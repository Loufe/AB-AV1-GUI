//! Level 0 discovery: the bounded breadth-first traversal that streams
//! generation-scoped rows, and the entry classification it applies.

use std::{
    collections::{BTreeSet, VecDeque},
    ffi::OsStr,
    io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crfty_core::{
    AnalysisCommand, AnalysisDirectoryFailure, AnalysisDisplayText, AnalysisGenerationId,
    AnalysisRowId, Command, DiscoveredEntry, DiscoveredKind, DiscoveryOrigin, Reply,
    VideoExtension,
};

use crate::{
    driver::CommandSender,
    scan::{DirectoryReadError, read_video_directory},
};

use super::lock;
use super::runtime::AnalysisGenerationRegistry;
use crate::job::CancellationSource;

const DISCOVERY_BATCH_SIZE: usize = 128;

pub(super) struct DiscoveryRequest {
    #[cfg(target_os = "linux")]
    pub(super) libraries: crate::libraries::Libraries,
    pub(super) generation: AnalysisGenerationId,
    pub(super) roots: Vec<PathBuf>,
    pub(super) extensions: BTreeSet<VideoExtension>,
    pub(super) registry: Arc<Mutex<AnalysisGenerationRegistry>>,
    pub(super) cancellation: CancellationSource,
}

impl DiscoveryRequest {
    fn read_directory(
        &self,
        path: &Path,
    ) -> Result<Option<crate::scan::VideoDirectory>, DirectoryReadError> {
        let cancelled = || self.cancellation.token().is_cancelled();
        #[cfg(target_os = "linux")]
        if self.libraries.restricted_mode() {
            return self
                .libraries
                .analysis_directory(path, &self.extensions, cancelled);
        }
        read_video_directory(path, &self.extensions, cancelled)
    }
}

pub(super) fn run_discovery_request(request: &DiscoveryRequest, commands: &CommandSender) {
    let Some(batch_size) = NonZeroUsize::new(DISCOVERY_BATCH_SIZE) else {
        return;
    };
    let generation = request.generation;
    let mut publish_error = None;
    let outcome = discover(request, batch_size, |command| {
        match commands.submit(Command::Analysis(command)) {
            Ok(Reply::Accepted) => true,
            Ok(Reply::Rejected { reason } | Reply::DurabilityUnknown { reason }) => {
                publish_error = Some(reason);
                false
            }
            Ok(reply) => {
                publish_error = Some(format!("unexpected Analysis discovery reply: {reply:?}"));
                false
            }
            Err(error) => {
                publish_error = Some(error.to_string());
                false
            }
        }
    });
    if request.cancellation.token().is_cancelled() {
        return;
    }
    let completion = if let Some(detail) = publish_error {
        tracing::debug!(
            generation = generation.0,
            "Analysis discovery publication stopped: {detail}"
        );
        AnalysisCommand::FailDiscovery {
            generation,
            detail: "Analysis discovery could not publish its results".to_owned(),
        }
    } else {
        match outcome {
            DiscoveryOutcome::Complete => AnalysisCommand::FinishDiscovery { generation },
            DiscoveryOutcome::Cancelled => return,
            DiscoveryOutcome::RowIdExhausted => AnalysisCommand::FailDiscovery {
                generation,
                detail: "Analysis row id space is exhausted".to_owned(),
            },
        }
    };
    match commands.submit(Command::Analysis(completion)) {
        Ok(Reply::Accepted | Reply::Rejected { .. }) => {}
        Ok(reply) => tracing::warn!(
            generation = generation.0,
            "unexpected Analysis completion reply: {reply:?}"
        ),
        Err(error) => tracing::warn!(
            generation = generation.0,
            "failed to submit Analysis completion: {error}"
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiscoveryOutcome {
    Complete,
    Cancelled,
    RowIdExhausted,
}

struct DirectoryTask {
    id: AnalysisRowId,
    path: PathBuf,
    source_root: PathBuf,
}

fn discover(
    request: &DiscoveryRequest,
    batch_size: NonZeroUsize,
    mut publish: impl FnMut(AnalysisCommand) -> bool,
) -> DiscoveryOutcome {
    let generation = request.generation;
    let cancellation = request.cancellation.token();
    let mut emit = |command| !cancellation.is_cancelled() && publish(command);
    let mut pending = VecDeque::new();
    let mut batch = Vec::with_capacity(batch_size.get());
    for root in &request.roots {
        if cancellation.is_cancelled() {
            return DiscoveryOutcome::Cancelled;
        }
        let id = match lock(&request.registry).insert(
            root.clone(),
            root.clone(),
            DiscoveredKind::Folder,
        ) {
            Ok(id) => id,
            Err(()) => return DiscoveryOutcome::RowIdExhausted,
        };
        batch.push(discovered_entry(id, DiscoveryOrigin::Root, root));
        pending.push_back(DirectoryTask {
            id,
            path: root.clone(),
            source_root: root.clone(),
        });
        if batch.len() == batch_size.get() && !emit_batch(generation, &mut emit, &mut batch) {
            return DiscoveryOutcome::Cancelled;
        }
    }
    if !batch.is_empty() && !emit_batch(generation, &mut emit, &mut batch) {
        return DiscoveryOutcome::Cancelled;
    }

    while let Some(directory) = pending.pop_front() {
        if cancellation.is_cancelled() {
            return DiscoveryOutcome::Cancelled;
        }
        let contents = match request.read_directory(&directory.path) {
            Ok(Some(contents)) => contents,
            Ok(None) => return DiscoveryOutcome::Cancelled,
            Err(error) => {
                let failure = match error {
                    DirectoryReadError::TraversalRefused => {
                        AnalysisDirectoryFailure::TraversalRefused
                    }
                    DirectoryReadError::Unreadable(error) => failure_for(error),
                };
                if !emit(AnalysisCommand::FailDirectory {
                    generation,
                    row_id: directory.id,
                    failure,
                }) {
                    return DiscoveryOutcome::Cancelled;
                }
                continue;
            }
        };
        for child in contents.entries {
            let kind = if child.is_directory {
                DiscoveredKind::Folder
            } else {
                DiscoveredKind::File
            };
            if cancellation.is_cancelled() {
                return DiscoveryOutcome::Cancelled;
            }
            let id = match lock(&request.registry).insert(
                child.path.clone(),
                directory.source_root.clone(),
                kind,
            ) {
                Ok(id) => id,
                Err(()) => return DiscoveryOutcome::RowIdExhausted,
            };
            batch.push(discovered_entry(
                id,
                DiscoveryOrigin::Child {
                    parent: directory.id,
                    kind,
                },
                &child.path,
            ));
            if kind == DiscoveredKind::Folder {
                pending.push_back(DirectoryTask {
                    id,
                    path: child.path,
                    source_root: directory.source_root.clone(),
                });
            }
            if batch.len() == batch_size.get() && !emit_batch(generation, &mut emit, &mut batch) {
                return DiscoveryOutcome::Cancelled;
            }
        }
        if !batch.is_empty() && !emit_batch(generation, &mut emit, &mut batch) {
            return DiscoveryOutcome::Cancelled;
        }
        if let Some((error, count)) = contents.errors
            && !emit(AnalysisCommand::FailDirectory {
                generation,
                row_id: directory.id,
                failure: AnalysisDirectoryFailure::EntriesUnavailable {
                    count,
                    detail: error.to_string(),
                },
            })
        {
            return DiscoveryOutcome::Cancelled;
        }
    }
    DiscoveryOutcome::Complete
}

fn emit_batch(
    generation: AnalysisGenerationId,
    emit: &mut impl FnMut(AnalysisCommand) -> bool,
    batch: &mut Vec<DiscoveredEntry>,
) -> bool {
    emit(AnalysisCommand::DiscoverEntries {
        generation,
        entries: std::mem::take(batch),
    })
}

fn discovered_entry(id: AnalysisRowId, origin: DiscoveryOrigin, path: &Path) -> DiscoveredEntry {
    let name = path.file_name().unwrap_or(path.as_os_str());
    DiscoveredEntry {
        id,
        origin,
        display_name: display_text(name),
        display_path: display_text(path.as_os_str()),
    }
}

pub(super) fn display_text(value: &OsStr) -> AnalysisDisplayText {
    AnalysisDisplayText {
        text: value.to_string_lossy().into_owned(),
        lossy: value.to_str().is_none(),
    }
}

pub(super) fn deduplicate_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    roots
        .into_iter()
        .filter(|root| !root.as_os_str().is_empty())
        .filter(|root| seen.insert(root.clone()))
        .collect()
}

fn failure_for(error: io::Error) -> AnalysisDirectoryFailure {
    match error.kind() {
        io::ErrorKind::NotFound => AnalysisDirectoryFailure::Missing,
        io::ErrorKind::PermissionDenied => AnalysisDirectoryFailure::PermissionDenied,
        io::ErrorKind::NotADirectory => AnalysisDirectoryFailure::NotDirectory,
        _ => AnalysisDirectoryFailure::Unavailable {
            detail: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::super::test_support::{extensions, test_directory};
    use super::*;

    fn request(roots: Vec<PathBuf>) -> DiscoveryRequest {
        DiscoveryRequest {
            #[cfg(target_os = "linux")]
            libraries: Default::default(),
            generation: AnalysisGenerationId(1),
            roots,
            extensions: extensions(),
            registry: Arc::new(Mutex::new(AnalysisGenerationRegistry::new(
                AnalysisGenerationId(1),
            ))),
            cancellation: CancellationSource::new(),
        }
    }

    #[expect(clippy::expect_used, reason = "fixture setup")]
    fn collect(request: &DiscoveryRequest, batch_size: usize) -> Vec<Vec<DiscoveredEntry>> {
        let mut batches = Vec::new();
        assert_eq!(
            discover(
                request,
                NonZeroUsize::new(batch_size).expect("non-zero batch"),
                |command| {
                    let AnalysisCommand::DiscoverEntries { entries, .. } = command else {
                        panic!("unexpected discovery command: {command:?}");
                    };
                    batches.push(entries);
                    true
                }
            ),
            DiscoveryOutcome::Complete
        );
        batches
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn streams_deterministic_breadth_first_rows_and_filters_extensions() {
        let root = test_directory("bfs");
        fs::write(root.join("b.mkv"), b"b").expect("b.mkv");
        fs::write(root.join("a.MP4"), b"a").expect("a.MP4");
        fs::write(root.join("notes.txt"), b"n").expect("notes.txt");
        fs::create_dir(root.join("zeta")).expect("zeta");
        fs::write(root.join("zeta/c.avi"), b"c").expect("c.avi");
        fs::create_dir(root.join("alpha")).expect("alpha");
        fs::write(root.join("alpha/d.wmv"), b"d").expect("d.wmv");

        fs::write(root.join(".b.crfty-71.part.mkv"), b"retained").expect("retained staging");

        let first_request = request(vec![root.clone()]);
        let first = collect(&first_request, 3);
        let second_request = request(vec![root.clone()]);
        let second = collect(&second_request, 3);
        assert_eq!(first, second);
        assert!(first.iter().all(|batch| batch.len() <= 3));
        let names: Vec<_> = first
            .into_iter()
            .flatten()
            .map(|row| row.display_name.text)
            .collect();
        assert_eq!(
            names,
            vec![
                root.file_name().expect("root name").to_string_lossy(),
                "a.MP4".into(),
                "alpha".into(),
                "b.mkv".into(),
                "zeta".into(),
                "d.wmv".into(),
                "c.avi".into(),
            ]
        );
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn deep_and_wide_trees_keep_parents_before_children_and_batches_bounded() {
        let root = test_directory("deep-wide");
        let mut current = root.clone();
        for depth in 0..20 {
            let next = current.join(format!("depth-{depth:02}"));
            fs::create_dir(&next).expect("deep directory");
            fs::write(current.join(format!("video-{depth:02}.mkv")), b"v").expect("deep video");
            current = next;
        }
        for index in 0..70 {
            fs::write(root.join(format!("wide-{index:03}.mp4")), b"w").expect("wide video");
        }
        let request = request(vec![root.clone()]);
        let batches = collect(&request, 7);
        assert!(batches.len() > 10);
        assert!(batches.iter().all(|batch| batch.len() <= 7));
        let mut published_folders = BTreeSet::new();
        for batch in batches {
            for entry in &batch {
                if let DiscoveryOrigin::Child { parent, .. } = entry.origin {
                    assert!(published_folders.contains(&parent));
                }
            }
            published_folders.extend(
                batch
                    .into_iter()
                    .filter(|entry| entry.origin.kind() == DiscoveredKind::Folder)
                    .map(|entry| entry.id),
            );
        }
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn duplicate_roots_are_removed_without_normalizing_native_spelling() {
        let root = test_directory("duplicates");
        let roots = deduplicate_roots(vec![root.clone(), root.clone(), PathBuf::new()]);
        assert_eq!(roots, vec![root.clone()]);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn disappearing_directory_is_a_typed_row_failure_and_does_not_abort() {
        let root = test_directory("disappearing");
        let doomed = root.join("a-doomed");
        fs::create_dir(&doomed).expect("doomed directory");
        let kept = root.join("z-kept");
        fs::create_dir(&kept).expect("kept directory");
        fs::write(kept.join("movie.mkv"), b"v").expect("movie");
        let request = request(vec![root.clone()]);
        let mut batches = Vec::new();
        let mut doomed_id = None;
        let mut failures = Vec::new();
        assert_eq!(
            discover(&request, NonZeroUsize::new(32).expect("batch"), |command| {
                match command {
                    AnalysisCommand::DiscoverEntries { entries, .. } => {
                        if let Some(row) = entries
                            .iter()
                            .find(|row| row.display_name.text == "a-doomed")
                        {
                            assert!(doomed_id.replace(row.id).is_none());
                            fs::remove_dir(&doomed).expect("remove doomed");
                        }
                        batches.push(entries);
                    }
                    AnalysisCommand::FailDirectory {
                        row_id, failure, ..
                    } => {
                        assert_eq!(Some(row_id), doomed_id);
                        failures.push(failure);
                    }
                    other => panic!("unexpected discovery command: {other:?}"),
                }
                true
            }),
            DiscoveryOutcome::Complete
        );
        let rows: Vec<_> = batches.into_iter().flatten().collect();
        assert_eq!(failures, vec![AnalysisDirectoryFailure::Missing]);
        assert!(rows.iter().any(|row| row.display_name.text == "movie.mkv"));
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn cancellation_is_checked_before_the_next_batch() {
        let root = test_directory("cancel");
        for index in 0..10 {
            fs::write(root.join(format!("video-{index:02}.mkv")), b"v").expect("video");
        }
        let request = request(vec![root.clone()]);
        let mut batches = Vec::new();
        assert_eq!(
            discover(&request, NonZeroUsize::new(2).expect("batch"), |command| {
                batches.push(command);
                request.cancellation.cancel();
                true
            }),
            DiscoveryOutcome::Cancelled
        );
        assert_eq!(batches.len(), 1);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn non_unicode_paths_remain_native_and_display_is_marked_lossy() {
        use std::os::unix::ffi::OsStringExt;

        let root = test_directory("non-unicode");
        let name = std::ffi::OsString::from_vec(b"movie-\x80.mkv".to_vec());
        let path = root.join(&name);
        fs::write(&path, b"v").expect("non-unicode video");
        let request = request(vec![root.clone()]);
        let rows: Vec<_> = collect(&request, 32).into_iter().flatten().collect();
        let row = rows
            .iter()
            .find(|row| row.origin.kind() == DiscoveredKind::File)
            .expect("file row");
        assert!(row.display_name.lossy);
        let native = lock(&request.registry)
            .rows
            .get(&row.id)
            .expect("native row")
            .path
            .clone();
        assert_eq!(native, path);
        fs::remove_dir_all(root).expect("remove fixture");
    }

    #[cfg(windows)]
    #[test]
    fn windows_verbatim_and_unc_root_spellings_are_retained() -> Result<(), &'static str> {
        let roots = vec![
            PathBuf::from(r"\\?\C:\Videos\Long Folder"),
            PathBuf::from(r"\\server\share\Videos"),
        ];
        let request = request(roots.clone());
        // Stop after registering the roots so the fixture never contacts a share.
        let outcome = discover(
            &request,
            NonZeroUsize::new(roots.len()).ok_or("no fixture roots")?,
            |command| {
                assert!(
                    matches!(command, AnalysisCommand::DiscoverEntries { entries, .. } if entries.len() == roots.len())
                );
                false
            },
        );
        assert_eq!(outcome, DiscoveryOutcome::Cancelled);
        let native: Vec<_> = lock(&request.registry)
            .rows
            .values()
            .map(|row| row.path.clone())
            .collect();
        assert_eq!(native, roots);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn symlinked_directories_are_not_traversed() {
        let root = test_directory("symlink");
        let target = test_directory("symlink-target");
        fs::write(target.join("hidden.mkv"), b"v").expect("hidden video");
        std::os::unix::fs::symlink(&target, root.join("linked")).expect("directory symlink");
        fs::write(root.join("visible.mkv"), b"v").expect("visible video");
        let request = request(vec![root.clone()]);
        let names: Vec<_> = collect(&request, 32)
            .into_iter()
            .flatten()
            .map(|row| row.display_name.text)
            .collect();
        assert!(names.contains(&"visible.mkv".to_owned()));
        assert!(!names.contains(&"hidden.mkv".to_owned()));
        assert!(!names.contains(&"linked".to_owned()));
        fs::remove_dir_all(root).expect("remove fixture");
        fs::remove_dir_all(target).expect("remove target");
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn inaccessible_directory_is_typed_when_permissions_are_enforced() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_directory("permission");
        let secret = root.join("secret");
        fs::create_dir(&secret).expect("secret");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).expect("chmod");
        if fs::read_dir(&secret).is_ok() {
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).expect("restore");
            fs::remove_dir_all(root).expect("remove fixture");
            return;
        }
        let request = request(vec![root.clone()]);
        let mut secret_id = None;
        let mut failures = Vec::new();
        let outcome = discover(&request, NonZeroUsize::new(32).expect("batch"), |command| {
            match command {
                AnalysisCommand::DiscoverEntries { entries, .. } => {
                    if let Some(entry) = entries
                        .iter()
                        .find(|entry| entry.display_name.text == "secret")
                    {
                        secret_id = Some(entry.id);
                    }
                }
                AnalysisCommand::FailDirectory {
                    row_id, failure, ..
                } => failures.push((row_id, failure)),
                other => panic!("unexpected discovery command: {other:?}"),
            }
            true
        });
        assert_eq!(outcome, DiscoveryOutcome::Complete);
        assert_eq!(
            failures,
            [(
                secret_id.expect("secret folder"),
                AnalysisDirectoryFailure::PermissionDenied
            )]
        );
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).expect("restore");
        fs::remove_dir_all(root).expect("remove fixture");
    }
}

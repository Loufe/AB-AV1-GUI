//! Filesystem discovery for queue adds.
//!
//! Expands user-selected files and folders into concrete video files plus
//! their enqueue facts (path hash and destructive identity). Analysis Level 0
//! deliberately uses the generation-scoped `analysis` runtime instead: queue adds need an eager
//! complete list and enqueue identities, while Analysis must stream native
//! path rows without hashing.

use std::{
    collections::{BTreeSet, VecDeque},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use crfty_core::{DestructiveIdentity, PathHash, TimestampReliability, VideoExtension};

use crate::media;

/// One discovered file with its enqueue facts. Facts are best-effort: a
/// failed stat or canonicalization yields `None` and the add fails open —
/// the reducer enqueues the item and claim-time inspection is authoritative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScannedFile {
    pub path: PathBuf,
    pub path_hash: Option<PathHash>,
    pub identity: Option<DestructiveIdentity>,
    pub timestamp_reliability: TimestampReliability,
    /// The added folder this file was discovered under; `None` for files
    /// passed directly. Feeds `OutputTarget::SeparateFolder`'s
    /// relative-tree layout.
    pub source_root: Option<PathBuf>,
}

/// Expand inputs in argument order and folders in breadth-first name order.
/// Explicit files bypass extension filtering. Both forms skip staging names
/// and links. Unreadable entries are logged and skipped.
#[must_use]
pub(crate) fn expand_inputs(
    inputs: &[PathBuf],
    extensions: &BTreeSet<VideoExtension>,
) -> Vec<ScannedFile> {
    let mut files = Vec::new();
    for input in inputs {
        match fs::symlink_metadata(input) {
            Ok(metadata) if is_link_or_reparse(&metadata) => continue,
            Ok(metadata) if metadata.is_dir() => expand_folder(input, extensions, &mut files),
            Ok(metadata) if metadata.is_file() && !crate::output::is_staging_file(input) => {
                files.push(scanned(input.clone(), None));
            }
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!(path = ?input, %error, "skipping unreadable input");
            }
        }
    }
    files
}

fn expand_folder(root: &Path, extensions: &BTreeSet<VideoExtension>, files: &mut Vec<ScannedFile>) {
    let mut pending = VecDeque::from([root.to_path_buf()]);
    while let Some(directory) = pending.pop_front() {
        let contents = match read_video_directory(&directory, extensions, || false) {
            Ok(Some(contents)) => contents,
            Ok(None) => break,
            Err(DirectoryReadError::Unreadable(error)) => {
                tracing::warn!(?directory, %error, "skipping unreadable directory");
                continue;
            }
            Err(DirectoryReadError::TraversalRefused) => {
                tracing::warn!(?directory, "skipping linked directory");
                continue;
            }
        };
        if let Some((error, count)) = contents.errors {
            tracing::warn!(?directory, %error, "skipping {count} unreadable entries");
        }
        for entry in contents.entries {
            if entry.is_directory {
                pending.push_back(entry.path);
            } else {
                files.push(scanned(entry.path, Some(root.to_path_buf())));
            }
        }
    }
}

pub(crate) struct VideoEntry {
    pub path: PathBuf,
    pub is_directory: bool,
}

pub(crate) type VideoDirectory = DirectoryContents<VideoEntry>;

pub(crate) struct DirectoryContents<T> {
    pub entries: Vec<T>,
    /// First entry error and total number of failed lookups.
    pub errors: Option<(io::Error, u32)>,
}

pub(crate) enum DirectoryReadError {
    TraversalRefused,
    Unreadable(io::Error),
}

pub(crate) fn read_video_directory(
    path: &Path,
    extensions: &BTreeSet<VideoExtension>,
    is_cancelled: impl Fn() -> bool,
) -> Result<Option<VideoDirectory>, DirectoryReadError> {
    if is_cancelled() {
        return Ok(None);
    }
    let metadata = fs::symlink_metadata(path).map_err(DirectoryReadError::Unreadable)?;
    if is_link_or_reparse(&metadata) {
        return Err(DirectoryReadError::TraversalRefused);
    }
    if !metadata.is_dir() {
        return Err(DirectoryReadError::Unreadable(
            io::ErrorKind::NotADirectory.into(),
        ));
    }
    if is_cancelled() {
        return Ok(None);
    }
    let entries = fs::read_dir(path).map_err(DirectoryReadError::Unreadable)?;
    let Some(mut contents) = collect_entries(
        entries,
        |entry| video_entry(&entry, extensions),
        &is_cancelled,
    ) else {
        return Ok(None);
    };
    contents
        .entries
        .sort_by(|left, right| left.path.cmp(&right.path));
    Ok((!is_cancelled()).then_some(contents))
}

pub(crate) fn collect_entries<T>(
    entries: impl IntoIterator<Item = io::Result<fs::DirEntry>>,
    mut read_entry: impl FnMut(fs::DirEntry) -> io::Result<Option<T>>,
    is_cancelled: impl Fn() -> bool,
) -> Option<DirectoryContents<T>> {
    let mut contents = DirectoryContents {
        entries: Vec::new(),
        errors: None,
    };
    for entry in entries {
        if is_cancelled() {
            return None;
        }
        match entry.and_then(&mut read_entry) {
            Ok(Some(entry)) => contents.entries.push(entry),
            Ok(None) => {}
            Err(error) => {
                let (_, count) = contents.errors.get_or_insert((error, 0));
                *count = count.saturating_add(1);
            }
        }
    }
    Some(contents)
}

fn video_entry(
    entry: &fs::DirEntry,
    extensions: &BTreeSet<VideoExtension>,
) -> io::Result<Option<VideoEntry>> {
    let file_type = entry.file_type()?;
    if file_type.is_symlink() {
        return Ok(None);
    }
    let path = entry.path();
    #[cfg(windows)]
    if is_link_or_reparse(&fs::symlink_metadata(&path)?) {
        return Ok(None);
    }
    let is_directory = file_type.is_dir();
    Ok(
        (is_directory || file_type.is_file() && is_discoverable_video(&path, extensions))
            .then_some(VideoEntry { path, is_directory }),
    )
}

#[cfg(not(windows))]
pub(crate) fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
pub(crate) fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
}

pub(crate) fn is_discoverable_video(path: &Path, extensions: &BTreeSet<VideoExtension>) -> bool {
    !crate::output::is_staging_file(path)
        && path.extension().is_some_and(|extension| {
            extensions.iter().any(|candidate| {
                extension.eq_ignore_ascii_case(OsStr::new(candidate.as_extension()))
            })
        })
}

fn scanned(path: PathBuf, source_root: Option<PathBuf>) -> ScannedFile {
    let path_hash = match media::path_hash(&path) {
        Ok(hash) => Some(hash),
        Err(error) => {
            tracing::warn!(?path, %error, "failed to hash path");
            None
        }
    };
    let identity = match media::destructive_identity(&path) {
        Ok(identity) => Some(identity),
        Err(error) => {
            tracing::warn!(?path, %error, "failed to identify file");
            None
        }
    };
    let timestamp_reliability = identity
        .as_ref()
        .map_or(TimestampReliability::Unknown, |identity| {
            media::timestamp_reliability(identity, std::time::SystemTime::now())
        });
    ScannedFile {
        path,
        path_hash,
        identity,
        timestamp_reliability,
        source_root,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use crfty_core::VideoExtension;

    use super::{expand_inputs, read_video_directory};

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    #[expect(clippy::expect_used, reason = "fixture setup")]
    fn test_directory(label: &str) -> PathBuf {
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("crfty-{label}-{}-{sequence}", std::process::id()));
        fs::create_dir(&path).expect("fixture directory");
        path
    }

    fn all_extensions() -> std::collections::BTreeSet<VideoExtension> {
        [
            VideoExtension::Mp4,
            VideoExtension::Mkv,
            VideoExtension::Avi,
            VideoExtension::Wmv,
        ]
        .into_iter()
        .collect()
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn folders_expand_breadth_first_in_sorted_order_with_facts() {
        let root = test_directory("scan-bfs");
        fs::write(root.join("b.mkv"), b"b").expect("b.mkv");
        fs::write(root.join("a.mp4"), b"aa").expect("a.mp4");
        fs::write(root.join("notes.txt"), b"skip").expect("notes.txt");
        fs::create_dir(root.join("zebra")).expect("zebra");
        fs::write(root.join("zebra").join("c.avi"), b"ccc").expect("c.avi");
        fs::create_dir(root.join("alpha")).expect("alpha");
        fs::write(root.join("alpha").join("d.wmv"), b"dddd").expect("d.wmv");
        fs::create_dir(root.join("alpha").join("empty")).expect("empty");

        fs::write(root.join(".b.crfty-71.part.mkv"), b"retained").expect("retained staging");

        let files = expand_inputs(std::slice::from_ref(&root), &all_extensions());

        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        assert_eq!(
            paths,
            vec![
                root.join("a.mp4"),
                root.join("b.mkv"),
                root.join("alpha").join("d.wmv"),
                root.join("zebra").join("c.avi"),
            ]
        );
        for file in &files {
            assert_eq!(file.source_root.as_deref(), Some(root.as_path()));
            assert!(file.path_hash.is_some());
        }
        let sizes: Vec<_> = files
            .iter()
            .map(|file| file.identity.as_ref().expect("identity").size)
            .collect();
        assert_eq!(sizes, vec![2, 1, 4, 3]);
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn extension_filter_is_case_insensitive_and_honors_the_configured_set() {
        let root = test_directory("scan-case");
        fs::write(root.join("upper.MKV"), b"u").expect("upper.MKV");
        fs::write(root.join("mixed.Mp4"), b"m").expect("mixed.Mp4");
        fs::write(root.join("plain.avi"), b"p").expect("plain.avi");
        fs::write(root.join("noext"), b"n").expect("noext");

        let only_mkv = [VideoExtension::Mkv].into_iter().collect();
        let files = expand_inputs(std::slice::from_ref(&root), &only_mkv);
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        assert_eq!(paths, vec![root.join("upper.MKV")]);
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn direct_file_inputs_bypass_the_filter_and_carry_no_source_root() {
        let root = test_directory("scan-direct");
        let file = root.join("explicit.webm");
        fs::write(&file, b"webm").expect("explicit.webm");

        let files = expand_inputs(std::slice::from_ref(&file), &all_extensions());
        assert_eq!(files.len(), 1);
        let scanned = files.first().expect("one file");
        assert_eq!(scanned.path, file);
        assert_eq!(scanned.source_root, None);
        assert!(scanned.path_hash.is_some());
        assert_eq!(scanned.identity.as_ref().expect("identity").size, 4);
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[test]
    fn explicit_inputs_and_complete_folders_keep_argument_order() -> std::io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let first = fixture.path().join("z-first");
        let second = fixture.path().join("a-second");
        let explicit = fixture.path().join("explicit.webm");
        fs::create_dir_all(first.join("nested"))?;
        fs::create_dir(&second)?;
        let expected = [
            first.join("top.MKV"),
            first.join("nested/deep.mkv"),
            explicit.clone(),
            second.join("other.mkv"),
        ];
        for path in &expected {
            fs::write(path, b"fixture")?;
        }
        let files = expand_inputs(&[first, explicit, second], &all_extensions());
        assert!(files.into_iter().map(|file| file.path).eq(expected));
        Ok(())
    }

    #[test]
    fn cancellation_discards_a_directory_snapshot() -> std::io::Result<()> {
        let fixture = tempfile::tempdir()?;
        fs::write(fixture.path().join("movie.mkv"), b"fixture")?;
        let checks = Cell::new(0);
        let contents = read_video_directory(fixture.path(), &all_extensions(), || {
            checks.set(checks.get() + 1);
            checks.get() > 3
        });
        assert!(matches!(contents, Ok(None)));
        Ok(())
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn empty_folders_and_missing_inputs_yield_nothing() {
        let root = test_directory("scan-empty");
        let missing = root.join("does-not-exist");
        assert_eq!(
            expand_inputs(&[root.clone(), missing], &all_extensions()),
            Vec::new()
        );
        fs::remove_dir_all(root).expect("remove fixture directory");
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn symlinked_directories_and_files_are_not_followed() {
        let root = test_directory("scan-symlink");
        let real = test_directory("scan-symlink-target");
        fs::write(real.join("real.mkv"), b"r").expect("real.mkv");
        fs::write(root.join("kept.mkv"), b"k").expect("kept.mkv");
        std::os::unix::fs::symlink(&real, root.join("loop")).expect("dir symlink");
        std::os::unix::fs::symlink(real.join("real.mkv"), root.join("alias.mkv"))
            .expect("file symlink");

        let files = expand_inputs(std::slice::from_ref(&root), &all_extensions());
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        assert_eq!(paths, vec![root.join("kept.mkv")]);
        assert!(expand_inputs(&[root.join("alias.mkv")], &all_extensions()).is_empty());
        assert!(expand_inputs(&[root.join("loop")], &all_extensions()).is_empty());
        fs::remove_dir_all(root).expect("remove fixture directory");
        fs::remove_dir_all(real).expect("remove target directory");
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn unreadable_directories_are_skipped_without_aborting_the_scan() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_directory("scan-unreadable");
        fs::write(root.join("visible.mkv"), b"v").expect("visible.mkv");
        let secret = root.join("secret");
        fs::create_dir(&secret).expect("secret directory");
        fs::write(secret.join("hidden.mkv"), b"h").expect("hidden.mkv");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).expect("chmod");
        if fs::read_dir(&secret).is_ok() {
            // Running privileged: an unreadable directory is unrepresentable.
            fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).expect("chmod back");
            fs::remove_dir_all(root).expect("remove fixture directory");
            return;
        }

        let files = expand_inputs(std::slice::from_ref(&root), &all_extensions());
        let paths: Vec<_> = files.iter().map(|file| file.path.clone()).collect();
        assert_eq!(paths, vec![root.join("visible.mkv")]);

        fs::set_permissions(&secret, fs::Permissions::from_mode(0o755)).expect("chmod back");
        fs::remove_dir_all(root).expect("remove fixture directory");
    }
}

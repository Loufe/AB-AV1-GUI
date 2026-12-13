//! Resource inspection runs on the submitting thread. The writer supplies
//! paths, then checks facts against live state at the actual commit boundary.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::mpsc,
};

use crfty_core::{
    AnalysisCommand, AnalysisSelection, Command, DurableState, OutputDelta, QueueCommand,
    QueueItemId, ResourceFacts, ResourceIdentity, RunId, WorkerCommand,
};

use super::{CommandSender, DriverCommand, SubmitError};
use crate::media::destructive_identity;

pub(super) enum Inspection {
    Add,
    Retry(QueueItemId),
    Write(RunId),
}

impl Inspection {
    fn for_command(command: &DriverCommand) -> Option<Self> {
        match command {
            DriverCommand::QueuePaths { .. } | DriverCommand::AnalysisQueue { .. } => {
                Some(Self::Add)
            }
            DriverCommand::Core(command) => match command.as_ref() {
                Command::Queue(QueueCommand::AddMany { .. })
                | Command::Analysis(AnalysisCommand::Enqueue { .. }) => Some(Self::Add),
                Command::Queue(QueueCommand::Retry { item_id, .. }) => Some(Self::Retry(*item_id)),
                Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
                    transaction,
                })) => Some(Self::Write(transaction.run_id)),
                Command::Worker(WorkerCommand::Output(OutputDelta::RetryStaging {
                    run_id,
                    ..
                })) => Some(Self::Write(*run_id)),
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn paths(self, state: &DurableState) -> Vec<PathBuf> {
        let mut paths = state
            .active_writes()
            .map(Path::to_owned)
            .collect::<Vec<_>>();
        match self {
            Self::Write(run) => paths.extend(state.protected_inputs(run).map(Path::to_owned)),
            Self::Retry(id) if !paths.is_empty() => {
                if let Some(item) = state.queue.iter().find(|item| item.id == id) {
                    paths.push(item.input.clone());
                }
            }
            _ => {}
        }
        paths
    }
}

impl CommandSender {
    pub(super) fn inspect(&self, command: &DriverCommand) -> Result<ResourceFacts, SubmitError> {
        let Some(inspection) = Inspection::for_command(command) else {
            return Ok(ResourceFacts::new());
        };
        let (reply, receiver) = mpsc::sync_channel(1);
        self.send_driver(
            DriverCommand::ReadResources { inspection, reply },
            ResourceFacts::new(),
        )?;
        let mut paths = receiver
            .recv()
            .map_err(|_| SubmitError::ReplyDisconnected)?;
        if paths.is_empty() {
            return Ok(ResourceFacts::new());
        }
        extend_paths(command, &mut paths);
        let mut facts = ResourceFacts::new();
        let mut parents = BTreeMap::new();
        for path in paths {
            #[cfg(target_os = "linux")]
            let resource = if self.libraries.restricted_mode() {
                self.libraries.resource(&path)
            } else {
                identify(&path, &mut parents)
            };
            #[cfg(not(target_os = "linux"))]
            let resource = identify(&path, &mut parents);
            match resource {
                Ok(resource) => {
                    facts.insert(path, resource);
                }
                Err(error) => {
                    tracing::warn!(%error, "Could not establish resource identity for output admission")
                }
            }
        }
        Ok(facts)
    }
}

fn extend_paths(command: &DriverCommand, paths: &mut Vec<PathBuf>) {
    match command {
        DriverCommand::QueuePaths { files, .. } => {
            paths.extend(files.iter().map(|file| file.path.clone()))
        }
        DriverCommand::AnalysisQueue { request, registry } => {
            let selected = match &request.selection {
                AnalysisSelection::AllFiles => None,
                AnalysisSelection::Selected { row_ids } => {
                    Some(row_ids.iter().copied().collect::<BTreeSet<_>>())
                }
            };
            let registry = registry.lock().unwrap_or_else(|poisoned| {
                tracing::warn!("Resource inspection recovered a poisoned native-path registry");
                poisoned.into_inner()
            });
            paths.extend(
                registry
                    .rows
                    .iter()
                    .filter(|(id, row)| {
                        row.kind == crate::analysis::NativeEntryKind::File
                            && selected.as_ref().is_none_or(|ids| ids.contains(id))
                    })
                    .map(|(_, row)| row.path.clone()),
            );
        }
        DriverCommand::Core(command) => match command.as_ref() {
            Command::Queue(QueueCommand::AddMany { requests }) => {
                paths.extend(requests.iter().map(|request| request.input.clone()))
            }
            Command::Analysis(AnalysisCommand::Enqueue { files, .. }) => {
                paths.extend(files.iter().map(|file| file.input.clone()))
            }
            Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted { transaction })) => {
                paths.extend(transaction.writes().map(Path::to_owned))
            }
            Command::Worker(WorkerCommand::Output(OutputDelta::RetryStaging {
                next_path, ..
            })) => paths.push(next_path.clone()),
            _ => {}
        },
        _ => {}
    }
}

fn identify(
    path: &Path,
    parents: &mut BTreeMap<PathBuf, crfty_core::FileSystemId>,
) -> io::Result<ResourceIdentity> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing file or directory name",
        )
    };
    let mut parent = path.parent().ok_or_else(invalid)?;
    if parent.as_os_str().is_empty() {
        parent = Path::new(".");
    }
    let mut name = PathBuf::from(path.file_name().ok_or_else(invalid)?);
    let object = match destructive_identity(path) {
        Ok(identity) => Some(identity.file_id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A dangling symlink does not establish a vacant entry.
            match std::fs::symlink_metadata(path) {
                Err(absent) if absent.kind() == io::ErrorKind::NotFound => None,
                Err(other) => return Err(other),
                Ok(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    // A queued library can be offline. Anchor a demonstrably absent
    // subtree at its nearest existing ancestor, preserving directory aliases.
    let parent = loop {
        if let Some(id) = parents.get(parent) {
            break id.clone();
        }
        match destructive_identity(parent) {
            Ok(identity) => {
                parents.insert(parent.to_owned(), identity.file_id.clone());
                break identity.file_id;
            }
            Err(error) if object.is_none() && error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(parent) {
                    Err(absent) if absent.kind() == io::ErrorKind::NotFound => {}
                    Err(other) => return Err(other),
                    Ok(_) => return Err(error),
                }
                name = Path::new(parent.file_name().ok_or_else(invalid)?).join(name);
                parent = parent.parent().ok_or_else(invalid)?;
                if parent.as_os_str().is_empty() {
                    parent = Path::new(".");
                }
            }
            Err(error) => return Err(error),
        }
    };
    #[cfg(windows)]
    let name = name
        .to_str()
        .ok_or_else(invalid)?
        .trim_end_matches(['.', ' '])
        .to_uppercase();
    Ok(ResourceIdentity {
        parent,
        name: name.into(),
        object,
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, io};

    fn identify(path: &std::path::Path) -> io::Result<crfty_core::ResourceIdentity> {
        super::identify(path, &mut std::collections::BTreeMap::new())
    }

    #[test]
    fn aliases_retain_the_object_id_and_vacant_entries_retain_the_parent() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let target = folder.path().join("output.mkv");
        let vacant = identify(&target)?;
        assert!(vacant.object.is_none());
        fs::write(&target, b"fixture")?;
        let alias = folder.path().join("elsewhere.mkv");
        fs::hard_link(&target, &alias)?;
        let existing = identify(&target)?;
        assert_eq!(existing.parent, vacant.parent);
        assert_eq!(existing.name, vacant.name);
        assert!(existing.object.is_some());
        assert_eq!(existing.object, identify(&alias)?.object);
        Ok(())
    }

    #[test]
    fn offline_subtree_has_a_distinct_identity_from_a_sibling_output() -> io::Result<()> {
        let folder = tempfile::tempdir()?;
        let missing = identify(&folder.path().join("offline/series/episode.mkv"))?;
        let sibling = identify(&folder.path().join("episode.mkv"))?;
        assert_eq!(missing.parent, sibling.parent);
        assert_ne!(missing.name, sibling.name);
        assert!(missing.object.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn directory_symlink_identifies_one_vacant_entry_and_dangling_links_fail_closed()
    -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let folder = tempfile::tempdir()?;
        let target = folder.path().join("output.mkv");
        let alias = folder.path().join("alias");
        symlink(folder.path(), &alias)?;
        assert_eq!(identify(&target)?, identify(&alias.join("output.mkv"))?);
        symlink(folder.path().join("missing.mkv"), &target)?;
        assert!(identify(&target).is_err());
        assert!(identify(&target.join("nested/input.mkv")).is_err());
        assert_eq!(
            identify(&alias.join("missing/input.mkv"))?,
            identify(&folder.path().join("missing/input.mkv"))?
        );
        Ok(())
    }
}

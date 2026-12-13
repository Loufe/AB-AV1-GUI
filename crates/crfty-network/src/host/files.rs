//! References belong to this particular coordinator. Keep a bounded number
//! of selections and never interpret a display name as part of a path.
use std::{collections::VecDeque, io};

use crfty_core::{Reply, SkipReason};
use crfty_engine::{
    coordinator::UserCommandSender,
    libraries::{LibraryEntry, LibraryRole},
};

use crate::wire::{Entry, FileError, FileRef, Listing, PAGE_SIZE, Response, Role};

const MAX_REFERENCES: usize = 4096;

#[derive(Default)]
pub(super) struct Browser {
    entries: VecDeque<(FileRef, LibraryEntry)>,
}

impl Browser {
    fn resolve(&self, id: &FileRef, role: LibraryRole) -> Result<&LibraryEntry, FileError> {
        let (_, entry) = self
            .entries
            .iter()
            .find(|(key, _)| key == id)
            .ok_or(FileError::Expired)?;
        if entry.role != role {
            return Err(FileError::Denied);
        }
        Ok(entry)
    }

    pub(super) fn list(
        &mut self,
        commands: &UserCommandSender,
        role: Role,
        directory: Option<FileRef>,
        offset: u64,
    ) -> Result<Response, FileError> {
        let role = match role {
            Role::Input => LibraryRole::Input,
            Role::Output => LibraryRole::Output,
        };
        let selected = directory
            .as_ref()
            .map(|id| self.resolve(id, role))
            .transpose()?;
        let files = commands
            .browse_library(role, selected)
            .map_err(file_error)?;
        if let Some(id) = directory
            && let Some(index) = self.entries.iter().position(|(key, _)| key == &id)
            && let Some(folder) = self.entries.remove(index)
        {
            self.entries.push_back(folder);
        }
        let total = files.len() as u64;
        let offset = offset.min(total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        let mut entries = Vec::new();
        for file in files
            .into_iter()
            .skip(offset as usize)
            .take(PAGE_SIZE as usize)
        {
            let mut random = [0; 16];
            getrandom::fill(&mut random).map_err(|error| {
                tracing::error!(%error, "Cannot issue a server file reference");
                FileError::Unavailable
            })?;
            let id = FileRef(format!("{:032x}", u128::from_ne_bytes(random)));
            entries.push(Entry {
                name: file.name.clone(),
                id: id.clone(),
                directory: file.directory,
            });
            if self.entries.len() == MAX_REFERENCES {
                self.entries.pop_front();
            }
            self.entries.push_back((id, file));
        }
        Ok(Response::Listing(Listing {
            entries,
            total,
            offset,
        }))
    }

    pub(super) fn add(
        &self,
        commands: &UserCommandSender,
        source: &FileRef,
        destination: &FileRef,
    ) -> Result<Response, FileError> {
        let source = self.resolve(source, LibraryRole::Input)?;
        let destination = self.resolve(destination, LibraryRole::Output)?;
        let result = commands
            .queue_add_selection(source, destination)
            .map_err(file_error)?;
        match result {
            Reply::QueueAdded(summary) => {
                let mut skipped = 0u32;
                let mut unpersistable = 0;
                for (reason, count) in summary.skipped {
                    skipped = skipped.saturating_add(count);
                    if reason == SkipReason::PathNotPersistable {
                        unpersistable = count;
                    }
                }
                Ok(Response::Added {
                    added: summary.added,
                    skipped,
                    unpersistable,
                })
            }
            Reply::Rejected { .. } => Ok(Response::Rejected),
            _ => {
                tracing::warn!("Could not confirm server file submission");
                Ok(Response::Unknown)
            }
        }
    }
}

fn file_error(error: io::Error) -> FileError {
    tracing::warn!(kind = ?error.kind(), "Could not access server library selection");
    match error.kind() {
        io::ErrorKind::PermissionDenied => FileError::Denied,
        _ => FileError::Unavailable,
    }
}

#[cfg(test)]
mod tests;

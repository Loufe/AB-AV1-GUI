//! References belong to this particular coordinator. Keep a bounded number
//! of selections and never interpret a display name as part of a path.
use std::{
    collections::VecDeque,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
};

use crfty_core::{Reply, SkipReason};
use crfty_engine::{
    coordinator::UserCommandSender,
    libraries::{LibraryEntry, LibraryRole},
};

use super::{Control, Host, call};
use crate::wire::{
    AddOutcome, AddStatus, AddSummary, Entry, FileError, FileRef, Listing, PAGE_SIZE, Response,
    Role,
};

const MAX_REFERENCES: usize = 4096;

#[derive(Default)]
pub(super) struct Browser {
    entries: VecDeque<(FileRef, LibraryEntry)>,
}

impl Browser {
    pub(super) fn resolve(
        &self,
        id: &FileRef,
        role: LibraryRole,
    ) -> Result<&LibraryEntry, FileError> {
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
        let total = files.entries.len() as u64;
        let offset = offset.min(total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        let mut entries = Vec::new();
        for file in files
            .entries
            .into_iter()
            .skip(offset as usize)
            .take(PAGE_SIZE as usize)
        {
            let id = FileRef(super::random_key().map_err(|_| FileError::Unavailable)?);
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
            unavailable: files.skipped,
            entries,
            total,
            offset,
        }))
    }
}

/// Expanding a folder on slow storage can outlast the exchange deadline. One
/// add at a time runs on its own thread and the queue view reports its outcome.
#[derive(Default)]
pub(super) struct Adds {
    status: Arc<Mutex<Option<AddStatus>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Adds {
    pub(super) fn status(&self) -> Option<AddStatus> {
        *lock(&self.status)
    }

    /// Accept `work` unless an earlier add is still running.
    pub(super) fn start(&self, work: impl FnOnce() -> AddOutcome + Send + 'static) -> Response {
        let mut thread = lock(&self.thread);
        let previous = {
            let mut status = lock(&self.status);
            if *status == Some(AddStatus::Running) {
                return Response::Rejected;
            }
            status.replace(AddStatus::Running)
        };
        settle(thread.take());
        let status = Arc::clone(&self.status);
        let spawned = thread::Builder::new()
            .name("crfty-server-add".to_owned())
            .spawn(move || {
                let outcome = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
                    tracing::error!("Server file add panicked");
                    AddOutcome::Unknown
                });
                *lock(&status) = Some(AddStatus::Finished(outcome));
            });
        match spawned {
            Ok(handle) => {
                *thread = Some(handle);
                Response::Accepted
            }
            Err(error) => {
                tracing::error!(%error, "Cannot start a server file add");
                *lock(&self.status) = previous;
                Response::Rejected
            }
        }
    }

    pub(super) fn join(&self) {
        settle(lock(&self.thread).take());
    }
}

fn settle(thread: Option<JoinHandle<()>>) {
    if let Some(thread) = thread
        && thread.join().is_err()
    {
        tracing::error!("Server file add failed to settle");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Host {
    pub(super) fn add(&self, source: &FileRef, destination: &FileRef) -> Response {
        let (source, destination) = {
            let Ok(browser) = self.browser.try_lock() else {
                return Response::Rejected;
            };
            match (
                browser.resolve(source, LibraryRole::Input),
                browser.resolve(destination, LibraryRole::Output),
            ) {
                (Ok(source), Ok(destination)) => (source.clone(), destination.clone()),
                (Err(error), _) | (_, Err(error)) => return Response::FileError(error),
            }
        };
        if self.control(Control::CheckReady) != Response::Accepted {
            return Response::Rejected;
        }
        let commands = self.commands.clone();
        let requests = self.requests.clone();
        self.adds.start(move || {
            let outcome = add_selection(&commands, &source, &destination);
            // Report completion only once the queue view includes the change.
            if matches!(outcome, AddOutcome::Added(_) | AddOutcome::Unknown)
                && call(&requests, Control::Refresh) != Response::Accepted
            {
                return AddOutcome::Unknown;
            }
            outcome
        })
    }
}

fn add_selection(
    commands: &UserCommandSender,
    source: &LibraryEntry,
    destination: &LibraryEntry,
) -> AddOutcome {
    match commands.queue_add_selection(source, destination) {
        Ok((Reply::QueueAdded(summary), unavailable)) => {
            let mut skipped = unavailable;
            let mut unpersistable = 0;
            for (reason, count) in summary.skipped {
                skipped = skipped.saturating_add(count);
                if reason == SkipReason::PathNotPersistable {
                    unpersistable = count;
                }
            }
            AddOutcome::Added(AddSummary {
                added: summary.added,
                skipped,
                unpersistable,
                unavailable,
            })
        }
        Ok((Reply::Rejected { .. }, _)) => AddOutcome::Rejected,
        Ok(_) => {
            tracing::warn!("Could not confirm server file submission");
            AddOutcome::Unknown
        }
        Err(error) => AddOutcome::FileError(file_error(error)),
    }
}

pub(super) fn file_error(error: io::Error) -> FileError {
    tracing::warn!(kind = ?error.kind(), "Could not access server library selection");
    match error.kind() {
        io::ErrorKind::PermissionDenied => FileError::Denied,
        _ => FileError::Unavailable,
    }
}

#[cfg(test)]
mod tests;

//! Live admission against the same queue and output ledger that the writer
//! will fold. Replay uses the committed decision, never today's filesystem.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use crate::{
    DurableDelta, DurableState, FileSystemId, OutputDelta, OutputState, OutputTransaction,
    QueueItemState, Replacement, RunId,
};

/// A directory entry remains reserved across creation and replacement.
/// The object ID also protects spellings in other directories (hard links).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceIdentity {
    pub parent: FileSystemId,
    pub name: OsString,
    pub object: Option<FileSystemId>,
}

impl ResourceIdentity {
    fn overlaps(&self, other: &Self) -> bool {
        (self.parent == other.parent && self.name == other.name)
            || (self.object.is_some() && self.object == other.object)
    }
}

pub type ResourceFacts = BTreeMap<PathBuf, ResourceIdentity>;

impl OutputTransaction {
    pub fn writes(&self) -> impl Iterator<Item = &Path> {
        let retirement =
            (self.replacement == Replacement::RetireOriginal).then_some(self.input.as_path());
        let retry = match &self.state {
            OutputState::RetryIntent { next_path, .. } => Some(next_path.as_path()),
            _ => None,
        };
        [self.final_path.as_path(), self.staging.as_path()]
            .into_iter()
            .chain(retirement)
            .chain(retry)
    }
}

impl DurableState {
    pub fn active_writes(&self) -> impl Iterator<Item = &Path> {
        self.outputs
            .values()
            .filter(|output| !output.is_settled())
            .flat_map(OutputTransaction::writes)
    }

    pub fn protected_inputs(&self, owner: RunId) -> impl Iterator<Item = &Path> {
        self.queue
            .iter()
            .filter(move |item| match item.state {
                QueueItemState::Finished(_) => false,
                QueueItemState::Queued => true,
                QueueItemState::Reserved { run_id, .. }
                | QueueItemState::Claimed { run_id, .. }
                | QueueItemState::Running { run_id, .. } => run_id != owner,
            })
            .map(|item| item.input.as_path())
            .chain(self.remote_holds.iter().filter_map(move |id| {
                let run = self.conversion_runs.get(id)?;
                // Recovery can finish and remove the queue row before
                // the worker on the other host has actually stopped.
                (run.finished().is_some() && *id != owner).then_some(run.spec.input.as_path())
            }))
    }
}

pub(crate) fn admit(
    state: &DurableState,
    delta: &DurableDelta,
    facts: &ResourceFacts,
) -> Result<(), &'static str> {
    // An intervening queue mutation can introduce a path absent from the
    // inspection. Never infer disjointness from an incomplete observation.
    let collides = |a: &Path, b: &Path| {
        let missing = "cannot establish file identity for the current queue and output paths";
        Ok::<_, &'static str>(
            a == b
                || facts
                    .get(a)
                    .ok_or(missing)?
                    .overlaps(facts.get(b).ok_or(missing)?),
        )
    };
    let protect = |items: &[crate::QueueItem]| {
        for write in state.active_writes() {
            for item in items {
                if collides(&item.input, write)? {
                    return Err("input is reserved by an active output");
                }
            }
        }
        Ok(())
    };
    let reserve = |owner: RunId, write: &Path| {
        for input in state.protected_inputs(owner) {
            if collides(write, input)? {
                return Err("output would modify another queued input");
            }
        }
        for active in state.active_writes() {
            if collides(write, active)? {
                return Err("output is reserved by another active write");
            }
        }
        Ok(())
    };
    match delta {
        DurableDelta::QueueAdded { items } => protect(items)?,
        DurableDelta::QueueRetried { item_id, .. } => {
            if let Some(item) = state.queue.iter().find(|item| item.id == *item_id) {
                protect(std::slice::from_ref(item))?;
            }
        }
        DurableDelta::Output(OutputDelta::OutputStarted { transaction }) => {
            for write in transaction.writes() {
                reserve(transaction.run_id, write)?;
            }
        }
        DurableDelta::Output(OutputDelta::RetryStaging {
            run_id, next_path, ..
        }) => {
            reserve(*run_id, next_path)?;
        }
        _ => {}
    }
    Ok(())
}

//! Interrupted output recovery: reconciling a journal whose last session died
//! mid-job against what the filesystem actually holds.

use std::path::PathBuf;

use crfty_core::{
    Command, DurableState, ItemOutcome, OutputDelta, OutputState, QueueItemState, RunId,
    WorkerCommand,
};

use crate::{driver::CommandSender, job::Cancellation, output::OutputManager};

use super::output_flow::{Reporter, settled_outcome};
use super::require_accepted;
use crate::clock::now_millis;

pub(super) struct RecoveryWorker {
    pub(super) ffprobe: Option<PathBuf>,
    cancellation: Cancellation,
}

impl RecoveryWorker {
    pub(super) fn new(ffprobe: Option<PathBuf>, cancellation: Cancellation) -> Self {
        Self {
            ffprobe,
            cancellation,
        }
    }

    pub(super) fn settle(&self, commands: &CommandSender) {
        recover_interrupted(commands, self.ffprobe.clone(), &self.cancellation);
    }
}

/// Settles work a previous process left active. Each output decision reads
/// the driver's committed state after the preceding recovery write, so
/// recovery keeps no copy of durable state and the driver remains the only
/// state anyone publishes.
pub(super) fn recover_interrupted(
    commands: &CommandSender,
    ffprobe: Option<PathBuf>,
    cancellation: &Cancellation,
) {
    if cancellation.is_cancelled() {
        return;
    }
    let Some(initial) = pending_recovery(commands) else {
        return;
    };
    let can_probe = ffprobe.is_some();
    let manager =
        OutputManager::for_media(ffprobe, cancellation.clone(), commands.libraries.clone());
    let active: Vec<_> = initial
        .queue
        .iter()
        .filter_map(|item| match item.state {
            QueueItemState::Reserved { claim_id, run_id }
            | QueueItemState::Claimed { claim_id, run_id }
            | QueueItemState::Running { claim_id, run_id } => Some((
                item.id,
                claim_id,
                run_id,
                matches!(item.state, QueueItemState::Reserved { .. }),
            )),
            QueueItemState::Queued | QueueItemState::Finished(_) => None,
        })
        .collect();
    for (item_id, claim_id, run_id, reservation_only) in active {
        if cancellation.is_cancelled() {
            return;
        }
        if reservation_only {
            accepted(
                commands.submit(Command::Worker(WorkerCommand::ReleaseReservation {
                    item_id,
                    claim_id,
                    run_id,
                })),
            );
            continue;
        }
        let Some(mut state) = pending_recovery(commands) else {
            return;
        };
        while let Some(transaction) = state.outputs.get(&run_id).cloned() {
            if transaction.is_settled() {
                break;
            }
            if cancellation.is_cancelled() {
                return;
            }
            if !can_probe
                && matches!(
                    transaction.state,
                    OutputState::Ready { .. }
                        | OutputState::Committed { .. }
                        | OutputState::RetireIntent { .. }
                )
            {
                break;
            }
            let delta = match manager.recover_once(&transaction) {
                Ok(Some(delta)) => delta,
                Ok(None) => break,
                Err(error) if error.is_cancelled() => return,
                Err(error) => OutputDelta::Conflict {
                    run_id,
                    kind: error.conflict_kind(),
                    detail: format!("startup output recovery failed: {error}"),
                },
            };
            if !accepted(commands.submit(Command::Worker(WorkerCommand::Output(delta)))) {
                return;
            }
            let Some(next) = pending_recovery(commands) else {
                return;
            };
            state = next;
        }
        let output_settled = state
            .outputs
            .get(&run_id)
            .is_none_or(crfty_core::OutputTransaction::is_settled);
        if output_settled {
            let outcome = match recovered_outcome(&state, run_id) {
                Ok(outcome) => outcome,
                Err(reason) => {
                    tracing::error!(
                        run_id = run_id.0,
                        "startup terminal recovery failed: {reason}"
                    );
                    continue;
                }
            };
            // Honest timestamp: this is when the outcome was decided, which
            // for a crash-recovered run is recovery time, not encode time.
            accepted(commands.submit(Command::Worker(WorkerCommand::Terminal {
                item_id,
                claim_id,
                run_id,
                outcome,
                at: now_millis(),
                phase_spans: Vec::new(),
                final_telemetry: None,
            })));
        }
    }
}

/// The driver's durable state while interrupted work remains, or `None`
/// once replay failed, a session runs, or nothing is left to settle.
fn pending_recovery(commands: &CommandSender) -> Option<DurableState> {
    commands
        .recovery_snapshot()
        .inspect_err(|error| tracing::warn!(%error, "could not read work pending recovery"))
        .ok()
        .flatten()
}

/// Derives the terminal outcome for a recovered run: a run that never started
/// an output lacks a recorded completion, and a started output answers
/// through the same settlement mapping a live run uses, so a promoted output
/// is a success even though the process died before acknowledging it.
fn recovered_outcome(state: &DurableState, run_id: RunId) -> Result<ItemOutcome, &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("active prepared item has no conversion run");
    };
    let Some(transaction) = state.outputs.get(&run_id) else {
        return Ok(ItemOutcome::Incomplete);
    };
    settled_outcome(transaction, Reporter::Recovery(&run.spec.action))
}

fn accepted(reply: Result<crfty_core::Reply, crate::driver::SubmitError>) -> bool {
    match require_accepted("record startup recovery", reply) {
        Ok(()) => true,
        Err(error) => {
            tracing::error!("{error}");
            false
        }
    }
}

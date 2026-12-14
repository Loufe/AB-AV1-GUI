//! Interrupted output recovery: reconciling a journal whose last session died
//! mid-job against what the filesystem actually holds.

use std::path::PathBuf;

use crfty_core::{
    Command, DurableDelta, DurableState, ItemOutcome, OutputDelta, OutputState, QueueItemState,
    RunId, WorkerCommand, fold,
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
        if self.cancellation.is_cancelled() {
            return;
        }
        match commands.recovery_snapshot() {
            Ok(Some(state)) => {
                recover_startup(commands, self.ffprobe.clone(), &self.cancellation, state);
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "could not read work pending recovery"),
        }
    }
}

pub(super) fn recover_startup(
    commands: &CommandSender,
    ffprobe: Option<PathBuf>,
    cancellation: &Cancellation,
    mut state: DurableState,
) -> DurableState {
    let can_probe = ffprobe.is_some();
    let manager =
        OutputManager::for_media(ffprobe, cancellation.clone(), commands.libraries.clone());
    let active: Vec<_> = state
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
            return state;
        }
        if reservation_only {
            if accepted(
                commands.submit(Command::Worker(WorkerCommand::ReleaseReservation {
                    item_id,
                    claim_id,
                    run_id,
                })),
            ) {
                fold(
                    &mut state,
                    &DurableDelta::ReservationReleased {
                        item_id,
                        claim_id,
                        run_id,
                    },
                );
            }
            continue;
        }
        while let Some(transaction) = state.outputs.get(&run_id).cloned() {
            if transaction.is_settled() {
                break;
            }
            if cancellation.is_cancelled() {
                return state;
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
                Err(error) if error.is_cancelled() => return state,
                Err(error) => OutputDelta::Conflict {
                    run_id,
                    kind: error.conflict_kind(),
                    detail: format!("startup output recovery failed: {error}"),
                },
            };
            if !accepted(commands.submit(Command::Worker(WorkerCommand::Output(delta.clone())))) {
                return state;
            }
            fold(&mut state, &DurableDelta::Output(delta));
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
            let at = now_millis();
            if accepted(commands.submit(Command::Worker(WorkerCommand::Terminal {
                item_id,
                claim_id,
                run_id,
                outcome: outcome.clone(),
                at,
                phase_spans: Vec::new(),
                final_telemetry: None,
            }))) {
                fold(
                    &mut state,
                    &DurableDelta::ItemFinished {
                        item_id,
                        claim_id,
                        run_id,
                        outcome,
                        at,
                        phase_spans: Vec::new(),
                    },
                );
            }
        }
    }
    state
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

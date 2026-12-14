//! The output transaction: preparing a destination, opening the ledger
//! entry, settling it against the filesystem, and abandoning it on failure.

use std::path::PathBuf;

use crfty_core::{
    ClaimedJob, Command, ConflictKind, EncodeCompletion, FailureFacts, FailureKind, ItemOutcome,
    JobPhase, JobProgress, OutputDelta, OutputState, OutputTransaction, RemuxCompletion,
    Replacement, RetainedArtifact, RetainedLocation, RunId, SkipReason, SourceAssessment,
    Telemetry, WorkerCommand,
};

use crate::{
    driver::CommandSender,
    media::Av1Verification,
    output::{MediaArtifactInspector, OutputError, OutputManager},
    redaction::{Placeholder, scrub_tail},
};

use super::job::SuccessfulJob;
use super::output_path::resolve_output;
use super::require_accepted;
use super::session::{PhaseTracker, map_progress, publish_phase, terminal};
use super::source::{assess_source, source_failure};

pub(super) type MediaOutputManager = OutputManager<MediaArtifactInspector>;

pub(super) struct OutputDestination {
    final_path: PathBuf,
    replacement: Replacement,
}

impl OutputDestination {
    pub(super) fn av1_verification(&self) -> Av1Verification {
        match self.replacement {
            Replacement::KeepOriginal => Av1Verification::Headers,
            Replacement::ReplaceInPlace | Replacement::RetireOriginal => Av1Verification::Packets,
        }
    }
}

pub(super) struct PreparedOutput {
    pub(super) manager: MediaOutputManager,
    pub(super) transaction: OutputTransaction,
}

pub(super) fn abandon_output(
    manager: &MediaOutputManager,
    commands: &CommandSender,
    job: &ClaimedJob,
    transaction: &OutputTransaction,
    outcome: ItemOutcome,
    final_telemetry: Option<Telemetry>,
    tracker: &mut PhaseTracker,
) -> Result<(), String> {
    let outcome = settle_abandoned(manager, commands, transaction)?.outcome(outcome);
    terminal(commands, job, tracker, outcome, final_telemetry)
}

pub(super) fn resolve_output_destination(
    commands: &CommandSender,
    job: &ClaimedJob,
) -> Result<OutputDestination, ItemOutcome> {
    let (final_path, replacement) = resolve_output(job).map_err(output_prepare_failure)?;
    let exists = commands
        .libraries
        .prepare_output(&final_path)
        .map_err(|error| {
            output_prepare_failure(format!("failed to create output directory: {error}"))
        })?;
    if exists && !job.spec.execution.overwrite_existing && final_path != job.spec.input {
        return Err(ItemOutcome::Skipped {
            reason: SkipReason::OutputExists,
        });
    }
    Ok(OutputDestination {
        final_path,
        replacement,
    })
}

fn output_prepare_failure(reason: String) -> ItemOutcome {
    ItemOutcome::Failed(FailureFacts::new(FailureKind::OutputPrepare, reason))
}

pub(super) fn begin_output(
    commands: &CommandSender,
    manager: MediaOutputManager,
    job: &ClaimedJob,
    destination: OutputDestination,
) -> Result<Result<PreparedOutput, ItemOutcome>, String> {
    if let Some(failure) = source_failure(
        assess_source(&commands.libraries, job),
        "before output planning",
    ) {
        return Ok(Err(ItemOutcome::Failed(failure)));
    }
    let mut transaction = match manager.plan(
        job.spec.run_id,
        &job.spec.input,
        &destination.final_path,
        destination.replacement,
        job.spec.execution.overwrite_existing,
    ) {
        Ok(transaction) => transaction,
        Err(OutputError::DestinationExists) => {
            return Ok(Err(ItemOutcome::Skipped {
                reason: SkipReason::OutputExists,
            }));
        }
        Err(error) => {
            return Ok(Err(output_prepare_failure(error.to_string())));
        }
    };
    let assessment = job
        .spec
        .source
        .as_ref()
        .map_or(SourceAssessment::Unassessable, |source| {
            source.identity.assess_source(&transaction.input_identity)
        });
    if let Some(failure) = source_failure(assessment, "before output planning") {
        return Ok(Err(ItemOutcome::Failed(failure)));
    }
    // The intent must be durable before the staging file exists: a crash
    // after this submit is recovered from the journal (staging absent →
    // abandoned), whereas a file created before the journal record would
    // leak with no record to recover it from.
    match commands.submit(Command::Worker(WorkerCommand::Output(
        OutputDelta::OutputStarted {
            transaction: Box::new(transaction.clone()),
        },
    ))) {
        Ok(crfty_core::Reply::Rejected { reason }) => {
            return Ok(Err(output_prepare_failure(reason)));
        }
        reply => require_accepted("begin output transaction", reply)?,
    }
    let initial = match manager.create_staging(&transaction) {
        Ok(initial) => initial,
        Err(error) => {
            submit_output(
                commands,
                OutputDelta::Abandoned {
                    run_id: job.spec.run_id,
                },
            )?;
            return Ok(Err(output_prepare_failure(error.to_string())));
        }
    };
    let created = OutputDelta::StagingCreated {
        run_id: job.spec.run_id,
        initial: initial.clone(),
    };
    if let Err(error) = submit_output(commands, created.clone()) {
        return match manager.remove_staging(&transaction.staging, &initial) {
            Ok(()) => Err(error),
            Err(cleanup) => Err(format!(
                "{error}; unjournaled staging cleanup failed: {cleanup}"
            )),
        };
    }
    transaction.fold_delta(&created);
    Ok(Ok(PreparedOutput {
        manager,
        transaction,
    }))
}

pub(super) fn finish_successful_output(
    commands: &CommandSender,
    job: &ClaimedJob,
    manager: MediaOutputManager,
    mut transaction: OutputTransaction,
    success: SuccessfulJob,
    final_progress: Option<JobProgress>,
    tracker: &mut PhaseTracker,
) -> Result<(), String> {
    let mut assessment = assess_source(&commands.libraries, job);
    publish_phase(commands, job.spec.run_id, tracker, JobPhase::Verifying);
    let verified = match &success {
        SuccessfulJob::RemoteEncode {
            candidate,
            expected,
            ..
        } => manager.verify_received(&transaction, candidate, expected),
        _ => manager.verify_staging(&transaction),
    };
    let staging_identity = match verified {
        Ok(identity) => identity,
        Err(error) => {
            let final_telemetry = map_progress(
                job.spec.run_id,
                tracker,
                JobPhase::Verifying,
                final_progress,
            );
            let outcome =
                if let Some(failure) = source_failure(assessment, "after reading the source") {
                    settle_conflict(
                        commands,
                        job.spec.run_id,
                        error.conflict_kind(),
                        error.to_string(),
                    )?;
                    ItemOutcome::Failed(failure)
                } else {
                    let settlement = settle_abandoned(&manager, commands, &transaction)?;
                    let outcome = if error.is_cancelled() {
                        ItemOutcome::Stopped
                    } else {
                        ItemOutcome::Failed(output_failure(
                            FailureKind::OutputPromote,
                            &error,
                            job,
                            &transaction,
                        ))
                    };
                    settlement.outcome(outcome)
                };
            return terminal(commands, job, tracker, outcome, final_telemetry);
        }
    };
    if assessment == SourceAssessment::Matched {
        assessment = assess_source(&commands.libraries, job);
    }
    let run_id = job.spec.run_id;
    let ready = if assessment == SourceAssessment::Matched {
        OutputDelta::OutputReady {
            run_id,
            staging_identity,
            assessment,
        }
    } else {
        OutputDelta::Retained {
            run_id,
            artifact: RetainedArtifact {
                location: RetainedLocation::Staging,
                identity: staging_identity,
                assessment,
            },
        }
    };
    submit_output(commands, ready.clone())?;
    transaction.fold_delta(&ready);
    publish_phase(commands, job.spec.run_id, tracker, JobPhase::Finalizing);
    while !transaction.is_settled() {
        let next = match manager.recover_once(&transaction) {
            Ok(Some(next)) => next,
            Ok(None) => {
                return Err("output recovery made no progress before settlement".to_owned());
            }
            Err(error) => {
                let final_telemetry = map_progress(
                    job.spec.run_id,
                    tracker,
                    JobPhase::Finalizing,
                    final_progress,
                );
                let outcome = if error.is_cancelled()
                    && matches!(transaction.state, OutputState::Ready { .. })
                {
                    // Ready is journaled before rename. Only a still-present,
                    // identity-matched staging can authorize abandonment.
                    match settle_abandoned(&manager, commands, &transaction)? {
                        AbandonSettlement::Abandoned => ItemOutcome::Stopped,
                        conflict => conflict.outcome(ItemOutcome::Failed(output_failure(
                            FailureKind::OutputConflict,
                            &error,
                            job,
                            &transaction,
                        ))),
                    }
                } else {
                    settle_conflict(
                        commands,
                        job.spec.run_id,
                        error.conflict_kind(),
                        error.to_string(),
                    )?;
                    ItemOutcome::Failed(output_failure(
                        FailureKind::OutputConflict,
                        &error,
                        job,
                        &transaction,
                    ))
                };
                terminal(commands, job, tracker, outcome, final_telemetry)?;
                return Ok(());
            }
        };
        submit_output(commands, next.clone())?;
        transaction.fold_delta(&next);
    }
    // The outcome is built only now, after settlement: remux evidence needs
    // the settled final identity, and a delta-borne conflict settlement must
    // surface as the structured failure it is rather than a claimed success.
    let outcome = settled_outcome(success, &transaction)?;
    let final_telemetry = map_progress(
        job.spec.run_id,
        tracker,
        JobPhase::Finalizing,
        final_progress,
    );
    terminal(commands, job, tracker, outcome, final_telemetry)
}

/// Failure facts for an output-transaction error. A tool's stderr tail, when
/// the error carries one, travels as a scrubbed diagnostic rather than
/// message prose: it may quote the run's paths.
fn output_failure(
    kind: FailureKind,
    error: &OutputError,
    job: &ClaimedJob,
    transaction: &OutputTransaction,
) -> FailureFacts {
    let facts = FailureFacts::new(kind, error.to_string());
    match error.diagnostic() {
        Some(diagnostic) => facts.with_diagnostic(scrub_tail(
            String::from_utf8_lossy(diagnostic.as_bytes()).trim(),
            &[
                (job.spec.input.as_path(), Placeholder::Input),
                (transaction.staging.as_path(), Placeholder::Staging),
                (transaction.final_path.as_path(), Placeholder::Output),
            ],
        )),
        None => facts,
    }
}

/// Maps a settled transaction plus the adapter's success facts to the
/// terminal outcome. Success requires the replacement-consistent settled
/// state; a Conflict settlement becomes a structured output-conflict failure.
fn settled_outcome(
    success: SuccessfulJob,
    transaction: &OutputTransaction,
) -> Result<ItemOutcome, String> {
    if let Some(final_identity) = transaction.settled_identity() {
        return Ok(match success {
            SuccessfulJob::Encode { decode_mode }
            | SuccessfulJob::RemoteEncode { decode_mode, .. } => {
                ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                    input_size: transaction.input_identity.size,
                    output_size: final_identity.destructive.size,
                    encode_decode: decode_mode,
                })
            }
            // The remux adapter reports only the output path; sizes come from
            // the identities the settlement itself verified.
            SuccessfulJob::Remux => ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size: transaction.input_identity.size,
                output_size: final_identity.destructive.size,
            }),
        });
    }
    match &transaction.state {
        OutputState::Retained { artifact } => {
            source_failure(artifact.assessment, "before output settlement")
                .map(ItemOutcome::Failed)
                .ok_or_else(|| "retained output has a matching source assessment".to_owned())
        }
        OutputState::Conflict { .. } => Ok(ItemOutcome::Failed(FailureFacts::new(
            FailureKind::OutputConflict,
            "output transaction settled as a conflict",
        ))),
        _ => Err("successful adapter has no reportable output settlement".to_owned()),
    }
}

pub(super) fn submit_output(commands: &CommandSender, delta: OutputDelta) -> Result<(), String> {
    require_accepted(
        "record output transition",
        commands.submit(Command::Worker(WorkerCommand::Output(delta))),
    )
}

fn settle_conflict(
    commands: &CommandSender,
    run_id: RunId,
    kind: ConflictKind,
    detail: String,
) -> Result<(), String> {
    tracing::warn!(
        "output transaction {} requires intervention: {detail}",
        run_id.0
    );
    submit_output(
        commands,
        OutputDelta::Conflict {
            run_id,
            kind,
            detail,
        },
    )
}

enum AbandonSettlement {
    Abandoned,
    Conflict(String),
}

impl AbandonSettlement {
    fn outcome(self, outcome: ItemOutcome) -> ItemOutcome {
        match self {
            Self::Abandoned => outcome,
            Self::Conflict(detail) => {
                let mut facts = match outcome {
                    ItemOutcome::Failed(facts) => facts,
                    _ => FailureFacts::new(FailureKind::OutputConflict, "run stopped"),
                };
                facts.kind = FailureKind::OutputConflict;
                facts.message = format!("{}; output cleanup failed: {detail}", facts.message);
                ItemOutcome::Failed(facts)
            }
        }
    }
}

fn abandon_conflict(
    commands: &CommandSender,
    run_id: RunId,
    error: OutputError,
) -> Result<AbandonSettlement, String> {
    let detail = error.to_string();
    settle_conflict(commands, run_id, error.conflict_kind(), detail.clone())?;
    Ok(AbandonSettlement::Conflict(detail))
}

fn settle_abandoned(
    manager: &OutputManager<MediaArtifactInspector>,
    commands: &CommandSender,
    transaction: &crfty_core::OutputTransaction,
) -> Result<AbandonSettlement, String> {
    let intent = match manager.abandon_intent(transaction) {
        Ok(intent) => intent,
        Err(error) => {
            return abandon_conflict(commands, transaction.run_id, error);
        }
    };
    submit_output(commands, intent.clone())?;
    if matches!(intent, OutputDelta::Abandoned { .. }) {
        return Ok(AbandonSettlement::Abandoned);
    }
    let mut abandoning = transaction.clone();
    abandoning.fold_delta(&intent);
    match manager.recover_once(&abandoning) {
        Ok(Some(delta @ OutputDelta::Abandoned { .. })) => {
            submit_output(commands, delta)?;
            Ok(AbandonSettlement::Abandoned)
        }
        Ok(Some(OutputDelta::Conflict { kind, detail, .. })) => {
            submit_output(
                commands,
                OutputDelta::Conflict {
                    run_id: transaction.run_id,
                    kind,
                    detail: detail.clone(),
                },
            )?;
            tracing::warn!("output abandonment failed: {detail}");
            Ok(AbandonSettlement::Conflict(detail))
        }
        Ok(_) => Err("output abandonment made no progress toward settlement".to_owned()),
        Err(error) => abandon_conflict(commands, transaction.run_id, error),
    }
}

#[cfg(test)]
mod tests {
    use super::AbandonSettlement;
    use crfty_core::{FailureFacts, FailureKind, ItemOutcome};

    #[test]
    fn cleanup_conflict_does_not_report_a_clean_stop_or_discard_the_initial_failure() {
        assert_eq!(
            AbandonSettlement::Abandoned.outcome(ItemOutcome::Stopped),
            ItemOutcome::Stopped
        );
        for outcome in [
            ItemOutcome::Stopped,
            ItemOutcome::Failed(FailureFacts::new(
                FailureKind::OutputPromote,
                "probe rejected",
            )),
        ] {
            let initial_message = match &outcome {
                ItemOutcome::Failed(facts) => facts.message.as_str(),
                _ => "run stopped",
            };
            let expected = initial_message.to_owned();
            let ItemOutcome::Failed(facts) =
                AbandonSettlement::Conflict("staging removal denied".to_owned()).outcome(outcome)
            else {
                panic!("cleanup failure must remain visible");
            };
            assert_eq!(facts.kind, FailureKind::OutputConflict);
            assert!(facts.message.contains(&expected));
            assert!(facts.message.contains("staging removal denied"));
        }
    }
}

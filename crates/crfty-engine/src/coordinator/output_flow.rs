//! The output transaction: preparing a destination, opening the ledger
//! entry, settling it against the filesystem, and abandoning it on failure.
//!
//! [`OutputRun::begin`] journals the intent and creates staging. From then on
//! the [`OutputRun`] owns the transaction until one of its consuming terminal
//! methods journals the settlement and the item's terminal record:
//!
//! | Terminal | Journal deltas | Files | Outcome |
//! | --- | --- | --- | --- |
//! | `abandoned`, staging absent | `Abandoned` | none to remove | the reason |
//! | `abandoned`, staging owned | `AbandonStagingIntent`, `Abandoned` | staging removed | the reason |
//! | `abandoned`, ownership or removal fails | `Conflict` | all kept | output-conflict failure that keeps the reason's message |
//! | `committed`, source matched | `OutputReady`, then promotion and retirement steps | staging promoted; original retired in retire mode | live success from [`settled_outcome`] |
//! | `committed`, source changed | `Retained` | artifact kept where it lies | source-conflict failure from [`settled_outcome`] |
//! | `committed`, verification fails | as `abandoned` | as `abandoned` | stopped, or output-promotion failure |
//! | `committed`, verification fails after a source change | `Conflict` | all kept | source-conflict failure |
//! | `committed`, promotion cancelled while `Ready` | as `abandoned` | as `abandoned` | stopped, or output-conflict failure |
//! | `committed`, promotion fails or finds a mismatch | `Conflict` | all kept | output-conflict failure |
//!
//! A journal write that is not accepted ends the job with no terminal record
//! and leaves the unsettled transaction to recovery, which derives its
//! outcome through the same [`settled_outcome`].

use std::{ops::ControlFlow, path::PathBuf};

use crfty_core::{
    ClaimedJob, ConflictKind, EncodeCompletion, FailureFacts, FailureKind, ItemOutcome, JobAction,
    JobPhase, JobProgress, OutputDelta, OutputState, OutputTransaction, RemuxCompletion,
    Replacement, RetainedArtifact, RetainedLocation, SourceAssessment, Telemetry,
    TerminalSkipReason, WorkerCommand,
};

use crate::{
    driver::CommandSender,
    media::Av1Verification,
    output::{MediaArtifactInspector, OutputError, OutputManager, VerifiedStage},
    redaction::{Placeholder, scrub_tail},
};

use super::dispatch::DispatchFailure;
use super::job::SuccessfulJob;
use super::output_path::resolve_output;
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
            reason: TerminalSkipReason::OutputExists,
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

/// Why a started output is abandoned: the outcome reported once staging has
/// settled, and the adapter's last progress when it reported any.
pub(super) struct Abandonment {
    outcome: ItemOutcome,
    last_progress: Option<(JobPhase, JobProgress)>,
}

impl Abandonment {
    pub(super) fn after(
        outcome: ItemOutcome,
        phase: JobPhase,
        progress: Option<JobProgress>,
    ) -> Self {
        Self {
            outcome,
            last_progress: progress.map(|progress| (phase, progress)),
        }
    }
}

impl From<ItemOutcome> for Abandonment {
    fn from(outcome: ItemOutcome) -> Self {
        Self {
            outcome,
            last_progress: None,
        }
    }
}

/// A started output: its journaled transaction (stage path and run
/// identity), the journal handle, and the manager whose cancellation governs
/// filesystem steps. Every exit consumes it through `committed` or
/// `abandoned`, so an output cannot reach its terminal record unsettled.
#[must_use = "a started output must settle through `committed` or `abandoned`"]
pub(super) struct OutputRun<'a> {
    commands: &'a CommandSender,
    job: &'a ClaimedJob,
    tracker: &'a mut PhaseTracker,
    manager: MediaOutputManager,
    transaction: OutputTransaction,
}

impl<'a> OutputRun<'a> {
    pub(super) fn begin(
        commands: &'a CommandSender,
        job: &'a ClaimedJob,
        tracker: &'a mut PhaseTracker,
        manager: MediaOutputManager,
        destination: OutputDestination,
    ) -> Result<ControlFlow<ItemOutcome, Self>, DispatchFailure> {
        if let Some(failure) = source_failure(
            assess_source(&commands.libraries, job),
            "before output planning",
        ) {
            return Ok(ControlFlow::Break(ItemOutcome::Failed(failure)));
        }
        let transaction = match manager.plan(
            job.spec.run_id,
            &job.spec.input,
            &destination.final_path,
            destination.replacement,
            job.spec.execution.overwrite_existing,
        ) {
            Ok(transaction) => transaction,
            Err(OutputError::DestinationExists) => {
                return Ok(ControlFlow::Break(ItemOutcome::Skipped {
                    reason: TerminalSkipReason::OutputExists,
                }));
            }
            Err(error) => {
                return Ok(ControlFlow::Break(output_prepare_failure(
                    error.to_string(),
                )));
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
            return Ok(ControlFlow::Break(ItemOutcome::Failed(failure)));
        }
        // The intent must be durable before the staging file exists: a crash
        // after this submit is recovered from the journal (staging absent →
        // abandoned), whereas a file created before the journal record would
        // leak with no record to recover it from.
        match commands.submit_worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(transaction.clone()),
        })) {
            Err(crate::driver::CommandError::Rejected { reason }) => {
                return Ok(ControlFlow::Break(output_prepare_failure(reason)));
            }
            reply => reply?,
        }
        let initial = match manager.create_staging(&transaction) {
            Ok(initial) => initial,
            Err(error) => {
                commands.submit_worker(WorkerCommand::Output(OutputDelta::Abandoned {
                    run_id: job.spec.run_id,
                }))?;
                return Ok(ControlFlow::Break(output_prepare_failure(
                    error.to_string(),
                )));
            }
        };
        let mut run = Self {
            commands,
            job,
            tracker,
            manager,
            transaction,
        };
        let created = OutputDelta::StagingCreated {
            run_id: job.spec.run_id,
            initial: initial.clone(),
        };
        if let Err(error) = run.advance(created) {
            // An uncertain commit may already own this stage. Let recovery
            // inspect its identity instead of deleting it under a stale pin.
            if matches!(
                error,
                DispatchFailure::Driver(crate::driver::CommandError::Rejected { .. })
            ) && let Err(cleanup) = run
                .manager
                .remove_staging(&run.transaction.staging, &initial)
            {
                tracing::error!(%cleanup, "could not remove unjournaled staging");
            }
            return Err(error);
        }
        Ok(ControlFlow::Continue(run))
    }
}

impl OutputRun<'_> {
    pub(super) fn transaction(&self) -> &OutputTransaction {
        &self.transaction
    }

    pub(super) fn tracker(&mut self) -> &mut PhaseTracker {
        self.tracker
    }

    pub(super) fn open_upload_stage(&self) -> Result<VerifiedStage, OutputError> {
        self.manager.open_upload_stage(&self.transaction)
    }

    /// Replaces a failed attempt's partial staging with a fresh file and
    /// moves the journaled pin to it. The ledger refuses to restage once the
    /// transaction is abandoned, which keeps retry-after-abandonment
    /// unrepresentable.
    pub(super) fn restage(&mut self) -> Result<ControlFlow<String>, DispatchFailure> {
        let intent = match self.manager.retry_intent(&self.transaction) {
            Ok(intent) => intent,
            Err(error) => return Ok(ControlFlow::Break(error.to_string())),
        };
        self.advance(intent)?;
        match self.manager.recover_once(&self.transaction) {
            Ok(Some(delta @ OutputDelta::StagingDiscarded { .. })) => self.advance(delta)?,
            Ok(Some(OutputDelta::Conflict { detail, .. })) => {
                return Ok(ControlFlow::Break(detail));
            }
            Err(error) => return Ok(ControlFlow::Break(error.to_string())),
            _ => return Err(DispatchFailure::Invariant("retry staging did not settle")),
        }
        let initial = match self.manager.create_staging(&self.transaction) {
            Ok(initial) => initial,
            Err(error) => return Ok(ControlFlow::Break(error.to_string())),
        };
        self.advance(OutputDelta::StagingCreated {
            run_id: self.transaction.run_id,
            initial,
        })?;
        Ok(ControlFlow::Continue(()))
    }

    /// Removes owned staging under an exact identity match and records the
    /// terminal outcome. A cleanup conflict keeps every file and replaces the
    /// reason with an output-conflict failure that still carries its message.
    pub(super) fn abandoned(
        mut self,
        reason: impl Into<Abandonment>,
    ) -> Result<(), DispatchFailure> {
        let Abandonment {
            outcome,
            last_progress,
        } = reason.into();
        let final_telemetry =
            last_progress.and_then(|(phase, progress)| self.final_telemetry(phase, Some(progress)));
        let outcome = self.abandon_staging()?.outcome(outcome);
        self.record(outcome, final_telemetry)
    }

    /// Verifies the adapter's output, journals it ready (or retained when the
    /// source changed), drives promotion until the transaction settles, and
    /// records the outcome derived from the settled state. A verification or
    /// promotion failure settles through abandonment or a conflict instead.
    pub(super) fn committed(
        mut self,
        success: SuccessfulJob,
        final_progress: Option<JobProgress>,
    ) -> Result<(), DispatchFailure> {
        let mut assessment = assess_source(&self.commands.libraries, self.job);
        self.phase(JobPhase::Verifying);
        let verified = match &success {
            SuccessfulJob::RemoteEncode {
                candidate,
                expected,
                ..
            } => self
                .manager
                .verify_received(&self.transaction, candidate, expected),
            _ => self.manager.verify_staging(&self.transaction),
        };
        let staging_identity = match verified {
            Ok(identity) => identity,
            Err(error) => {
                let final_telemetry = self.final_telemetry(JobPhase::Verifying, final_progress);
                if let Some(failure) = source_failure(assessment, "after reading the source") {
                    return self.failed(&error, failure, final_telemetry);
                }
                let settlement = self.abandon_staging()?;
                let outcome = if error.is_cancelled() {
                    ItemOutcome::Stopped
                } else {
                    ItemOutcome::Failed(output_failure(
                        FailureKind::OutputPromote,
                        &error,
                        self.job,
                        &self.transaction,
                    ))
                };
                return self.record(settlement.outcome(outcome), final_telemetry);
            }
        };
        if assessment == SourceAssessment::Matched {
            assessment = assess_source(&self.commands.libraries, self.job);
        }
        let run_id = self.transaction.run_id;
        let ready = if assessment == SourceAssessment::Matched {
            OutputDelta::OutputReady {
                run_id,
                staging_identity,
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
        self.advance(ready)?;
        self.phase(JobPhase::Finalizing);
        while !self.transaction.is_settled() {
            let next = match self.manager.recover_once(&self.transaction) {
                Ok(Some(next)) => next,
                Ok(None) => {
                    return Err(DispatchFailure::Invariant(
                        "output recovery made no progress before settlement",
                    ));
                }
                Err(error) => {
                    let final_telemetry =
                        self.final_telemetry(JobPhase::Finalizing, final_progress);
                    let failure = output_failure(
                        FailureKind::OutputConflict,
                        &error,
                        self.job,
                        &self.transaction,
                    );
                    if error.is_cancelled()
                        && matches!(self.transaction.state, OutputState::Ready { .. })
                    {
                        // Ready is journaled before rename. Only a still-present,
                        // identity-matched staging can authorize abandonment.
                        let outcome = match self.abandon_staging()? {
                            AbandonSettlement::Abandoned => ItemOutcome::Stopped,
                            conflict => conflict.outcome(ItemOutcome::Failed(failure)),
                        };
                        return self.record(outcome, final_telemetry);
                    }
                    return self.failed(&error, failure, final_telemetry);
                }
            };
            self.advance(next)?;
        }
        // The outcome is built only now, after settlement: remux evidence needs
        // the settled final identity, and a delta-borne conflict settlement must
        // surface as the structured failure it is rather than a claimed success.
        let outcome = settled_outcome(&self.transaction, Reporter::Live(success))
            .map_err(DispatchFailure::Invariant)?;
        let final_telemetry = self.final_telemetry(JobPhase::Finalizing, final_progress);
        self.record(outcome, final_telemetry)
    }

    /// Settles the transaction as a conflict, preserving every file, and
    /// records the failure.
    fn failed(
        mut self,
        error: &OutputError,
        failure: FailureFacts,
        final_telemetry: Option<Telemetry>,
    ) -> Result<(), DispatchFailure> {
        self.settle_conflict(error.conflict_kind(), error.to_string())?;
        self.record(ItemOutcome::Failed(failure), final_telemetry)
    }

    fn record(
        self,
        outcome: ItemOutcome,
        final_telemetry: Option<Telemetry>,
    ) -> Result<(), DispatchFailure> {
        terminal(
            self.commands,
            self.job,
            self.tracker,
            outcome,
            final_telemetry,
        )
    }

    fn phase(&mut self, phase: JobPhase) {
        publish_phase(self.commands, self.job.spec.run_id, self.tracker, phase);
    }

    fn final_telemetry(
        &mut self,
        phase: JobPhase,
        progress: Option<JobProgress>,
    ) -> Option<Telemetry> {
        map_progress(self.job.spec.run_id, self.tracker, phase, progress)
    }

    /// Journals a transition before the in-memory transaction adopts it.
    fn advance(&mut self, delta: OutputDelta) -> Result<(), DispatchFailure> {
        self.commands
            .submit_worker(WorkerCommand::Output(delta.clone()))?;
        self.transaction.fold_delta(&delta);
        Ok(())
    }

    fn settle_conflict(
        &mut self,
        kind: ConflictKind,
        detail: String,
    ) -> Result<(), DispatchFailure> {
        tracing::warn!(
            "output transaction {} requires intervention: {detail}",
            self.transaction.run_id.0
        );
        self.advance(OutputDelta::Conflict {
            run_id: self.transaction.run_id,
            kind,
            detail,
        })
    }

    fn abandon_conflict(
        &mut self,
        error: OutputError,
    ) -> Result<AbandonSettlement, DispatchFailure> {
        let detail = error.to_string();
        self.settle_conflict(error.conflict_kind(), detail.clone())?;
        Ok(AbandonSettlement::Conflict(detail))
    }

    fn abandon_staging(&mut self) -> Result<AbandonSettlement, DispatchFailure> {
        let intent = match self.manager.abandon_intent(&self.transaction) {
            Ok(intent) => intent,
            Err(error) => return self.abandon_conflict(error),
        };
        let abandoned = matches!(intent, OutputDelta::Abandoned { .. });
        self.advance(intent)?;
        if abandoned {
            return Ok(AbandonSettlement::Abandoned);
        }
        match self.manager.recover_once(&self.transaction) {
            Ok(Some(delta @ OutputDelta::Abandoned { .. })) => {
                self.advance(delta)?;
                Ok(AbandonSettlement::Abandoned)
            }
            Ok(Some(OutputDelta::Conflict { kind, detail, .. })) => {
                self.advance(OutputDelta::Conflict {
                    run_id: self.transaction.run_id,
                    kind,
                    detail: detail.clone(),
                })?;
                tracing::warn!("output abandonment failed: {detail}");
                Ok(AbandonSettlement::Conflict(detail))
            }
            Ok(_) => Err(DispatchFailure::Invariant(
                "output abandonment made no progress toward settlement",
            )),
            Err(error) => self.abandon_conflict(error),
        }
    }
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

/// Who reports a settled output: the live adapter that produced it, or
/// startup recovery after the producing session ended without a terminal.
pub(super) enum Reporter<'a> {
    Live(SuccessfulJob),
    Recovery(&'a JobAction),
}

/// Maps a settled transaction to its item outcome, for live settlement and
/// startup recovery alike. Success requires the replacement-consistent
/// settled state; only a live adapter knows the encode decoder, so recovery
/// reports success without sizes. A retained artifact is the source failure
/// that blocked promotion, a conflict is a structured output-conflict
/// failure, and abandoned staging has no recorded completion.
pub(super) fn settled_outcome(
    transaction: &OutputTransaction,
    reporter: Reporter<'_>,
) -> Result<ItemOutcome, &'static str> {
    if let Some(final_identity) = transaction.settled_identity() {
        let input_size = transaction.input_identity.size;
        let output_size = final_identity.destructive.size;
        return match reporter {
            Reporter::Live(
                SuccessfulJob::Encode { decode_mode }
                | SuccessfulJob::RemoteEncode { decode_mode, .. },
            ) => Ok(ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                input_size,
                output_size,
                encode_decode: decode_mode,
            })),
            // The remux adapter reports no sizes; they come from the
            // identities the settlement itself verified.
            Reporter::Live(SuccessfulJob::Remux) => {
                Ok(ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                    input_size,
                    output_size,
                }))
            }
            Reporter::Recovery(JobAction::Encode { .. }) => {
                Ok(ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup))
            }
            Reporter::Recovery(JobAction::Remux) => {
                Ok(ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup))
            }
            Reporter::Recovery(JobAction::Analyze { .. } | JobAction::Skip { .. }) => {
                Err("successfully settled output belongs to a non-output action")
            }
        };
    }
    let when = match reporter {
        Reporter::Live(_) => "before output settlement",
        Reporter::Recovery(_) => "during output recovery",
    };
    match &transaction.state {
        OutputState::Retained { artifact } => source_failure(artifact.assessment, when)
            .map(ItemOutcome::Failed)
            .ok_or("retained output has a matching source assessment"),
        OutputState::Conflict { .. } => Ok(ItemOutcome::Failed(FailureFacts::new(
            FailureKind::OutputConflict,
            "output transaction settled as a conflict",
        ))),
        OutputState::Abandoned => Ok(ItemOutcome::Incomplete),
        _ => Err("output transaction has not settled"),
    }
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

#[cfg(test)]
mod tests {
    use super::{AbandonSettlement, Reporter, SuccessfulJob, settled_outcome};
    use crfty_core::{
        ArtifactIdentity, ConflictKind, ContentKey, DecodeMode, DestructiveIdentity,
        EncodeCompletion, FailureFacts, FailureKind, FileSystemId, ItemOutcome, JobAction,
        MediaSkipReason, OutputState, OutputTransaction, PolicySkipReason, RemuxCompletion,
        Replacement, RetainedArtifact, RetainedLocation, RunId, SourceAssessment,
    };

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

    fn identity(inode: u64, size: u64) -> DestructiveIdentity {
        DestructiveIdentity {
            file_id: FileSystemId::Unix { device: 1, inode },
            size,
            modified_ns: None,
        }
    }

    fn artifact(size: u64) -> ArtifactIdentity {
        ArtifactIdentity {
            content_key: ContentKey("key".to_owned()),
            destructive: identity(3, size),
        }
    }

    fn transaction(replacement: Replacement, state: OutputState) -> OutputTransaction {
        OutputTransaction {
            run_id: RunId(7),
            input: "in.mkv".into(),
            input_identity: identity(2, 1_000),
            staging: ".in.crfty-0.part.mkv".into(),
            final_path: "out.mkv".into(),
            final_preimage: None,
            replacement,
            state,
        }
    }

    fn live_encode() -> Reporter<'static> {
        Reporter::Live(SuccessfulJob::Encode {
            decode_mode: DecodeMode::Software,
        })
    }

    static ENCODE: JobAction = JobAction::Encode {
        selected_analysis: None,
    };

    fn recovered_encode() -> Reporter<'static> {
        Reporter::Recovery(&ENCODE)
    }

    #[test]
    fn settled_success_reports_live_sizes_or_a_recovered_completion() {
        let committed = transaction(
            Replacement::KeepOriginal,
            OutputState::Committed {
                final_identity: artifact(600),
            },
        );
        assert_eq!(
            settled_outcome(&committed, live_encode()),
            Ok(ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                input_size: 1_000,
                output_size: 600,
                encode_decode: DecodeMode::Software,
            }))
        );
        assert_eq!(
            settled_outcome(&committed, Reporter::Live(SuccessfulJob::Remux)),
            Ok(ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size: 1_000,
                output_size: 600,
            }))
        );
        assert_eq!(
            settled_outcome(&committed, recovered_encode()),
            Ok(ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup))
        );
        assert_eq!(
            settled_outcome(&committed, Reporter::Recovery(&JobAction::Remux)),
            Ok(ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup))
        );
        assert!(
            settled_outcome(
                &committed,
                Reporter::Recovery(&JobAction::Skip {
                    reason: PolicySkipReason::Media(MediaSkipReason::AlreadyAv1Matroska),
                }),
            )
            .is_err()
        );
    }

    #[test]
    fn success_waits_for_the_replacement_mode_to_settle() {
        let committed = transaction(
            Replacement::RetireOriginal,
            OutputState::Committed {
                final_identity: artifact(600),
            },
        );
        assert!(settled_outcome(&committed, live_encode()).is_err());
        assert!(settled_outcome(&committed, recovered_encode()).is_err());
        let retired = transaction(
            Replacement::RetireOriginal,
            OutputState::Retired {
                final_identity: artifact(600),
            },
        );
        assert!(matches!(
            settled_outcome(&retired, recovered_encode()),
            Ok(ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup))
        ));
    }

    #[test]
    fn unsuccessful_settlements_map_alike_for_live_and_recovered_runs() {
        let conflict = transaction(
            Replacement::KeepOriginal,
            OutputState::Conflict {
                kind: ConflictKind::IdentityMismatch,
                detail: "destination changed".to_owned(),
            },
        );
        let abandoned = transaction(Replacement::KeepOriginal, OutputState::Abandoned);
        for reporter in [live_encode as fn() -> Reporter<'static>, recovered_encode] {
            let Ok(ItemOutcome::Failed(facts)) = settled_outcome(&conflict, reporter()) else {
                panic!("a conflict settlement must be a failure");
            };
            assert_eq!(facts.kind, FailureKind::OutputConflict);
            assert_eq!(
                settled_outcome(&abandoned, reporter()),
                Ok(ItemOutcome::Incomplete)
            );
        }
    }

    #[test]
    fn retained_output_is_the_source_failure_that_blocked_promotion() {
        let retained = transaction(
            Replacement::KeepOriginal,
            OutputState::Retained {
                artifact: RetainedArtifact {
                    location: RetainedLocation::Staging,
                    identity: artifact(600),
                    assessment: SourceAssessment::Absent,
                },
            },
        );
        for (reporter, when) in [
            (live_encode(), "before output settlement"),
            (recovered_encode(), "during output recovery"),
        ] {
            let Ok(ItemOutcome::Failed(facts)) = settled_outcome(&retained, reporter) else {
                panic!("a retained artifact must be a source failure");
            };
            assert_eq!(
                facts.kind,
                FailureKind::SourceConflict {
                    assessment: SourceAssessment::Absent,
                }
            );
            assert!(facts.message.contains(when));
        }
    }

    #[test]
    fn an_unsettled_transaction_has_no_outcome() {
        let ready = transaction(
            Replacement::KeepOriginal,
            OutputState::Ready {
                staging_identity: artifact(600),
            },
        );
        assert!(settled_outcome(&ready, live_encode()).is_err());
        assert!(settled_outcome(&ready, recovered_encode()).is_err());
    }
}

//! A remote assignment runs every media attempt on the same registered slot.
//! The coordinator owns source checks, the output ledger and terminal History.

use std::{thread, time::Duration};

use crfty_core::{
    AnalysisAttempt, ClaimedJob, Crf, DecodeMode, FailureFacts, FailureKind, ItemOutcome, JobPhase,
    JobProgress, SourceAssessment, Telemetry,
};

use crate::{
    driver::CommandSender,
    job::CancellationSource,
    media::ExpectedAv1,
    output::OutputManager,
    tools::MediaTools,
    worker::{Operation, Outcome, RemoteSlot, Source},
};

use super::{
    job::{SuccessfulJob, fallback_target, unqualified_search},
    output_flow::{
        PreparedOutput, abandon_output, begin_output, finish_successful_output,
        resolve_output_destination,
    },
    require_accepted,
    session::{PhaseTracker, publish_phase, terminal},
    source::{SearchBoundary, assess_source, search_source_failure, source_failure},
    supervision::RunScope,
};

const REPORT_POLL: Duration = Duration::from_millis(20);

pub(super) fn process_remote(
    commands: &CommandSender,
    tools: &MediaTools,
    run: &RunScope<'_>,
    job: &ClaimedJob,
    owner: &mut RemoteSlot,
) -> Result<(), String> {
    let mut remote = RemoteRun {
        commands,
        job,
        run,
        owner,
        tracker: PhaseTracker::new(),
    };
    remote.phase(JobPhase::Preparing);
    let destination = match resolve_output_destination(commands, job) {
        Ok(destination) => destination,
        Err(outcome) => return remote.finish(outcome),
    };
    let (Some(source), Some(extension)) =
        (job.spec.source.clone(), Source::extension(&job.spec.input))
    else {
        return remote.finish(failed(
            FailureKind::Internal,
            "Remote assignment has no transferable source.",
        ));
    };
    let source_identity = source.identity.clone();
    if let Err(reason) = remote.owner.bind_input(Source::new(
        commands.libraries.clone(),
        job.spec.input.clone(),
        source,
        extension,
    )) {
        let outcome = remote.failure(FailureKind::EncodeStart, reason);
        return remote.finish(outcome);
    }
    let (crf, decoder) = if let Some(analysis) = job.spec.action.selected_analysis() {
        (analysis.measurement.crf, analysis.profile.decode_mode)
    } else {
        match remote.search()? {
            Ok(settings) => settings,
            Err(outcome) => return remote.finish(outcome),
        }
    };
    if run.probes().is_cancelled() {
        return remote.finish(ItemOutcome::Stopped);
    }
    // Accepted bytes belong to the coordinator. Further stop signals do not
    // interrupt verification and publication of that accepted candidate.
    let manager = OutputManager::for_media(
        Some(tools.ffprobe.clone()),
        CancellationSource::new().token(),
        commands.libraries.clone(),
    );
    let expected = match manager.expect_av1(
        &job.spec.input,
        &source_identity,
        destination.av1_verification(),
        &run.probes(),
    ) {
        Ok(expected) => expected,
        Err(error) => {
            let outcome = source_failure(
                assess_source(&commands.libraries, job),
                "before verifying media",
            )
            .map_or_else(
                || remote.failure(FailureKind::OutputPrepare, &error.to_string()),
                ItemOutcome::Failed,
            );
            return remote.finish(outcome);
        }
    };
    let output = match begin_output(commands, manager, job, destination)? {
        Ok(output) => output,
        Err(outcome) => return remote.finish(outcome),
    };
    remote.encode(output, expected, crf, decoder)
}

struct RemoteRun<'a> {
    commands: &'a CommandSender,
    job: &'a ClaimedJob,
    run: &'a RunScope<'a>,
    owner: &'a mut RemoteSlot,
    tracker: PhaseTracker,
}

impl RemoteRun<'_> {
    fn phase(&mut self, phase: JobPhase) {
        publish_phase(self.commands, self.run.id(), &mut self.tracker, phase);
    }

    fn search(&mut self) -> Result<Result<(Crf, DecodeMode), ItemOutcome>, String> {
        let execution = &self.job.spec.execution;
        let mut profile = execution.profile.clone();
        let mut target = execution.requested_target;
        let mut attempts = Vec::new();
        loop {
            if let Some(failure) =
                search_source_failure(&self.commands.libraries, self.job, SearchBoundary::Before)
            {
                return Ok(Err(unqualified_search(failure, &profile, attempts)));
            }
            if let Err(reason) = self
                .owner
                .authorize(Operation::Search { target }, profile.decode_mode)
            {
                return Ok(Err(self.failure(FailureKind::SearchStart, reason)));
            }
            let started_at = self.tracker.enter(JobPhase::Analyzing);
            self.commands.publish_telemetry(Telemetry {
                run_id: self.run.id(),
                sequence: self.tracker.next_sequence(),
                phase: JobPhase::Analyzing,
                progress: JobProgress::Search {
                    target,
                    started_at,
                    last_trial: None,
                },
                fps_centi: None,
                eta_ms: None,
            });
            let (outcome, _) = match self.wait_report() {
                Ok(report) => report,
                Err(reason) => return Ok(Err(self.failure(FailureKind::SearchRun, reason))),
            };
            let measured = match outcome {
                Outcome::Searched(measurement) => Some(measurement),
                Outcome::NoMatch { last } => last,
                _ => None,
            };
            if outcome != Outcome::Cancelled
                && let Some(failure) =
                    search_source_failure(&self.commands.libraries, self.job, SearchBoundary::After)
            {
                attempts.push(AnalysisAttempt {
                    target,
                    last_measurement: measured,
                });
                return Ok(Err(unqualified_search(failure, &profile, attempts)));
            }
            match outcome {
                Outcome::Searched(measurement) => {
                    require_accepted(
                        "record worker analysis",
                        self.owner
                            .record_analysis(SourceAssessment::Matched, attempts),
                    )?;
                    return Ok(Ok((measurement.crf, profile.decode_mode)));
                }
                Outcome::NoMatch { last } => attempts.push(AnalysisAttempt {
                    target,
                    last_measurement: last,
                }),
                Outcome::Failed if matches!(profile.decode_mode, DecodeMode::Hardware(_)) => {
                    profile.decode_mode = DecodeMode::Software;
                    target = execution.requested_target;
                    attempts.clear();
                    continue;
                }
                _ => {
                    return Ok(Err(self.failure(
                        FailureKind::SearchRun,
                        "Worker quality search stopped.",
                    )));
                }
            }
            let Some(next) = fallback_target(execution, target) else {
                return Ok(Err(ItemOutcome::NotWorthwhile {
                    attempts,
                    assessment: SourceAssessment::Matched,
                }));
            };
            target = next;
        }
    }

    fn encode(
        &mut self,
        output: PreparedOutput,
        expected: ExpectedAv1,
        crf: Crf,
        mut decode_mode: DecodeMode,
    ) -> Result<(), String> {
        let PreparedOutput {
            manager,
            transaction,
        } = output;
        let outcome = loop {
            if let Some(failure) = source_failure(
                assess_source(&self.commands.libraries, self.job),
                "before encoding",
            ) {
                break ItemOutcome::Failed(failure);
            }
            let stage = match manager.open_upload_stage(&transaction) {
                Ok(stage) => stage,
                Err(error) => break self.failure(FailureKind::OutputPrepare, &error.to_string()),
            };
            if let Err(reason) = self.owner.authorize_encode(crf, decode_mode, stage) {
                break self.failure(FailureKind::EncodeStart, reason);
            }
            self.phase(JobPhase::Encoding);
            match self.wait_report() {
                Ok((Outcome::Encoded { .. }, _)) => {
                    let candidate = self
                        .owner
                        .candidate_identity()
                        .ok_or("accepted worker upload has no staging identity")?;
                    self.settle_source()?;
                    finish_successful_output(
                        self.commands,
                        self.job,
                        manager,
                        transaction,
                        SuccessfulJob::RemoteEncode {
                            decode_mode,
                            candidate,
                            expected,
                        },
                        None,
                        &mut self.tracker,
                    )?;
                    self.owner.confirm_candidate();
                    return Ok(());
                }
                Ok((Outcome::Failed, false)) if matches!(decode_mode, DecodeMode::Hardware(_)) => {
                    tracing::warn!(
                        run_id = self.run.id().0,
                        "Worker hardware encode failed. Retrying with software decode."
                    );
                    decode_mode = DecodeMode::Software;
                }
                Ok(_) => {
                    break self.failure(
                        FailureKind::EncodeRun,
                        "Worker encode or candidate transfer stopped.",
                    );
                }
                Err(reason) => break self.failure(FailureKind::EncodeRun, reason),
            }
        };
        self.settle_source()?;
        abandon_output(
            &manager,
            self.commands,
            self.job,
            &transaction,
            outcome,
            None,
            &mut self.tracker,
        )
    }

    fn wait_report(&mut self) -> Result<(Outcome, bool), &'static str> {
        let mut previous = None;
        loop {
            let progress = self.owner.upload_progress();
            if let Some(progress) = progress
                && previous != Some(progress)
            {
                self.tracker.enter(JobPhase::Receiving);
                self.commands.publish_telemetry(Telemetry {
                    run_id: self.run.id(),
                    sequence: self.tracker.next_sequence(),
                    phase: JobPhase::Receiving,
                    progress: JobProgress::Transfer {
                        received_bytes: progress.received_bytes,
                        total_bytes: progress.total_bytes,
                    },
                    fps_centi: None,
                    eta_ms: None,
                });
                previous = Some(progress);
            }
            if let Some(report) = self.owner.take_report()? {
                return Ok((report.outcome, previous.is_some()));
            }
            thread::sleep(REPORT_POLL);
        }
    }

    fn failure(&self, kind: FailureKind, reason: &str) -> ItemOutcome {
        if self.run.probes().is_cancelled() {
            if self.owner.can_release_source() {
                ItemOutcome::Stopped
            } else {
                ItemOutcome::Incomplete
            }
        } else {
            tracing::warn!(run_id = self.run.id().0, %reason, "Remote run failed");
            failed(kind, reason)
        }
    }

    fn settle_source(&mut self) -> Result<(), String> {
        if self.owner.can_release_source() {
            require_accepted("release remote source", self.owner.release_source())?;
        }
        Ok(())
    }

    fn finish(&mut self, outcome: ItemOutcome) -> Result<(), String> {
        self.settle_source()?;
        terminal(self.commands, self.job, &mut self.tracker, outcome, None)
    }
}

fn failed(kind: FailureKind, reason: &str) -> ItemOutcome {
    ItemOutcome::Failed(FailureFacts::new(kind, reason))
}

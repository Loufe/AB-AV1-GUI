//! A remote assignment runs every media attempt on the same registered slot.
//! The coordinator owns source checks, the output ledger and terminal History.

use std::{ops::ControlFlow, thread, time::Duration};

use crfty_core::{
    AttemptTerminal, ClaimedJob, Crf, DecodeMode, FailureFacts, FailureKind, ItemOutcome, JobPhase,
    JobProgress, SearchLadder, Telemetry,
};

use crate::{
    driver::CommandSender,
    job::CancellationSource,
    media::ExpectedAv1,
    output::OutputManager,
    tools::MediaTools,
    worker::{Outcome, RemoteSlot, Report, Source},
};

use super::{
    dispatch::DispatchFailure,
    job::SuccessfulJob,
    output_flow::{OutputRun, resolve_output_destination},
    session::{RunTracker, publish_phase, terminal},
    source::{SearchBoundary, assess_source, search_source_failure, source_failure},
    supervision::RunScope,
};

/// How often the coordinator checks a remote slot for the worker's report and
/// candidate upload progress.
const WORKER_REPORT_POLL: Duration = Duration::from_millis(20);

pub(super) fn process_remote(
    commands: &CommandSender,
    tools: &MediaTools,
    run: &RunScope<'_>,
    job: &ClaimedJob,
    owner: &mut RemoteSlot,
) -> Result<(), DispatchFailure> {
    let mut tracker = RunTracker::new();
    let mut remote = RemoteRun {
        commands,
        job,
        run,
        owner,
    };
    remote.phase(&mut tracker, JobPhase::Preparing);
    let destination = match resolve_output_destination(commands, job) {
        Ok(destination) => destination,
        Err(outcome) => return remote.finish(&mut tracker, outcome),
    };
    let (Some(source), Some(extension)) = (
        job.spec.source.clone(),
        crfty_core::VideoExtension::from_path(&job.spec.input),
    ) else {
        return remote.finish(
            &mut tracker,
            failed(
                FailureKind::Internal,
                "Remote assignment has no transferable source.",
            ),
        );
    };
    let source_identity = source.identity.clone();
    if let Err(reason) = remote.owner.bind_input(Source::new(
        commands.libraries.clone(),
        job.spec.input.clone(),
        source,
        extension,
    )) {
        let outcome = remote.failure(FailureKind::EncodeStart, reason);
        return remote.finish(&mut tracker, outcome);
    }
    let (crf, decoder) = if let Some(analysis) = job.spec.action.selected_analysis() {
        (analysis.measurement.crf, analysis.profile.decode_mode)
    } else {
        match remote.search(&mut tracker)? {
            ControlFlow::Continue(settings) => settings,
            ControlFlow::Break(outcome) => return remote.finish(&mut tracker, outcome),
        }
    };
    if run.probes().is_cancelled() {
        return remote.finish(&mut tracker, ItemOutcome::Stopped);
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
            return remote.finish(&mut tracker, outcome);
        }
    };
    let output = match OutputRun::begin(commands, job, &mut tracker, manager, destination)? {
        ControlFlow::Continue(output) => output,
        ControlFlow::Break(outcome) => return remote.finish(&mut tracker, outcome),
    };
    remote.encode(output, expected, crf, decoder)
}

struct RemoteRun<'a> {
    commands: &'a CommandSender,
    job: &'a ClaimedJob,
    run: &'a RunScope<'a>,
    owner: &'a mut RemoteSlot,
}

impl RemoteRun<'_> {
    fn phase(&self, tracker: &mut RunTracker, phase: JobPhase) {
        publish_phase(self.commands, self.run.id(), tracker, phase);
    }

    fn search(
        &mut self,
        tracker: &mut RunTracker,
    ) -> Result<ControlFlow<ItemOutcome, (Crf, DecodeMode)>, DispatchFailure> {
        let mut ladder = SearchLadder::new(&self.job.spec.execution);
        loop {
            if let Some(failure) =
                search_source_failure(&self.commands.libraries, self.job, SearchBoundary::Before)
            {
                return Ok(ControlFlow::Break(ItemOutcome::Failed(failure)));
            }
            let target = ladder.target();
            if let Err(reason) = self
                .owner
                .authorize_search(target, ladder.profile().decode_mode)
            {
                return Ok(ControlFlow::Break(
                    self.failure(FailureKind::SearchStart, reason),
                ));
            }
            super::session::publish_search_started(self.commands, self.run.id(), tracker, target);
            let Report {
                outcome, trials, ..
            } = match self.wait_report(tracker) {
                Ok((report, _)) => report,
                Err(reason) => {
                    return Ok(ControlFlow::Break(
                        self.failure(FailureKind::SearchRun, reason),
                    ));
                }
            };
            // A worker whose tool panicked or left cleanup unsettled abandons
            // the step without reporting, so every report but cancellation
            // settled its attempt.
            let source = if outcome == Outcome::Cancelled {
                None
            } else {
                search_source_failure(&self.commands.libraries, self.job, SearchBoundary::After)
            };
            let last = trials.last().copied().flatten();
            let terminal = match &outcome {
                _ if source.is_some() => AttemptTerminal::NoTerminal,
                Outcome::Searched(measurement) => AttemptTerminal::selecting(&trials, measurement),
                Outcome::NoMatch => AttemptTerminal::NoSuitableCrf,
                Outcome::InvalidMeasurement
                | Outcome::Failed
                | Outcome::Cancelled
                | Outcome::Encoded { .. } => AttemptTerminal::NoTerminal,
            };
            tracker.searched(ladder.attempt(trials, terminal));
            if let Some(failure) = source {
                return Ok(ControlFlow::Break(ItemOutcome::Failed(failure)));
            }
            ladder = match outcome {
                Outcome::Searched(measurement) => {
                    let selected = ladder.select(measurement);
                    self.owner.record_analysis(selected.failed_attempts)?;
                    return Ok(ControlFlow::Continue((
                        measurement.crf,
                        selected.profile.decode_mode,
                    )));
                }
                Outcome::NoMatch => match ladder.no_match(last) {
                    Ok(next) => next,
                    Err(outcome) => return Ok(ControlFlow::Break(outcome)),
                },
                Outcome::InvalidMeasurement => {
                    return Ok(ControlFlow::Break(self.failure(
                        FailureKind::SearchRun,
                        "Worker search returned an invalid measurement.",
                    )));
                }
                Outcome::Failed => {
                    let Some(restarted) = ladder.restart_in_software() else {
                        return Ok(ControlFlow::Break(self.stopped_search()));
                    };
                    tracing::warn!(
                        run_id = self.run.id().0,
                        "Worker hardware search failed. Retrying with software decode."
                    );
                    restarted
                }
                Outcome::Encoded { .. } | Outcome::Cancelled => {
                    return Ok(ControlFlow::Break(self.stopped_search()));
                }
            };
        }
    }

    fn encode(
        &mut self,
        mut output: OutputRun<'_>,
        expected: ExpectedAv1,
        crf: Crf,
        mut decode_mode: DecodeMode,
    ) -> Result<(), DispatchFailure> {
        let outcome = loop {
            if let Some(failure) = source_failure(
                assess_source(&self.commands.libraries, self.job),
                "before encoding",
            ) {
                break ItemOutcome::Failed(failure);
            }
            let stage = match output.open_upload_stage() {
                Ok(stage) => stage,
                Err(error) => break self.failure(FailureKind::OutputPrepare, &error.to_string()),
            };
            if let Err(reason) = self.owner.authorize_encode(crf, decode_mode, stage) {
                break self.failure(FailureKind::EncodeStart, reason);
            }
            self.phase(output.tracker(), JobPhase::Encoding);
            match self
                .wait_report(output.tracker())
                .map(|(report, received)| (report.outcome, received))
            {
                Ok((Outcome::Encoded { .. }, _)) => {
                    let candidate =
                        self.owner
                            .candidate_identity()
                            .ok_or(DispatchFailure::Invariant(
                                "accepted worker upload has no staging identity",
                            ))?;
                    self.settle_source()?;
                    output.committed(
                        SuccessfulJob::RemoteEncode {
                            decode_mode,
                            candidate,
                            expected,
                        },
                        None,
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
        output.abandoned(outcome)
    }

    fn wait_report(&mut self, tracker: &mut RunTracker) -> Result<(Report, bool), &'static str> {
        let mut previous = None;
        loop {
            let progress = self.owner.upload_progress();
            if let Some(progress) = progress
                && previous != Some(progress)
            {
                tracker.enter(JobPhase::Receiving);
                self.commands.publish_telemetry(Telemetry {
                    run_id: self.run.id(),
                    sequence: tracker.next_sequence(),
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
                return Ok((report, previous.is_some()));
            }
            thread::sleep(WORKER_REPORT_POLL);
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

    fn stopped_search(&self) -> ItemOutcome {
        self.failure(FailureKind::SearchRun, "Worker quality search stopped.")
    }

    fn settle_source(&mut self) -> Result<(), DispatchFailure> {
        if self.owner.can_release_source() {
            self.owner.release_source()?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        tracker: &mut RunTracker,
        outcome: ItemOutcome,
    ) -> Result<(), DispatchFailure> {
        self.settle_source()?;
        terminal(self.commands, self.job, tracker, outcome, None)
    }
}

fn failed(kind: FailureKind, reason: &str) -> ItemOutcome {
    ItemOutcome::Failed(FailureFacts::new(kind, reason))
}

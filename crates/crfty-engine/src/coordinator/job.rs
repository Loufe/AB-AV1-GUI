//! Local search over the core fallback ladder, decoder retry and output
//! settlement.

use std::ops::ControlFlow;

use crfty_core::{
    AnalysisResult, AttemptTerminal, ClaimedJob, DecodeMode, DestructiveIdentity, FailureFacts,
    FailureKind, ItemOutcome, JobPhase, OutputTransaction, SearchLadder,
};

use crate::{
    ab_av1::{
        JobFailure, JobTerminal,
        attempt::{EncodeAttempt, SearchAttempt, SettledSearch, completed_trials},
    },
    job::JobReport,
    media::ExpectedAv1,
    rate::RateSample,
    redaction::{Placeholder, scrub_tail},
    remux::{self, RemuxRequest},
};

use super::dispatch::DispatchFailure;
use super::output_flow::{Abandonment, OutputRun};
use super::session::{JobServices, RunTracker};
use super::source::{SearchBoundary, assess_source, search_source_failure, source_failure};
use super::telemetry::{output_position, remux_progress};

/// Which adapter completed before settlement. The terminal outcome is built
/// only after the output transaction settles.
pub(super) enum SuccessfulJob {
    Encode {
        decode_mode: DecodeMode,
    },
    RemoteEncode {
        decode_mode: DecodeMode,
        candidate: DestructiveIdentity,
        expected: ExpectedAv1,
    },
    Remux,
}

pub(super) fn run_encode(
    services: JobServices<'_>,
    job: &ClaimedJob,
    mut output: OutputRun<'_>,
    mut attempt: EncodeAttempt,
) -> Result<(), DispatchFailure> {
    loop {
        if let Some(failure) = source_failure(
            assess_source(&services.commands.libraries, job),
            "before encoding",
        ) {
            return output.abandoned(ItemOutcome::Failed(failure));
        }
        let JobReport {
            terminal,
            final_telemetry,
        } = match services.encode_attempt(&mut output, attempt) {
            Ok(report) => report,
            Err(failure) => return output.abandoned(ItemOutcome::Failed(failure)),
        };
        let progress = final_telemetry.as_ref().map(output_position);
        let outcome = match terminal {
            JobTerminal::Completed(()) => {
                return output.committed(
                    SuccessfulJob::Encode {
                        decode_mode: attempt.decode_mode,
                    },
                    progress,
                );
            }
            JobTerminal::Cancelled => ItemOutcome::Stopped,
            JobTerminal::Failed(failure) => {
                // A process tree that failed to settle may still write to staging.
                if matches!(attempt.decode_mode, DecodeMode::Hardware(_))
                    && !failure.kind.cleanup_failed()
                {
                    if let Some(failure) = source_failure(
                        assess_source(&services.commands.libraries, job),
                        "before retrying with software decode",
                    ) {
                        return output.abandoned(ItemOutcome::Failed(failure));
                    }
                    match output.restage()? {
                        ControlFlow::Continue(()) => {
                            tracing::warn!(
                                "hardware-decode encode failed ({}); retrying once with software decode",
                                failure.message
                            );
                            attempt.decode_mode = DecodeMode::Software;
                            continue;
                        }
                        ControlFlow::Break(restage_error) => {
                            tracing::warn!(
                                "staging could not be recreated for the software retry: {restage_error}"
                            );
                        }
                    }
                }
                ItemOutcome::Failed(
                    FailureFacts::new(FailureKind::EncodeRun, failure.message)
                        .with_diagnostic(failure.diagnostic),
                )
            }
            JobTerminal::Panicked { cleanup_failure } => ItemOutcome::Failed(panicked_facts(
                "encode adapter panicked",
                cleanup_failure,
                job,
                output.transaction(),
            )),
        };
        return output.abandoned(Abandonment::after(outcome, JobPhase::Encoding, progress));
    }
}

/// Facts for an adapter panic: the cleanup error, if any, may embed run paths,
/// so it travels as a scrubbed diagnostic rather than message prose.
fn panicked_facts(
    message: &str,
    cleanup_failure: Option<String>,
    job: &ClaimedJob,
    transaction: &OutputTransaction,
) -> FailureFacts {
    let facts = FailureFacts::new(
        FailureKind::AdapterPanicked {
            cleanup_failed: cleanup_failure.is_some(),
        },
        message,
    );
    match cleanup_failure {
        Some(cleanup) => facts.with_diagnostic(scrub_tail(
            &cleanup,
            &[
                (job.spec.input.as_path(), Placeholder::Input),
                (transaction.staging.as_path(), Placeholder::Staging),
                (transaction.final_path.as_path(), Placeholder::Output),
            ],
        )),
        None => facts,
    }
}

pub(super) fn run_remux(
    services: JobServices<'_>,
    job: &ClaimedJob,
    mut output: OutputRun<'_>,
) -> Result<(), DispatchFailure> {
    if let Some(failure) = source_failure(
        assess_source(&services.commands.libraries, job),
        "before remuxing",
    ) {
        return output.abandoned(ItemOutcome::Failed(failure));
    }
    let staging = match services
        .commands
        .libraries
        .tool_output(output.transaction())
    {
        Ok(pin) => pin,
        Err(error) => {
            return output.abandoned(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::RemuxStart,
                error.to_string(),
            )));
        }
    };
    let handle = match remux::start(RemuxRequest {
        ffmpeg: services.tools.ffmpeg.clone(),
        input: services.media.input().to_owned(),
        output: staging.path,
    }) {
        Ok(handle) => handle,
        Err(error) => {
            return output.abandoned(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::RemuxStart,
                error.to_string(),
            )));
        }
    };
    output.tracker().enter(JobPhase::Remuxing);
    let report = services.monitor(
        handle,
        output.tracker(),
        (
            JobPhase::Remuxing,
            services.input_duration_ms.map(|duration| duration as f64),
        ),
        |update| {
            (
                remux_progress(update),
                Some(RateSample {
                    frames: None,
                    fps_gauge: None,
                    work_done: update.position_ms as f64,
                }),
            )
        },
    );
    let JobReport {
        terminal,
        final_telemetry,
    } = match report {
        Ok(report) => report,
        Err(message) => {
            return output.abandoned(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                message,
            )));
        }
    };
    let progress = final_telemetry.as_ref().map(remux_progress);
    let outcome = match terminal {
        JobTerminal::Completed(()) => return output.committed(SuccessfulJob::Remux, progress),
        JobTerminal::Cancelled => ItemOutcome::Stopped,
        JobTerminal::Failed(failure) => {
            let transaction = output.transaction();
            let facts = FailureFacts::new(FailureKind::RemuxRun, failure.message).with_diagnostic(
                scrub_tail(
                    failure.diagnostic.as_str(),
                    &[
                        (job.spec.input.as_path(), Placeholder::Input),
                        (transaction.staging.as_path(), Placeholder::Staging),
                        (transaction.final_path.as_path(), Placeholder::Output),
                    ],
                ),
            );
            ItemOutcome::Failed(facts)
        }
        JobTerminal::Panicked { cleanup_failure } => ItemOutcome::Failed(panicked_facts(
            "remux adapter panicked",
            cleanup_failure,
            job,
            output.transaction(),
        )),
    };
    output.abandoned(Abandonment::after(outcome, JobPhase::Remuxing, progress))
}

pub(super) fn search_with_fallback(
    services: JobServices<'_>,
    job: &ClaimedJob,
    tracker: &mut RunTracker,
) -> Result<AnalysisResult, ItemOutcome> {
    let mut ladder = SearchLadder::new(&job.spec.execution);
    loop {
        if let Some(failure) =
            search_source_failure(&services.commands.libraries, job, SearchBoundary::Before)
        {
            return Err(ItemOutcome::Failed(failure));
        }
        let attempt = SearchAttempt {
            background_cores: job.spec.background_cores,
            target: ladder.target(),
            profile: ladder.profile(),
        };
        let report = services
            .search_attempt(attempt, tracker)
            .map_err(ItemOutcome::Failed)?;
        let metric = ladder.profile().metric;
        let trials = completed_trials(&report.trials, metric, job.spec.background_cores);
        let settled = match report.terminal {
            JobTerminal::Completed(outcome) => Ok(Ok(outcome)),
            // Residue from an unsettled process tree or workspace must not
            // be raced by another search, so cleanup failure ends both
            // ladders with the primary failure still in its message.
            JobTerminal::Failed(failure) if failure.kind.cleanup_failed() => {
                Err(search_failed(failure))
            }
            JobTerminal::Failed(failure) => Ok(Err(failure)),
            JobTerminal::Cancelled => Err(ItemOutcome::Stopped),
            JobTerminal::Panicked { cleanup_failure } => Err(search_panicked(cleanup_failure, job)),
        };
        let settled = match settled {
            Ok(settled) => SettledSearch::new(settled, metric, job.spec.background_cores),
            Err(outcome) => {
                tracker.searched(ladder.attempt(trials, AttemptTerminal::NoTerminal));
                return Err(outcome);
            }
        };
        let source =
            search_source_failure(&services.commands.libraries, job, SearchBoundary::After);
        let terminal = match &settled {
            _ if source.is_some() => AttemptTerminal::NoTerminal,
            SettledSearch::Measured(measurement) => {
                AttemptTerminal::selecting(&trials, measurement)
            }
            SettledSearch::NoMatch(_) => AttemptTerminal::NoSuitableCrf,
            SettledSearch::Invalid(_) | SettledSearch::Failed(_) => AttemptTerminal::NoTerminal,
        };
        tracker.searched(ladder.attempt(trials, terminal));
        if let Some(failure) = source {
            return Err(ItemOutcome::Failed(failure));
        }
        ladder = match settled {
            SettledSearch::Measured(measurement) => return Ok(ladder.select(measurement)),
            SettledSearch::NoMatch(last) => ladder.no_match(Some(last))?,
            SettledSearch::Invalid(message) => {
                return Err(ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::SearchRun,
                    message,
                )));
            }
            SettledSearch::Failed(failure) => {
                let Some(restarted) = ladder.restart_in_software() else {
                    return Err(search_failed(failure));
                };
                tracing::warn!(
                    "hardware-decode search failed ({}); retrying with software decode",
                    failure.message
                );
                restarted
            }
        };
    }
}

fn search_panicked(cleanup_failure: Option<String>, job: &ClaimedJob) -> ItemOutcome {
    let facts = FailureFacts::new(
        FailureKind::AdapterPanicked {
            cleanup_failed: cleanup_failure.is_some(),
        },
        "analysis adapter panicked",
    );
    ItemOutcome::Failed(match cleanup_failure {
        Some(cleanup) => facts.with_diagnostic(scrub_tail(
            &cleanup,
            &[(job.spec.input.as_path(), Placeholder::Input)],
        )),
        None => facts,
    })
}

fn search_failed(failure: JobFailure) -> ItemOutcome {
    ItemOutcome::Failed(
        FailureFacts::new(FailureKind::SearchRun, failure.message)
            .with_diagnostic(failure.diagnostic),
    )
}

//! Local search over the core fallback ladder, decoder retry and output
//! settlement.

use crfty_core::{
    AnalysisResult, ClaimedJob, DecodeMode, DestructiveIdentity, FailureFacts, FailureKind,
    ItemOutcome, JobPhase, OutputTransaction, SearchLadder,
};

use crate::{
    ab_av1::{
        JobFailure, JobTerminal,
        attempt::{EncodeAttempt, SearchAttempt, SettledSearch},
    },
    job::JobReport,
    media::ExpectedAv1,
    rate::RateSample,
    redaction::{Placeholder, scrub_tail},
    remux::{self, RemuxRequest},
};

use super::output_flow::{Abandonment, OutputRun};
use super::session::{JobServices, PhaseTracker};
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
    analysis: AnalysisResult,
) -> Result<(), String> {
    let mut decode_mode = analysis.profile.decode_mode;
    loop {
        if let Some(failure) = source_failure(
            assess_source(&services.commands.libraries, job),
            "before encoding",
        ) {
            return output.abandoned(ItemOutcome::Failed(failure));
        }
        let attempt = EncodeAttempt {
            crf: analysis.measurement.crf,
            preset: analysis.profile.preset,
            decode_mode,
        };
        match services.encode_attempt(&mut output, attempt) {
            Ok(JobReport {
                terminal: JobTerminal::Completed(()),
                final_telemetry,
            }) => {
                return output.committed(
                    SuccessfulJob::Encode { decode_mode },
                    final_telemetry.as_ref().map(output_position),
                );
            }
            Ok(JobReport {
                terminal: JobTerminal::Cancelled,
                final_telemetry,
            }) => {
                return output.abandoned(Abandonment::after(
                    ItemOutcome::Stopped,
                    JobPhase::Encoding,
                    final_telemetry.as_ref().map(output_position),
                ));
            }
            Ok(JobReport {
                terminal: JobTerminal::Failed(failure),
                final_telemetry,
            }) => {
                // Hardware→software retry: hook BEFORE any abandonment so the
                // still-unsettled transaction is reused. A process tree that
                // could not be settled may still write to staging, so cleanup
                // failure never retries. The requested JobSpec is never
                // rewritten — the divergence is recorded in the terminal
                // evidence's `encode_decode`.
                if matches!(decode_mode, DecodeMode::Hardware(_)) && !failure.kind.cleanup_failed()
                {
                    if let Some(failure) = source_failure(
                        assess_source(&services.commands.libraries, job),
                        "before retrying with software decode",
                    ) {
                        return output.abandoned(ItemOutcome::Failed(failure));
                    }
                    match output.restage() {
                        Ok(()) => {
                            tracing::warn!(
                                "hardware-decode encode failed ({}); retrying once with software decode",
                                failure.message
                            );
                            decode_mode = DecodeMode::Software;
                            continue;
                        }
                        Err(restage_error) => {
                            tracing::warn!(
                                "staging could not be recreated for the software retry: {restage_error}"
                            );
                        }
                    }
                }
                return output.abandoned(Abandonment::after(
                    ItemOutcome::Failed(
                        FailureFacts::new(FailureKind::EncodeRun, failure.message)
                            .with_diagnostic(failure.diagnostic),
                    ),
                    JobPhase::Encoding,
                    final_telemetry.as_ref().map(output_position),
                ));
            }
            Ok(JobReport {
                terminal: JobTerminal::Panicked { cleanup_failure },
                final_telemetry,
            }) => {
                let facts = panicked_facts(
                    "encode adapter panicked",
                    cleanup_failure,
                    job,
                    output.transaction(),
                );
                return output.abandoned(Abandonment::after(
                    ItemOutcome::Failed(facts),
                    JobPhase::Encoding,
                    final_telemetry.as_ref().map(output_position),
                ));
            }
            Err(failure) => {
                return output.abandoned(ItemOutcome::Failed(failure));
            }
        }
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
) -> Result<(), String> {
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
        output: staging.path.clone(),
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
    match report {
        Ok(JobReport {
            terminal: JobTerminal::Completed(()),
            final_telemetry,
        }) => output.committed(
            SuccessfulJob::Remux,
            final_telemetry.as_ref().map(remux_progress),
        ),
        Ok(JobReport {
            terminal: JobTerminal::Cancelled,
            final_telemetry,
        }) => output.abandoned(Abandonment::after(
            ItemOutcome::Stopped,
            JobPhase::Remuxing,
            final_telemetry.as_ref().map(remux_progress),
        )),
        Ok(JobReport {
            terminal: JobTerminal::Failed(failure),
            final_telemetry,
        }) => {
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
            output.abandoned(Abandonment::after(
                ItemOutcome::Failed(facts),
                JobPhase::Remuxing,
                final_telemetry.as_ref().map(remux_progress),
            ))
        }
        Ok(JobReport {
            terminal: JobTerminal::Panicked { cleanup_failure },
            final_telemetry,
        }) => {
            let facts = panicked_facts(
                "remux adapter panicked",
                cleanup_failure,
                job,
                output.transaction(),
            );
            output.abandoned(Abandonment::after(
                ItemOutcome::Failed(facts),
                JobPhase::Remuxing,
                final_telemetry.as_ref().map(remux_progress),
            ))
        }
        Err(message) => output.abandoned(ItemOutcome::Failed(FailureFacts::new(
            FailureKind::Internal,
            message,
        ))),
    }
}

pub(super) fn search_with_fallback(
    services: JobServices<'_>,
    job: &ClaimedJob,
    tracker: &mut PhaseTracker,
) -> Result<AnalysisResult, ItemOutcome> {
    let mut ladder = SearchLadder::new(&job.spec.execution);
    loop {
        if let Some(failure) =
            search_source_failure(&services.commands.libraries, job, SearchBoundary::Before)
        {
            return Err(ladder.source_conflict(failure));
        }
        let attempt = SearchAttempt {
            background_cores: job.spec.background_cores,
            target: ladder.target(),
            profile: ladder.profile(),
        };
        let settled = match services
            .search_attempt(attempt, tracker)
            .map_err(ItemOutcome::Failed)?
        {
            JobTerminal::Completed(outcome) => Ok(outcome),
            // Residue from an unsettled process tree or workspace must not
            // be raced by another search, so cleanup failure ends both
            // ladders with the primary failure still in its message.
            JobTerminal::Failed(failure) if failure.kind.cleanup_failed() => {
                return Err(search_failed(failure));
            }
            JobTerminal::Failed(failure) => Err(failure),
            JobTerminal::Cancelled => return Err(ItemOutcome::Stopped),
            JobTerminal::Panicked { cleanup_failure } => {
                let facts = FailureFacts::new(
                    FailureKind::AdapterPanicked {
                        cleanup_failed: cleanup_failure.is_some(),
                    },
                    "analysis adapter panicked",
                );
                let facts = match cleanup_failure {
                    Some(cleanup) => facts.with_diagnostic(scrub_tail(
                        &cleanup,
                        &[(job.spec.input.as_path(), Placeholder::Input)],
                    )),
                    None => facts,
                };
                return Err(ItemOutcome::Failed(facts));
            }
        };
        let settled =
            SettledSearch::new(settled, ladder.profile().metric, job.spec.background_cores);
        if let Some(failure) =
            search_source_failure(&services.commands.libraries, job, SearchBoundary::After)
        {
            let last = match &settled {
                SettledSearch::Measured(measurement) | SettledSearch::NoMatch(measurement) => {
                    Some(*measurement)
                }
                SettledSearch::Invalid(error) => {
                    tracing::warn!("could not retain unqualified search measurement: {error}");
                    None
                }
                SettledSearch::Failed(_) => None,
            };
            return Err(ladder.source_conflict_after(failure, last));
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

fn search_failed(failure: JobFailure) -> ItemOutcome {
    ItemOutcome::Failed(
        FailureFacts::new(FailureKind::SearchRun, failure.message)
            .with_diagnostic(failure.diagnostic),
    )
}

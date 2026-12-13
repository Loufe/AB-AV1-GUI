//! Coordinator policy for search fallback, decoder retry and output settlement.

use crfty_core::{
    AnalysisAttempt, AnalysisResult, ClaimedJob, DecodeMode, DestructiveIdentity,
    ExecutionSettings, FailureFacts, FailureKind, ItemOutcome, JobPhase, OutputDelta,
    OutputTransaction, QualityTarget, SourceAssessment, UnqualifiedSearch,
};

use crate::{
    ab_av1::{
        JobFailureKind, JobTerminal,
        attempt::{EncodeAttempt, SearchAttempt},
    },
    driver::CommandSender,
    failure::scrub_tail,
    job::JobReport,
    media::ExpectedAv1,
    rate::RateSample,
    remux::{self, RemuxRequest, RemuxTerminal},
};

use super::output_flow::{
    MediaOutputManager, PreparedOutput, abandon_output, finish_successful_output, submit_output,
};
use super::session::{JobServices, PhaseTracker, map_progress};
use super::source::{SearchBoundary, assess_source, search_source_failure, source_failure};
use super::telemetry::{encode_progress, measurement, remux_progress};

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
    output: PreparedOutput,
    analysis: AnalysisResult,
    tracker: &mut PhaseTracker,
) -> Result<(), String> {
    let PreparedOutput {
        manager,
        mut transaction,
    } = output;
    let mut decode_mode = analysis.profile.decode_mode;
    loop {
        if let Some(failure) = source_failure(
            assess_source(&services.commands.libraries, job),
            "before encoding",
        ) {
            return abandon_output(
                &manager,
                services.commands,
                job,
                &transaction,
                ItemOutcome::Failed(failure),
                None,
                tracker,
            );
        }
        let attempt = EncodeAttempt {
            crf: analysis.measurement.crf,
            preset: analysis.profile.preset,
            decode_mode,
        };
        match services.encode_attempt(&transaction, attempt, tracker) {
            Ok(JobReport {
                terminal: JobTerminal::Completed(()),
                final_telemetry,
            }) => {
                return finish_successful_output(
                    services.commands,
                    job,
                    manager,
                    transaction,
                    SuccessfulJob::Encode { decode_mode },
                    final_telemetry.as_ref().and_then(encode_progress),
                    tracker,
                );
            }
            Ok(JobReport {
                terminal: JobTerminal::Cancelled,
                final_telemetry,
            }) => {
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Stopped,
                    map_progress(
                        job.spec.run_id,
                        tracker,
                        JobPhase::Encoding,
                        final_telemetry.as_ref().and_then(encode_progress),
                    ),
                    tracker,
                );
            }
            Ok(JobReport {
                terminal: JobTerminal::Failed(failure),
                final_telemetry,
            }) => {
                // Hardware→software retry: hook BEFORE any abandonment so the
                // still-unsettled transaction is reused. Restaging replaces the
                // failed attempt's partial staging file and moves the journaled
                // pin to the recreated one; once a transaction is abandoned the
                // ledger refuses to restage, which is what makes
                // retry-after-abandonment unrepresentable. A process tree that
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
                        return abandon_output(
                            &manager,
                            services.commands,
                            job,
                            &transaction,
                            ItemOutcome::Failed(failure),
                            None,
                            tracker,
                        );
                    }
                    match restage_for_retry(&manager, services.commands, &mut transaction) {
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
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Failed(
                        FailureFacts::new(FailureKind::EncodeRun, failure.message)
                            .with_diagnostic(failure.diagnostic),
                    ),
                    map_progress(
                        job.spec.run_id,
                        tracker,
                        JobPhase::Encoding,
                        final_telemetry.as_ref().and_then(encode_progress),
                    ),
                    tracker,
                );
            }
            Ok(JobReport {
                terminal: JobTerminal::Panicked { cleanup_failure },
                final_telemetry,
            }) => {
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Failed(panicked_facts(
                        "encode adapter panicked",
                        cleanup_failure,
                        job,
                        &transaction,
                    )),
                    map_progress(
                        job.spec.run_id,
                        tracker,
                        JobPhase::Encoding,
                        final_telemetry.as_ref().and_then(encode_progress),
                    ),
                    tracker,
                );
            }
            Err(failure) => {
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Failed(failure),
                    None,
                    tracker,
                );
            }
        }
    }
}

fn restage_for_retry(
    manager: &MediaOutputManager,
    commands: &CommandSender,
    transaction: &mut OutputTransaction,
) -> Result<(), String> {
    let intent = manager
        .retry_intent(transaction)
        .map_err(|error| error.to_string())?;
    submit_output(commands, intent.clone())?;
    transaction.fold_delta(&intent);
    match manager
        .recover_once(transaction)
        .map_err(|error| error.to_string())?
    {
        Some(delta @ OutputDelta::StagingDiscarded { .. }) => {
            submit_output(commands, delta.clone())?;
            transaction.fold_delta(&delta);
        }
        Some(OutputDelta::Conflict { detail, .. }) => return Err(detail),
        _ => return Err("retry staging did not settle".to_owned()),
    }
    let initial = manager
        .create_staging(transaction)
        .map_err(|error| error.to_string())?;
    let created = OutputDelta::StagingCreated {
        run_id: transaction.run_id,
        initial,
    };
    submit_output(commands, created.clone())?;
    transaction.fold_delta(&created);
    Ok(())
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
                (job.spec.input.as_path(), "<input>"),
                (transaction.staging.as_path(), "<staging>"),
                (transaction.final_path.as_path(), "<output>"),
            ],
        )),
        None => facts,
    }
}

pub(super) fn run_remux(
    services: JobServices<'_>,
    job: &ClaimedJob,
    output: PreparedOutput,
    tracker: &mut PhaseTracker,
) -> Result<(), String> {
    let PreparedOutput {
        manager,
        transaction,
    } = output;
    if let Some(failure) = source_failure(
        assess_source(&services.commands.libraries, job),
        "before remuxing",
    ) {
        return abandon_output(
            &manager,
            services.commands,
            job,
            &transaction,
            ItemOutcome::Failed(failure),
            None,
            tracker,
        );
    }
    let output = match services.commands.libraries.tool_output(&transaction) {
        Ok(pin) => pin,
        Err(error) => {
            return abandon_output(
                &manager,
                services.commands,
                job,
                &transaction,
                ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::RemuxStart,
                    error.to_string(),
                )),
                None,
                tracker,
            );
        }
    };
    let handle = match remux::start(RemuxRequest {
        ffmpeg: services.tools.ffmpeg.clone(),
        input: services.media.input().to_owned(),
        output: output.path.clone(),
    }) {
        Ok(handle) => handle,
        Err(error) => {
            abandon_output(
                &manager,
                services.commands,
                job,
                &transaction,
                ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::RemuxStart,
                    error.to_string(),
                )),
                None,
                tracker,
            )?;
            return Ok(());
        }
    };
    tracker.enter(JobPhase::Remuxing);
    let report = services.monitor(
        handle,
        tracker,
        (
            JobPhase::Remuxing,
            services.input_duration_ms.map(|duration| duration as f64),
        ),
        |update| {
            Some((
                remux_progress(*update),
                Some(RateSample {
                    frames: None,
                    fps_gauge: None,
                    work_done: update.position_ms as f64,
                }),
            ))
        },
    );
    match report {
        Ok(JobReport {
            terminal: RemuxTerminal::Completed(_),
            final_telemetry,
        }) => finish_successful_output(
            services.commands,
            job,
            manager,
            transaction,
            SuccessfulJob::Remux,
            final_telemetry.map(remux_progress),
            tracker,
        )?,
        Ok(JobReport {
            terminal: RemuxTerminal::Cancelled,
            final_telemetry,
        }) => abandon_output(
            &manager,
            services.commands,
            job,
            &transaction,
            ItemOutcome::Stopped,
            map_progress(
                job.spec.run_id,
                tracker,
                JobPhase::Remuxing,
                final_telemetry.map(remux_progress),
            ),
            tracker,
        )?,
        Ok(JobReport {
            terminal: RemuxTerminal::Failed(failure),
            final_telemetry,
        }) => {
            let facts = FailureFacts::new(FailureKind::RemuxRun, failure.message).with_diagnostic(
                scrub_tail(
                    failure.stderr_tail.trim(),
                    &[
                        (job.spec.input.as_path(), "<input>"),
                        (transaction.staging.as_path(), "<staging>"),
                        (transaction.final_path.as_path(), "<output>"),
                    ],
                ),
            );
            abandon_output(
                &manager,
                services.commands,
                job,
                &transaction,
                ItemOutcome::Failed(facts),
                map_progress(
                    job.spec.run_id,
                    tracker,
                    JobPhase::Remuxing,
                    final_telemetry.map(remux_progress),
                ),
                tracker,
            )?;
        }
        Err(message) => abandon_output(
            &manager,
            services.commands,
            job,
            &transaction,
            ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, message)),
            None,
            tracker,
        )?,
    }
    Ok(())
}

pub(super) fn search_with_fallback(
    services: JobServices<'_>,
    job: &ClaimedJob,
    tracker: &mut PhaseTracker,
) -> Result<AnalysisResult, ItemOutcome> {
    let execution = &job.spec.execution;
    let mut profile = execution.profile.clone();
    let mut target = execution.requested_target;
    let mut failed_attempts = Vec::new();
    loop {
        if let Some(failure) =
            search_source_failure(&services.commands.libraries, job, SearchBoundary::Before)
        {
            return Err(unqualified_search(failure, &profile, failed_attempts));
        }
        let attempt = SearchAttempt {
            background_cores: job.spec.background_cores,
            target,
            profile: &profile,
        };
        let terminal = services
            .search_attempt(attempt, tracker)
            .map_err(ItemOutcome::Failed)?;
        let settled = match &terminal {
            JobTerminal::Completed(_) => true,
            JobTerminal::Failed(failure) => !failure.kind.cleanup_failed(),
            JobTerminal::Cancelled | JobTerminal::Panicked { .. } => false,
        };
        if settled
            && let Some(failure) =
                search_source_failure(&services.commands.libraries, job, SearchBoundary::After)
        {
            let last = match terminal {
                JobTerminal::Completed(outcome) => Some(outcome),
                JobTerminal::Failed(failure) => match failure.kind {
                    JobFailureKind::NoGoodCrf { last } => Some(last),
                    _ => None,
                },
                _ => None,
            };
            let last_measurement = last.and_then(|outcome| {
                match measurement(outcome, profile.metric, job.spec.background_cores) {
                    Ok(measurement) => Some(measurement),
                    Err(error) => {
                        tracing::warn!("could not retain unqualified search measurement: {error}");
                        None
                    }
                }
            });
            failed_attempts.push(AnalysisAttempt {
                target,
                last_measurement,
            });
            return Err(unqualified_search(failure, &profile, failed_attempts));
        }
        match terminal {
            JobTerminal::Completed(outcome) => {
                let measured = measurement(outcome, profile.metric, job.spec.background_cores)
                    .map_err(|message| {
                        ItemOutcome::Failed(FailureFacts::new(FailureKind::SearchRun, message))
                    })?;
                return Ok(AnalysisResult {
                    requested_target: execution.requested_target,
                    successful_target: target,
                    fallback_floor: execution.fallback_floor,
                    fallback_step: execution.fallback_step,
                    failed_attempts,
                    measurement: measured,
                    profile: profile.clone(),
                });
            }
            JobTerminal::Failed(failure) => match failure.kind {
                // Residue from an unsettled process tree or workspace must not
                // be raced by another search, so cleanup failure ends both
                // ladders with the primary failure still in its message.
                kind if kind.cleanup_failed() => {
                    return Err(ItemOutcome::Failed(
                        FailureFacts::new(FailureKind::SearchRun, failure.message)
                            .with_diagnostic(failure.diagnostic),
                    ));
                }
                JobFailureKind::NoGoodCrf { last } => {
                    let measured = measurement(last, profile.metric, job.spec.background_cores)
                        .map_err(|message| {
                            ItemOutcome::Failed(FailureFacts::new(FailureKind::SearchRun, message))
                        })?;
                    failed_attempts.push(AnalysisAttempt {
                        target,
                        last_measurement: Some(measured),
                    });
                }
                JobFailureKind::Other | JobFailureKind::Process { .. } => {
                    // Hardware→software retry (parse-free trigger): any
                    // encode/score failure under hardware decode
                    // restarts the whole VMAF ladder once with the software
                    // profile. Attempts measured under hardware are discarded
                    // so the recorded result is honest about the profile it
                    // ran with; the widened `permitted_profiles` gate accepts
                    // the divergent profile while the JobSpec stays as
                    // requested.
                    if matches!(profile.decode_mode, DecodeMode::Hardware(_)) {
                        tracing::warn!(
                            "hardware-decode search failed ({}); retrying with software decode",
                            failure.message
                        );
                        profile.decode_mode = DecodeMode::Software;
                        target = execution.requested_target;
                        failed_attempts.clear();
                        continue;
                    }
                    return Err(ItemOutcome::Failed(
                        FailureFacts::new(FailureKind::SearchRun, failure.message)
                            .with_diagnostic(failure.diagnostic),
                    ));
                }
            },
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
                        &[(job.spec.input.as_path(), "<input>")],
                    )),
                    None => facts,
                };
                return Err(ItemOutcome::Failed(facts));
            }
        }
        let Some(next) = fallback_target(execution, target) else {
            return Err(ItemOutcome::NotWorthwhile {
                attempts: failed_attempts,
                assessment: SourceAssessment::Matched,
            });
        };
        target = next;
    }
}

pub(super) fn fallback_target(
    execution: &ExecutionSettings,
    target: QualityTarget,
) -> Option<QualityTarget> {
    let next = QualityTarget(target.0.saturating_sub(execution.fallback_step));
    (target > execution.fallback_floor
        && execution.fallback_step > 0
        && next >= execution.fallback_floor)
        .then_some(next)
}

pub(super) fn unqualified_search(
    mut failure: FailureFacts,
    profile: &crfty_core::AnalysisProfile,
    attempts: Vec<AnalysisAttempt>,
) -> ItemOutcome {
    if !attempts.is_empty() {
        failure.unqualified_search = Some(Box::new(UnqualifiedSearch {
            metric: profile.metric,
            decode: profile.decode_mode,
            attempts,
        }));
    }
    ItemOutcome::Failed(failure)
}

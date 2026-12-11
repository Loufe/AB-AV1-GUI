//! Adapter runs for one claimed job: the encode path with its search and
//! hardware-decode fallback, the remux path, and the report waits both use.

use std::time::{Duration, Instant};

use crfty_core::{
    AnalysisAttempt, AnalysisResult, ClaimedJob, DecodeMode, FailureFacts, FailureKind,
    ItemOutcome, JobPhase, JobProgress, OutputDelta, OutputTransaction, PERCENT_BASIS_POINTS_SCALE,
    QualityMetric, QualityTarget, RunId, SourceAssessment, Telemetry, UnqualifiedSearch,
};

use crate::{
    ab_av1::{
        AbAv1Runtime, EncodeRequest, JobFailureKind, JobHandle, JobReport, JobTerminal,
        ProcessFailureKind, SearchRequest, Telemetry as AdapterTelemetry,
    },
    driver::CommandSender,
    failure::scrub_tail,
    rate::{RateSample, RateTracker},
    remux::{self, RemuxHandle, RemuxReport, RemuxRequest, RemuxTerminal},
    tools::MediaTools,
};

use super::output_flow::{
    MediaOutputManager, PreparedOutput, abandon_output, finish_successful_output, submit_output,
};
use super::session::{JobServices, PhaseTracker, map_progress, publish_phase};
use super::source::{SearchBoundary, assess_source, search_source_failure, source_failure};
use super::supervision::{ActiveJobCancellation, RunScope};
use super::telemetry::{
    crf_to_f32, encode_progress, encode_rate_sample, measurement, output_position, remux_progress,
    search_trial,
};

const ADAPTER_REPORT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Which adapter completed before settlement. The terminal outcome is built
/// only after the output transaction settles.
pub(super) enum SuccessfulJob {
    Encode { decode_mode: DecodeMode },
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
        if let Some(failure) = source_failure(assess_source(job), "before encoding") {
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
        let request = EncodeRequest {
            input: job.spec.input.clone(),
            output: transaction.staging.clone(),
            crf: crf_to_f32(analysis.measurement.crf),
            preset: analysis.profile.preset,
            decode_mode,
        };
        let handle = match services
            .runtime
            .start_encode(services.tools.clone(), request)
        {
            Ok(handle) => handle,
            Err(error) => {
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Failed(FailureFacts::new(
                        FailureKind::EncodeStart,
                        error.to_string(),
                    )),
                    None,
                    tracker,
                );
            }
        };
        publish_phase(
            services.commands,
            job.spec.run_id,
            tracker,
            JobPhase::Encoding,
        );
        let report = wait_for_report(
            services.commands,
            job.spec.run_id,
            handle,
            services.run,
            tracker,
            AdapterWork::Encode(services.input_duration_ms),
        );
        match report {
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
                if matches!(decode_mode, DecodeMode::Hardware(_)) && !cleanup_failed(&failure.kind)
                {
                    if let Some(failure) =
                        source_failure(assess_source(job), "before retrying with software decode")
                    {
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
            Err(message) => {
                return abandon_output(
                    &manager,
                    services.commands,
                    job,
                    &transaction,
                    ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, message)),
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
    if let Some(failure) = source_failure(assess_source(job), "before remuxing") {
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
    let handle = match remux::start(RemuxRequest {
        ffmpeg: services.tools.ffmpeg.clone(),
        input: job.spec.input.clone(),
        output: transaction.staging.clone(),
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
    let report = wait_for_remux_report(
        services.commands,
        job.spec.run_id,
        handle,
        services.run,
        tracker,
        services.input_duration_ms.map(|duration| duration as f64),
    );
    match report {
        Ok(RemuxReport {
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
        Ok(RemuxReport {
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
        Ok(RemuxReport {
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
    commands: &CommandSender,
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    run: &RunScope<'_>,
    job: &ClaimedJob,
    tracker: &mut PhaseTracker,
) -> Result<AnalysisResult, ItemOutcome> {
    let execution = &job.spec.execution;
    let mut profile = execution.profile.clone();
    let mut target = execution.requested_target;
    let mut failed_attempts = Vec::new();
    loop {
        if let Some(failure) = search_source_failure(job, SearchBoundary::Before) {
            return Err(unqualified_search(failure, &profile, failed_attempts));
        }
        let request = SearchRequest {
            input: job.spec.input.clone(),
            target_vmaf: match profile.metric {
                QualityMetric::Vmaf => f32::from(target.0),
            },
            max_encoded_percent: profile.max_encoded_percent_basis_points as f32
                / PERCENT_BASIS_POINTS_SCALE as f32,
            preset: profile.preset,
            samples: profile.samples,
            sample_duration: Duration::from_millis(profile.sample_duration_ms),
            thorough: profile.thorough,
            decode_mode: profile.decode_mode,
        };
        let started_at = tracker.enter(JobPhase::Analyzing);
        commands.publish_telemetry(Telemetry {
            run_id: job.spec.run_id,
            sequence: tracker.next_sequence(),
            phase: JobPhase::Analyzing,
            progress: JobProgress::Search {
                target,
                started_at,
                last_trial: None,
            },
            fps_centi: None,
            eta_ms: None,
        });
        let handle = runtime
            .start_search(tools.clone(), request)
            .map_err(|error| {
                ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::SearchStart,
                    error.to_string(),
                ))
            })?;
        let report = wait_for_report(
            commands,
            job.spec.run_id,
            handle,
            run,
            tracker,
            AdapterWork::Search { target, started_at },
        )
        .map_err(|message| {
            ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, message))
        })?;
        let settled = match &report.terminal {
            JobTerminal::Completed(_) => true,
            JobTerminal::Failed(failure) => !cleanup_failed(&failure.kind),
            JobTerminal::Cancelled | JobTerminal::Panicked { .. } => false,
        };
        if settled && let Some(failure) = search_source_failure(job, SearchBoundary::After) {
            let last = match report.terminal {
                JobTerminal::Completed(outcome) => Some(outcome),
                JobTerminal::Failed(failure) => match failure.kind {
                    JobFailureKind::NoGoodCrf { last } => Some(last),
                    _ => None,
                },
                _ => None,
            };
            let last_measurement =
                last.and_then(|outcome| match measurement(outcome, profile.metric) {
                    Ok(measurement) => Some(measurement),
                    Err(error) => {
                        tracing::warn!("could not retain unqualified search measurement: {error}");
                        None
                    }
                });
            failed_attempts.push(AnalysisAttempt {
                target,
                last_measurement,
            });
            return Err(unqualified_search(failure, &profile, failed_attempts));
        }
        match report.terminal {
            JobTerminal::Completed(outcome) => {
                let measured = measurement(outcome, profile.metric).map_err(|message| {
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
                kind if cleanup_failed(&kind) => {
                    return Err(ItemOutcome::Failed(
                        FailureFacts::new(FailureKind::SearchRun, failure.message)
                            .with_diagnostic(failure.diagnostic),
                    ));
                }
                JobFailureKind::NoGoodCrf { last } => {
                    let measured = measurement(last, profile.metric).map_err(|message| {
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
        let next = QualityTarget(target.0.saturating_sub(execution.fallback_step));
        if target <= execution.fallback_floor
            || execution.fallback_step == 0
            || next < execution.fallback_floor
        {
            return Err(ItemOutcome::NotWorthwhile {
                attempts: failed_attempts,
                assessment: SourceAssessment::Matched,
            });
        }
        target = next;
    }
}

fn unqualified_search(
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

fn cleanup_failed(kind: &JobFailureKind) -> bool {
    matches!(
        kind,
        JobFailureKind::Process {
            kind: ProcessFailureKind::Cleanup
        }
    )
}

#[derive(Clone, Copy)]
enum AdapterWork {
    Search {
        target: QualityTarget,
        started_at: Instant,
    },
    Encode(Option<u64>),
}

fn wait_for_report<T>(
    commands: &CommandSender,
    run_id: RunId,
    mut handle: JobHandle<T>,
    run: &RunScope<'_>,
    tracker: &mut PhaseTracker,
    work: AdapterWork,
) -> Result<JobReport<T>, String> {
    let (phase, total_work) = match work {
        AdapterWork::Search { .. } => (JobPhase::Analyzing, None),
        AdapterWork::Encode(duration) => (JobPhase::Encoding, duration.map(|ms| ms as f64)),
    };
    let _registration =
        run.register_adapter(ActiveJobCancellation::AbAv1(handle.cancellation_handle()));
    let started = Instant::now();
    let mut rates = RateTracker::new(total_work);
    let mut last_update = None;
    let mut last_published = None;
    loop {
        match handle
            .recv_report(ADAPTER_REPORT_POLL_INTERVAL)
            .map_err(|error| error.to_string())?
        {
            Some(report) => {
                return Ok(report);
            }
            None => {
                // Only a changed adapter value becomes a rate sample: the
                // poll re-reads the latest value every interval, and feeding
                // repeats would drag the window's slope down between the
                // adapter's real updates.
                if let Some(update) = handle.latest_telemetry()
                    && last_update.as_ref() != Some(&update)
                {
                    let published = match (&update, work) {
                        (
                            AdapterTelemetry::Search(trial),
                            AdapterWork::Search { target, started_at },
                        ) => (
                            JobProgress::Search {
                                target,
                                started_at,
                                last_trial: Some(search_trial(trial)),
                            },
                            None,
                            None,
                        ),
                        (AdapterTelemetry::Encode(encode), AdapterWork::Encode(_)) => {
                            let elapsed = started.elapsed();
                            rates.record(elapsed, &encode_rate_sample(encode));
                            (
                                output_position(encode),
                                rates.fps_centi(),
                                rates.eta_ms(elapsed),
                            )
                        }
                        _ => {
                            tracing::warn!("adapter reported progress for a different operation");
                            last_update = Some(update);
                            continue;
                        }
                    };
                    last_update = Some(update);
                    if last_published.as_ref() != Some(&published) {
                        commands.publish_telemetry(Telemetry {
                            run_id,
                            sequence: tracker.next_sequence(),
                            phase,
                            progress: published.0.clone(),
                            fps_centi: published.1,
                            eta_ms: published.2,
                        });
                        last_published = Some(published);
                    }
                }
            }
        }
    }
}

fn wait_for_remux_report(
    commands: &CommandSender,
    run_id: RunId,
    mut handle: RemuxHandle,
    run: &RunScope<'_>,
    tracker: &mut PhaseTracker,
    total_work: Option<f64>,
) -> Result<RemuxReport, String> {
    tracker.enter(JobPhase::Remuxing);
    let _registration =
        run.register_adapter(ActiveJobCancellation::Remux(handle.cancellation_handle()));
    let started = Instant::now();
    let mut rates = RateTracker::new(total_work);
    let mut last_update = None;
    let mut last_published = None;
    loop {
        match handle
            .recv_report(ADAPTER_REPORT_POLL_INTERVAL)
            .map_err(|error| error.to_string())?
        {
            Some(report) => return Ok(report),
            None => {
                if let Some(update) = handle.latest_telemetry()
                    && last_update != Some(update)
                {
                    let elapsed = started.elapsed();
                    // A remux reports no frame rate; only the position feeds
                    // the window, so fps stays absent and the ETA works.
                    rates.record(
                        elapsed,
                        &RateSample {
                            frames: None,
                            fps_gauge: None,
                            work_done: update.position_ms as f64,
                        },
                    );
                    last_update = Some(update);
                    let published = (
                        remux_progress(update),
                        rates.fps_centi(),
                        rates.eta_ms(elapsed),
                    );
                    if last_published.as_ref() != Some(&published) {
                        commands.publish_telemetry(Telemetry {
                            run_id,
                            sequence: tracker.next_sequence(),
                            phase: JobPhase::Remuxing,
                            progress: published.0.clone(),
                            fps_centi: published.1,
                            eta_ms: published.2,
                        });
                        last_published = Some(published);
                    }
                }
            }
        }
    }
}

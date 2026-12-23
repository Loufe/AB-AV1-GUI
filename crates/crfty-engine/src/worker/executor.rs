//! Execute one coordinator-authorized attempt and wait for process settlement.
//! An error is never a report. The coordinator must keep its source hold when
//! the worker cannot confirm that every process has stopped.

use std::fmt;

use crfty_core::{
    AnalysisProfile, QualityMetric, SearchMeasurement, WorkerArchitecture, WorkerOs, WorkerPlatform,
};

use super::{Capabilities, Operation, Outcome};
use crate::{
    ab_av1::{
        AbAv1Runtime, EncodeTelemetry, JobFailure, JobTerminal, SearchOutcome, SearchReport,
        SearchTelemetry, StartJobError,
        attempt::{
            EncodeAttempt, MediaRun, RunWorkspace, SearchAttempt, SettledSearch, completed_trials,
        },
    },
    job::{Cancellation, JobHandle, WaitError},
    tools::{
        MediaTools,
        probe::{ProbeOutcome, probe_capabilities},
    },
};

/// What a settled attempt has to report. Only a search completes trials, and
/// it reports them whatever its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    pub outcome: Outcome,
    pub trials: Vec<Option<SearchMeasurement>>,
}

impl From<Outcome> for Settled {
    fn from(outcome: Outcome) -> Self {
        Self {
            outcome,
            trials: Vec::new(),
        }
    }
}

/// The latest progress of the attempt a worker is executing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AttemptProgress<'a> {
    Search(&'a SearchTelemetry),
    Encode(&'a EncodeTelemetry),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityError {
    UnsupportedOs,
    UnsupportedArchitecture,
    VerificationCancelled,
    VerificationFailed,
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedOs => "Unsupported worker operating system.",
            Self::UnsupportedArchitecture => "Unsupported worker architecture.",
            Self::VerificationCancelled => "Worker tool verification cancelled.",
            Self::VerificationFailed => "Worker media tools failed verification.",
        })
    }
}

impl std::error::Error for CapabilityError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptError {
    Busy,
    Wait(WaitError),
    SupervisorPanicked,
    CleanupFailed,
}

impl fmt::Display for AttemptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Busy => "Worker runtime is already occupied.",
            Self::Wait(error) => return error.fmt(f),
            Self::SupervisorPanicked => "Worker media supervisor panicked.",
            Self::CleanupFailed => "Worker media cleanup failed.",
        })
    }
}

impl std::error::Error for AttemptError {}

pub fn capabilities(
    tools: &MediaTools,
    cancel: &Cancellation,
) -> Result<Capabilities, CapabilityError> {
    let platform = WorkerPlatform {
        os: match std::env::consts::OS {
            "linux" => WorkerOs::Linux,
            "windows" => WorkerOs::Windows,
            _ => return Err(CapabilityError::UnsupportedOs),
        },
        architecture: match std::env::consts::ARCH {
            "x86_64" => WorkerArchitecture::X86_64,
            "aarch64" => WorkerArchitecture::Aarch64,
            _ => return Err(CapabilityError::UnsupportedArchitecture),
        },
    };
    let (revisions, hardware_decoders) = match probe_capabilities(tools, cancel) {
        ProbeOutcome::Verified {
            revisions,
            hardware_decoders,
        } => (revisions, hardware_decoders),
        ProbeOutcome::Cancelled => return Err(CapabilityError::VerificationCancelled),
        ProbeOutcome::Failed(failure) => {
            tracing::warn!(?failure, "worker media verification failed");
            return Err(CapabilityError::VerificationFailed);
        }
    };
    Ok(Capabilities {
        platform,
        revisions,
        hardware_decoders,
    })
}

pub fn execute(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    workspace: &RunWorkspace,
    operation: Operation,
    profile: &AnalysisProfile,
    cancel: &Cancellation,
    mut progress: impl FnMut(AttemptProgress<'_>),
) -> Result<Settled, AttemptError> {
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled.into());
    }
    let media = MediaRun::isolated(runtime, tools, workspace);
    match operation {
        Operation::Search { target } => {
            let job = media.search(SearchAttempt {
                background_cores: None,
                target,
                profile,
            });
            let mut trials = Vec::new();
            let outcome = settle(
                job,
                cancel,
                |update| progress(AttemptProgress::Search(update)),
                |report: SearchReport| {
                    trials = completed_trials(&report.trials, profile.metric, None);
                    report.terminal
                },
                |settled| searched(settled, profile.metric),
            )?;
            Ok(Settled { outcome, trials })
        }
        Operation::Encode { crf } => {
            if crf.0 > crate::ab_av1::MAX_CRF * crfty_core::CRF_FIXED_SCALE {
                return Ok(Outcome::Failed.into());
            }
            let job = media.encode(
                workspace.candidate(),
                EncodeAttempt {
                    crf,
                    preset: profile.preset,
                    decode_mode: profile.decode_mode,
                },
            );
            settle(
                job,
                cancel,
                |update| progress(AttemptProgress::Encode(update)),
                |terminal| terminal,
                |settled| match settled {
                    Ok(()) => match workspace.candidate().symlink_metadata() {
                        Ok(info) if info.is_file() && info.len() > 0 => {
                            Outcome::Encoded { bytes: info.len() }
                        }
                        _ => {
                            tracing::warn!("worker encode produced no regular non-empty candidate");
                            Outcome::Failed
                        }
                    },
                    Err(failure) => {
                        tracing::warn!(kind = ?failure.kind, "worker media attempt failed");
                        Outcome::Failed
                    }
                },
            )
            .map(Settled::from)
        }
    }
}

/// Classifies a settled search exactly as a local slot does. A report must
/// also predict a non-empty output.
fn searched(settled: Result<SearchOutcome, JobFailure>, metric: QualityMetric) -> Outcome {
    match SettledSearch::new(settled, metric, None) {
        SettledSearch::Measured(measurement) if measurement.predicted_size > 0 => {
            Outcome::Searched(measurement)
        }
        SettledSearch::NoMatch(_) => Outcome::NoMatch,
        SettledSearch::Measured(_) | SettledSearch::Invalid(_) => {
            tracing::warn!("worker search returned an invalid measurement");
            Outcome::InvalidMeasurement
        }
        SettledSearch::Failed(failure) => {
            tracing::warn!(kind = ?failure.kind, "worker media attempt failed");
            Outcome::Failed
        }
    }
}

/// An error withholds the report: the job's processes may not have settled.
fn settle<R: Send + 'static, T, P: Clone + PartialEq + Send + 'static>(
    job: Result<JobHandle<R, P>, StartJobError>,
    cancel: &Cancellation,
    mut progress: impl FnMut(&P),
    terminal: impl FnOnce(R) -> JobTerminal<T>,
    settled: impl FnOnce(Result<T, JobFailure>) -> Outcome,
) -> Result<Outcome, AttemptError> {
    let job = match job {
        Ok(job) => job,
        Err(StartJobError::Busy) => return Err(AttemptError::Busy),
        Err(error) => {
            tracing::warn!(%error, "worker could not start media attempt");
            return Ok(Outcome::Failed);
        }
    };
    let mut observed = None;
    let report = job
        .follow(Some(cancel), |update| {
            progress(update);
            observed = Some(update.clone());
        })
        .map_err(AttemptError::Wait)?;
    if let Some(update) = &report.final_telemetry
        && observed.as_ref() != Some(update)
    {
        progress(update);
    }
    match terminal(report.terminal) {
        JobTerminal::Panicked { .. } => Err(AttemptError::SupervisorPanicked),
        JobTerminal::Failed(failure) if failure.kind.cleanup_failed() => {
            Err(AttemptError::CleanupFailed)
        }
        _ if cancel.is_cancelled() => Ok(Outcome::Cancelled),
        JobTerminal::Cancelled => Ok(Outcome::Cancelled),
        JobTerminal::Completed(value) => Ok(settled(Ok(value))),
        JobTerminal::Failed(failure) => Ok(settled(Err(failure))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        ab_av1::{JobFailureKind, ProcessFailureKind},
        job::{CancellationSource, Progress},
    };

    #[test]
    fn cancellation_cannot_acknowledge_uncertain_settlement() {
        let source = CancellationSource::new();
        source.cancel();
        let mut failure = JobFailure::new("failed to terminate");
        failure.kind = JobFailureKind::Process {
            kind: ProcessFailureKind::Cleanup,
        };
        for terminal in [
            JobTerminal::<()>::Failed(failure),
            JobTerminal::Panicked {
                cleanup_failure: None,
            },
        ] {
            let (handle, task) =
                JobHandle::prepare(source.clone(), move |_, _: Progress<()>| terminal);
            task();
            assert!(
                settle(
                    Ok(handle),
                    &source.token(),
                    |_: &()| {},
                    |terminal| terminal,
                    |_| Outcome::Failed
                )
                .is_err()
            );
        }
        let (handle, task) = JobHandle::prepare(source.clone(), |_, _: Progress<()>| {
            JobTerminal::Completed(())
        });
        drop(task);
        assert!(
            settle(
                Ok(handle),
                &source.token(),
                |_: &()| {},
                |terminal| terminal,
                |_| Outcome::Failed
            )
            .is_err()
        );
    }

    #[test]
    fn an_unrecordable_search_result_ends_the_search_as_it_does_locally() {
        let unrecordable = SearchOutcome {
            crf: 30.0,
            vmaf: 95.0,
            predicted_size: 1,
            predicted_percent: f64::from(u32::MAX),
            predicted_duration: Duration::from_secs(1),
            from_cache: false,
        };
        for settled in [
            Ok(unrecordable.clone()),
            Err(JobFailure::no_good_crf(unrecordable)),
        ] {
            assert_eq!(
                searched(settled, QualityMetric::Vmaf),
                Outcome::InvalidMeasurement
            );
        }
        assert_eq!(
            searched(Err(JobFailure::new("tool failed")), QualityMetric::Vmaf),
            Outcome::Failed
        );
    }

    #[test]
    fn progress_reaches_the_worker_once_including_the_final_snapshot() -> Result<(), AttemptError> {
        let source = CancellationSource::new();
        let (handle, task) = JobHandle::prepare(source.clone(), |_, telemetry| {
            telemetry.publish(7_u64);
            JobTerminal::Completed(())
        });
        task();
        let mut seen = Vec::new();
        let outcome = settle(
            Ok(handle),
            &source.token(),
            |update| seen.push(*update),
            |terminal| terminal,
            |_| Outcome::Encoded { bytes: 1 },
        )?;
        assert_eq!(outcome, Outcome::Encoded { bytes: 1 });
        assert_eq!(seen, [7]);
        Ok(())
    }
}

//! Execute one coordinator-authorized attempt and wait for process settlement.
//! An error is never a report. The coordinator must keep its source hold when
//! the worker cannot confirm that every process has stopped.

use std::time::Duration;

use crfty_core::{AnalysisProfile, QualityMetric, WorkerArchitecture, WorkerOs, WorkerPlatform};

use super::{Capabilities, Operation, Outcome};
use crate::{
    ab_av1::{
        AbAv1Runtime, JobFailureKind, JobTerminal, StartJobError, Telemetry,
        attempt::{EncodeAttempt, MediaRun, RunWorkspace, SearchAttempt},
    },
    coordinator::telemetry::measurement,
    job::{Cancellation, JobHandle},
    tools::{
        MediaTools, executable_revision,
        probe::{ProbeOutcome, probe_capabilities},
    },
};

const CANCEL_POLL: Duration = Duration::from_millis(20);

pub fn capabilities(tools: &MediaTools, cancel: &Cancellation) -> Result<Capabilities, String> {
    let platform = WorkerPlatform {
        os: match std::env::consts::OS {
            "linux" => WorkerOs::Linux,
            "windows" => WorkerOs::Windows,
            _ => return Err("Unsupported worker operating system.".into()),
        },
        architecture: match std::env::consts::ARCH {
            "x86_64" => WorkerArchitecture::X86_64,
            "aarch64" => WorkerArchitecture::Aarch64,
            _ => return Err("Unsupported worker architecture.".into()),
        },
    };
    let (revisions, hardware_decoders) = match probe_capabilities(tools, cancel) {
        ProbeOutcome::Verified {
            revisions,
            hardware_decoders,
        } => (revisions, hardware_decoders),
        ProbeOutcome::Cancelled => return Err("Worker tool verification cancelled.".into()),
        ProbeOutcome::Failed(failure) => {
            tracing::warn!(?failure, "worker media verification failed");
            return Err("Worker media tools failed verification.".into());
        }
    };
    let ffmpeg = executable_revision(&tools.ffmpeg).map_err(|error| {
        tracing::warn!(%error, "could not identify worker FFmpeg executable");
        "Cannot identify the worker FFmpeg executable."
    })?;
    let digest = |revision: &str| {
        revision
            .strip_prefix("blake2b:")
            .map(str::to_owned)
            .ok_or("Unknown worker tool digest format.")
    };
    Ok(Capabilities {
        platform,
        ab_av1_digest: digest(&revisions.ab_av1)?,
        ffmpeg_digest: digest(&ffmpeg)?,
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
    progress: impl FnMut(&Telemetry),
) -> Result<Outcome, String> {
    if cancel.is_cancelled() {
        return Ok(Outcome::Cancelled);
    }
    let media = MediaRun::isolated(runtime, tools, workspace);
    match operation {
        Operation::Search { target } => {
            let job = media.search(SearchAttempt {
                background_cores: None,
                target,
                profile,
            });
            settle(
                job,
                cancel,
                Some(profile.metric),
                progress,
                |result| match measurement(result, profile.metric, None) {
                    Ok(measured) if measured.predicted_size > 0 => Outcome::Searched(measured),
                    _ => {
                        tracing::warn!("worker search returned an invalid measurement");
                        Outcome::Failed
                    }
                },
            )
        }
        Operation::Encode { crf } => {
            if crf.0 > crate::ab_av1::MAX_CRF * crfty_core::CRF_FIXED_SCALE {
                return Ok(Outcome::Failed);
            }
            let job = media.encode(
                workspace.candidate(),
                EncodeAttempt {
                    crf,
                    preset: profile.preset,
                    decode_mode: profile.decode_mode,
                },
            );
            settle(job, cancel, None, progress, |()| {
                match workspace.candidate().symlink_metadata() {
                    Ok(info) if info.is_file() && info.len() > 0 => {
                        Outcome::Encoded { bytes: info.len() }
                    }
                    _ => {
                        tracing::warn!("worker encode produced no regular non-empty candidate");
                        Outcome::Failed
                    }
                }
            })
        }
    }
}

fn settle<T: Send + 'static>(
    job: Result<JobHandle<JobTerminal<T>, Telemetry>, StartJobError>,
    cancel: &Cancellation,
    search_metric: Option<QualityMetric>,
    mut progress: impl FnMut(&Telemetry),
    completed: impl FnOnce(T) -> Outcome,
) -> Result<Outcome, String> {
    let mut job = match job {
        Ok(job) => job,
        Err(StartJobError::Busy) => return Err("Worker runtime is already occupied.".into()),
        Err(error) => {
            tracing::warn!(%error, "worker could not start media attempt");
            return Ok(Outcome::Failed);
        }
    };
    let mut previous = None;
    loop {
        if cancel.is_cancelled() {
            job.cancel();
        }
        let Some(report) = job
            .recv_report(CANCEL_POLL)
            .map_err(|error| error.to_string())?
        else {
            let latest = job.latest_telemetry();
            if latest != previous {
                if let Some(telemetry) = &latest {
                    progress(telemetry);
                }
                previous = latest;
            }
            continue;
        };
        if let Some(telemetry) = &report.final_telemetry
            && previous.as_ref() != Some(telemetry)
        {
            progress(telemetry);
        }
        return match report.terminal {
            JobTerminal::Panicked { .. } => Err("Worker media supervisor panicked.".into()),
            JobTerminal::Failed(failure) if failure.kind.cleanup_failed() => {
                Err("Worker media cleanup failed.".into())
            }
            _ if cancel.is_cancelled() => Ok(Outcome::Cancelled),
            JobTerminal::Cancelled => Ok(Outcome::Cancelled),
            JobTerminal::Completed(value) => Ok(completed(value)),
            JobTerminal::Failed(failure) => match failure.kind {
                JobFailureKind::NoGoodCrf { last } => match search_metric {
                    Some(metric) => match measurement(last, metric, None) {
                        Ok(measured) => Ok(Outcome::NoMatch {
                            last: Some(measured),
                        }),
                        Err(error) => {
                            tracing::warn!(%error, "worker could not retain a failed search measurement");
                            Ok(Outcome::NoMatch { last: None })
                        }
                    },
                    None => Ok(Outcome::Failed),
                },
                kind => {
                    tracing::warn!(?kind, "worker media attempt failed");
                    Ok(Outcome::Failed)
                }
            },
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ab_av1::{JobFailure, ProcessFailureKind},
        job::CancellationSource,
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
            JobTerminal::Failed(failure),
            JobTerminal::Panicked {
                cleanup_failure: None,
            },
        ] {
            let (handle, task) = JobHandle::prepare(source.clone(), move |_, _| terminal);
            task();
            assert!(
                settle(
                    Ok(handle),
                    &source.token(),
                    None,
                    |_| {},
                    |()| Outcome::Failed
                )
                .is_err()
            );
        }
        let (handle, task) = JobHandle::prepare(source.clone(), |_, _| JobTerminal::Completed(()));
        drop(task);
        assert!(
            settle(
                Ok(handle),
                &source.token(),
                None,
                |_| {},
                |()| Outcome::Failed
            )
            .is_err()
        );
    }
}

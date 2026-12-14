use std::{fmt, path::PathBuf, process::Command};

use crate::{
    ab_av1::{JobFailure, JobFailureKind, JobTerminal, ProcessFailureKind},
    ffmpeg_progress::{self, ProgressLines},
    job::{Cancellation, JobHandle, Progress},
    process_supervisor::{self, ProcessLimits, ProcessTerminal},
    redaction::{KnownPaths, Placeholder},
};

const MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemuxRequest {
    pub ffmpeg: PathBuf,
    pub input: PathBuf,
    pub output: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemuxTelemetry {
    pub position_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartRemuxError(String);

impl fmt::Display for StartRemuxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StartRemuxError {}

pub fn start(
    request: RemuxRequest,
) -> Result<JobHandle<JobTerminal<()>, RemuxTelemetry>, StartRemuxError> {
    validate_request(&request)?;
    JobHandle::spawn("crfty-ffmpeg-remux", move |token, telemetry| {
        run(request, &token, telemetry)
    })
    .map_err(|error| StartRemuxError(format!("failed to start remux worker: {error}")))
}

fn validate_request(request: &RemuxRequest) -> Result<(), StartRemuxError> {
    if !request.ffmpeg.is_absolute() || !request.ffmpeg.is_file() {
        return Err(StartRemuxError(format!(
            "ffmpeg is not an absolute executable file: {}",
            request.ffmpeg.display()
        )));
    }
    if request.input == request.output {
        return Err(StartRemuxError(
            "remux input and staging output must differ".to_owned(),
        ));
    }
    Ok(())
}

/// The diagnostic is the stderr tail redacted at the read boundary; the
/// coordinator redacts it again with the run's settled paths.
fn run(
    request: RemuxRequest,
    cancellation: &Cancellation,
    telemetry: Progress<RemuxTelemetry>,
) -> JobTerminal<()> {
    let mut command = remux_command(&request);
    let mut progress = ProgressLines::default();
    let report = process_supervisor::run_streaming(
        &mut command,
        cancellation,
        ProcessLimits::new(None, 0, MAX_STDERR_TAIL_BYTES),
        KnownPaths::default()
            .source(&request.input)
            .path(&request.output, Placeholder::Staging),
        &mut |bytes| read_progress(&mut progress, bytes, &telemetry),
    );
    let (message, kind) = match report.terminal {
        ProcessTerminal::Cancelled => return JobTerminal::Cancelled,
        ProcessTerminal::Success(_) if progress.finish().is_ok() => {
            return JobTerminal::Completed(());
        }
        ProcessTerminal::Success(_) => (
            "FFmpeg remux ended without progress=end".to_owned(),
            JobFailureKind::Other,
        ),
        ProcessTerminal::ToolFailed(status) => (
            format!("FFmpeg remux exited with {status}"),
            process_kind(ProcessFailureKind::Rejected {
                code: status.code(),
            }),
        ),
        ProcessTerminal::SpawnFailed(failure) => (
            format!("failed to start FFmpeg remux: {}", failure.message),
            process_kind(ProcessFailureKind::Unavailable),
        ),
        ProcessTerminal::SupervisionFailed(failure) => (
            failure.message,
            process_kind(ProcessFailureKind::Supervision),
        ),
        ProcessTerminal::CleanupFailed(failure) => (
            format!("failed to settle FFmpeg remux: {}", failure.message),
            process_kind(ProcessFailureKind::Cleanup),
        ),
        ProcessTerminal::TimedOut => (
            "FFmpeg remux exceeded its deadline".to_owned(),
            process_kind(ProcessFailureKind::TimedOut),
        ),
    };
    JobTerminal::Failed(JobFailure {
        kind,
        message,
        diagnostic: crfty_core::DiagnosticTail::truncated(
            String::from_utf8_lossy(report.stderr_tail.as_bytes()).trim(),
        ),
    })
}

fn process_kind(kind: ProcessFailureKind) -> JobFailureKind {
    JobFailureKind::Process { kind }
}

fn remux_command(request: &RemuxRequest) -> Command {
    let mut command = Command::new(&request.ffmpeg);
    command
        .args([
            "-hide_banner",
            "-nostdin",
            "-nostats",
            "-loglevel",
            "error",
            "-progress",
            "pipe:1",
            "-y",
            "-i",
        ])
        .arg(&request.input)
        .args([
            "-map",
            "0",
            "-map_metadata",
            "0",
            "-map_chapters",
            "0",
            "-c",
            "copy",
            "-f",
            "matroska",
        ])
        .arg(&request.output);
    command
}

fn read_progress(
    progress: &mut ProgressLines,
    bytes: &[u8],
    telemetry: &Progress<RemuxTelemetry>,
) -> Result<(), String> {
    progress.push(bytes, |key, value| {
        if key == "out_time_us" && value != "N/A" {
            let position = ffmpeg_progress::position(value)?;
            telemetry.publish(RemuxTelemetry {
                position_ms: u64::try_from(position.as_millis()).unwrap_or(u64::MAX),
            });
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_progress_crosses_chunks_and_requires_end() -> Result<(), crate::job::WaitError> {
        let (mut handle, task) =
            JobHandle::prepare(crate::job::CancellationSource::new(), |_, telemetry| {
                let mut progress = ProgressLines::default();
                read_progress(&mut progress, b"out_time_us=123", &telemetry)?;
                read_progress(
                    &mut progress,
                    b"4567\r\nunknown=value\nprogress=end\n",
                    &telemetry,
                )?;
                Ok::<_, String>(progress.finish().is_ok())
            });
        task();
        let report = handle.recv_report(std::time::Duration::ZERO)?;
        assert!(matches!(
            report,
            Some(crate::job::JobReport {
                terminal: Ok(true),
                final_telemetry: Some(RemuxTelemetry { position_ms: 1234 }),
            })
        ));
        Ok(())
    }

    #[test]
    fn invalid_required_progress_value_is_rejected() -> Result<(), crate::job::WaitError> {
        let (mut handle, task) =
            JobHandle::prepare(crate::job::CancellationSource::new(), |_, telemetry| {
                read_progress(
                    &mut ProgressLines::default(),
                    b"out_time_us=invalid\n",
                    &telemetry,
                )
            });
        task();
        assert!(matches!(
            handle
                .recv_report(std::time::Duration::ZERO)?
                .map(|report| report.terminal),
            Some(Err(_))
        ));
        Ok(())
    }

    #[test]
    fn command_preserves_every_stream_in_matroska() {
        let request = RemuxRequest {
            ffmpeg: PathBuf::from("ffmpeg"),
            input: PathBuf::from("input.mp4"),
            output: PathBuf::from(".output.mkv.crfty-1.part"),
        };
        let command = remux_command(&request);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            arguments,
            vec![
                "-hide_banner",
                "-nostdin",
                "-nostats",
                "-loglevel",
                "error",
                "-progress",
                "pipe:1",
                "-y",
                "-i",
                "input.mp4",
                "-map",
                "0",
                "-map_metadata",
                "0",
                "-map_chapters",
                "0",
                "-c",
                "copy",
                "-f",
                "matroska",
                ".output.mkv.crfty-1.part",
            ]
        );
    }
}

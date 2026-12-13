//! Bounded, cancellable supervision for short-lived external tools.
//!
//! The caller owns concurrency: hold a permit while calling [`run`]. The call
//! requests process-group/Job termination, waits for the direct child, and joins
//! both pipe readers before returning. Windows cleanup checks the active
//! process count across the entire Job tree.

use std::{
    collections::VecDeque,
    ffi::OsStr,
    io::Read,
    process::{Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{
    job::{Cancellation, CancellationSource},
    process::ContainedChild,
};

mod redact;

const STATUS_POLL_INTERVAL: Duration = Duration::from_millis(20);
const READ_BUFFER_BYTES: usize = 8 * 1024;

/// Resource limits applied while supervising one process invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcessLimits {
    /// `None` disables the deadline; cancellation remains available.
    pub timeout: Option<Duration>,
    /// Retain this many bytes from the beginning of stdout while continuing
    /// to drain all later bytes.
    pub stdout_head_bytes: usize,
    /// Retain this many bytes from the end of stderr while continuing to drain
    /// the complete stream.
    pub stderr_tail_bytes: usize,
}

impl ProcessLimits {
    #[must_use]
    pub const fn new(
        timeout: Option<Duration>,
        stdout_head_bytes: usize,
        stderr_tail_bytes: usize,
    ) -> Self {
        Self {
            timeout,
            stdout_head_bytes,
            stderr_tail_bytes,
        }
    }
}

/// A bounded capture with the total number of bytes available after redaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundedOutput {
    bytes: Vec<u8>,
    total_bytes: usize,
}

impl BoundedOutput {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[must_use]
    pub fn was_truncated(&self) -> bool {
        self.total_bytes > self.bytes.len()
    }
}

struct BoundedTail {
    bytes: VecDeque<u8>,
    limit: usize,
    total_bytes: usize,
}

impl BoundedTail {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::with_capacity(limit.min(READ_BUFFER_BYTES)),
            limit,
            total_bytes: 0,
        }
    }

    fn extend(&mut self, bytes: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        let retained = bytes.len().min(self.limit);
        let discard = self.bytes.len().saturating_sub(self.limit - retained);
        self.bytes.drain(..discard);
        self.bytes.extend(bytes.iter().skip(bytes.len() - retained));
    }

    fn finish(self) -> BoundedOutput {
        BoundedOutput {
            bytes: self.bytes.into(),
            total_bytes: self.total_bytes,
        }
    }
}

pub(crate) fn native_diagnostic_bytes(value: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(windows)]
    {
        value.to_string_lossy().as_bytes().to_vec()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessFailureStage {
    Spawn,
    CaptureSetup,
    Wait,
    Terminate,
    ReadStdout,
    ReadStderr,
    JoinStdout,
    JoinStderr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessFailure {
    pub stage: ProcessFailureStage,
    pub message: String,
}

/// The terminal reason for a supervised invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessTerminal {
    Success(ExitStatus),
    ToolFailed(ExitStatus),
    Cancelled,
    TimedOut,
    SpawnFailed(ProcessFailure),
    SupervisionFailed(ProcessFailure),
    CleanupFailed(ProcessFailure),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessReport {
    pub terminal: ProcessTerminal,
    pub stdout: BoundedOutput,
    pub stderr_tail: BoundedOutput,
}

/// Runs one command in an operating-system process group/job.
///
/// Standard input is closed. Standard output and standard error are replaced
/// with pipes and drained concurrently. Stdout retains a bounded head suitable
/// for machine-readable output; stderr retains a bounded diagnostic tail.
#[must_use]
pub fn run(
    command: &mut Command,
    cancellation: &Cancellation,
    limits: ProcessLimits,
) -> ProcessReport {
    run_streaming(command, cancellation, limits, Vec::new(), |_| Ok(()))
}

/// Drains stdout while delivering bounded chunks to a machine-protocol consumer.
/// A rejected chunk cancels the process before both readers are joined.
pub(crate) fn run_streaming<F>(
    command: &mut Command,
    cancellation: &Cancellation,
    limits: ProcessLimits,
    redactions: Vec<(Vec<u8>, Vec<u8>)>,
    observer: F,
) -> ProcessReport
where
    F: FnMut(&[u8]) -> Result<(), String> + Send + 'static,
{
    if cancellation.is_cancelled() {
        return report(ProcessTerminal::Cancelled);
    }

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match ContainedChild::spawn(command) {
        Ok(child) => child,
        #[cfg(windows)]
        Err(error) if crate::process::windows::spawn_cleanup_failed(&error) => {
            return report(ProcessTerminal::CleanupFailed(failure(
                ProcessFailureStage::Spawn,
                error,
            )));
        }
        Err(error) => {
            return report(ProcessTerminal::SpawnFailed(failure(
                ProcessFailureStage::Spawn,
                error,
            )));
        }
    };

    let stdout = match child.take_stdout() {
        Some(stdout) => stdout,
        None => {
            return terminate_without_readers(
                &mut child,
                ProcessFailureStage::CaptureSetup,
                "supervised process has no stdout pipe".to_owned(),
            );
        }
    };
    let stderr = match child.take_stderr() {
        Some(stderr) => stderr,
        None => {
            drop(stdout);
            return terminate_without_readers(
                &mut child,
                ProcessFailureStage::CaptureSetup,
                "supervised process has no stderr pipe".to_owned(),
            );
        }
    };

    // Reader failures stop this invocation only; the caller's token may be
    // shared by later work in the same run and must reflect user intent alone.
    let reader_stop = CancellationSource::new();
    let reader_cancelled = reader_stop.token();
    let stdout_stop = reader_stop.clone();
    let stdout_reader = thread::Builder::new()
        .name("crfty-process-stdout".to_owned())
        .spawn(move || read_head(stdout, limits.stdout_head_bytes, observer, stdout_stop));
    let stdout_reader = match stdout_reader {
        Ok(reader) => reader,
        Err(error) => {
            drop(stderr);
            return terminate_without_readers(
                &mut child,
                ProcessFailureStage::CaptureSetup,
                format!("failed to start stdout reader: {error}"),
            );
        }
    };
    let stderr_stop = reader_stop.clone();
    let stderr_reader = thread::Builder::new()
        .name("crfty-process-stderr".to_owned())
        .spawn(move || {
            read_tail_redacted(stderr, limits.stderr_tail_bytes, redactions, stderr_stop)
        });
    let stderr_reader = match stderr_reader {
        Ok(reader) => reader,
        Err(error) => {
            let intended = ProcessTerminal::SupervisionFailed(failure(
                ProcessFailureStage::CaptureSetup,
                format!("failed to start stderr reader: {error}"),
            ));
            let terminal = cleanup_terminal(intended, child.terminate_group_and_wait());
            let stdout = join_reader(stdout_reader, ProcessFailureStage::JoinStdout);
            return ProcessReport {
                terminal: with_reader_failures(terminal, stdout.failure),
                stdout: stdout.output,
                stderr_tail: BoundedOutput::default(),
            };
        }
    };

    let started = Instant::now();
    let mut exit_status = None;
    loop {
        // A reader stop always records its failure, which `finish` reports in
        // place of this placeholder terminal.
        if cancellation.is_cancelled() || reader_cancelled.is_cancelled() {
            return terminate_and_finish(
                &mut child,
                ProcessTerminal::Cancelled,
                stdout_reader,
                stderr_reader,
            );
        }

        if exit_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => exit_status = Some(status),
                Ok(None) => {}
                Err(error) => {
                    let terminal = ProcessTerminal::SupervisionFailed(failure(
                        ProcessFailureStage::Wait,
                        error,
                    ));
                    return terminate_and_finish(
                        &mut child,
                        terminal,
                        stdout_reader,
                        stderr_reader,
                    );
                }
            }
        }

        if let Some(status) = exit_status {
            let terminal = if status.success() {
                ProcessTerminal::Success(status)
            } else {
                ProcessTerminal::ToolFailed(status)
            };
            // The directly spawned leader defines the invocation's terminal
            // status. Any descendants still in its containment unit are
            // cleanup, regardless of whether they retained or replaced the
            // leader's pipe handles. This keeps pipe inheritance from changing
            // success into a timeout and prevents silent descendants from
            // outliving the caller-owned concurrency permit.
            return terminate_and_finish(&mut child, terminal, stdout_reader, stderr_reader);
        }

        if limits
            .timeout
            .is_some_and(|timeout| started.elapsed() >= timeout)
        {
            return terminate_and_finish(
                &mut child,
                ProcessTerminal::TimedOut,
                stdout_reader,
                stderr_reader,
            );
        }
        thread::sleep(STATUS_POLL_INTERVAL);
    }
}

fn terminate_without_readers(
    child: &mut ContainedChild,
    stage: ProcessFailureStage,
    message: String,
) -> ProcessReport {
    let intended = ProcessTerminal::SupervisionFailed(ProcessFailure { stage, message });
    let terminal = cleanup_terminal(intended, child.terminate_group_and_wait());
    report(terminal)
}

fn terminate_and_finish(
    child: &mut ContainedChild,
    intended: ProcessTerminal,
    stdout_reader: thread::JoinHandle<ReaderResult>,
    stderr_reader: thread::JoinHandle<ReaderResult>,
) -> ProcessReport {
    let terminal = cleanup_terminal(intended, child.terminate_group_and_wait());
    finish(terminal, stdout_reader, stderr_reader)
}

fn cleanup_terminal(
    intended: ProcessTerminal,
    cleanup: std::io::Result<ExitStatus>,
) -> ProcessTerminal {
    match cleanup {
        Ok(_) => intended,
        Err(error) => {
            tracing::error!(%error, "failed to settle supervised process");
            let message = match intended {
                ProcessTerminal::SupervisionFailed(primary) => {
                    format!("{}; process cleanup failed: {error}", primary.message)
                }
                ProcessTerminal::ToolFailed(status) => format!("after tool exit {status}: {error}"),
                ProcessTerminal::Cancelled => format!("after cancellation: {error}"),
                ProcessTerminal::TimedOut => format!("after reaching the deadline: {error}"),
                _ => error.to_string(),
            };
            ProcessTerminal::CleanupFailed(failure(ProcessFailureStage::Terminate, message))
        }
    }
}

fn finish(
    terminal: ProcessTerminal,
    stdout_reader: thread::JoinHandle<ReaderResult>,
    stderr_reader: thread::JoinHandle<ReaderResult>,
) -> ProcessReport {
    let stdout = join_reader(stdout_reader, ProcessFailureStage::JoinStdout);
    let stderr = join_reader(stderr_reader, ProcessFailureStage::JoinStderr);
    let terminal = with_reader_failures(terminal, stdout.failure.into_iter().chain(stderr.failure));
    ProcessReport {
        terminal,
        stdout: stdout.output,
        stderr_tail: stderr.output,
    }
}

fn with_reader_failures(
    mut terminal: ProcessTerminal,
    failures: impl IntoIterator<Item = ProcessFailure>,
) -> ProcessTerminal {
    use std::fmt::Write as _;

    for failure in failures {
        match &mut terminal {
            ProcessTerminal::CleanupFailed(primary)
            | ProcessTerminal::SupervisionFailed(primary) => {
                let _written = write!(
                    primary.message,
                    "; {:?}: {}",
                    failure.stage, failure.message
                );
            }
            _ => terminal = ProcessTerminal::SupervisionFailed(failure),
        }
    }
    terminal
}

struct JoinedReader {
    output: BoundedOutput,
    failure: Option<ProcessFailure>,
}

fn join_reader(
    reader: thread::JoinHandle<ReaderResult>,
    panic_stage: ProcessFailureStage,
) -> JoinedReader {
    match reader.join() {
        Ok(result) => JoinedReader {
            output: result.output,
            failure: result.failure,
        },
        Err(_panic) => JoinedReader {
            output: BoundedOutput::default(),
            failure: Some(ProcessFailure {
                stage: panic_stage,
                message: "process output reader panicked".to_owned(),
            }),
        },
    }
}

struct ReaderResult {
    output: BoundedOutput,
    failure: Option<ProcessFailure>,
}

fn read_head(
    mut reader: impl Read,
    limit: usize,
    mut observer: impl FnMut(&[u8]) -> Result<(), String>,
    stop: CancellationSource,
) -> ReaderResult {
    let mut output = Vec::with_capacity(limit.min(READ_BUFFER_BYTES));
    let mut total_bytes = 0_usize;
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    let mut observer_failure = None;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if observer_failure.is_none()
                    && let Some(chunk) = buffer.get(..count)
                {
                    let observed =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer(chunk)));
                    let error = match observed {
                        Ok(Ok(())) => None,
                        Ok(Err(error)) => Some(error),
                        Err(_) => Some("stdout protocol consumer panicked".to_owned()),
                    };
                    if let Some(error) = error {
                        observer_failure = Some(ProcessFailure {
                            stage: ProcessFailureStage::ReadStdout,
                            message: error,
                        });
                        stop.cancel();
                    }
                }
                total_bytes = total_bytes.saturating_add(count);
                let remaining = limit.saturating_sub(output.len());
                let retained = count.min(remaining);
                if let Some(chunk) = buffer.get(..retained) {
                    output.extend_from_slice(chunk);
                }
            }
            Err(error) => {
                stop.cancel();
                return ReaderResult {
                    output: BoundedOutput {
                        bytes: output,
                        total_bytes,
                    },
                    failure: Some(failure(ProcessFailureStage::ReadStdout, error)),
                };
            }
        }
    }
    ReaderResult {
        output: BoundedOutput {
            bytes: output,
            total_bytes,
        },
        failure: observer_failure,
    }
}

#[cfg(test)]
pub(crate) fn redact_all(bytes: &[u8], patterns: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
    redact::Redactor::new(patterns).push(bytes, true)
}

#[cfg(test)]
fn read_tail(reader: impl Read, limit: usize) -> ReaderResult {
    read_tail_redacted(reader, limit, Vec::new(), CancellationSource::new())
}

fn read_tail_redacted(
    mut reader: impl Read,
    limit: usize,
    redactions: Vec<(Vec<u8>, Vec<u8>)>,
    stop: CancellationSource,
) -> ReaderResult {
    let mut redactor = redact::Redactor::new(redactions);
    let mut output = BoundedTail::new(limit);
    let mut buffer = [0_u8; READ_BUFFER_BYTES];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                if let Some(chunk) = buffer.get(..count) {
                    output.extend(&redactor.push(chunk, false));
                }
            }
            Err(error) => {
                stop.cancel();
                return ReaderResult {
                    output: output.finish(),
                    failure: Some(failure(ProcessFailureStage::ReadStderr, error)),
                };
            }
        }
    }
    output.extend(&redactor.push(&[], true));
    ReaderResult {
        output: output.finish(),
        failure: None,
    }
}

fn failure(stage: ProcessFailureStage, error: impl std::fmt::Display) -> ProcessFailure {
    ProcessFailure {
        stage,
        message: error.to_string(),
    }
}

fn report(terminal: ProcessTerminal) -> ProcessReport {
    ProcessReport {
        terminal,
        stdout: BoundedOutput::default(),
        stderr_tail: BoundedOutput::default(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor, Read};

    use super::{ProcessFailureStage, read_head, read_tail};

    #[test]
    fn head_retains_prefix_and_counts_discarded_bytes() {
        let result = read_head(
            Cursor::new(b"abcdefghij"),
            4,
            |_| Ok(()),
            super::CancellationSource::new(),
        );
        assert_eq!(result.output.as_bytes(), b"abcd");
        assert_eq!(result.output.total_bytes(), 10);
        assert!(result.output.was_truncated());
        assert_eq!(result.failure, None);
    }

    #[test]
    fn tail_retains_suffix_and_counts_discarded_bytes() {
        let result = read_tail(Cursor::new(b"abcdefghij"), 4);
        assert_eq!(result.output.as_bytes(), b"ghij");
        assert_eq!(result.output.total_bytes(), 10);
        assert!(result.output.was_truncated());
        assert_eq!(result.failure, None);
    }

    #[test]
    fn zero_limits_still_drain_the_streams() {
        let head = read_head(
            Cursor::new(b"stdout"),
            0,
            |_| Ok(()),
            super::CancellationSource::new(),
        );
        let tail = read_tail(Cursor::new(b"stderr"), 0);
        assert!(head.output.as_bytes().is_empty());
        assert_eq!(head.output.total_bytes(), 6);
        assert!(tail.output.as_bytes().is_empty());
        assert_eq!(tail.output.total_bytes(), 6);
    }

    #[test]
    fn read_failure_preserves_retained_bytes_and_identifies_the_pipe() {
        let cancellation = super::CancellationSource::new();
        let result = read_head(
            FailingReader::default(),
            8,
            |_| Ok(()),
            cancellation.clone(),
        );
        assert!(cancellation.token().is_cancelled());
        assert_eq!(result.output.as_bytes(), b"abc");
        assert_eq!(result.output.total_bytes(), 3);
        assert!(matches!(
            result.failure,
            Some(failure) if failure.stage == ProcessFailureStage::ReadStdout
        ));
    }

    #[test]
    fn stderr_read_failure_requests_supervision_stop() {
        let cancellation = super::CancellationSource::new();
        let result = super::read_tail_redacted(
            FailingReader::default(),
            8,
            Vec::new(),
            cancellation.clone(),
        );
        assert!(cancellation.token().is_cancelled());
        assert!(
            matches!(result.failure, Some(failure) if failure.stage == ProcessFailureStage::ReadStderr)
        );
    }

    #[test]
    fn cleanup_failure_overrides_cancel_and_keeps_both_pipe_failures() {
        let terminal = super::cleanup_terminal(
            super::ProcessTerminal::Cancelled,
            Err(io::Error::other("terminate failed")),
        );
        let terminal = super::with_reader_failures(
            terminal,
            [
                super::failure(ProcessFailureStage::ReadStdout, "stdout failed"),
                super::failure(ProcessFailureStage::ReadStderr, "stderr failed"),
            ],
        );
        assert!(
            matches!(terminal, super::ProcessTerminal::CleanupFailed(failure)
                if failure.stage == ProcessFailureStage::Terminate
                    && failure.message.contains("after cancellation: terminate failed")
                    && failure.message.contains("stdout failed")
                    && failure.message.contains("stderr failed")
            )
        );
    }

    #[derive(Default)]
    struct FailingReader {
        emitted: bool,
    }

    impl Read for FailingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.emitted {
                return Err(io::Error::other("fixture read failure"));
            }
            self.emitted = true;
            buffer
                .get_mut(..3)
                .ok_or_else(|| io::Error::other("fixture buffer is too small"))?
                .copy_from_slice(b"abc");
            Ok(3)
        }
    }
}

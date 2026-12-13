//! Windows Job ownership with the maintained Tokio wrappers and blocking pipes.

use std::{
    future::Future,
    io,
    num::NonZeroU16,
    os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle},
    pin::Pin,
    process::{Child, ChildStderr, ChildStdout, Command, ExitStatus},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ::windows::Win32::System::Threading::{BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW};
use process_wrap::tokio::{ChildWrapper, CommandWrap, CreationFlags, JobObject, KillOnDrop};
use tokio::process::Command as TokioCommand;
use win32job::{ExtendedLimitInfo, Job, utils};

const SETTLEMENT_LIMIT: Duration = Duration::from_secs(10);
const SETTLEMENT_POLL: Duration = Duration::from_millis(10);

pub(super) struct WindowsChild {
    child: Box<dyn ChildWrapper>,
    accounting: Job,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

impl WindowsChild {
    pub(super) fn spawn(command: &mut Command, core_limit: Option<NonZeroU16>) -> io::Result<Self> {
        let affinity = core_limit.map(background_affinity).transpose()?;
        let accounting = accounting_job(affinity)?;
        let placeholder = Command::new(command.get_program());
        let owned_command = TokioCommand::from(std::mem::replace(command, placeholder));
        let mut wrapped = command_wrap(owned_command, core_limit.is_some());
        let mut stdout = None;
        let mut stderr = None;
        let cleanup = CleanupNotes::default();
        // Retain native blocking pipes for the supervisor's reader threads.
        // Tokio's Job wrapper only needs the child's process capability.
        let result = wrapped.spawn_with_child(|command| {
            let mut child = command.as_std_mut().spawn()?;
            stdout = child.stdout.take();
            stderr = child.stderr.take();
            let native = NativeChild::new(child, cleanup.clone());
            let process_handle = native.child.as_raw_handle() as isize;
            // The wrapper resumes the suspended child only after this hook
            // returns. Its termination Job nests inside this accounting Job.
            accounting
                .assign_process(process_handle)
                .map_err(io::Error::other)?;
            if let Some(expected) = affinity {
                verify_affinity(process_handle, expected)?;
            }
            Ok(Box::new(native))
        });
        *command = wrapped.into_command().into_std();
        cleanup.finish(result).map(|child| Self {
            child,
            accounting,
            stdout,
            stderr,
        })
    }

    pub(super) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.stdout.take()
    }

    pub(super) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.stderr.take()
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.inner_mut().try_wait()
    }

    pub(super) fn start_kill(&mut self) -> io::Result<()> {
        self.child.start_kill()
    }

    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        // process-wrap accepts any completion packet, including creation
        // notifications. Only zero active processes proves the tree exited.
        let started = Instant::now();
        loop {
            if let Some(status) = self.try_wait()?
                && self
                    .accounting
                    .query_basic_and_io_accounting_info()
                    .map_err(io::Error::other)?
                    .active_processes
                    == 0
            {
                return Ok(status);
            }
            if started.elapsed() >= SETTLEMENT_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Windows Job tree did not settle after termination",
                ));
            }
            std::thread::sleep(SETTLEMENT_POLL);
        }
    }
}

fn accounting_job(affinity: Option<usize>) -> io::Result<Job> {
    let mut limits = ExtendedLimitInfo::new();
    limits.limit_kill_on_job_close();
    if let Some(affinity) = affinity {
        limits.limit_affinity(affinity);
    }
    Job::create_with_limit_info(&limits)
        .map_err(|error| io::Error::other(format!("configure Windows accounting Job: {error}")))
}

fn background_affinity(core_limit: NonZeroU16) -> io::Result<usize> {
    // Concurrent trees share a CPU subset so their combined execution stays
    // within the cap even though each operation owns a cancellation Job.
    let (available, _) = utils::get_process_affinity_mask(utils::get_current_process())
        .map_err(|error| io::Error::other(format!("read active processor group: {error}")))?;
    if available == 0 {
        return Err(io::Error::other(
            "process has no single processor-group affinity mask",
        ));
    }
    Ok(limit_affinity(available, core_limit))
}

fn limit_affinity(available: usize, core_limit: NonZeroU16) -> usize {
    (0..usize::BITS)
        .map(|cpu| 1 << cpu)
        .filter(|cpu_bit| available & cpu_bit != 0)
        .take(usize::from(core_limit.get()))
        .fold(0, |mask, cpu_bit| mask | cpu_bit)
}

fn verify_affinity(process_handle: isize, expected: usize) -> io::Result<()> {
    let (actual, _) = utils::get_process_affinity_mask(process_handle)
        .map_err(|error| io::Error::other(format!("read suspended child CPU affinity: {error}")))?;
    if actual == 0 || actual & !expected != 0 {
        return Err(io::Error::other(
            "Windows Job did not restrict the suspended child to the selected CPUs",
        ));
    }
    Ok(())
}

fn command_wrap(command: TokioCommand, background: bool) -> CommandWrap {
    // Ordinary CreateProcess descendants inherit the below-normal class.
    let flags = if background {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    } else {
        CREATE_NO_WINDOW
    };
    let mut wrapped = CommandWrap::from(command);
    wrapped
        .wrap(KillOnDrop)
        .wrap(CreationFlags(flags))
        .wrap(JobObject);
    wrapped
}

/// Native child ownership exists before Job setup can fail. The pipes stay with
/// the synchronous supervisor, and no asynchronous pipe methods are exposed.
#[derive(Debug)]
struct NativeChild {
    child: Child,
    cleanup: CleanupNotes,
    stdin: Option<tokio::process::ChildStdin>,
    stdout: Option<tokio::process::ChildStdout>,
    stderr: Option<tokio::process::ChildStderr>,
    #[cfg(test)]
    job_handle: Option<std::os::windows::io::OwnedHandle>,
}

impl NativeChild {
    fn new(child: Child, cleanup: CleanupNotes) -> Self {
        Self {
            child,
            cleanup,
            stdin: None,
            stdout: None,
            stderr: None,
            #[cfg(test)]
            job_handle: None,
        }
    }
}

impl ChildWrapper for NativeChild {
    fn inner(&self) -> &dyn ChildWrapper {
        self
    }

    fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
        self
    }

    fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
        self
    }

    fn process_handle(&self) -> Option<BorrowedHandle<'_>> {
        #[cfg(test)]
        if let Some(handle) = &self.job_handle {
            return Some(handle.as_handle());
        }
        Some(self.child.as_handle())
    }

    fn id(&self) -> Option<u32> {
        Some(self.child.id())
    }

    fn stdin(&mut self) -> &mut Option<tokio::process::ChildStdin> {
        &mut self.stdin
    }

    fn stdout(&mut self) -> &mut Option<tokio::process::ChildStdout> {
        &mut self.stdout
    }

    fn stderr(&mut self) -> &mut Option<tokio::process::ChildStderr> {
        &mut self.stderr
    }

    fn start_kill(&mut self) -> io::Result<()> {
        let result = self.child.kill();
        if let Err(error) = &result {
            self.cleanup.record("terminate child", error);
        }
        result
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn wait(&mut self) -> Pin<Box<dyn Future<Output = io::Result<ExitStatus>> + Send + '_>> {
        // This adapter is driven only by the synchronous containment boundary.
        Box::pin(async { self.child.wait() })
    }
}

impl Drop for NativeChild {
    fn drop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => self.cleanup.record("observe child", &error),
        }
        if let Err(error) = self.child.kill() {
            self.cleanup.record("terminate child", &error);
            // A failed request does not justify an unbounded wait for a child
            // that might still be suspended or unable to exit.
            if let Err(error) = self.child.try_wait() {
                self.cleanup
                    .record("observe child after termination failure", &error);
            }
            return;
        }
        if let Err(error) = self.child.wait() {
            self.cleanup.record("reap child", &error);
        }
    }
}

#[derive(Clone, Debug)]
struct CleanupNotes(Arc<Mutex<Option<Vec<String>>>>);

impl Default for CleanupNotes {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Some(Vec::new()))))
    }
}

impl CleanupNotes {
    fn record(&self, step: &str, error: &io::Error) {
        tracing::error!("Windows child cleanup failed at {step}: {error}");
        let mut notes = self.0.lock().unwrap_or_else(|error| {
            tracing::error!("Windows spawn cleanup notes were poisoned: {error}");
            error.into_inner()
        });
        if let Some(notes) = notes.as_mut() {
            notes.push(format!("{step}: {error}"));
        }
    }

    fn finish<T>(&self, result: io::Result<T>) -> io::Result<T> {
        let mut notes = self.0.lock().unwrap_or_else(|error| {
            tracing::error!("Windows spawn cleanup notes were poisoned: {error}");
            error.into_inner()
        });
        let notes = notes.take().unwrap_or_default();
        result.map_err(|primary| {
            if notes.is_empty() {
                primary
            } else {
                io::Error::new(primary.kind(), SpawnFailure { primary, notes })
            }
        })
    }
}

pub(crate) fn spawn_cleanup_failed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<SpawnFailure>())
}

#[derive(Debug)]
struct SpawnFailure {
    primary: io::Error,
    notes: Vec<String>,
}

impl std::fmt::Display for SpawnFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}; cleanup: {}",
            self.primary,
            self.notes.join("; ")
        )
    }
}

impl std::error::Error for SpawnFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.primary)
    }
}

#[cfg(test)]
mod tests;

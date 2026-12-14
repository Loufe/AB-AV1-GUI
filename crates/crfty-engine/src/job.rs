//! Sticky cancellation, latest progress and terminal reports for supervised work.

use std::{
    fmt, io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// How often a follower samples progress and forwards upstream cancellation.
/// A terminal report ends the wait as soon as it is published.
const FOLLOW_POLL: Duration = Duration::from_millis(20);

/// Authority to request cancellation for one job or a synchronous work scope.
#[derive(Clone, Debug, Default)]
pub struct CancellationSource(Arc<AtomicBool>);

impl CancellationSource {
    pub fn new() -> Self {
        Self::default()
    }

    /// The owner may also latch this flag directly from a signal handler.
    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    pub fn token(&self) -> Cancellation {
        Cancellation(Arc::clone(&self.0))
    }
}

/// Observation of a cancellation request. A request persists for this token's lifetime.
#[derive(Clone, Debug)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobReport<T, P> {
    pub terminal: T,
    pub final_telemetry: Option<P>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitError {
    Disconnected,
    WorkerPanicked,
}

impl fmt::Display for WaitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => formatter.write_str("job worker dropped the result channel"),
            Self::WorkerPanicked => formatter.write_str("job worker panicked"),
        }
    }
}

impl std::error::Error for WaitError {}

#[derive(Clone)]
pub(crate) struct Progress<P>(Arc<Mutex<Option<P>>>);

impl<P: Clone> Progress<P> {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(None)))
    }

    pub(crate) fn publish(&self, value: P) {
        *crate::sync::lock(&self.0) = Some(value);
    }

    fn latest(&self) -> Option<P> {
        crate::sync::lock(&self.0).clone()
    }
}

pub(crate) type JobTask = Box<dyn FnOnce() + Send>;

#[must_use]
pub struct JobHandle<T, P> {
    cancellation: CancellationSource,
    result: Receiver<JobReport<T, P>>,
    telemetry: Progress<P>,
    worker: Option<JoinHandle<()>>,
    completed: bool,
}

impl<T: Send + 'static, P: Clone + Send + 'static> JobHandle<T, P> {
    /// The operation owns its cleanup and returns its terminal outcome to the sole publisher.
    pub(crate) fn prepare(
        cancellation: CancellationSource,
        operation: impl FnOnce(Cancellation, Progress<P>) -> T + Send + 'static,
    ) -> (Self, JobTask) {
        let (result_tx, result) = mpsc::sync_channel(1);
        let progress = Progress::new();
        let telemetry = progress.clone();
        let observation = cancellation.token();
        let task = Box::new(move || {
            let terminal = operation(observation, progress.clone());
            let final_telemetry = progress.latest();
            // A dropped controller may no longer receive the report.
            let _result = result_tx.send(JobReport {
                terminal,
                final_telemetry,
            });
        });
        (
            Self {
                cancellation,
                result,
                telemetry,
                worker: None,
                completed: false,
            },
            task,
        )
    }

    pub(crate) fn spawn(
        name: &str,
        operation: impl FnOnce(Cancellation, Progress<P>) -> T + Send + 'static,
    ) -> io::Result<Self> {
        let (mut handle, task) = Self::prepare(CancellationSource::new(), operation);
        handle.worker = Some(thread::Builder::new().name(name.to_owned()).spawn(task)?);
        Ok(handle)
    }

    pub fn latest_telemetry(&self) -> Option<P> {
        self.telemetry.latest()
    }

    pub fn cancellation_source(&self) -> CancellationSource {
        self.cancellation.clone()
    }

    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn wait(mut self) -> Result<JobReport<T, P>, WaitError> {
        let report = self.result.recv().map_err(|_| WaitError::Disconnected);
        self.finish(report)
    }

    /// Waits up to `timeout` for the terminal report. A timeout retains the job
    /// and its cancel-on-drop behavior. A terminal result joins a dedicated worker.
    pub fn recv_report(&mut self, timeout: Duration) -> Result<Option<JobReport<T, P>>, WaitError> {
        match self.result.recv_timeout(timeout) {
            Ok(report) => self.finish(Ok(report)).map(Some),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.finish(Err(WaitError::Disconnected)).map(Some)
            }
        }
    }

    fn finish(
        &mut self,
        report: Result<JobReport<T, P>, WaitError>,
    ) -> Result<JobReport<T, P>, WaitError> {
        self.completed |= report.is_ok();
        self.join_worker()?;
        report
    }
}

impl<T: Send + 'static, P: Clone + PartialEq + Send + 'static> JobHandle<T, P> {
    /// Waits for the terminal report, sampling progress every [`FOLLOW_POLL`].
    /// Each distinct progress snapshot seen while it runs reaches `observe`
    /// once; the report's final snapshot is left to the caller. A request
    /// latched on `upstream` cancels the job at the next sample.
    pub fn follow(
        mut self,
        upstream: Option<&Cancellation>,
        mut observe: impl FnMut(&P),
    ) -> Result<JobReport<T, P>, WaitError> {
        let mut observed = None;
        loop {
            if upstream.is_some_and(Cancellation::is_cancelled) {
                self.cancel();
            }
            if let Some(report) = self.recv_report(FOLLOW_POLL)? {
                return Ok(report);
            }
            let Some(update) = self.latest_telemetry() else {
                continue;
            };
            if observed.as_ref() != Some(&update) {
                observe(&update);
                observed = Some(update);
            }
        }
    }
}

impl<T, P> JobHandle<T, P> {
    fn join_worker(&mut self) -> Result<(), WaitError> {
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| WaitError::WorkerPanicked)?;
        }
        Ok(())
    }
}

impl<T, P> Drop for JobHandle<T, P> {
    fn drop(&mut self) {
        if !self.completed {
            self.cancellation.cancel();
        }
        if let Err(error) = self.join_worker() {
            tracing::error!(%error, "failed to settle dropped job");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEADLINE: Duration = Duration::from_secs(3);

    #[test]
    fn cloned_requests_are_idempotent_and_local_to_one_job() -> Result<(), WaitError> {
        let source = CancellationSource::new();
        source.clone().cancel();
        source.cancel();
        let (mut handle, task) = JobHandle::prepare(source, |cancellation, _: Progress<()>| {
            cancellation.is_cancelled()
        });
        task();
        assert_eq!(
            handle.recv_report(DEADLINE)?.map(|report| report.terminal),
            Some(true)
        );
        assert!(!CancellationSource::new().is_cancelled());
        Ok(())
    }

    #[test]
    fn source_and_tokens_observe_one_latched_request() {
        let source = CancellationSource::new();
        let token = source.token();
        assert!(!source.is_cancelled());
        source.clone().cancel();
        assert!(source.is_cancelled());
        assert!(token.is_cancelled());
        assert!(source.token().is_cancelled());
    }

    #[test]
    fn timeout_keeps_job_and_drop_cancels_and_joins() -> Result<(), Box<dyn std::error::Error>> {
        let (finished, settled) = mpsc::sync_channel(1);
        let mut handle =
            JobHandle::spawn("timeout-fixture", move |cancellation, _: Progress<()>| {
                let deadline = std::time::Instant::now() + DEADLINE;
                while !cancellation.is_cancelled() && std::time::Instant::now() < deadline {
                    thread::park_timeout(Duration::from_millis(1));
                }
                finished.send(cancellation.is_cancelled())
            })?;
        assert!(handle.recv_report(Duration::ZERO)?.is_none());
        assert!(!handle.cancellation_source().is_cancelled());
        drop(handle);
        // The message is already available because Drop joined the worker.
        assert!(settled.try_recv()?);
        Ok(())
    }

    #[test]
    fn finished_job_owns_final_telemetry_and_does_not_cancel_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut handle = JobHandle::spawn("completion-fixture", |_, telemetry| {
            telemetry.publish(1);
            telemetry.publish(2);
            "complete"
        })?;
        let observation = handle.cancellation_source().token();
        assert_eq!(
            handle.recv_report(DEADLINE)?,
            Some(JobReport {
                terminal: "complete",
                final_telemetry: Some(2),
            })
        );
        assert_eq!(
            handle.recv_report(Duration::ZERO),
            Err(WaitError::Disconnected)
        );
        drop(handle);
        assert!(!observation.is_cancelled());
        Ok(())
    }

    #[test]
    fn cancellation_remains_visible_while_progress_is_continuous()
    -> Result<(), Box<dyn std::error::Error>> {
        let (started, ready) = mpsc::sync_channel(1);
        let mut handle = JobHandle::spawn("progress-fixture", move |cancellation, telemetry| {
            let mut ticks = 1_u64;
            telemetry.publish(ticks);
            started.send(())?;
            let deadline = std::time::Instant::now() + DEADLINE;
            while !cancellation.is_cancelled() && std::time::Instant::now() < deadline {
                ticks += 1;
                telemetry.publish(ticks);
            }
            Ok::<_, mpsc::SendError<()>>((cancellation.is_cancelled(), ticks))
        })?;
        ready.recv_timeout(DEADLINE)?;
        handle.cancel();
        let report = handle
            .recv_report(DEADLINE)?
            .ok_or("missing progress fixture report")?;
        let (cancelled, ticks) = report.terminal?;
        assert!(cancelled);
        assert_eq!(report.final_telemetry, Some(ticks));
        Ok(())
    }

    #[test]
    fn following_observes_each_distinct_snapshot_and_forwards_upstream_cancellation()
    -> Result<(), Box<dyn std::error::Error>> {
        let (step, steps) = mpsc::sync_channel::<u64>(0);
        let (seen, observed) = mpsc::channel();
        let handle = JobHandle::spawn("follow-fixture", move |cancellation, telemetry| {
            while let Ok(value) = steps.recv() {
                telemetry.publish(value);
            }
            let deadline = std::time::Instant::now() + DEADLINE;
            while !cancellation.is_cancelled() && std::time::Instant::now() < deadline {
                thread::park_timeout(Duration::from_millis(1));
            }
            cancellation.is_cancelled()
        })?;
        let upstream = CancellationSource::new();
        let driver = thread::spawn({
            let upstream = upstream.clone();
            move || -> Result<Vec<u64>, Box<dyn std::error::Error + Send + Sync>> {
                let mut seen = Vec::new();
                step.send(1)?;
                seen.push(observed.recv_timeout(DEADLINE)?);
                step.send(1)?;
                step.send(2)?;
                seen.push(observed.recv_timeout(DEADLINE)?);
                drop(step);
                upstream.cancel();
                Ok(seen)
            }
        });
        let report = handle.follow(Some(&upstream.token()), |value| {
            let _sent = seen.send(*value);
        })?;
        let seen = driver
            .join()
            .map_err(|_| "driver panicked")?
            .map_err(|error| error.to_string())?;
        assert!(report.terminal);
        assert_eq!(report.final_telemetry, Some(2));
        assert_eq!(seen, [1, 2]);
        Ok(())
    }

    #[test]
    fn disconnection_and_worker_panic_are_failures() -> Result<(), Box<dyn std::error::Error>> {
        let (mut queued, task) =
            JobHandle::prepare(CancellationSource::new(), |_, _: Progress<()>| ());
        drop(task);
        assert_eq!(queued.recv_report(DEADLINE), Err(WaitError::Disconnected));

        let mut spawned = JobHandle::spawn("panic-fixture", |_, telemetry| -> () {
            telemetry.publish(1);
            panic!("injected worker panic");
        })?;
        spawned.cancel();
        assert_eq!(
            spawned.recv_report(DEADLINE),
            Err(WaitError::WorkerPanicked)
        );
        assert!(spawned.worker.is_none());
        Ok(())
    }
}

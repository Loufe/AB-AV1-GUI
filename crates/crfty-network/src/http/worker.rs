//! One worker owns one scratch root and never opens the coordinator database.
//! The control thread remains independent of file I/O and process settlement.

use std::{
    io,
    path::Path,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crfty_core::{AnalysisProfile, ExecutionSlotId, ToolAvailability};
use crfty_engine::{
    ab_av1::{AbAv1Runtime, Scratch, attempt::RunWorkspace},
    job::{Cancellation, CancellationSource},
    tools::{
        MediaTools,
        discovery::{DiscoveryEnvironment, discover},
    },
    worker::{
        Capabilities, Operation, Outcome, Report, Request, Response, Session, Settlement, Shutdown,
        Step, executor,
    },
};

use super::{Client, Profile, RequestError, media};

mod lifecycle;
pub use lifecycle::{
    WorkerFailure, WorkerLifecycle, WorkerPhase, WorkerProgress, WorkerShutdown, WorkerSnapshot,
};

/// How often an idle, closing, waiting or settling worker asks the
/// coordinator again.
const COORDINATOR_POLL: Duration = Duration::from_millis(500);
const HEARTBEAT: Duration = Duration::from_secs(2);
const LOST: &str = "Worker authorization lost. Check the server and tunnel.";
const STORAGE: &str = "Check the worker scratch directory, available space and ownership.";
const SETTLEMENT_UNKNOWN: &str = "Output settlement unknown. Worker candidate retained.";

pub(crate) fn run_worker(
    profile: Profile,
    parent: &Path,
    lifecycle: WorkerLifecycle,
) -> Result<(), String> {
    let result = start(profile, parent, &lifecycle);
    lifecycle.finished(&result);
    result
}

fn start(profile: Profile, parent: &Path, lifecycle: &WorkerLifecycle) -> Result<(), String> {
    if lifecycle.shutdown() != WorkerShutdown::Running {
        return Ok(());
    }
    lifecycle.phase(WorkerPhase::OpeningScratch);
    let scratch = Scratch::open(parent).map_err(|error| {
        tracing::warn!(kind = ?error.kind(), "Could not open worker scratch workspace");
        if error.kind() == io::ErrorKind::WouldBlock {
            "Another CRFty worker owns this scratch workspace. Stop it or select a different scratch directory."
        } else {
            STORAGE
        }
    })?;
    if lifecycle.shutdown() != WorkerShutdown::Running {
        return Ok(());
    }
    lifecycle.phase(WorkerPhase::VerifyingTools);
    let ToolAvailability::Located { tools, .. } =
        discover(&DiscoveryEnvironment::from_process(), &Default::default())
    else {
        return Err("The worker needs ab-av1, FFmpeg and ffprobe.".into());
    };
    let tools = MediaTools::from(&tools);
    let capabilities = executor::capabilities(&tools, &lifecycle.stop.token());
    if lifecycle.shutdown() != WorkerShutdown::Running {
        return Ok(());
    }
    let capabilities = capabilities?;
    lifecycle.phase(WorkerPhase::Registering);
    let client = Client::new(profile)?;
    let runtime = AbAv1Runtime::start().map_err(|_| "Cannot start media executor.")?;
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|_| "Cannot create a worker identity.")?;
    let request = Request::Register {
        nonce,
        capabilities: capabilities.clone(),
    };
    let Response::Registered {
        session,
        slot,
        lease_seconds,
    } = exchange(&client, &request)?
    else {
        return Err("Worker registration rejected.".into());
    };
    let lease = Duration::from_secs(lease_seconds);
    if lease <= super::CLIENT_DEADLINE + HEARTBEAT {
        return Err("Worker lease too short.".into());
    }
    let worker = Worker {
        client,
        tools,
        capabilities,
        scratch,
        session,
        slot,
        lease,
        lifecycle: lifecycle.clone(),
        runtime,
    };
    tracing::info!("Worker registered");
    let result = worker.listen();
    let shutdown = worker.runtime.shutdown().map_err(|error| {
        tracing::warn!(%error, "Worker media executor did not shut down cleanly");
        "Worker shutdown failed.".to_owned()
    });
    result.and(shutdown)
}

// Registration, reads and identical reports are idempotent. A retry never
// repeats a process or an upload.
fn exchange(client: &Client, request: &Request) -> Result<Response, String> {
    let send = || client.json("/worker/v1", request);
    match send() {
        Err(RequestError::Unavailable) => send(),
        result => result,
    }
    .map_err(|e| e.to_string())
}

struct Worker {
    client: Client,
    tools: MediaTools,
    capabilities: Capabilities,
    scratch: Scratch,
    session: Session,
    slot: ExecutionSlotId,
    lease: Duration,
    lifecycle: WorkerLifecycle,
    runtime: AbAv1Runtime,
}

struct Assignment {
    step: Step,
    operation: Operation,
    profile: AnalysisProfile,
}

impl Worker {
    fn listen(&self) -> Result<(), String> {
        let mut previous: Option<Step> = None;
        let mut workspace = None;
        let mut current = None;
        let mut ready = true;
        let mut shutdown = None;
        let session = self.session;
        self.lifecycle.idle();
        loop {
            if self.sync_shutdown(&mut shutdown)? {
                break;
            }
            if ready && shutdown.is_none() {
                let after = previous.map(|step| step.run);
                if exchange(&self.client, &Request::Ready { session, after })? != Response::Accepted
                {
                    return Err(LOST.into());
                }
                ready = false;
            }
            let response = exchange(&self.client, &Request::Poll { session })?;
            let (step, mut outcome, started) = match response {
                Response::Idle => {
                    if current.take().is_some() {
                        close(&mut workspace)?;
                        self.lifecycle.idle();
                        ready = true;
                        continue;
                    }
                    thread::sleep(COORDINATOR_POLL);
                    continue;
                }
                Response::Closed => break,
                Response::Closing => {
                    self.lifecycle.phase(WorkerPhase::Settling);
                    thread::sleep(COORDINATOR_POLL);
                    continue;
                }
                Response::Waiting { previous: last } if previous == Some(last) => {
                    self.lifecycle.phase(WorkerPhase::Waiting);
                    thread::sleep(COORDINATOR_POLL);
                    continue;
                }
                Response::Cancel { step }
                    if step.slot == self.slot && next_step(current, previous, step) =>
                {
                    current = Some(step.run);
                    self.lifecycle.assigned(step.run);
                    self.lifecycle.phase(WorkerPhase::Settling);
                    (step, Outcome::Cancelled, Instant::now())
                }
                Response::Attempt {
                    step,
                    operation,
                    profile,
                } if step.slot == self.slot && self.capabilities.supports(&profile) => {
                    if !next_step(current, previous, step) {
                        return Err("Unexpected worker step.".into());
                    }
                    if self.lifecycle.shutdown() == WorkerShutdown::Stop {
                        continue;
                    }
                    current = Some(step.run);
                    self.lifecycle.assigned(step.run);
                    let started = Instant::now();
                    let assignment = Assignment {
                        step,
                        operation,
                        profile,
                    };
                    let outcome = self.run(&assignment, &mut workspace, &mut shutdown)?;
                    (step, outcome, started)
                }
                _ => return Err(LOST.into()),
            };
            if matches!(outcome, Outcome::Encoded { .. }) {
                // The upload itself delivers the encode result. Never replay it
                // or release scratch based on a transport receipt alone.
                let settlement = self.await_settlement(step, &mut shutdown)?;
                self.lifecycle.settled(settlement);
                if settlement == Settlement::Accepted {
                    previous = Some(step);
                    close(&mut workspace)?;
                    continue;
                }
                outcome = Outcome::Cancelled;
            }
            let mut report = Report {
                step,
                outcome,
                elapsed_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            };
            if self.sync_shutdown(&mut shutdown)? {
                return Err(LOST.into());
            }
            let response = exchange(&self.client, &Request::Report { session, report })?;
            if response != Response::Accepted {
                // Stop can race a completed search. Only acknowledge cancellation
                // after its process has settled and the coordinator requests it.
                if exchange(&self.client, &Request::Poll { session })?
                    != (Response::Cancel { step })
                {
                    return Err(LOST.into());
                }
                report.outcome = Outcome::Cancelled;
                if exchange(&self.client, &Request::Report { session, report })?
                    != Response::Accepted
                {
                    return Err(LOST.into());
                }
            }
            previous = Some(step);
            if report.outcome == Outcome::Cancelled {
                close(&mut workspace)?;
            }
        }
        close(&mut workspace)
    }

    fn sync_shutdown(&self, sent: &mut Option<Shutdown>) -> Result<bool, String> {
        let action = match self.lifecycle.shutdown() {
            WorkerShutdown::Running => return Ok(false),
            WorkerShutdown::Drain => Shutdown::Drain,
            WorkerShutdown::Stop => Shutdown::Stop,
        };
        if *sent == Some(action) {
            return Ok(false);
        }
        match exchange(
            &self.client,
            &Request::Shutdown {
                session: self.session,
                action,
            },
        )? {
            Response::Accepted => {
                *sent = Some(action);
                Ok(false)
            }
            Response::Closed => Ok(true),
            _ => Err(LOST.into()),
        }
    }

    fn await_settlement(
        &self,
        step: Step,
        shutdown: &mut Option<Shutdown>,
    ) -> Result<Settlement, String> {
        self.lifecycle.phase(WorkerPhase::Settling);
        let request = Request::Settlement {
            session: self.session,
            step,
        };
        let unknown = |error: String| {
            tracing::warn!(%error, "Worker candidate settlement could not be confirmed");
            SETTLEMENT_UNKNOWN
        };
        loop {
            if self.sync_shutdown(shutdown).map_err(unknown)? {
                break;
            }
            match exchange(&self.client, &request).map_err(unknown)? {
                Response::Settlement(status @ (Settlement::Accepted | Settlement::Rejected)) => {
                    return Ok(status);
                }
                Response::Settlement(Settlement::Pending) => thread::sleep(COORDINATOR_POLL),
                _ => break,
            }
        }
        Err(SETTLEMENT_UNKNOWN.into())
    }

    fn run(
        &self,
        assignment: &Assignment,
        workspace: &mut Option<RunWorkspace>,
        shutdown: &mut Option<Shutdown>,
    ) -> Result<Outcome, String> {
        let cancel = CancellationSource::new();
        thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            let token = cancel.token();
            let task = scope.spawn(move || {
                let result = self.perform(assignment, workspace, &token);
                drop(done);
                result
            });
            let mut last = Instant::now();
            let mut control_failure = None;
            while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(super::STOP_POLL) {
                if let Err(error) = self
                    .sync_shutdown(shutdown)
                    .and_then(|closed| if closed { Err(LOST.into()) } else { Ok(()) })
                {
                    control_failure = Some(error);
                    cancel.cancel();
                    break;
                }
                if *shutdown == Some(Shutdown::Stop) {
                    cancel.cancel();
                    break;
                }
                if last.elapsed() >= HEARTBEAT {
                    let sent = Instant::now();
                    let reply = self.client.json(
                        "/worker/v1",
                        &Request::Renew {
                            session: self.session,
                        },
                    );
                    if last.elapsed() >= self.lease || !matches!(reply, Ok(Response::Accepted)) {
                        cancel.cancel();
                        break;
                    }
                    last = sent;
                }
            }
            let result = task.join().map_err(|_| "Worker task panicked.")??;
            if let Some(error) = control_failure {
                return Err(error);
            }
            Ok(
                if cancel.is_cancelled() && !matches!(result, Outcome::Encoded { .. }) {
                    Outcome::Cancelled
                } else {
                    result
                },
            )
        })
    }

    fn authorized(&self, assignment: &Assignment, cancel: &Cancellation) -> Result<bool, String> {
        if cancel.is_cancelled() || self.lifecycle.stop.is_cancelled() {
            return Ok(false);
        }
        let sent = Instant::now();
        let reply = exchange(
            &self.client,
            &Request::Poll {
                session: self.session,
            },
        )?;
        match reply {
            Response::Attempt {
                step,
                operation,
                profile,
            } if step == assignment.step
                && operation == assignment.operation
                && profile == assignment.profile
                && sent.elapsed() < self.lease =>
            {
                Ok(!cancel.is_cancelled() && !self.lifecycle.stop.is_cancelled())
            }
            Response::Cancel { step } if step == assignment.step => Ok(false),
            _ => Err(LOST.into()),
        }
    }

    fn perform(
        &self,
        assignment: &Assignment,
        workspace: &mut Option<RunWorkspace>,
        cancel: &Cancellation,
    ) -> Result<Outcome, String> {
        let step = assignment.step;
        if cancel.is_cancelled() || self.lifecycle.stop.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        if workspace.is_none() {
            let transfer = self.lifecycle.transfer(WorkerPhase::Downloading);
            match media::download(
                &self.client.profile,
                self.session,
                step,
                &self.scratch,
                cancel,
                &transfer,
            ) {
                Ok(input) => *workspace = Some(input),
                Err(error) => {
                    tracing::warn!(%error, "Input transfer failed");
                    if !cancel.is_cancelled() && !self.lifecycle.stop.is_cancelled() {
                        self.lifecycle.failure(&error);
                    }
                    return Ok(Outcome::Failed);
                }
            }
        }
        let input = workspace.as_mut().ok_or(STORAGE)?;
        if !self.authorized(assignment, cancel)? {
            return Ok(Outcome::Cancelled);
        }
        self.lifecycle.phase(match assignment.operation {
            Operation::Search { .. } => WorkerPhase::Searching,
            Operation::Encode { .. } => WorkerPhase::Encoding,
        });
        let outcome = executor::execute(
            &self.runtime,
            &self.tools,
            input,
            assignment.operation,
            &assignment.profile,
            cancel,
            |progress| self.lifecycle.media(progress),
        )?;
        if matches!(outcome, Outcome::Failed | Outcome::InvalidMeasurement) {
            self.lifecycle
                .failure("Worker media attempt failed. Check the tools and retry.");
        }
        if let Outcome::Encoded { bytes } = outcome {
            if !self.authorized(assignment, cancel)? {
                return Ok(Outcome::Cancelled);
            }
            input.retain_candidate().map_err(|_| STORAGE)?;
            let transfer = self.lifecycle.transfer(WorkerPhase::Uploading);
            if let Err(error) = media::upload(
                &self.client.profile,
                self.session,
                step,
                input,
                bytes,
                cancel,
                &transfer,
            ) {
                tracing::warn!(%error, "Checking candidate settlement after upload failure");
                if !cancel.is_cancelled() && !self.lifecycle.stop.is_cancelled() {
                    self.lifecycle.unconfirmed_upload(error);
                }
            }
        }
        Ok(outcome)
    }
}

fn next_step(current: Option<crfty_core::RunId>, previous: Option<Step>, step: Step) -> bool {
    if current.is_some_and(|run| run != step.run) {
        return false;
    }
    match previous {
        Some(last) if last.run == step.run => {
            last.claim == step.claim && last.number.checked_add(1) == Some(step.number)
        }
        Some(last) => step.run.0 > last.run.0 && step.number == 1,
        None => step.number == 1,
    }
}

fn close(workspace: &mut Option<RunWorkspace>) -> Result<(), String> {
    if let Some(input) = workspace.take() {
        input.close().map_err(|_| STORAGE)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crfty_core::{ClaimId, RunId};

    #[test]
    fn a_preexisting_shutdown_takes_no_scratch_lock() -> Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let scratch = parent.path().join("scratch");
        let profile = Profile::new(1, "a".repeat(64))?;
        let lifecycle = WorkerLifecycle::default();
        lifecycle.stop();
        lifecycle.drain();
        run_worker(profile, &scratch, lifecycle.clone())?;
        assert!(!scratch.exists());
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.phase, WorkerPhase::Stopped);
        assert_eq!(snapshot.shutdown, WorkerShutdown::Stop);
        Ok(())
    }

    #[test]
    fn another_worker_cannot_take_the_scratch_lock() -> Result<(), Box<dyn std::error::Error>> {
        let parent = tempfile::tempdir()?;
        let _scratch = Scratch::open(parent.path())?;
        let profile = Profile::new(1, "a".repeat(64))?;
        let lifecycle = WorkerLifecycle::default();
        let Err(error) = run_worker(profile, parent.path(), lifecycle.clone()) else {
            return Err("worker started with someone else's scratch workspace".into());
        };
        assert!(error.contains("Another CRFty worker owns"));
        let snapshot = lifecycle.snapshot();
        assert_eq!(snapshot.phase, WorkerPhase::Failed);
        let failure = snapshot.failure.ok_or("missing scratch failure")?;
        assert_eq!(failure.phase, WorkerPhase::OpeningScratch);
        assert_eq!(failure.message, error);
        assert!(!error.contains(parent.path().to_string_lossy().as_ref()));
        Ok(())
    }

    #[test]
    fn retries_cannot_execute_a_step_twice_or_switch_inputs() {
        let step = Step {
            slot: ExecutionSlotId::FIRST_REMOTE,
            claim: ClaimId(7),
            run: RunId(8),
            number: 1,
        };
        let next = Step { number: 2, ..step };
        assert!(next_step(None, None, step));
        assert!(next_step(Some(step.run), Some(step), next));
        assert!(next_step(
            None,
            Some(next),
            Step {
                claim: ClaimId(9),
                run: RunId(10),
                ..step
            }
        ));
        assert!(!next_step(None, None, next));
        assert!(!next_step(
            Some(step.run),
            Some(next),
            Step {
                run: RunId(9),
                ..step
            }
        ));
        for stale in [
            step,
            Step {
                claim: ClaimId(6),
                ..next
            },
            Step {
                run: RunId(7),
                ..step
            },
            Step { number: 3, ..step },
        ] {
            assert!(!next_step(Some(step.run), Some(step), stale));
        }
    }
}

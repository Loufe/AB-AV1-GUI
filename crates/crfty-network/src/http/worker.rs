//! One worker owns one scratch root and never opens the coordinator database.
//! The control thread remains independent of file I/O and process settlement.

use std::{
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
        Capabilities, Operation, Outcome, Report, Request, Response, Session, Settlement, Step,
        executor,
    },
};

use super::{Client, Profile, RequestError, media};

const POLL: Duration = Duration::from_millis(500);
const HEARTBEAT: Duration = Duration::from_secs(2);
const LOST: &str = "Worker authorization lost. Check the server and tunnel.";
const STORAGE: &str = "Check the worker scratch directory, available space and ownership.";

pub fn run_worker(profile: Profile, parent: &Path, stop: Cancellation) -> Result<(), String> {
    let scratch = Scratch::open(parent).map_err(|_| STORAGE)?;
    let ToolAvailability::Located { tools, .. } =
        discover(&DiscoveryEnvironment::from_process(), &Default::default())
    else {
        return Err("The worker needs ab-av1, FFmpeg and ffprobe.".into());
    };
    let tools = MediaTools::from(&tools);
    let capabilities = executor::capabilities(&tools, &stop)?;
    let client = Client::new(profile)?;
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
    let runtime = AbAv1Runtime::start().map_err(|_| "Cannot start media executor.")?;
    let worker = Worker {
        client,
        tools,
        capabilities,
        scratch,
        session,
        slot,
        lease,
        stop,
        runtime,
    };
    tracing::info!("Worker registered");
    let result = worker.listen();
    worker
        .runtime
        .shutdown()
        .map_err(|_| "Worker shutdown failed.")?;
    result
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
    stop: Cancellation,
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
        let session = self.session;
        while !self.stop.is_cancelled() {
            let response = exchange(&self.client, &Request::Poll { session })?;
            let (step, mut outcome, started) = match response {
                Response::Idle => {
                    close(&mut workspace)?;
                    thread::sleep(POLL);
                    continue;
                }
                Response::Waiting { previous: last } if previous == Some(last) => {
                    thread::sleep(POLL);
                    continue;
                }
                Response::Cancel { step }
                    if step.slot == self.slot && next_step(previous, step) =>
                {
                    (step, Outcome::Cancelled, Instant::now())
                }
                Response::Attempt {
                    step,
                    operation,
                    profile,
                } if step.slot == self.slot && self.capabilities.supports(&profile) => {
                    if !next_step(previous, step) {
                        return Err("Unexpected worker step.".into());
                    }
                    if step.number == 1 {
                        close(&mut workspace)?;
                    }
                    let started = Instant::now();
                    let assignment = Assignment {
                        step,
                        operation,
                        profile,
                    };
                    let outcome = self.run(&assignment, &mut workspace)?;
                    (step, outcome, started)
                }
                _ => return Err(LOST.into()),
            };
            if matches!(outcome, Outcome::Encoded { .. }) {
                // The upload itself delivers the encode result. Never replay it
                // or release scratch based on a transport receipt alone.
                if self.await_settlement(step)? == Settlement::Accepted {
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

    fn await_settlement(&self, step: Step) -> Result<Settlement, String> {
        let request = Request::Settlement {
            session: self.session,
            step,
        };
        while !self.stop.is_cancelled() {
            match exchange(&self.client, &request)? {
                Response::Settlement(status @ (Settlement::Accepted | Settlement::Rejected)) => {
                    return Ok(status);
                }
                Response::Settlement(Settlement::Pending) => thread::sleep(POLL),
                _ => break,
            }
        }
        Err("Output settlement unknown. Worker candidate retained.".into())
    }

    fn run(
        &self,
        assignment: &Assignment,
        workspace: &mut Option<RunWorkspace>,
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
            while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(super::STOP_POLL) {
                if self.stop.is_cancelled() {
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
            Ok(
                if cancel.token().is_cancelled() && !matches!(result, Outcome::Encoded { .. }) {
                    Outcome::Cancelled
                } else {
                    result
                },
            )
        })
    }

    fn authorized(&self, assignment: &Assignment, cancel: &Cancellation) -> Result<bool, String> {
        if cancel.is_cancelled() || self.stop.is_cancelled() {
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
                Ok(!cancel.is_cancelled() && !self.stop.is_cancelled())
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
        if workspace.is_none() {
            match media::download(
                &self.client.profile,
                self.session,
                step,
                &self.scratch,
                cancel,
            ) {
                Ok(input) => *workspace = Some(input),
                Err(error) => {
                    tracing::warn!(%error, "Input transfer failed");
                    return Ok(Outcome::Failed);
                }
            }
        }
        let input = workspace.as_mut().ok_or(STORAGE)?;
        if !self.authorized(assignment, cancel)? {
            return Ok(Outcome::Cancelled);
        }
        let outcome = executor::execute(
            &self.runtime,
            &self.tools,
            input,
            assignment.operation,
            &assignment.profile,
            cancel,
        )?;
        if let Outcome::Encoded { bytes } = outcome {
            if !self.authorized(assignment, cancel)? {
                return Ok(Outcome::Cancelled);
            }
            input.retain_candidate().map_err(|_| STORAGE)?;
            if let Err(error) = media::upload(
                &self.client.profile,
                self.session,
                step,
                input,
                bytes,
                cancel,
            ) {
                tracing::warn!(%error, "Checking candidate settlement after upload failure");
            }
        }
        Ok(outcome)
    }
}

fn next_step(previous: Option<Step>, step: Step) -> bool {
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
    fn retries_cannot_execute_a_step_twice_or_switch_inputs() {
        let step = Step {
            slot: ExecutionSlotId::FIRST_REMOTE,
            claim: ClaimId(7),
            run: RunId(8),
            number: 1,
        };
        let next = Step { number: 2, ..step };
        assert!(next_step(None, step));
        assert!(next_step(Some(step), next));
        assert!(next_step(
            Some(next),
            Step {
                claim: ClaimId(9),
                run: RunId(10),
                ..step
            }
        ));
        assert!(!next_step(None, next));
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
            assert!(!next_step(Some(step), stale));
        }
    }
}

//! One dispatcher prepares the first eligible row. Only a committed assignment
//! crosses into a run task, which owns its pinned input until settlement.

use std::{
    collections::{BTreeMap, BTreeSet},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, mpsc},
    thread,
};

use crfty_core::{
    ClaimedJob, ExecutionSlotId, FailureFacts, FailureKind, Preparation, PrepareCommand,
    QueueItemId, ReservationDisposition, ReservationFilter, ReservedJob, SessionFinish,
    WorkerCommand,
};

use super::{
    remote::process_remote,
    session::process_job,
    supervision::{ActiveCancellation, RunScope},
};
use crate::{
    ab_av1::AbAv1Runtime,
    clock::now_millis,
    driver::{CommandError, CommandSender, Reply},
    job::CancellationSource,
    libraries::PinnedPath,
    media::{MediaError, MediaInspector},
    tools::MediaTools,
    worker::RemoteSlot,
};

/// Only failures that require stopping dispatch cross the session boundary.
/// A normal job failure has already settled its row and returns success here.
#[derive(Debug)]
pub(super) enum DispatchFailure {
    Driver(CommandError),
    Invariant(&'static str),
    Spawn(std::io::Error),
}

impl From<CommandError> for DispatchFailure {
    fn from(error: CommandError) -> Self {
        Self::Driver(error)
    }
}

impl std::fmt::Display for DispatchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Driver(CommandError::DurabilityUnknown { reason }) => {
                write!(f, "dispatch commit uncertain: {reason}")
            }
            Self::Driver(error) => write!(f, "dispatch command failed: {error}"),
            Self::Invariant(reason) => f.write_str(reason),
            Self::Spawn(error) => write!(f, "could not launch assigned run: {error}"),
        }
    }
}

pub(super) enum Event {
    Changed,
    Settled(
        ExecutionSlotId,
        Option<Box<RemoteSlot>>,
        Result<(), DispatchFailure>,
    ),
}

struct Assignment<'a> {
    slot: ExecutionSlotId,
    runner: Runner<'a>,
    job: Box<ClaimedJob>,
    input: PinnedPath,
    duration_ms: Option<u64>,
    run: RunScope<'a>,
}

enum Runner<'a> {
    Local(&'a AbAv1Runtime),
    Remote(Box<RemoteSlot>),
}

#[derive(PartialEq, Eq)]
enum WaitFor {
    Local,
    Settlement(ExecutionSlotId),
}

struct Dispatcher<'a> {
    commands: &'a CommandSender,
    cancellation: &'a ActiveCancellation,
    inspector: MediaInspector,
    events: mpsc::Receiver<Event>,
    busy: BTreeSet<ExecutionSlotId>,
    deferred: BTreeMap<QueueItemId, WaitFor>,
    runtimes: &'a [Arc<AbAv1Runtime>],
}

impl Drop for Dispatcher<'_> {
    fn drop(&mut self) {
        self.commands.workers.unsubscribe();
        // An admission failure or panic must cancel siblings before the
        // scoped thread join waits for their process trees.
        if !self.busy.is_empty() {
            self.cancellation.force();
        }
    }
}

pub(super) fn run(
    commands: &CommandSender,
    runtimes: &[Arc<AbAv1Runtime>],
    tools: &MediaTools,
    cancellation: &ActiveCancellation,
) -> Result<(), DispatchFailure> {
    let (notify, events) = mpsc::channel();
    cancellation.subscribe(notify.clone());
    let worker_change = notify.clone();
    commands.workers.subscribe(move || {
        let _ = worker_change.send(Event::Changed);
    });
    thread::scope(|scope| {
        let mut dispatcher = Dispatcher {
            commands,
            cancellation,
            events,
            inspector: MediaInspector::new(tools.ffprobe.clone()),
            busy: BTreeSet::new(),
            deferred: BTreeMap::new(),
            runtimes,
        };
        loop {
            while let Ok(event) = dispatcher.events.try_recv() {
                dispatcher.apply(event)?;
            }
            if dispatcher.local_slot().is_none() && !commands.workers.has_capacity() {
                dispatcher.wait()?;
                continue;
            }
            let Some(reserved) = dispatcher.reserve()? else {
                if !dispatcher.busy.is_empty() {
                    dispatcher.wait()?;
                    continue;
                }
                match commands.finish_session()? {
                    SessionFinish::Continue => continue,
                    SessionFinish::Ended => return Ok(()),
                }
            };
            let Some(mut assignment) = dispatcher.prepare(&reserved)? else {
                continue;
            };
            let completed = notify.clone();
            let slot = assignment.slot;
            dispatcher.busy.insert(slot);
            thread::Builder::new()
                .name(format!("crfty-run-{}", assignment.run.id().0))
                .spawn_scoped(scope, move || {
                    let result = catch_unwind(AssertUnwindSafe(|| match &mut assignment.runner {
                        Runner::Local(runtime) => process_job(
                            commands,
                            runtime,
                            tools,
                            &assignment.run,
                            &assignment.job,
                            &assignment.input.path,
                            assignment.duration_ms,
                        ),
                        Runner::Remote(owner) => {
                            process_remote(commands, tools, &assignment.run, &assignment.job, owner)
                        }
                    }))
                    .unwrap_or_else(|_| Err(DispatchFailure::Invariant("run task panicked")));
                    let Assignment {
                        runner, run, input, ..
                    } = assignment;
                    let remote = match runner {
                        Runner::Local(_) => None,
                        Runner::Remote(owner) => Some(owner),
                    };
                    drop(run);
                    drop(input);
                    if result.is_err() {
                        cancellation.force();
                    }
                    let _ = completed.send(Event::Settled(slot, remote, result));
                })
                .map_err(DispatchFailure::Spawn)?;
        }
    })
}

impl<'a> Dispatcher<'a> {
    fn local_slot(&self) -> Option<(ExecutionSlotId, &'a AbAv1Runtime)> {
        self.runtimes
            .iter()
            .enumerate()
            .map(|(index, runtime)| (ExecutionSlotId(index as u64), runtime.as_ref()))
            .find(|(id, _)| !self.busy.contains(id))
    }

    fn apply(&mut self, event: Event) -> Result<(), DispatchFailure> {
        if let Event::Settled(slot, remote, result) = event {
            self.busy.remove(&slot);
            self.deferred
                .retain(|_, reason| *reason != WaitFor::Settlement(slot));
            drop(remote);
            result?;
        }
        Ok(())
    }

    fn wait(&mut self) -> Result<(), DispatchFailure> {
        let event = self
            .events
            .recv()
            .map_err(|_| DispatchFailure::Invariant("dispatcher lost its event stream"))?;
        self.apply(event)
    }

    fn reserve(&mut self) -> Result<Option<Box<ReservedJob>>, DispatchFailure> {
        if self.cancellation.stopping() {
            return Ok(None);
        }
        let remote_only = self.local_slot().is_none();
        let deferred = self
            .deferred
            .iter()
            .filter_map(|(&id, reason)| (remote_only || *reason != WaitFor::Local).then_some(id))
            .collect();
        let job = self.commands.reserve_next(ReservationFilter {
            remote_only,
            deferred,
        })?;
        if let Some(job) = &job {
            self.deferred.remove(&job.item_id);
        }
        Ok(job)
    }

    fn prepare(
        &mut self,
        reserved: &ReservedJob,
    ) -> Result<Option<Assignment<'a>>, DispatchFailure> {
        let ReservedJob {
            item_id,
            claim_id,
            run_id,
            ..
        } = *reserved;
        let commands = self.commands;
        let run = self.cancellation.begin_run(run_id);
        loop {
            if run.probes().is_cancelled() {
                abandon(commands, reserved, ReservationDisposition::Stopped)?;
                return Ok(None);
            }
            if self.cancellation.stopping() {
                release(commands, reserved)?;
                return Ok(None);
            }
            let input = match self.commands.libraries.reserve(reserved) {
                Ok(input) => input,
                Err(error) => {
                    tracing::warn!(%error, "Could not authorize server library paths");
                    abandon(
                        commands,
                        reserved,
                        ReservationDisposition::Failed(FailureFacts::new(
                            FailureKind::LibraryAccess,
                            "Check the server library paths and permissions.",
                        )),
                    )?;
                    return Ok(None);
                }
            };
            // Drain can race the writer's assignment reply. Cancelling the
            // admission probe must never cancel verification of an assigned job.
            let probe = CancellationSource::new();
            let observation = {
                let _guard = self.cancellation.register_probe(&probe);
                match self.inspector.observe(&input.path, &probe.token()) {
                    Ok(observation) => Some(Box::new(observation)),
                    Err(MediaError::Cancelled) => None,
                    Err(error) => {
                        tracing::warn!("could not prepare the source observation: {error}");
                        None
                    }
                }
            };
            if probe.is_cancelled() {
                continue;
            }
            let duration_ms = observation
                .as_ref()
                .map(|observed| observed.metadata.duration_ms)
                .filter(|duration| *duration > 0);
            let (slot, runner, reply) = if let Some((slot, runtime)) = self.local_slot() {
                let reply = commands.admit(
                    reserved,
                    PrepareCommand::Local {
                        slot,
                        item_id,
                        claim_id,
                        run_id,
                        observation,
                    },
                )?;
                (slot, Runner::Local(runtime), reply)
            } else if let Some(observed) = observation {
                let Some(mut owner) = commands.workers.reserve() else {
                    release(commands, reserved)?;
                    return Ok(None);
                };
                let slot = owner.id();
                let reply =
                    owner.prepare(commands, reserved, observed, run.remote_cancellation())?;
                (slot, Runner::Remote(Box::new(owner)), reply)
            } else {
                self.deferred.insert(item_id, WaitFor::Local);
                release(commands, reserved)?;
                return Ok(None);
            };
            let wait = match reply {
                Preparation::Claimed(job) => {
                    return Ok(Some(Assignment {
                        slot,
                        runner,
                        job,
                        input,
                        duration_ms,
                        run,
                    }));
                }
                Preparation::Released => return Ok(None),
                Preparation::SourceHeld { run_id } => {
                    abandon(
                        commands,
                        reserved,
                        ReservationDisposition::Failed(FailureFacts::new(
                            FailureKind::RemoteUnsettled { run_id },
                            format!(
                                "Confirm the worker for run {} has stopped before retrying.",
                                run_id.0
                            ),
                        )),
                    )?;
                    return Ok(None);
                }
                Preparation::RequiresLocal => WaitFor::Local,
                Preparation::ContentBusy { slot } => {
                    if !self.busy.contains(&slot) {
                        return Err(DispatchFailure::Invariant(
                            "content conflict without an assigned run",
                        ));
                    }
                    WaitFor::Settlement(slot)
                }
                Preparation::WorkerUnavailable => {
                    release(commands, reserved)?;
                    return Ok(None);
                }
            };
            self.deferred.insert(item_id, wait);
            release(commands, reserved)?;
            return Ok(None);
        }
    }
}

fn release(commands: &CommandSender, job: &ReservedJob) -> Reply<()> {
    commands.submit_worker(WorkerCommand::ReleaseReservation {
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
    })
}

fn abandon(
    commands: &CommandSender,
    job: &ReservedJob,
    disposition: ReservationDisposition,
) -> Reply<()> {
    commands.submit_worker(WorkerCommand::AbandonReservation {
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
        at: now_millis(),
        disposition,
    })
}

impl CommandSender {
    /// Both slot types cross the same durability boundary. Never expose an
    /// attempt before the writer has committed its assignment and start.
    pub(crate) fn admit(
        &self,
        reserved: &ReservedJob,
        preparation: PrepareCommand,
    ) -> Reply<Preparation> {
        let reply = admission(self.prepare(preparation), |reason| {
            abandon(
                self,
                reserved,
                ReservationDisposition::Failed(FailureFacts::new(FailureKind::Internal, reason)),
            )
        })?;
        if let Preparation::Claimed(claim) = &reply {
            self.submit_worker(WorkerCommand::Started {
                item_id: claim.spec.item_id,
                claim_id: claim.spec.claim_id,
                run_id: claim.spec.run_id,
                at: now_millis(),
            })?;
        }
        Ok(reply)
    }
}

/// A refused preparation indicates a protocol violation. Record the failure
/// only when the writer has confirmed it never created a run.
fn admission(
    reply: Reply<Preparation>,
    record_rejection: impl FnOnce(&str) -> Reply<()>,
) -> Reply<Preparation> {
    if let Err(CommandError::Rejected { reason }) = &reply {
        tracing::error!(%reason, "writer rejected a reserved job");
        record_rejection(reason)?;
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::SubmitError;

    #[test]
    fn only_definitive_rejections_allow_recording_a_reservation_failure() {
        for failure in [
            CommandError::Rejected {
                reason: "invalid preparation".into(),
            },
            CommandError::DurabilityUnknown {
                reason: "uncertain write".into(),
            },
            CommandError::Submit(SubmitError::Disconnected),
            CommandError::Submit(SubmitError::ReplyDisconnected),
        ] {
            let mut recorded = None;
            let result = admission(Err(failure.clone()), |reason| {
                recorded = Some(reason.to_owned());
                Ok(())
            });
            assert_eq!(result, Err(failure.clone()));
            assert_eq!(
                recorded,
                match failure {
                    CommandError::Rejected { reason } => Some(reason),
                    _ => None,
                }
            );
        }
    }

    #[test]
    fn an_uncertain_failure_record_remains_uncertain() {
        let rejected = CommandError::Rejected {
            reason: "invalid preparation".into(),
        };
        let unknown = CommandError::DurabilityUnknown {
            reason: "lost commit".into(),
        };
        assert_eq!(
            admission(Err(rejected), |_| Err(unknown.clone())),
            Err(unknown)
        );
    }
}

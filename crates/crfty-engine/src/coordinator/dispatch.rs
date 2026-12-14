//! One dispatcher prepares the queue head. Only a committed assignment
//! crosses into a run task, which owns its pinned input until settlement.

use std::{
    collections::BTreeSet,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, mpsc},
    thread,
};

use crfty_core::{
    ClaimedJob, Command, ExecutionSlotId, FailureFacts, FailureKind, Preparation,
    ReservationDisposition, ReservedJob, SessionFinish, WorkerCommand,
};

use super::{
    remote::process_remote,
    require_accepted,
    session::{prepared_job, process_job},
    supervision::{ActiveCancellation, RunScope},
};
use crate::{
    ab_av1::AbAv1Runtime,
    clock::now_millis,
    driver::{CommandError, CommandSender},
    job::CancellationSource,
    libraries::PinnedPath,
    media::{MediaError, MediaInspector},
    tools::MediaTools,
    worker::{RemoteSlot, Source},
};

pub(super) enum Event {
    Changed,
    Settled(ExecutionSlotId, Option<Box<RemoteSlot>>, Result<(), String>),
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

struct Dispatcher<'a> {
    commands: &'a CommandSender,
    cancellation: &'a ActiveCancellation,
    inspector: MediaInspector,
    events: mpsc::Receiver<Event>,
    busy: BTreeSet<ExecutionSlotId>,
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
) -> Result<(), String> {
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
                match commands.finish_session() {
                    Ok(SessionFinish::Continue) => continue,
                    Ok(SessionFinish::Ended) => return Ok(()),
                    Err(error) => return Err(format!("finish worker session: {error}")),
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
                    .unwrap_or_else(|_| Err("run task panicked".to_owned()));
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
                .map_err(|error| format!("failed to start run: {error}"))?;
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

    fn apply(&mut self, event: Event) -> Result<(), String> {
        if let Event::Settled(slot, remote, result) = event {
            self.busy.remove(&slot);
            drop(remote);
            result?;
        }
        Ok(())
    }

    fn wait(&mut self) -> Result<(), String> {
        let event = self
            .events
            .recv()
            .map_err(|_| "dispatcher lost its event stream")?;
        self.apply(event)
    }

    fn reserve(&self) -> Result<Option<Box<ReservedJob>>, String> {
        if self.cancellation.stopping() {
            return Ok(None);
        }
        match self.commands.reserve_next() {
            Ok(job) => Ok(job),
            Err(CommandError::Rejected { reason }) => {
                tracing::debug!(%reason, "Worker reservation refused");
                Ok(None)
            }
            Err(CommandError::DurabilityUnknown { reason }) => Err(reason),
            Err(CommandError::Submit(error)) => Err(format!("worker reservation failed: {error}")),
        }
    }

    fn prepare(&mut self, reserved: &ReservedJob) -> Result<Option<Assignment<'a>>, String> {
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
                require_accepted(
                    "release drained reservation",
                    self.commands
                        .accept(Command::Worker(WorkerCommand::ReleaseReservation {
                            item_id,
                            claim_id,
                            run_id,
                        })),
                )?;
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
                            FailureKind::OutputPrepare,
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
            if probe.token().is_cancelled() {
                continue;
            }
            let duration_ms = observation
                .as_ref()
                .map(|observed| observed.metadata.duration_ms)
                .filter(|duration| *duration > 0);
            let (slot, runner, reply) = if let Some((slot, runtime)) = self.local_slot() {
                let reply = commands.admit(
                    reserved,
                    WorkerCommand::PrepareReserved {
                        slot,
                        item_id,
                        claim_id,
                        run_id,
                        observation,
                    },
                )?;
                (slot, Runner::Local(runtime), reply)
            } else if let (Some(observed), Some(_), Some(mut owner)) = (
                observation,
                Source::extension(&reserved.input),
                commands.workers.reserve(),
            ) {
                let slot = owner.id();
                let reply =
                    owner.prepare(commands, reserved, observed, run.remote_cancellation())?;
                (slot, Runner::Remote(Box::new(owner)), reply)
            } else {
                self.wait()?;
                continue;
            };
            if matches!(reply, Preparation::RequiresLocal) {
                drop(runner);
                drop(input);
                self.wait()?;
                continue;
            }
            if matches!(reply, Preparation::ContentBusy) {
                drop(input);
                if self.busy.is_empty() {
                    return Err("content conflict without an assigned run".into());
                }
                while !self.busy.is_empty() && !self.cancellation.stopping() {
                    self.wait()?;
                }
                continue;
            }
            let Preparation::Claimed(Some(job)) = reply else {
                return Ok(None);
            };
            return Ok(Some(Assignment {
                slot,
                runner,
                job,
                input,
                duration_ms,
                run,
            }));
        }
    }
}

fn abandon(
    commands: &CommandSender,
    job: &ReservedJob,
    disposition: ReservationDisposition,
) -> Result<(), String> {
    require_accepted(
        "abandon reservation",
        commands.accept(Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: now_millis(),
            disposition,
        })),
    )
}

impl CommandSender {
    /// Both slot types cross the same durability boundary. Never expose an
    /// attempt before the writer has committed its assignment and start.
    pub(crate) fn admit(
        &self,
        reserved: &ReservedJob,
        preparation: WorkerCommand,
    ) -> Result<Preparation, String> {
        let claimed = match self.prepare(preparation) {
            Ok(Preparation::Claimed(job)) => Ok(job),
            Ok(reply @ (Preparation::ContentBusy | Preparation::RequiresLocal)) => {
                return Ok(reply);
            }
            Ok(Preparation::SourceHeld { run_id }) => {
                abandon(
                    self,
                    reserved,
                    ReservationDisposition::Failed(FailureFacts::new(
                        FailureKind::RemoteUnsettled { run_id },
                        format!(
                            "Confirm the worker for run {} has stopped before retrying.",
                            run_id.0
                        ),
                    )),
                )?;
                return Ok(Preparation::Claimed(None));
            }
            Err(error) => Err(error),
        };
        let job = prepared_job(claimed, |reason| {
            abandon(
                self,
                reserved,
                ReservationDisposition::Failed(FailureFacts::new(FailureKind::Internal, reason)),
            )
        })?;
        if let Some(claim) = &job {
            require_accepted(
                "mark worker item started",
                self.accept(Command::Worker(WorkerCommand::Started {
                    item_id: claim.spec.item_id,
                    claim_id: claim.spec.claim_id,
                    run_id: claim.spec.run_id,
                    at: now_millis(),
                })),
            )?;
        }
        Ok(Preparation::Claimed(job))
    }
}

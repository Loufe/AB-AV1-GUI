//! The supervision loop: draining driver effects, owning the session worker
//! thread, re-running tool discovery, and the cancellation registry the
//! worker shares with force-stop and shutdown.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, mpsc},
    thread,
};

use crfty_core::{LocatedTools, RunId, SystemCommand, WorkerCommand};

use crate::{
    ab_av1::AbAv1Runtime,
    driver::{CommandError, CommandSender, SupervisorEffect},
    job::{Cancellation, CancellationSource},
};

use super::{EngineConfig, dispatch::Event, located_tools};
use super::{recovery::RecoveryWorker, session::run_session};

/// Drain cancels admission only. Each assigned run keeps its own signal
/// through adapter retries and verification, even after a drain request.
#[derive(Clone)]
pub(super) struct ActiveCancellation {
    state: Arc<Mutex<CancellationState>>,
}

#[derive(Default)]
struct CancellationState {
    stop: Stop,
    active: BTreeMap<RunId, ActiveRun>,
    events: Option<mpsc::Sender<Event>>,
    probe: Option<CancellationSource>,
}

/// Each stop only escalates until the next session resets it.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stop {
    #[default]
    Running,
    /// Admission probes are cancelled; assigned runs continue.
    Draining,
    /// Every run, admission probe and later registration is cancelled.
    Forced,
}

struct ActiveRun {
    probes: CancellationSource,
    adapter: Option<CancellationSource>,
}

impl ActiveRun {
    fn cancel(&self) {
        self.probes.cancel();
        if let Some(adapter) = &self.adapter {
            adapter.cancel();
        }
    }
}

impl ActiveCancellation {
    fn new() -> Self {
        Self {
            state: Arc::default(),
        }
    }

    pub(super) fn subscribe(&self, events: mpsc::Sender<Event>) {
        self.lock().events = Some(events);
    }

    fn wake(&self) {
        if let Some(events) = &self.lock().events {
            let _ = events.send(Event::Changed);
        }
    }

    /// Register before preparation so a cancellation can reach the run
    /// even before the writer returns its committed assignment.
    pub(super) fn begin_run(&self, run_id: RunId) -> RunScope<'_> {
        let probes = CancellationSource::new();
        let mut state = self.lock();
        if state.stop == Stop::Forced {
            probes.cancel();
        }
        state.active.insert(
            run_id,
            ActiveRun {
                probes: probes.clone(),
                adapter: None,
            },
        );
        RunScope {
            cancellation: self,
            run_id,
            probes,
        }
    }

    fn end_run(&self, run_id: RunId) {
        self.lock().active.remove(&run_id);
    }

    fn set_adapter(&self, run_id: RunId, handle: Option<CancellationSource>) {
        if let Some(run) = self.lock().active.get_mut(&run_id) {
            run.adapter = handle;
            if run.probes.is_cancelled()
                && let Some(adapter) = &run.adapter
            {
                adapter.cancel();
            }
        }
    }

    /// Registers the capability or admission probe so drain and force reach
    /// it; the returned guard unregisters on drop.
    pub(super) fn register_probe(
        &self,
        cancellation: &CancellationSource,
    ) -> ProbeRegistration<'_> {
        let mut state = self.lock();
        state.probe = Some(cancellation.clone());
        if state.stop != Stop::Running {
            cancellation.cancel();
        }
        ProbeRegistration { cancellation: self }
    }

    fn clear_probe(&self) {
        let mut state = self.lock();
        state.probe = None;
    }

    fn cancel_run(&self, run_id: RunId) {
        if let Some(run) = self.lock().active.get(&run_id) {
            run.cancel();
        }
    }

    pub(super) fn stopping(&self) -> bool {
        self.lock().stop != Stop::Running
    }

    fn drain(&self) {
        let mut state = self.lock();
        if state.stop == Stop::Running {
            state.stop = Stop::Draining;
        }
        if let Some(probe) = &state.probe {
            probe.cancel();
        }
        drop(state);
        self.wake();
    }

    pub(super) fn force(&self) {
        let mut state = self.lock();
        state.stop = Stop::Forced;
        for run in state.active.values() {
            run.cancel();
        }
        drop(state);
        self.drain();
    }

    fn reset(&self) {
        *self.lock() = CancellationState::default();
    }

    fn lock(&self) -> MutexGuard<'_, CancellationState> {
        crate::sync::lock(&self.state)
    }
}

/// The active run's cancellation scope. Dropping it closes the run.
pub(super) struct RunScope<'a> {
    cancellation: &'a ActiveCancellation,
    run_id: RunId,
    probes: CancellationSource,
}

impl RunScope<'_> {
    pub(super) fn id(&self) -> RunId {
        self.run_id
    }

    /// The cancellation every supervised probe in this run must be given.
    pub(super) fn probes(&self) -> Cancellation {
        self.probes.token()
    }

    pub(super) fn remote_cancellation(&self) -> CancellationSource {
        self.probes.clone()
    }

    /// Registers the in-flight adapter job; the registration lasts until
    /// the returned guard drops.
    pub(super) fn register_adapter(&self, handle: CancellationSource) -> AdapterRegistration<'_> {
        self.cancellation.set_adapter(self.run_id, Some(handle));
        AdapterRegistration {
            cancellation: self.cancellation,
            run_id: self.run_id,
        }
    }
}

impl Drop for RunScope<'_> {
    fn drop(&mut self) {
        self.cancellation.end_run(self.run_id);
    }
}

pub(super) struct AdapterRegistration<'a> {
    cancellation: &'a ActiveCancellation,
    run_id: RunId,
}

impl Drop for AdapterRegistration<'_> {
    fn drop(&mut self) {
        self.cancellation.set_adapter(self.run_id, None);
    }
}

pub(super) struct ProbeRegistration<'a> {
    cancellation: &'a ActiveCancellation,
}

impl Drop for ProbeRegistration<'_> {
    fn drop(&mut self) {
        self.cancellation.clear_probe();
    }
}

struct SessionWorker {
    cancellation: ActiveCancellation,
    worker: Option<thread::JoinHandle<()>>,
}

impl SessionWorker {
    fn stop_and_join(&mut self) -> Result<(), &'static str> {
        self.cancellation.force();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "session worker panicked during join")?;
        }
        Ok(())
    }
}

impl Drop for SessionWorker {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            tracing::error!(%error, "session worker shutdown failed");
        }
    }
}

pub(super) fn supervise(
    effects: mpsc::Receiver<SupervisorEffect>,
    commands: CommandSender,
    runtimes: Vec<Arc<AbAv1Runtime>>,
    config: EngineConfig,
    tools_slot: Arc<Mutex<Option<LocatedTools>>>,
    sleep: super::SleepPolicy,
    mut recovery: RecoveryWorker,
) -> Result<(), String> {
    let mut session = SessionWorker {
        cancellation: ActiveCancellation::new(),
        worker: None,
    };
    while let Ok(effect) = effects.recv() {
        match effect {
            SupervisorEffect::StartWorker => {
                if let Err(error) = session.stop_and_join() {
                    report_worker_crash(&commands, error);
                    return Err(error.to_owned());
                }
                session.cancellation.reset();
                let worker_commands = commands.clone();
                let worker_runtimes = runtimes.clone();
                let worker_config = config.clone();
                let worker_tools = Arc::clone(&tools_slot);
                let worker_cancellation = session.cancellation.clone();
                let spawned = thread::Builder::new()
                    .name("crfty-session-worker".to_owned())
                    .spawn(move || {
                        // Held for the whole session and released on every
                        // exit path, including caught panics: the guard sits
                        // outside catch_unwind on this thread's stack.
                        let _sleep = match sleep {
                            super::SleepPolicy::Allow => None,
                            super::SleepPolicy::Inhibit => crate::power::inhibit_sleep(),
                        };
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_session(
                                &worker_commands,
                                &worker_runtimes,
                                &worker_config,
                                &worker_tools,
                                &worker_cancellation,
                            )
                        }));
                        match result {
                            Ok(Ok(())) => {}
                            Ok(Err(message)) => {
                                report_worker_crash(&worker_commands, &message.to_string());
                            }
                            Err(_) => {
                                report_worker_crash(&worker_commands, "session worker panicked");
                            }
                        }
                    });
                match spawned {
                    Ok(handle) => session.worker = Some(handle),
                    Err(error) => {
                        tracing::error!(%error, "failed to spawn session worker");
                        if let Err(error) = commands.submit_worker(WorkerCommand::StartFailed) {
                            let message = format!("could not end unstarted session: {error}");
                            report_worker_crash(&commands, &message);
                            return Err(message);
                        }
                    }
                }
            }
            SupervisorEffect::CancelRun { run_id } => session.cancellation.cancel_run(run_id),
            SupervisorEffect::Drain => session.cancellation.drain(),
            SupervisorEffect::ForceStop => session.cancellation.force(),
            SupervisorEffect::QueueChanged => session.cancellation.wake(),
            // Discovery is a handful of file-type checks, so it runs inline.
            // The slot is replaced before the reducer hears of the result, so
            // a session starting on the new report finds the new tools.
            SupervisorEffect::DiscoverTools {
                request,
                configured,
            } => {
                let (availability, ffprobe) = config.tools.locate(&configured);
                recovery.ffprobe = ffprobe;
                *crate::sync::lock(&tools_slot) = located_tools(&availability);
                match commands.submit_system(SystemCommand::ToolsRediscovered {
                    request,
                    availability,
                }) {
                    Ok(()) => recovery.settle(&commands),
                    Err(CommandError::Submit(error)) => {
                        tracing::error!("failed to report rediscovered tools: {error}");
                    }
                    Err(refused) => {
                        tracing::error!("tool rediscovery was not accepted: {refused:?}")
                    }
                }
            }
            SupervisorEffect::Stop => break,
        }
    }
    session.cancellation.force();
    commands.workers.invalidate_sessions();
    session.stop_and_join().map_err(|error| {
        report_worker_crash(&commands, error);
        error.to_owned()
    })
}

fn report_worker_crash(commands: &CommandSender, message: &str) {
    tracing::error!("session worker failed: {message}");
    if let Err(error) = commands.submit_worker(WorkerCommand::Crashed {
        message: message.to_owned(),
    }) {
        tracing::error!("failed to report worker crash ({message}): {error}");
    }
}

#[cfg(test)]
mod tests {
    use crfty_core::RunId;

    use super::{ActiveCancellation, CancellationSource};

    #[test]
    fn session_probe_registration_observes_latched_cancellation() {
        let cancellation = ActiveCancellation::new();
        let probe = CancellationSource::new();
        let registration = cancellation.register_probe(&probe);
        cancellation.force();
        assert!(probe.is_cancelled());
        drop(registration);
        let late = CancellationSource::new();
        let late_registration = cancellation.register_probe(&late);
        assert!(late.is_cancelled());
        drop(late_registration);
        cancellation.reset();
        let fresh = CancellationSource::new();
        let _fresh_registration = cancellation.register_probe(&fresh);
        assert!(!fresh.is_cancelled());
    }

    #[test]
    fn force_before_registration_cannot_miss_the_child() {
        let cancellation = ActiveCancellation::new();
        cancellation.force();
        let run = cancellation.begin_run(RunId(7));
        assert!(run.probes().is_cancelled());
        let handle = CancellationSource::new();
        let receiver = handle.token();
        let _registration = run.register_adapter(handle);
        assert!(receiver.is_cancelled());
    }

    #[test]
    fn force_reaches_the_active_run_probes_and_adapter_and_every_later_scope() {
        let cancellation = ActiveCancellation::new();
        let run = cancellation.begin_run(RunId(3));
        let handle = CancellationSource::new();
        let receiver = handle.token();
        let registration = run.register_adapter(handle);
        assert!(!run.probes().is_cancelled());

        cancellation.force();
        assert!(run.probes().is_cancelled());
        assert!(receiver.is_cancelled());

        // A probe that runs after the adapter registration is released, such
        // as output verification, still sees the same cancelled signal.
        drop(registration);
        assert!(run.probes().is_cancelled());
        drop(run);
        assert!(cancellation.begin_run(RunId(4)).probes().is_cancelled());
    }

    #[test]
    fn cancelling_one_run_spares_peers_and_later_registrations() {
        let cancellation = ActiveCancellation::new();
        let run = cancellation.begin_run(RunId(3));
        let other = cancellation.begin_run(RunId(9));
        cancellation.cancel_run(other.id());
        let late = CancellationSource::new();
        let _late_registration = other.register_adapter(late.clone());
        assert!(late.is_cancelled());
        assert!(!cancellation.begin_run(RunId(10)).probes().is_cancelled());
        let source = CancellationSource::new();
        let _registration = run.register_adapter(source.clone());
        assert!(!run.probes().is_cancelled());
        assert!(!source.is_cancelled());
    }

    #[test]
    fn drain_cancels_current_and_future_admission_probes_only() {
        let cancellation = ActiveCancellation::new();
        let run = cancellation.begin_run(RunId(3));
        let probe = CancellationSource::new();
        let guard = cancellation.register_probe(&probe);
        cancellation.drain();
        assert!(probe.is_cancelled());
        drop(guard);
        let later = CancellationSource::new();
        let _guard = cancellation.register_probe(&later);
        assert!(later.is_cancelled());
        let source = CancellationSource::new();
        let _adapter = run.register_adapter(source.clone());
        assert!(!run.probes().is_cancelled());
        assert!(!source.is_cancelled());
    }

    #[test]
    fn a_drain_after_force_stop_keeps_later_runs_cancelled() {
        let cancellation = ActiveCancellation::new();
        cancellation.force();
        cancellation.drain();
        assert!(cancellation.stopping());
        assert!(cancellation.begin_run(RunId(2)).probes().is_cancelled());
    }

    #[test]
    fn reset_clears_the_latch_for_the_next_worker() {
        let cancellation = ActiveCancellation::new();
        cancellation.force();
        cancellation.reset();
        assert!(!cancellation.begin_run(RunId(1)).probes().is_cancelled());
    }
}

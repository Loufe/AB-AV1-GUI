use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use crfty_core::RunId;
use crfty_engine::{ab_av1::Telemetry, job::CancellationSource};

use super::media::TransferProgress;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkerShutdown {
    #[default]
    Running,
    Drain,
    Stop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkerPhase {
    #[default]
    Starting,
    OpeningScratch,
    VerifyingTools,
    Registering,
    Idle,
    Downloading,
    Searching,
    Encoding,
    Uploading,
    Settling,
    Waiting,
    Stopped,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerProgress {
    Transfer { bytes: u64, total_bytes: u64 },
    Search { completed_trials: usize },
    Encode { frame: u64, position: Duration },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerFailure {
    pub run: Option<RunId>,
    pub phase: WorkerPhase,
    pub progress: Option<WorkerProgress>,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkerSnapshot {
    pub run: Option<RunId>,
    pub phase: WorkerPhase,
    pub shutdown: WorkerShutdown,
    pub progress: Option<WorkerProgress>,
    pub failure: Option<WorkerFailure>,
}

#[derive(Clone, Default)]
pub struct WorkerLifecycle {
    state: Arc<Mutex<State>>,
    pub(super) stop: CancellationSource,
}

#[derive(Default)]
struct State {
    snapshot: WorkerSnapshot,
    transfer: Option<Arc<TransferProgress>>,
}

impl State {
    fn progress(&self) -> Option<WorkerProgress> {
        match &self.transfer {
            Some(transfer) => transfer
                .latest()
                .map(|(bytes, total_bytes)| WorkerProgress::Transfer { bytes, total_bytes }),
            None => self.snapshot.progress,
        }
    }

    fn failure(&mut self, message: &str) {
        self.snapshot.failure = Some(WorkerFailure {
            run: self.snapshot.run,
            phase: self.snapshot.phase,
            progress: self.progress(),
            message: message.to_owned(),
        });
    }

    fn set_phase(&mut self, phase: WorkerPhase) {
        if self.snapshot.phase != WorkerPhase::Uploading || phase != WorkerPhase::Settling {
            self.transfer = None;
        }
        self.snapshot.phase = phase;
        self.snapshot.progress = None;
    }
}

impl WorkerLifecycle {
    /// A headless worker can supply a cancellation source backed by its signal handler.
    pub fn with_stop(stop: CancellationSource) -> Self {
        Self {
            stop,
            ..Self::default()
        }
    }

    pub fn drain(&self) {
        self.lock().snapshot.shutdown = WorkerShutdown::Drain;
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub fn snapshot(&self) -> WorkerSnapshot {
        let state = self.lock();
        let mut snapshot = state.snapshot.clone();
        if self.stop.token().is_cancelled() {
            snapshot.shutdown = WorkerShutdown::Stop;
        }
        snapshot.progress = state.progress();
        snapshot
    }

    pub(super) fn shutdown(&self) -> WorkerShutdown {
        if self.stop.token().is_cancelled() {
            WorkerShutdown::Stop
        } else {
            self.lock().snapshot.shutdown
        }
    }

    pub(super) fn phase(&self, phase: WorkerPhase) {
        self.lock().set_phase(phase);
    }

    pub(super) fn idle(&self) {
        let mut state = self.lock();
        state.snapshot.run = None;
        state.set_phase(WorkerPhase::Idle);
    }

    pub(super) fn assigned(&self, run: RunId) {
        self.lock().snapshot.run = Some(run);
    }

    pub(super) fn transfer(&self, phase: WorkerPhase) -> Arc<TransferProgress> {
        let mut state = self.lock();
        let transfer = Arc::new(TransferProgress::default());
        state.set_phase(phase);
        state.transfer = Some(Arc::clone(&transfer));
        transfer
    }

    pub(super) fn media(&self, telemetry: &Telemetry) {
        self.lock().snapshot.progress = Some(match telemetry {
            Telemetry::Search(search) => WorkerProgress::Search {
                completed_trials: search.completed_trials,
            },
            Telemetry::Encode(encode) => WorkerProgress::Encode {
                frame: encode.frame,
                position: encode.position,
            },
        });
    }

    pub(super) fn failure(&self, message: &str) {
        self.lock().failure(message);
    }

    pub(super) fn finished(&self, result: &Result<(), String>) {
        let mut state = self.lock();
        match result {
            Ok(()) => {
                state.snapshot.run = None;
                state.set_phase(WorkerPhase::Stopped);
            }
            Err(error) => {
                if !state
                    .snapshot
                    .failure
                    .as_ref()
                    .is_some_and(|failure| failure.run == state.snapshot.run)
                {
                    state.failure(error);
                }
                state.set_phase(WorkerPhase::Failed);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

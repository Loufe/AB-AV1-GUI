use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use crfty_core::RunId;
use crfty_engine::{job::CancellationSource, worker::executor::AttemptProgress};

use super::{
    Settlement, WorkerError,
    media::{TransferError, TransferProgress},
};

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
    upload_error: Option<WorkerFailure>,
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

    fn failure(&self, message: &str) -> WorkerFailure {
        WorkerFailure {
            run: self.snapshot.run,
            phase: self.snapshot.phase,
            progress: self.progress(),
            message: message.to_owned(),
        }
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
        if self.stop.is_cancelled() {
            snapshot.shutdown = WorkerShutdown::Stop;
        }
        snapshot.progress = state.progress();
        snapshot
    }

    pub(super) fn shutdown(&self) -> WorkerShutdown {
        if self.stop.is_cancelled() {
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

    pub(super) fn media(&self, progress: AttemptProgress<'_>) {
        self.lock().snapshot.progress = Some(match progress {
            AttemptProgress::Search(search) => WorkerProgress::Search {
                completed_trials: search.completed_trials,
            },
            AttemptProgress::Encode(encode) => WorkerProgress::Encode {
                frame: encode.frame,
                position: encode.position,
            },
        });
    }

    pub(super) fn failure(&self, message: &str) {
        let mut state = self.lock();
        state.snapshot.failure = Some(state.failure(message));
    }

    // The receipt may be lost after the server has already committed the file.
    pub(super) fn unconfirmed_upload(&self, error: TransferError) {
        let mut state = self.lock();
        state.upload_error = Some(state.failure(&error.to_string()));
    }

    pub(super) fn settled(&self, settlement: Settlement) {
        let mut state = self.lock();
        let failure = state.upload_error.take();
        if settlement == Settlement::Rejected && failure.is_some() {
            state.snapshot.failure = failure;
        }
    }

    pub(super) fn finished(&self, result: &Result<(), WorkerError>) {
        let mut state = self.lock();
        match result {
            Ok(()) => {
                state.snapshot.run = None;
                state.set_phase(WorkerPhase::Stopped);
            }
            Err(error) => {
                let message = error.to_string();
                let run = state.snapshot.run;
                if let Some(failure) = &mut state.snapshot.failure
                    && failure.run == run
                {
                    failure.message.push(' ');
                    failure.message.push_str(&message);
                } else {
                    state.snapshot.failure = Some(state.failure(&message));
                }
                state.set_phase(WorkerPhase::Failed);
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        crfty_engine::sync::lock(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lost_upload_receipt_defers_to_settlement() {
        for result in [Some(Settlement::Accepted), Some(Settlement::Rejected), None] {
            let lifecycle = WorkerLifecycle::default();
            lifecycle.assigned(RunId(4));
            lifecycle.transfer(WorkerPhase::Uploading);
            lifecycle.unconfirmed_upload(TransferError::ReceiptUnconfirmed);
            lifecycle.phase(WorkerPhase::Settling);
            assert!(lifecycle.snapshot().failure.is_none());
            if let Some(status) = result {
                lifecycle.settled(status);
            } else {
                lifecycle.finished(&Err(WorkerError::SettlementUnknown));
            }
            let failure = lifecycle.snapshot().failure;
            assert_eq!(
                failure.map(|f| (f.phase, f.message)),
                match result {
                    Some(Settlement::Rejected) => Some((
                        WorkerPhase::Uploading,
                        TransferError::ReceiptUnconfirmed.to_string(),
                    )),
                    None => Some((
                        WorkerPhase::Settling,
                        WorkerError::SettlementUnknown.to_string()
                    )),
                    _ => None,
                }
            );
        }
    }
}

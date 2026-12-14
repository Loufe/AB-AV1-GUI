//! Every controller exchange runs on one long-lived thread in submission
//! order. Polling reuses it and never starts another thread.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc,
    thread::{self, JoinHandle},
};

use crfty_network::{
    RequestError,
    wire::{Request, Response},
};
use eframe::egui;

use super::{Update, exchange};

const STOPPED: &str = "The remote request thread stopped.";

struct Job {
    request: Request,
    offset: u64,
    repaint: egui::Context,
}

pub(super) struct Requests {
    jobs: Option<mpsc::Sender<Job>>,
    updates: mpsc::Receiver<Result<Update, String>>,
    thread: Option<JoinHandle<()>>,
    busy: bool,
}

impl Requests {
    pub(super) fn start(
        send: impl Fn(Request) -> Result<Response, RequestError> + Send + 'static,
    ) -> Result<Self, String> {
        let (jobs, received) = mpsc::channel::<Job>();
        let (results, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("crfty-remote-requests".to_owned())
            .spawn(move || {
                for job in received {
                    let update = catch_unwind(AssertUnwindSafe(|| {
                        exchange(job.request, job.offset, &send)
                    }))
                    .map_err(|_| {
                        tracing::error!("Controller request panicked");
                        "The remote request failed unexpectedly.".to_owned()
                    });
                    if results.send(update).is_err() {
                        break;
                    }
                    job.repaint.request_repaint();
                }
            })
            .map_err(|error| format!("Could not start remote requests: {error}"))?;
        Ok(Self {
            jobs: Some(jobs),
            updates,
            thread: Some(thread),
            busy: false,
        })
    }

    pub(super) fn busy(&self) -> bool {
        self.busy
    }

    /// The caller waits for one update before submitting the next request.
    pub(super) fn submit(
        &mut self,
        ctx: &egui::Context,
        request: Request,
        offset: u64,
    ) -> Result<(), String> {
        let job = Job {
            request,
            offset,
            repaint: ctx.clone(),
        };
        self.jobs
            .as_ref()
            .ok_or(STOPPED)?
            .send(job)
            .map_err(|_| STOPPED.to_owned())?;
        self.busy = true;
        Ok(())
    }

    pub(super) fn poll(&mut self) -> Option<Result<Update, String>> {
        if !self.busy {
            return None;
        }
        let result = match self.updates.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err(STOPPED.to_owned()),
        };
        self.busy = false;
        Some(result)
    }
}

impl Drop for Requests {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("Remote request thread failed to settle");
        }
    }
}

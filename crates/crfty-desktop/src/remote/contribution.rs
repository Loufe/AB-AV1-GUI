//! Own the optional worker of a single connected window.

use std::{sync::Arc, time::Duration};

use crfty_core::{Operation, SessionState, queue_projection::Status};
use crfty_network::{
    Client, WorkerFailure, WorkerLifecycle, WorkerPhase, WorkerProgress, WorkerShutdown,
    WorkerSnapshot, run_contribution,
    wire::{Health, QueueView},
};
use eframe::egui;

use crate::{
    display::{bytes, duration},
    runtime::Task,
    ui::{palette, secondary},
};

const WORKER_REFRESH: Duration = Duration::from_millis(150);

pub(super) struct Contribution {
    name: String,
    worker: Option<Worker>,
    failure: Option<WorkerFailure>,
    unavailable: bool,
    close: Close,
}

struct Worker {
    task: Task<()>,
    lifecycle: WorkerLifecycle,
    snapshot: WorkerSnapshot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Close {
    Open,
    Confirm { focus: bool },
    AfterSettlement,
    Ready,
}

impl Contribution {
    pub(super) fn new(name: String) -> Self {
        Self {
            name,
            worker: None,
            failure: None,
            unavailable: false,
            close: Close::Open,
        }
    }

    pub(super) fn start(&mut self, ctx: &egui::Context, client: Arc<Client>) {
        let name = self.name.clone();
        self.spawn(ctx, move |lifecycle| {
            run_contribution(&name, Some(&client), lifecycle).map_err(|error| error.to_string())
        });
    }

    fn spawn(
        &mut self,
        ctx: &egui::Context,
        run: impl FnOnce(WorkerLifecycle) -> Result<(), String> + Send + 'static,
    ) {
        if self.worker.is_some() || self.close != Close::Open {
            return;
        }
        let lifecycle = WorkerLifecycle::default();
        let worker_lifecycle = lifecycle.clone();
        match Task::spawn(ctx, "contribution worker", move || run(worker_lifecycle)) {
            Ok(task) => {
                self.unavailable = false;
                self.worker = Some(Worker {
                    task,
                    snapshot: lifecycle.snapshot(),
                    lifecycle,
                });
                ctx.request_repaint();
            }
            Err(error) => self.startup_failed(error),
        }
    }

    fn startup_failed(&mut self, message: String) {
        tracing::warn!(%message, "This device could not contribute");
        self.unavailable = true;
        self.failure = Some(WorkerFailure {
            run: None,
            phase: WorkerPhase::Starting,
            progress: None,
            message,
        });
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        if let Some(worker) = &mut self.worker {
            let result = worker.task.poll(ctx);
            worker.snapshot = worker.lifecycle.snapshot();
            if let Some(failure) = &worker.snapshot.failure {
                self.failure = Some(failure.clone());
            }
            if let Some(result) = result {
                if let Err(message) = result {
                    self.unavailable = true;
                    if worker.snapshot.failure.is_none() {
                        self.startup_failed(message);
                    } else {
                        tracing::warn!(%message, "This device stopped contributing");
                    }
                }
                self.worker = None;
            } else {
                ctx.request_repaint_after(WORKER_REFRESH);
            }
        }
        if self.worker.is_none()
            && matches!(self.close, Close::Confirm { .. } | Close::AfterSettlement)
        {
            self.close = Close::Ready;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    pub(super) fn request_close(&mut self, ctx: &egui::Context, shortcut: bool) {
        if shortcut || ctx.input(|input| input.viewport().close_requested()) {
            if self.worker.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.close == Close::Open {
                    self.close = Close::Confirm { focus: true };
                }
            } else if shortcut {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn close_after(&mut self, shutdown: fn(&WorkerLifecycle)) {
        if let Some(worker) = &self.worker {
            shutdown(&worker.lifecycle);
            self.close = Close::AfterSettlement;
        }
    }

    pub(super) fn close_dialog(&mut self, ctx: &egui::Context) {
        let Some(worker) = self.worker.as_ref() else {
            return;
        };
        let shutdown = worker.snapshot.shutdown;
        match self.close {
            Close::Confirm { focus } => {
                self.close = Close::Confirm { focus: false };
                let response = egui::Modal::new(egui::Id::unique("close-during-contribution"))
                    .show(ctx, |ui| {
                        ui.heading("This device is contributing");
                        ui.label("The server queue will keep running.");
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Keep open").clicked() {
                                ui.close();
                            }
                            let finish = ui.button("Finish and close");
                            if focus {
                                finish.request_focus();
                            }
                            if finish.clicked() {
                                self.close_after(WorkerLifecycle::drain);
                            }
                            if ui.button("Stop and close").clicked() {
                                self.close_after(WorkerLifecycle::stop);
                            }
                        });
                    });
                if matches!(self.close, Close::Confirm { .. }) && response.should_close() {
                    self.close = Close::Open;
                }
            }
            Close::AfterSettlement => {
                egui::Modal::new(egui::Id::unique("close-after-contribution")).show(ctx, |ui| {
                    ui.heading(if shutdown == WorkerShutdown::Stop {
                        "Stopping this device’s worker"
                    } else {
                        "Finishing contribution"
                    });
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("CRFty will close once this device’s worker settles.");
                    });
                    if shutdown != WorkerShutdown::Stop && ui.button("Stop and close").clicked() {
                        self.close_after(WorkerLifecycle::stop);
                    }
                });
            }
            Close::Open | Close::Ready => {}
        }
    }

    pub(super) fn controls(&mut self, ui: &mut egui::Ui, client: Option<&Arc<Client>>) -> bool {
        if let Some(worker) = &self.worker {
            let snapshot = &worker.snapshot;
            ui.label(match snapshot.shutdown {
                WorkerShutdown::Running => phase(snapshot.phase),
                WorkerShutdown::Drain => "Finishing contribution",
                WorkerShutdown::Stop => "Stopping this device’s worker",
            });
            ui.menu_button("Contribution controls", |ui| {
                if secondary(
                    ui,
                    snapshot.shutdown == WorkerShutdown::Running,
                    "Finish and stop contributing",
                    "Finish this device’s current file and take no more files",
                )
                .clicked()
                {
                    worker.lifecycle.drain();
                    ui.close();
                }
                if secondary(
                    ui,
                    snapshot.shutdown != WorkerShutdown::Stop,
                    "Stop contributing now",
                    "Cancel this device’s current work and take no more files",
                )
                .clicked()
                {
                    worker.lifecycle.stop();
                    ui.close();
                }
            });
        } else if let Some(client) = client {
            let label = if self.unavailable {
                ui.colored_label(palette(ui).warning, "Contribution unavailable");
                "Retry contribution"
            } else {
                "Contribute"
            };
            if secondary(
                ui,
                self.close == Close::Open,
                label,
                "Check media tools and let this device encode separate queued videos",
            )
            .clicked()
            {
                self.start(ui.ctx(), Arc::clone(client));
                return true;
            }
        }
        false
    }

    pub(super) fn has_details(&self) -> bool {
        self.worker.is_some() || self.failure.is_some()
    }

    pub(super) fn active_run(&self) -> Option<crfty_core::RunId> {
        self.worker.as_ref().and_then(|worker| worker.snapshot.run)
    }

    pub(super) fn details(&self, ui: &mut egui::Ui, page: &QueueView, disconnected: bool) {
        ui.heading("This device");
        if let Some(worker) = &self.worker {
            let snapshot = &worker.snapshot;
            let status = if snapshot.phase == WorkerPhase::Idle {
                idle_reason(page, disconnected)
            } else {
                phase(snapshot.phase)
            };
            ui.label(status);
            if let Some(run) = snapshot.run {
                if let Some(active) = page.queue.active.iter().find(|active| active.run_id == run) {
                    ui.label(&active.row.name);
                }
                ui.label(format!("Run {}", run.0));
            }
            if let Some(progress) = &snapshot.progress {
                show_progress(ui, progress);
            }
        } else {
            ui.label("Contribution is off.");
        }
        if let Some(failure) = &self.failure {
            ui.separator();
            let phase = phase(failure.phase);
            let heading = failure.run.map_or_else(
                || format!("Last failure · {phase}"),
                |run| format!("Last failure · Run {} · {phase}", run.0),
            );
            ui.colored_label(palette(ui).warning, heading);
            ui.label(&failure.message);
            if let Some(progress) = &failure.progress {
                show_progress(ui, progress);
            }
            if failure.run.is_some() {
                ui.label("To retry this file, select it in the server queue.");
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.lifecycle.stop();
    }
}

fn phase(phase: WorkerPhase) -> &'static str {
    match phase {
        WorkerPhase::Starting => "Starting contribution",
        WorkerPhase::OpeningScratch => "Opening worker scratch space",
        WorkerPhase::VerifyingTools => "Verifying media tools",
        WorkerPhase::Registering => "Connecting this device",
        WorkerPhase::Idle => "Contributing · Idle",
        WorkerPhase::Downloading => "Downloading input",
        WorkerPhase::Searching => "Searching quality on this device",
        WorkerPhase::Encoding => "Encoding on this device",
        WorkerPhase::Uploading => "Uploading output",
        WorkerPhase::Settling => "Waiting for server settlement",
        WorkerPhase::Waiting => "Waiting for the server’s next step",
        WorkerPhase::Stopped => "Contribution stopped",
        WorkerPhase::Failed => "Contribution failed",
    }
}

fn idle_reason(page: &QueueView, disconnected: bool) -> &'static str {
    if disconnected {
        "Waiting for work. Server queue status is unavailable."
    } else if page.health != Health::Ready {
        "Waiting for the server queue to become available."
    } else if page.queue.pending == 0 {
        "Waiting for work. The server queue has no pending files."
    } else {
        match page.queue.session {
            SessionState::Idle => "Waiting for work. Start the server queue to assign more files.",
            SessionState::StopAfterCurrent | SessionState::ForceStopping => {
                "The server queue is finishing assigned work."
            }
            SessionState::Running
                if page.queue.offset == 0
                    && page
                        .queue
                        .rows
                        .iter()
                        .find(|row| row.status == Status::Queued)
                        .is_some_and(|row| row.operation == Operation::Analyze) =>
            {
                "The next queued job is Analysis and runs on the server."
            }
            SessionState::Running => {
                "Waiting for an eligible conversion. The server assigns whole files in queue order."
            }
        }
    }
}

fn show_progress(ui: &mut egui::Ui, progress: &WorkerProgress) {
    match progress {
        WorkerProgress::Transfer {
            bytes: transferred,
            total_bytes,
        } => {
            ui.label(format!(
                "{} of {}",
                bytes(*transferred),
                bytes(*total_bytes)
            ));
        }
        WorkerProgress::Search { completed_trials } => {
            ui.label(format!("Completed trials · {completed_trials}"));
        }
        WorkerProgress::Encode { frame, position } => {
            let position_ms = position.as_millis().try_into().unwrap_or(u64::MAX);
            ui.label(format!(
                "Frame {frame} · {} processed",
                duration(position_ms)
            ));
        }
    }
}

#[cfg(test)]
mod tests;

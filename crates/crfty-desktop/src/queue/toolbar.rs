use crate::ui::{controls::SplitButton, keys};
use crfty_core::{QueueActions, RunId, StartBlocker, ToolAvailability};
use eframe::egui::{self, RichText};
use fastframe_ui::MenuItem;

use super::{
    Add, AnalysisIntent, DRAIN_HINT, DRAIN_LABEL, DRAIN_STATUS, Operation, QueueCommand,
    QueueSummary, QueueView, SessionCommand, SessionState, View, operation, queue_command, session,
};
use crate::{
    app::Actions,
    runtime::Model,
    ui::{landing, palette, primary, secondary},
};

impl QueueView {
    pub(super) fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        model: &Model,
        summary: &QueueSummary,
        actions: &mut Actions,
        start_requested: bool,
    ) {
        let queue = &model.read.snapshot.durable.queue;
        let control = model.writable() && actions.can_control();
        let selectable = model.writable() && actions.can_use_files();
        let idle = model.read.session == SessionState::Idle;
        let pending_count = summary.pending;
        let discovering = matches!(model.read.tools, ToolAvailability::Discovering { .. });
        let blocker = (idle && model.writable() && !discovering)
            .then(|| model.read.tools.blocking_summary())
            .flatten();
        let settling = idle && !summary.active.is_empty();

        if selectable && self.edit.is_none() && self.confirm.is_none() && self.review.is_none() {
            let dropped: Vec<_> = ui.input(|input| {
                input
                    .raw
                    .dropped_files
                    .iter()
                    .map(|file| file.path().to_path_buf())
                    .collect()
            });
            if !dropped.is_empty() && ui.memory(|memory| memory.top_modal_layer().is_none()) {
                self.add(ui, actions, model, Add::Dropped(dropped));
            } else if keys::pressed(ui, keys::FOLDERS) {
                self.add(ui, actions, model, Add::Folders);
            } else if keys::pressed(ui, keys::FILES) {
                self.add(ui, actions, model, Add::Files);
            }
        }

        if !queue.is_empty() || !idle {
            ui.horizontal(|ui| {
                let mut counts = format!("{pending_count} pending");
                if pending_count != queue.len() {
                    counts.push_str(&format!(" · {} total", queue.len()));
                }
                if summary.failed > 0 {
                    counts.push_str(&format!(" · {} failed", summary.failed));
                }
                landing::section(ui, View::Queue, "Queue", &counts);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if idle {
                        let enabled = control && summary.actions.start.is_ok();
                        let start_hint =
                            keys::hint(ui, keys::START, "Process pending files in order");
                        let hint = match summary.actions.start {
                            Err(StartBlocker::NothingPending) => {
                                "Add files or retry a finished item first."
                            }
                            Err(StartBlocker::Settling) => {
                                "Waiting for the interrupted run to finish."
                            }
                            Err(StartBlocker::ToolsDiscovering) => "Checking media tool locations.",
                            Ok(())
                            | Err(StartBlocker::SessionActive | StartBlocker::ToolsMissing) => {
                                blocker.as_deref().unwrap_or(&start_hint)
                            }
                        };
                        if primary(ui, enabled, "Start queue", hint).clicked()
                            || (enabled
                                && self.edit.is_none()
                                && self.confirm.is_none()
                                && self.review.is_none()
                                && start_requested)
                        {
                            session(ui, actions, SessionCommand::Start);
                        }
                    } else {
                        self.stop_controls(ui, actions, model, &summary.actions, control);
                    }
                    let more = crate::ui::tool(
                        ui,
                        fastframe_ui::Icon::Ellipsis,
                        "More",
                        "Queue cleanup",
                        true,
                        false,
                    );
                    egui::Popup::menu(&more).show(|ui| {
                        if secondary(
                            ui,
                            control && summary.actions.clear_completed,
                            "Clear completed",
                            "Remove finished items except failed and interrupted ones. Files stay on disk.",
                        )
                        .clicked()
                        {
                            queue_command(ui, actions, QueueCommand::ClearCompleted);
                            ui.close();
                        }
                        if secondary(
                            ui,
                            control && summary.actions.clear,
                            "Clear queue…",
                            "Remove all items when the queue is idle. Files stay on disk.",
                        )
                        .clicked()
                        {
                            self.confirm =
                                Some(QueueCommandConfirmation::Clear(model.queue_revision));
                            ui.close();
                        }
                    });
                });
            });
        } else {
            landing::heading(ui, View::Queue, "Queue");
        }
        self.replacement_warning(ui, queue, summary.replacements);
        if let Some(reason) = blocker {
            egui::Frame::group(ui.style())
                .fill(palette(ui).surface)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(palette(ui).warning, "Media tools needed");
                        ui.label(reason);
                        if secondary(
                            ui,
                            control,
                            "Recheck tools",
                            "Look for installed tools again. Choose locations in Settings.",
                        )
                        .clicked()
                        {
                            actions.recheck_tools(ui.ctx(), View::Queue);
                        }
                    });
                });
        } else if discovering {
            ui.label("Checking media tool locations…");
        } else if settling {
            ui.label("Settling the interrupted run");
        }

        if queue.is_empty() {
            crate::ui::empty(
                ui,
                fastframe_ui::Icon::Folder,
                "Drop videos or folders here",
                "Add videos to the queue or open Analysis to preview savings first.",
            );
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() * 0.5 - 158.0).max(0.0));
                self.add_controls(ui, actions, model, true);
            });
        }
    }

    pub(super) fn add_controls(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        model: &Model,
        empty: bool,
    ) {
        let selectable = model.writable() && actions.can_use_files();
        let button = SplitButton {
            label: "Add files…",
            tip: &keys::hint(ui, keys::FILES, "Add video files"),
            primary: empty,
            enabled: selectable,
            main_enabled: true,
            menu_label: "Add options",
            menu_tip: &keys::hint(ui, keys::FOLDERS, "Add folders"),
        };
        if button.show(ui, |menu| {
            if menu
                .add(MenuItem::new("Add folders…").shortcut(keys::FOLDERS))
                .clicked()
            {
                self.add(menu.ui(), actions, model, Add::Folders);
            }
        }) {
            self.add(ui, actions, model, Add::Files);
        }
        let intent = match self.intent {
            AnalysisIntent::ReuseIfFresh => "reuse analysis",
            AnalysisIntent::Refresh => "search again",
        };
        ui.menu_button(
            (
                format!("{} · {intent}", operation(self.operation)),
                crate::ui::chevron(),
            ),
            |ui| {
                ui.strong("New items");
                ui.radio_value(&mut self.operation, Operation::Convert, "Convert")
                    .on_hover_text("Find a quality setting and encode the video.");
                ui.radio_value(&mut self.operation, Operation::Analyze, "Analyze")
                    .on_hover_text(
                        "Find a quality setting and predict output size without encoding.",
                    );
                ui.separator();
                ui.radio_value(
                    &mut self.intent,
                    AnalysisIntent::ReuseIfFresh,
                    "Reuse eligible results",
                )
                .on_hover_text("Skip the quality search when an applicable result exists.");
                ui.radio_value(&mut self.intent, AnalysisIntent::Refresh, "Search again")
                    .on_hover_text("Run a new quality search even if one is available.");
            },
        )
        .response
        .on_hover_text("Choose how to process newly added files. Existing items stay unchanged.");
    }

    fn stop_controls(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        model: &Model,
        allowed: &QueueActions,
        control: bool,
    ) {
        if model.read.session == SessionState::ForceStopping {
            ui.spinner();
            ui.label("Stopping");
            return;
        }
        let running = model.read.session == SessionState::Running;
        let button = SplitButton {
            label: if running { DRAIN_LABEL } else { DRAIN_STATUS },
            tip: DRAIN_HINT,
            primary: false,
            enabled: control && (allowed.stop_after_current || allowed.force_stop),
            main_enabled: allowed.stop_after_current,
            menu_label: "Stop options",
            menu_tip: "Interrupt active jobs",
        };
        if button.show(ui, |menu| {
            if menu
                .add(MenuItem::new("Force stop…").destructive())
                .clicked()
            {
                self.confirm = Some(QueueCommandConfirmation::ForceStop(
                    model.read.snapshot.durable.active_run_ids().collect(),
                ));
            }
        }) {
            session(ui, actions, SessionCommand::StopAfterCurrent);
        }
    }

    pub(super) fn confirm_action(
        &mut self,
        ui: &egui::Ui,
        model: &Model,
        allowed: &QueueActions,
        actions: &mut Actions,
    ) {
        let Some(action) = &self.confirm else { return };
        let (title, description, label) = match action {
            QueueCommandConfirmation::Clear(version)
                if *version == model.queue_revision && allowed.clear =>
            {
                (
                    "Clear the queue?",
                    "Remove all pending and finished items. Files stay on disk.",
                    "Clear queue",
                )
            }
            QueueCommandConfirmation::ForceStop(runs)
                if allowed.force_stop
                    && runs
                        .iter()
                        .copied()
                        .eq(model.read.snapshot.durable.active_run_ids()) =>
            {
                (
                    "Force stop now?",
                    "Interrupt active work. Unfinished work may be lost.",
                    "Force stop",
                )
            }
            QueueCommandConfirmation::CancelRun(run_id)
                if model
                    .read
                    .snapshot
                    .durable
                    .can_cancel_run(&model.read.session, *run_id) =>
            {
                (
                    "Cancel this file?",
                    "Interrupt this job. The queue can continue processing other files.",
                    "Cancel file",
                )
            }
            _ => {
                self.confirm = None;
                return;
            }
        };
        let response = egui::Modal::new(egui::Id::unique("queue-confirm")).show(ui.ctx(), |ui| {
            ui.heading(title);
            ui.label(description);
            ui.horizontal(|ui| {
                let back = if matches!(action, QueueCommandConfirmation::CancelRun(_)) {
                    "Keep running"
                } else {
                    "Cancel"
                };
                if ui.button(back).clicked() {
                    ui.close();
                }
                if ui
                    .add_enabled(
                        model.writable() && actions.can_control(),
                        egui::Button::new(RichText::new(label).color(palette(ui).danger)),
                    )
                    .clicked()
                {
                    match action {
                        QueueCommandConfirmation::Clear(_) => {
                            queue_command(ui, actions, QueueCommand::Clear)
                        }
                        QueueCommandConfirmation::ForceStop(_) => {
                            session(ui, actions, SessionCommand::ForceStop)
                        }
                        QueueCommandConfirmation::CancelRun(run_id) => {
                            session(ui, actions, SessionCommand::CancelRun { run_id: *run_id });
                        }
                    }
                    ui.close();
                }
            });
        });
        if response.should_close() {
            self.confirm = None;
        }
    }
}

pub(super) enum QueueCommandConfirmation {
    Clear(u64),
    ForceStop(Vec<RunId>),
    CancelRun(RunId),
}

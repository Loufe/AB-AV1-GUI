use crate::ui::keys;
use crfty_core::RunId;
use eframe::egui::{self, RichText};

use super::{
    Add, AnalysisIntent, DRAIN_HINT, DRAIN_LABEL, DRAIN_STATUS, Operation, QueueCommand, QueueView,
    SessionCommand, SessionState, View, clearable, operation, pending, queue_command, session,
};
use crate::{
    app::Actions,
    runtime::Model,
    ui::{palette, primary, secondary, section},
};

impl QueueView {
    pub(super) fn toolbar(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        let queue = &model.snapshot.durable.queue;
        let control = model.writable() && actions.can_control();
        let selectable = model.writable() && actions.can_use_files();
        let idle = model.session == SessionState::Idle;
        let pending_count = queue.iter().filter(|item| pending(item)).count();
        let blocker = (idle && model.writable())
            .then(|| model.tools.blocking_summary())
            .flatten();
        let settling = idle && model.snapshot.durable.has_active_item();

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
                let mut summary = format!("{pending_count} pending");
                if pending_count != queue.len() {
                    summary.push_str(&format!(" · {} total", queue.len()));
                }
                let errors = queue
                    .iter()
                    .filter(|item| {
                        matches!(
                            item.state,
                            super::QueueItemState::Finished(super::ItemOutcome::Failed(_))
                        )
                    })
                    .count();
                if errors > 0 {
                    summary.push_str(&format!(" · {errors} failed"));
                }
                section(ui, "Queue", &summary);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if idle {
                        let enabled =
                            control && pending_count > 0 && blocker.is_none() && !settling;
                        let start_hint =
                            keys::hint(ui, keys::START, "Process pending files in order");
                        let hint = if pending_count == 0 {
                            "Add files or retry a finished item first."
                        } else if settling {
                            "Waiting for the interrupted run to finish."
                        } else {
                            blocker.as_deref().unwrap_or(&start_hint)
                        };
                        if primary(ui, enabled, "Start queue", hint).clicked()
                            || (enabled
                                && self.edit.is_none()
                                && self.confirm.is_none()
                                && self.review.is_none()
                                && keys::pressed(ui, keys::START))
                        {
                            session(ui, actions, SessionCommand::Start);
                        }
                    } else {
                        self.stop_controls(ui, actions, model, control);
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
                            control && queue.iter().any(clearable),
                            "Clear completed",
                            "Remove finished items except failures. Files stay on disk.",
                        )
                        .clicked()
                        {
                            queue_command(ui, actions, QueueCommand::ClearCompleted);
                            ui.close();
                        }
                        if secondary(
                            ui,
                            control && idle,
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
        }
        self.replacement_warning(ui, queue);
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
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x *= 0.25;
            let button = if empty { primary } else { secondary };
            if button(
                ui,
                selectable,
                "Add files…",
                &keys::hint(ui, keys::FILES, "Add video files"),
            )
            .clicked()
            {
                self.add(ui, actions, model, Add::Files);
            }
            ui.add_enabled_ui(selectable, |ui| {
                ui.menu_button(crate::ui::chevron(), |ui| {
                    if ui
                        .button("Add folders…")
                        .on_hover_text(ui.ctx().format_shortcut(&keys::FOLDERS))
                        .clicked()
                    {
                        self.add(ui, actions, model, Add::Folders);
                        ui.close();
                    }
                })
                .response
                .accessible_name("Add options")
                .on_hover_text(keys::hint(ui, keys::FOLDERS, "Add folders"));
            });
        });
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
        control: bool,
    ) {
        if model.session == SessionState::ForceStopping {
            ui.spinner();
            ui.label("Stopping");
            return;
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x *= 0.25;
            let running = model.session == SessionState::Running;
            let label = if running { DRAIN_LABEL } else { DRAIN_STATUS };
            // The session controls flow from the right edge of the toolbar.
            ui.add_enabled_ui(control, |ui| {
                ui.menu_button(crate::ui::chevron(), |ui| {
                    if ui
                        .button(RichText::new("Force stop…").color(palette(ui).danger))
                        .clicked()
                    {
                        self.confirm = Some(QueueCommandConfirmation::ForceStop(
                            model.snapshot.durable.active_run_ids().collect(),
                        ));
                        ui.close();
                    }
                })
                .response
                .accessible_name("Stop options")
                .on_hover_text("Interrupt active jobs");
            });
            if secondary(ui, control && running, label, DRAIN_HINT).clicked() {
                session(ui, actions, SessionCommand::StopAfterCurrent);
            }
        });
    }

    pub(super) fn confirm_action(&mut self, ui: &egui::Ui, model: &Model, actions: &mut Actions) {
        let Some(action) = &self.confirm else { return };
        let (title, description, label) = match action {
            QueueCommandConfirmation::Clear(version)
                if *version == model.queue_revision && model.session == SessionState::Idle =>
            {
                (
                    "Clear the queue?",
                    "Remove all pending and finished items. Files stay on disk.",
                    "Clear queue",
                )
            }
            QueueCommandConfirmation::ForceStop(runs)
                if matches!(
                    model.session,
                    SessionState::Running | SessionState::StopAfterCurrent
                ) && runs
                    .iter()
                    .copied()
                    .eq(model.snapshot.durable.active_run_ids()) =>
            {
                (
                    "Force stop now?",
                    "Interrupt active work. Unfinished work may be lost.",
                    "Force stop",
                )
            }
            QueueCommandConfirmation::CancelRun(run_id)
                if model
                    .snapshot
                    .durable
                    .can_cancel_run(&model.session, *run_id) =>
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

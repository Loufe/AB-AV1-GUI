use crfty_core::{
    DISPLAY_PAGE_SIZE, Operation, RetryAction, SessionState,
    queue_projection::{QueuePage, Status, Tools},
};
use crfty_network::wire::{AddStatus, Health, QueueEdit, Request};
use eframe::egui;
use fastframe_ui::Table;
use std::sync::Arc;

use super::{Controller, Notice, contribution::Contribution};
use crate::{
    app::{View, chrome},
    display::phase,
    queue::{
        DRAIN_HINT, DRAIN_LABEL, DRAIN_STATUS, progress,
        rows::{self, Rows},
    },
    ui::{Density, inspector, keys, landing, palette, primary, secondary, table},
};

pub(crate) struct Window {
    contribution: Contribution,
    pub(super) controller: Controller,
    show_worker: bool,
}

impl Window {
    pub(crate) fn new(
        ctx: &egui::Context,
        controller: Controller,
        name: String,
        contribute: bool,
    ) -> Self {
        Density::default().apply(ctx);
        let mut contribution = Contribution::new(name);
        if contribute && let Some(client) = controller.contribution_client() {
            contribution.start(ctx, Arc::clone(client));
        }
        Self {
            contribution,
            controller,
            show_worker: contribute,
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context) {
        self.contribution.poll(ctx);
        let quit = ctx.input_mut(|input| input.consume_shortcut(&keys::QUIT));
        self.contribution.request_close(ctx, quit);
        self.controller.poll(ctx);
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui) {
        let controller = &mut self.controller;
        let start_requested = controller.workspace.view == View::Queue && keys::start_requested(ui);
        if controller.browser.is_none() {
            egui::Panel::top("remote-navigation").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Server");
                    let key = chrome::navigation_shortcut(ui, controller.workspace.view);
                    if let Some(view) =
                        chrome::navigation_buttons(ui, controller.workspace.view).or(key)
                    {
                        controller.workspace.navigate(view);
                        ui.ctx().request_repaint();
                    }
                    chrome::theme_button(ui);
                    if controller.requests.busy() {
                        ui.spinner();
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if self
                        .contribution
                        .controls(ui, controller.contribution_client())
                    {
                        self.show_worker = true;
                    }
                    if self.contribution.has_details() {
                        if controller.workspace.view == View::Queue {
                            ui.toggle_value(&mut self.show_worker, "Worker details");
                        } else if ui.button("Worker details").clicked() {
                            self.show_worker = true;
                            controller.workspace.navigate(View::Queue);
                        }
                    }
                });
            });
        }
        self.contribution.close_dialog(ui.ctx());
        let frame = egui::Frame::central_panel(ui.style())
            .inner_margin(Density::current(ui.ctx()).margin());
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let colors = palette(ui);
            if let Some(message) = controller.disconnected.clone() {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(colors.warning, format!("Disconnected · {message}"));
                    if secondary(
                        ui,
                        !controller.requests.busy(),
                        "Reconnect",
                        "Refresh the queue without resending commands",
                    )
                    .clicked()
                    {
                        controller.submit(
                            ui.ctx(),
                            Request::View {
                                offset: controller.page.queue.offset,
                            },
                        );
                    }
                });
            }
            if let Some(notice) = &controller.notice {
                let (color, text) = match notice {
                    Notice::Success(text) => (colors.success, text),
                    Notice::Warning(text) => (colors.warning, text),
                };
                let dismiss = ui.horizontal_wrapped(|ui| {
                    ui.colored_label(color, text);
                    ui.small_button("Dismiss").clicked()
                });
                if dismiss.inner {
                    controller.notice = None;
                }
            }
            if let Some(browser) = &mut controller.browser {
                let busy = controller.requests.busy();
                if secondary(ui, !busy, "Cancel", "Return to the previous view").clicked() {
                    controller.browser = None;
                } else if let Some(request) = ui.add_enabled_ui(!busy, |ui| browser.show(ui)).inner
                {
                    controller.submit(ui.ctx(), request);
                }
                return;
            }
            if controller.page.health == Health::Degraded {
                ui.colored_label(
                    colors.warning,
                    "The server couldn’t load the queue. History, Statistics and privacy settings are available.",
                );
                let view = controller.workspace.view;
                if !super::available_when_degraded(view) {
                    landing::heading(ui, view, view.label());
                    if secondary(
                        ui,
                        true,
                        "Browse History",
                        "View recorded results on the server",
                    )
                    .clicked()
                    {
                        controller.workspace.navigate(View::History);
                        ui.ctx().request_repaint();
                    }
                    if controller.workspace.view == View::Queue
                        && self.show_worker
                        && self.contribution.has_details()
                    {
                        self.contribution.details(
                            ui,
                            &controller.page,
                            controller.disconnected.is_some(),
                        );
                    }
                    return;
                }
            }
            let ready = controller.available() && controller.can_query(controller.workspace.view);
            let request = match controller.workspace.view {
                View::Queue => queue(
                    ui,
                    controller,
                    ready,
                    &self.contribution,
                    self.show_worker,
                    start_requested,
                ),
                View::Analysis => controller.workspace.analysis.show(
                    ui,
                    ready,
                    !matches!(
                        controller.page.queue.tools,
                        Tools::Discovering | Tools::Missing
                    ),
                    &mut controller.browser,
                ),
                View::History => {
                    if controller.workspace.history.show(ui, ready) {
                        controller.workspace.refresh = true;
                        ui.ctx().request_repaint();
                    }
                    None
                }
                View::Statistics => controller.workspace.statistics(ui, ready),
                View::Settings => controller.workspace.settings(
                    ui,
                    ready,
                    super::processing_lock(&controller.page),
                ),
            };
            if let Some(browser) = &controller.browser {
                controller.submit(ui.ctx(), browser.browse(0));
            } else if let Some(action) = request {
                controller.submit(ui.ctx(), action);
            }
        });
    }
}

fn queue(
    ui: &mut egui::Ui,
    controller: &mut Controller,
    ready: bool,
    contribution: &Contribution,
    show_worker: bool,
    start_requested: bool,
) -> Option<Request> {
    let colors = palette(ui);
    let can_start = ready && controller.allows(&Request::Start);
    let can_drain = ready && controller.allows(&Request::Drain);
    let page = &controller.page;
    let view = &page.queue;
    let adding = page.add == Some(AddStatus::Running);
    let mut request = None;
    let status = match view.session {
        SessionState::Idle => "Idle",
        SessionState::Running => "Running",
        SessionState::StopAfterCurrent => DRAIN_STATUS,
        SessionState::ForceStopping => "Stopping",
    };
    ui.horizontal_wrapped(|ui| {
        landing::section(
            ui,
            View::Queue,
            "Remote queue",
            &format!("{status} · {} pending · {} total", view.pending, view.total),
        );
        let browser = super::browser::Browser::default();
        if secondary(
            ui,
            ready && !adding,
            "Add from server…",
            "Choose a server file or folder and its output folder",
        )
        .clicked()
        {
            controller.browser = Some(browser);
            return;
        }
        if view.session == SessionState::Idle {
            let enabled = can_start;
            let hint = keys::hint(ui, keys::START, "Process pending files on the server");
            if primary(ui, enabled, "Start queue", &hint).clicked() || (enabled && start_requested)
            {
                request = Some(Request::Start);
            }
        } else if view.session == SessionState::Running
            && secondary(ui, can_drain, DRAIN_LABEL, DRAIN_HINT).clicked()
        {
            request = Some(Request::Drain);
        }
    });
    let message = match page.health {
        Health::Starting => Some("Starting the server engine…"),
        Health::Reconnecting => Some("Restoring the server queue…"),
        Health::Unavailable | Health::Degraded => {
            Some("Check the engine on the server. Queue controls are unavailable.")
        }
        Health::Ready => match view.tools {
            Tools::Discovering => Some("Checking media tool locations on the server…"),
            Tools::Missing => Some("Install or configure the media tools on the server."),
            Tools::Failed => {
                Some("Server media tool verification failed. Check the tools before restarting.")
            }
            _ => None,
        },
    };
    if let Some(message) = message {
        ui.colored_label(colors.warning, message);
    }
    if adding {
        ui.label("Adding the selection on the server…");
    }
    progress::show(ui, &view.active, "Server", contribution.active_run());
    if view.total == 0 {
        ui.label("Choose Add from server to queue a video or folder.");
    } else {
        ui.horizontal_wrapped(|ui| {
            let view = &controller.page.queue;
            if let Some(offset) = crate::ui::pager::offset(ui, view.offset, view.total, ready) {
                request = Some(Request::View { offset });
            }
            if let Some(cancel) = cancel_selected(ui, controller, ready) {
                request = Some(cancel);
            }
            if let Some(action) = queue_controls(ui, &mut controller.workspace, view, ready) {
                request = Some(action);
            }
        });
    }
    let page = &controller.page;
    let view = &page.queue;
    let selected = controller
        .workspace
        .queue
        .selection
        .cursor()
        .and_then(|id| view.rows.iter().find(|row| row.id == id))
        .filter(|row| row.status == Status::Active || row.blocked_by.is_some());
    let show_worker = show_worker && contribution.has_details();
    if selected.is_some() || show_worker {
        inspector::show(ui, "remote-queue-details", 540., 6., |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if show_worker {
                    contribution.details(ui, page, controller.disconnected.is_some());
                }
                if let Some(row) = selected {
                    if show_worker {
                        ui.separator();
                    }
                    ui.heading(&row.name);
                    if let Some(active) = view.active.iter().find(|active| active.row.id == row.id) {
                        ui.label(format!("Run {} · {}", active.run_id.0, phase(active.progress.phase)));
                    }
                    if let Some(run) = row.blocked_by {
                        ui.colored_label(
                            palette(ui).warning,
                            format!(
                                "Before retrying, confirm on the server that worker run {} has stopped.",
                                run.0
                            ),
                        );
                    }
                }
            });
        });
    }
    if view.total > 0 {
        let columns = rows::columns();
        let response = table(ui, Table::new(&mut controller.workspace.queue, &columns))
            .id_salt("remote-queue")
            .accessibility_label("Conversion queue")
            .max_height(ui.available_height())
            .show(ui, &mut Rows::Remote(view));
        controller.workspace.queue_id = Some(response.response.id);
        landing::finish(ui, View::Queue, &response.response);
        if let Some(id) = controller.workspace.reveal
            && let Some(index) = view.rows.iter().position(|row| row.id == id)
        {
            controller.workspace.reveal = None;
            controller.workspace.queue.selection.set([id]);
            response.scroll_to_row(ui, index, None);
            ui.ctx().request_repaint();
        }
    }
    request
}

fn cancel_selected(ui: &mut egui::Ui, controller: &Controller, ready: bool) -> Option<Request> {
    let selected = controller.workspace.queue.selection.cursor()?;
    let active = controller
        .page
        .queue
        .active
        .iter()
        .find(|active| active.row.id == selected)?;
    let cancel = Request::CancelRun {
        run_id: active.run_id,
    };
    let enabled = ready && controller.allows(&cancel);
    let mut confirmed = false;
    ui.push_id(active.run_id, |ui| {
        ui.add_enabled_ui(enabled, |ui| {
            ui.menu_button("Cancel this file…", |ui| {
                ui.label(format!(
                    "Stop {}? Other jobs will continue.",
                    active.row.name
                ));
                // An open menu does not inherit the disabled state of its button.
                if secondary(ui, enabled, "Stop this file", "Cancel only this run").clicked() {
                    confirmed = true;
                    ui.close();
                }
            });
        });
    });
    confirmed.then_some(cancel)
}

fn queue_controls(
    ui: &mut egui::Ui,
    workspace: &mut super::Workspace,
    view: &QueuePage,
    ready: bool,
) -> Option<Request> {
    if workspace.confirm_clear {
        ui.label("Remove all completed jobs from the server queue?");
        if secondary(ui, true, "Cancel", "Keep completed jobs").clicked() {
            workspace.confirm_clear = false;
        }
        if secondary(
            ui,
            ready && view.actions.clear_completed,
            "Clear completed",
            "Leave History and media files untouched",
        )
        .clicked()
        {
            workspace.confirm_clear = false;
            return Some(Request::Edit(QueueEdit::ClearCompleted));
        }
        return None;
    }
    if secondary(
        ui,
        ready && view.actions.clear_completed,
        "Clear completed…",
        "Remove completed items from all pages of the queue",
    )
    .clicked()
    {
        workspace.confirm_clear = true;
    }
    let id = workspace.queue.selection.cursor()?;
    let row = view.rows.iter().find(|row| row.id == id)?;
    let actions = row.actions;
    let focused = workspace
        .queue_id
        .is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
    if row.status == Status::Active {
        return None;
    }
    let removable = ready && actions.remove;
    if secondary(
        ui,
        removable,
        "Remove selected",
        &keys::hint(ui, keys::REMOVE, "Remove this item from the server queue"),
    )
    .clicked()
        || (focused && removable && keys::pressed(ui, keys::REMOVE))
    {
        return Some(Request::Edit(QueueEdit::Remove { id }));
    }
    if row.status == Status::Queued {
        for (label, key, up) in [
            ("Move up", keys::UP, true),
            ("Move down", keys::DOWN, false),
        ] {
            let movable = ready && actions.can_move(up);
            if secondary(
                ui,
                movable,
                label,
                &keys::hint(ui, key, "Reorder this pending job"),
            )
            .clicked()
                || (focused && movable && keys::pressed(ui, key))
            {
                return Some(Request::Edit(QueueEdit::Move { id, up }));
            }
        }
        let (operation, label) = match row.operation {
            Operation::Convert => (Operation::Analyze, "Change to Analyze"),
            Operation::Analyze => (Operation::Convert, "Change to Convert"),
        };
        if secondary(
            ui,
            ready && actions.change_to == Some(operation),
            label,
            "Change this job while idle. To choose an output folder, select Convert in Analysis.",
        )
        .clicked()
        {
            return Some(Request::Edit(QueueEdit::Operation { id, operation }));
        }
    } else if let RetryAction::AlreadyQueued { id, index } = actions.retry {
        if crate::queue::show_existing(ui, ready) {
            workspace.reveal = Some(id.0);
            if !view.rows.iter().any(|row| row.id == id.0) {
                return Some(Request::View {
                    offset: index / DISPLAY_PAGE_SIZE * DISPLAY_PAGE_SIZE,
                });
            }
        }
    } else if secondary(
        ui,
        ready && actions.retry == RetryAction::Available,
        "Retry",
        "Queue another attempt for this file",
    )
    .clicked()
    {
        return Some(Request::Edit(QueueEdit::Retry { id }));
    }
    None
}

impl eframe::App for Window {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.render(ui);
    }
}

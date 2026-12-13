use crfty_network::wire::{Health, PAGE_SIZE, Request, Session, Tools};
use eframe::egui;
use fastframe_ui::{Table, TableState};

use super::{Controller, Notice};
use crate::{
    queue::{
        progress,
        rows::{self, Rows},
    },
    ui::{Density, keys, palette, primary, secondary, section, table},
};

pub(crate) struct Window {
    controller: Controller,
    table: TableState,
}

impl Window {
    pub(crate) fn new(ctx: &egui::Context, controller: Controller) -> Self {
        Density::default().apply(ctx);
        Self {
            controller,
            table: TableState::default(),
        }
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui) {
        let frame = egui::Frame::central_panel(ui.style())
            .inner_margin(Density::current(ui.ctx()).margin());
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            let controller = &mut self.controller;
            let colors = palette(ui);
            if let Some(message) = controller.disconnected.clone() {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(colors.warning, format!("Disconnected · {message}"));
                    if secondary(
                        ui,
                        controller.task.is_none(),
                        "Reconnect",
                        "Refresh the queue without resending commands",
                    )
                    .clicked()
                    {
                        controller.submit(
                            ui.ctx(),
                            Request::View {
                                offset: controller.page.offset,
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
                let busy = controller.task.is_some();
                if secondary(ui, !busy, "Cancel", "Return to the queue").clicked() {
                    controller.browser = None;
                } else if let Some(request) = ui.add_enabled_ui(!busy, |ui| browser.show(ui)).inner
                {
                    controller.submit(ui.ctx(), request);
                }
                return;
            }
            let view = &controller.page;
            let mut request = None;
            let status = match view.session {
                Session::Idle => "Idle",
                Session::Running => "Running",
                Session::Draining => "Stopping after file",
                Session::Stopping => "Stopping",
            };
            ui.horizontal_wrapped(|ui| {
                section(
                    ui,
                    "Remote queue",
                    &format!("{status} · {} pending · {} total", view.pending, view.total),
                );
                let browser = super::browser::Browser::default();
                if secondary(
                    ui,
                    controller.allows(&browser.browse(0)),
                    "Add from server…",
                    "Choose a server file or folder and its output folder",
                )
                .clicked()
                {
                    request = Some(browser.browse(0));
                    return;
                }
                if view.session == Session::Idle {
                    let enabled = controller.allows(&Request::Start);
                    let hint = keys::hint(ui, keys::START, "Process pending files on the server");
                    if primary(ui, enabled, "Start queue", &hint).clicked()
                        || (enabled && keys::pressed(ui, keys::START))
                    {
                        request = Some(Request::Start);
                    }
                } else if view.session == Session::Running
                    && secondary(
                        ui,
                        controller.allows(&Request::Drain),
                        "Stop after file",
                        "Finish the current file and leave remaining files queued",
                    )
                    .clicked()
                {
                    request = Some(Request::Drain);
                }
            });
            let message = match view.health {
                Health::Starting => Some("Starting the server engine…"),
                Health::Reconnecting => Some("Restoring the server queue…"),
                Health::Unavailable | Health::Degraded => {
                    Some("Check the engine on the server. Queue controls are unavailable.")
                }
                Health::Ready => match view.tools {
                    Tools::Missing => Some("Install or configure the media tools on the server."),
                    Tools::Failed => Some(
                        "Server media tool verification failed. Check the tools before restarting.",
                    ),
                    _ => None,
                },
            };
            if let Some(message) = message {
                ui.colored_label(colors.warning, message);
            }
            progress::show(ui, &view.active, "Server");
            if view.total == 0 {
                ui.label("Choose Add from server to queue a video or folder.");
            } else {
                if view.total > PAGE_SIZE || view.offset > 0 {
                    ui.horizontal(|ui| {
                        let end = view.offset.saturating_add(PAGE_SIZE).min(view.total);
                        if secondary(
                            ui,
                            controller.available() && view.offset > 0,
                            "Previous",
                            "Show the previous page",
                        )
                        .clicked()
                        {
                            request = Some(Request::View {
                                offset: view.offset.saturating_sub(PAGE_SIZE),
                            });
                        }
                        ui.label(format!(
                            "{}–{end} of {}",
                            view.offset.saturating_add(1),
                            view.total
                        ));
                        if secondary(
                            ui,
                            controller.available() && end < view.total,
                            "Next",
                            "Show the next page",
                        )
                        .clicked()
                        {
                            request = Some(Request::View { offset: end });
                        }
                    });
                }
                let columns = rows::columns();
                table(ui, Table::new(&mut self.table, &columns))
                    .id_salt("remote-queue")
                    .accessibility_label("Conversion queue")
                    .max_height(ui.available_height())
                    .show(ui, &mut Rows::Remote(view));
            }
            if let Some(action) = request {
                if matches!(action, Request::Browse { .. }) {
                    controller.browser = Some(super::browser::Browser::default());
                }
                controller.submit(ui.ctx(), action);
            }
        });
    }
}

impl eframe::App for Window {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if ctx.input_mut(|input| input.consume_shortcut(&keys::QUIT)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.controller.poll(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.render(ui);
    }
}

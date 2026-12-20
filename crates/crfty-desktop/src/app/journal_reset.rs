use eframe::egui;

use super::{Actions, Completion, View};
use crate::{display, ui};

#[derive(Default)]
pub(super) enum State {
    #[default]
    Idle,
    Confirm,
    Restart,
}

impl Actions {
    pub(super) fn degraded(&mut self, ui: &mut egui::Ui, view: View, reason: &str) {
        if matches!(self.journal_reset, State::Restart) {
            ui.label("Queue data reset. Restart CRFty to use the queue and convert files.");
            return;
        }

        let message = format!("Queue and conversion are unavailable. {reason}");
        if !self.controller.owns_engine() {
            display::status(ui, &message, true);
            return;
        }
        let enabled = self.can_control();
        let opening = ui
            .horizontal(|ui| {
                let reset = ui::secondary(
                    ui,
                    enabled,
                    "Reset queue data…",
                    "Review what a reset discards",
                );
                ui.vertical(|ui| display::status(ui, &message, true));
                reset.clicked()
            })
            .inner;
        if opening {
            self.journal_reset = State::Confirm;
        }
        if !matches!(self.journal_reset, State::Confirm) {
            return;
        }

        let dialog = confirmation(ui.ctx(), reason, opening, enabled);
        if dialog.should_close() {
            self.journal_reset = State::Idle;
        } else if dialog.inner {
            self.journal_reset = State::Idle;
            self.command(ui.ctx(), view, "reset queue data", |sender| {
                sender.reset_unavailable_journal()?;
                Ok(Completion::JournalReset)
            });
        }
    }
}

fn confirmation(
    context: &egui::Context,
    reason: &str,
    opening: bool,
    enabled: bool,
) -> egui::ModalResponse<bool> {
    egui::Modal::new(egui::Id::unique("reset-queue-data")).show(context, |ui| {
        ui.set_max_width(460.0);
        ui.heading("Permanently reset queue data?");
        ui.label(reason);
        ui.label(
            "This discards the queue, saved analyses, verdicts and recovery references. \
             You cannot undo this.",
        );
        ui.label(
            "History and media stay unchanged. Staged files may remain on disk and \
             completed outputs may be missing from History.",
        );
        ui.label("Stop any workers before resetting. Restart CRFty after the reset.");
        ui.horizontal_wrapped(|ui| {
            let cancel = ui.button("Cancel");
            if opening {
                cancel.request_focus();
            }
            if cancel.clicked() {
                ui.close();
            }
            let label = egui::RichText::new("Discard queue data").color(ui::palette(ui).danger);
            ui.add_enabled(enabled, egui::Button::new(label)).clicked()
        })
        .inner
    })
}

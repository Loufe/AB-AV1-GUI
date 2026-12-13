use crfty_core::{CRF_FIXED_SCALE, QualityMetric, RunId};
use crfty_network::wire::{ActiveRow, Activity};
use eframe::egui;

use crate::{
    display::{bytes, duration, phase},
    ui::palette,
};

pub(crate) fn show(
    ui: &mut egui::Ui,
    active: &[ActiveRow],
    server_worker: &str,
    this_device: Option<RunId>,
) {
    if active.is_empty() {
        return;
    }
    let colors = palette(ui);
    egui::ScrollArea::vertical()
        .id_salt("active-runs")
        .max_height(ui.available_height() / 3.0)
        .show(ui, |ui| {
            for row in active {
                egui::Frame::group(ui.style())
                    .fill(colors.raised)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let worker = if this_device == Some(row.run_id) {
                            "This device"
                        } else if row.slot.is_some_and(|slot| slot.is_remote()) {
                            "Remote worker"
                        } else {
                            server_worker
                        };
                        job(ui, row, worker);
                    });
            }
        });
}

fn job(ui: &mut egui::Ui, row: &ActiveRow, worker: &str) {
    let colors = palette(ui);
    let progress = &row.progress;
    ui.add(egui::Label::new(egui::RichText::new(&row.row.name).strong()).truncate());
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(colors.active, phase(progress.phase));
        if let Some(slot) = row.slot {
            ui.label(format!("{worker} · Slot {}", slot.0.saturating_add(1)));
        }
        match progress.activity {
            Activity::Working => {
                ui.spinner();
            }
            Activity::Transfer {
                received_bytes,
                total_bytes,
            } => {
                ui.label(format!(
                    "{} of {}",
                    bytes(received_bytes),
                    bytes(total_bytes)
                ));
            }
            Activity::Search {
                elapsed_ms,
                target_vmaf,
                last_trial,
            } => {
                ui.spinner();
                ui.label(format!(
                    "Searching for VMAF {target_vmaf} · {} elapsed",
                    duration(elapsed_ms)
                ));
                if let Some(trial) = last_trial {
                    let unit = if trial.completed == 1 {
                        "trial"
                    } else {
                        "trials"
                    };
                    ui.label(format!(
                        "{} {unit} complete · Last CRF {:.2} at VMAF {:.2}",
                        trial.completed,
                        f64::from(trial.crf.0) / f64::from(CRF_FIXED_SCALE),
                        QualityMetric::Vmaf.normalize(trial.vmaf),
                    ));
                } else {
                    ui.label("Waiting for the first trial");
                }
            }
            Activity::Output {
                position_ms,
                duration_ms: Some(duration_ms),
            } if duration_ms > 0 => {
                let fraction = (position_ms as f32 / duration_ms as f32).min(1.0);
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .desired_width((ui.available_width() * 0.58).max(120.0))
                        .fill(colors.active)
                        .show_percentage(),
                );
            }
            Activity::Output { position_ms, .. } => {
                ui.spinner();
                ui.label(format!("{} processed", duration(position_ms)));
            }
        }
        if let Some(fps) = progress.fps_centi {
            ui.label(format!("{:.1} fps", f64::from(fps) / 100.0));
        }
        if let Some(eta) = progress.eta_ms {
            ui.label(format!("{} remaining", duration(eta)));
        }
    });
}

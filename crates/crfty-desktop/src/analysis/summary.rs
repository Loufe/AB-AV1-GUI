use crfty_core::{AnalysisGeneration, AnalysisRowEntry, AnalysisRowId, ApplicableLevel};
use eframe::egui;

use super::{Row, activity};
use crate::{display::bytes, ui::palette};

#[derive(Default)]
pub(super) struct Summary {
    pub files: usize,
    pub unreadable_folders: Vec<AnalysisRowId>,
    pub subtitle: String,
    prediction: Option<(String, String)>,
}

impl Summary {
    pub(super) fn from_generation(current: &AnalysisGeneration) -> Self {
        let mut files = 0;
        let mut unreadable_folders = Vec::new();
        let mut scanned = 0;
        let mut predicted = 0;
        let mut input = 0u64;
        let mut output = 0u64;
        for row in current.rows.values() {
            if !matches!(row.entry, AnalysisRowEntry::File { .. }) {
                if matches!(row.entry, AnalysisRowEntry::Folder { failure: Some(_) }) {
                    unreadable_folders.push(row.id);
                }
                continue;
            }
            files += 1;
            let Some(status) = Row::Local(row).standing() else {
                continue;
            };
            scanned += 1;
            if let ApplicableLevel::Analyzed { prediction } = &status.applicable
                && let Some(media) = Row::Local(row).metadata()
            {
                predicted += 1;
                input = input.saturating_add(media.size_bytes);
                output = output.saturating_add(prediction.predicted_size);
            }
        }
        Self {
            files,
            unreadable_folders,
            subtitle: format!(
                "{}  ·  {scanned} of {files} scanned",
                activity(&current.activity)
            ),
            prediction: (predicted > 0).then(|| {
                let change = if output > input { "growth" } else { "savings" };
                (
                    format!("{} predicted {change}", bytes(input.abs_diff(output))),
                    format!(
                        "{} to {}  ·  {predicted} of {files} files",
                        bytes(input),
                        bytes(output)
                    ),
                )
            }),
        }
    }

    pub(super) fn show_prediction(&self, ui: &mut egui::Ui, filtered: bool) {
        if let Some((savings, detail)) = &self.prediction {
            ui.horizontal_wrapped(|ui| {
                if filtered {
                    ui.colored_label(palette(ui).muted, "Overall");
                }
                ui.strong(savings);
                ui.separator();
                ui.colored_label(palette(ui).muted, detail);
            });
        }
    }
}

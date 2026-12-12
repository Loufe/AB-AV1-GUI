use std::path::Path;

use crfty_core::{ImportReport, RecordKey};
use crfty_engine::{
    coordinator::{ImportFailure, UserCommandSender},
    history_import::ImportError,
};
use eframe::egui;

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::status,
};

const CONFLICT_DETAIL_LIMIT: usize = 8;

pub(crate) struct ImportSummary {
    inserted: usize,
    duplicates: usize,
    conflicts: usize,
    conflict_keys: Vec<RecordKey>,
}

impl From<ImportReport> for ImportSummary {
    fn from(report: ImportReport) -> Self {
        Self {
            inserted: report.inserted,
            duplicates: report.duplicates,
            conflicts: report.conflicts.len(),
            conflict_keys: report
                .conflicts
                .into_iter()
                .take(CONFLICT_DETAIL_LIMIT)
                .map(|conflict| conflict.record_key)
                .collect(),
        }
    }
}

impl ImportSummary {
    pub(crate) fn message(&self) -> String {
        format!(
            "History import complete · Added {} · Duplicates {} · Conflicts {}",
            self.inserted, self.duplicates, self.conflicts
        )
    }

    pub(crate) fn has_conflicts(&self) -> bool {
        self.conflicts > 0
    }

    pub(crate) fn show(&self, ui: &mut egui::Ui) {
        status(ui, &self.message(), false);
        if self.has_conflicts() {
            ui.collapsing("Import conflict details", |ui| {
                ui.label("The export contains changed records. CRFty kept the first record for each key.");
                for key in &self.conflict_keys {
                    ui.monospace(key.as_str());
                }
                let remaining = self.conflicts - self.conflict_keys.len();
                if remaining > 0 {
                    ui.label(format!("Additional conflicts · {remaining}"));
                }
            });
        }
    }
}

pub(super) fn pick(ui: &egui::Ui, actions: &mut Actions) {
    actions.files(ui.ctx(), View::History, "import History", |sender| {
        let Some(path) = file_dialog(None)
            .set_title("Import V2 History")
            .add_filter("JSON", &["json"])
            .pick_file()
        else {
            return Ok(Completion::Done);
        };
        Ok(import_file(&sender, &path))
    });
}

pub(crate) fn import_file(sender: &UserCommandSender, path: &Path) -> Completion {
    Completion::HistoryImport(
        sender
            .import_history(path)
            .map(ImportSummary::from)
            .map_err(failure_message),
    )
}

fn failure_message(error: ImportFailure) -> &'static str {
    let (kind, message) = match error {
        ImportFailure::Invalid(ImportError::Unreadable { .. }) => (
            "unreadable",
            "Could not read the History export. Check file permissions and try again.",
        ),
        ImportFailure::Invalid(ImportError::TooLarge { .. }) => (
            "too large",
            "The History export exceeds the import size limit. Choose a smaller export.",
        ),
        ImportFailure::Invalid(
            ImportError::Malformed { .. } | ImportError::UnsupportedVersion { .. },
        ) => (
            "invalid format",
            "CRFty rejected the History export. Create a fresh export with tools/export_history_v3.py and try again.",
        ),
        ImportFailure::Rejected => (
            "rejected",
            "CRFty rejected the History import. Create a fresh export with tools/export_history_v3.py and try again.",
        ),
        ImportFailure::Unavailable => (
            "unavailable",
            "History import is unavailable. Wait until the queue is idle, or reopen CRFty if the engine has stopped.",
        ),
        ImportFailure::Uncertain => (
            "uncertain commit",
            "CRFty could not verify the History import. Reopen CRFty and retry with the same export. CRFty skips duplicates.",
        ),
    };
    tracing::warn!(kind, "History import failed");
    message
}

#[cfg(test)]
mod tests;

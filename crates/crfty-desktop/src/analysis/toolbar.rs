use crate::{
    app::{Actions, Completion, View, file_dialog},
    runtime::Model,
    ui::{controls::SplitButton, palette, primary, secondary},
};
use crfty_core::{
    AnalysisActivity, AnalysisGenerationId, AnalysisQueueRequest, AnalysisRowId, AnalysisSelection,
    Operation, queue_projection::analysis_add_summary,
};
use eframe::egui;

pub(super) fn choose(ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
    let enabled = model.writable() && actions.can_use_files();
    let tip = "Discover videos in one or more folders. Choosing new folders replaces this list.";
    let button = if model.read.analysis.current.is_some() {
        crate::ui::tool(
            ui,
            fastframe_ui::Icon::Folder,
            "Choose folders…",
            "Choose folders · Replace the current list",
            enabled,
            false,
        )
    } else {
        primary(ui, enabled, "Choose folders…", tip)
    };
    if button.clicked() {
        let start = model.read.snapshot.settings.last_input_folder.clone();
        actions.files(
            ui.ctx(),
            View::Analysis,
            "choose Analysis folders",
            move |sender| {
                let roots = file_dialog(start)
                    .set_title("Choose folders to analyze")
                    .pick_folders()
                    .unwrap_or_default();
                if !roots.is_empty() {
                    sender
                        .begin_analysis_discovery(roots)
                        .map_err(|error| error.to_string())?;
                }
                Ok(Completion::Done)
            },
        );
    }
}

pub(super) struct Scope<'a> {
    pub selected_count: usize,
    pub selected_files: &'a dyn Fn() -> Vec<AnalysisRowId>,
    pub filtered_files: Option<&'a [AnalysisRowId]>,
    pub total: usize,
    pub has_selection: bool,
}

impl Scope<'_> {
    pub(super) fn status(&self, ui: &mut egui::Ui, table: &fastframe_ui::TableState, remote: bool) {
        if let Some(visible) = self.filtered_files {
            ui.end_row();
            let hidden = if self.selected_count == 0 {
                0
            } else {
                self.selected_count
                    - visible
                        .iter()
                        .filter(|id| table.selection.contains(id.0))
                        .count()
            };
            let selected_count = self.selected_count;
            let mut count = format!("{selected_count} selected · {} visible", visible.len());
            if remote {
                count.push_str(" on this page");
            }
            if hidden > 0 {
                count.push_str(&format!(" · {hidden} selected hidden by filter"));
            }
            let colors = palette(ui);
            ui.colored_label(
                if hidden > 0 {
                    colors.warning
                } else {
                    colors.muted
                },
                count,
            );
            if self.total > visible.len() && !self.has_selection {
                ui.colored_label(
                    colors.warning,
                    if remote {
                        "All includes files outside this view"
                    } else {
                        "All includes filtered files"
                    },
                );
            }
        }
    }

    fn action(
        &self,
        ui: &mut egui::Ui,
        verb: &str,
        primary_action: bool,
        enabled: bool,
        tip: &str,
    ) -> Option<AnalysisSelection> {
        let all = format!("{verb} all ({})", self.total);
        let label = if self.has_selection {
            format!("{verb} selected ({})", self.selected_count)
        } else {
            all.clone()
        };
        let enabled = enabled && self.total > 0;
        let visible = self.filtered_files.filter(|ids| !ids.is_empty());
        let mut result = None;
        let clicked = if self.has_selection || visible.is_some() {
            SplitButton {
                label: &label,
                tip,
                primary: primary_action,
                enabled,
                main_enabled: !self.has_selection || self.selected_count > 0,
                menu_label: &format!("{verb} options"),
                menu_tip: "Choose files for this action only.",
            }
            .show(ui, |menu| {
                if let Some(ids) = visible
                    && menu
                        .item(format!("{verb} visible ({})", ids.len()))
                        .clicked()
                {
                    result = Some(AnalysisSelection::Selected {
                        row_ids: ids.to_vec(),
                    });
                }
                if self.has_selection && menu.item(all).clicked() {
                    result = Some(AnalysisSelection::AllFiles);
                }
            })
        } else if primary_action {
            primary(ui, enabled, label, tip).clicked()
        } else {
            secondary(ui, enabled, label, tip).clicked()
        };
        if clicked {
            return Some(if self.has_selection {
                AnalysisSelection::Selected {
                    row_ids: (self.selected_files)(),
                }
            } else {
                AnalysisSelection::AllFiles
            });
        }
        result
    }
}

pub(crate) enum Command {
    Cancel,
    Scan(AnalysisSelection),
    Enqueue(Operation, AnalysisSelection),
}

pub(crate) struct Access<'a> {
    pub can_cancel: bool,
    pub can_control: bool,
    pub scan_blocked: Option<&'a str>,
}

pub(crate) fn busy(activity: &AnalysisActivity) -> bool {
    matches!(
        activity,
        AnalysisActivity::Discovering | AnalysisActivity::BasicScanning
    )
}

pub(super) fn commands(
    ui: &mut egui::Ui,
    activity: &AnalysisActivity,
    access: Access<'_>,
    scope: &Scope<'_>,
    remote: bool,
) -> Option<Command> {
    let mut command = None;
    if busy(activity) {
        if secondary(
            ui,
            access.can_cancel,
            "Cancel scan",
            "Stop discovery or scanning. Choose folders again to start a new scan.",
        )
        .clicked()
        {
            command = Some(Command::Cancel);
        }
        ui.spinner();
    } else if activity.is_live()
        && let Some(selection) = scope.action(
            ui,
            "Scan",
            matches!(activity, AnalysisActivity::Discovered),
            access.can_control && access.scan_blocked.is_none(),
            access.scan_blocked.unwrap_or(
                "Read media metadata without encoding. Reuse applicable results when possible.",
            ),
        )
    {
        command = Some(Command::Scan(selection));
    }
    ui.separator();
    ui.colored_label(palette(ui).muted, "Add to queue");
    for (operation, label, tip) in [
        (
            Operation::Analyze,
            "Analyze",
            "Queue a quality search to predict output size. No video is written.",
        ),
        (
            Operation::Convert,
            "Convert",
            if remote {
                "Choose an output folder and add conversions to the server queue"
            } else {
                "Queue AV1 encoding. Start the queue to run pending work."
            },
        ),
    ] {
        if let Some(selection) = scope.action(
            ui,
            label,
            operation == Operation::Convert && matches!(activity, AnalysisActivity::Ready),
            access.can_control && activity.is_live(),
            tip,
        ) {
            command = Some(Command::Enqueue(operation, selection));
        }
    }
    command
}

pub(super) fn submit(
    ui: &egui::Ui,
    actions: &mut Actions,
    generation: AnalysisGenerationId,
    command: Command,
) {
    let label = match command {
        Command::Cancel => "cancel scan",
        Command::Scan(_) => "basic scan",
        Command::Enqueue(..) => "queue Analysis files",
    };
    actions.analysis_command(ui.ctx(), generation, label, move |sender| match command {
        Command::Cancel => {
            sender
                .cancel_analysis(generation)
                .map_err(|error| error.to_string())?;
            Ok(Completion::Done)
        }
        Command::Scan(selection) => {
            sender
                .begin_analysis_basic_scan(generation, selection)
                .map_err(|error| error.to_string())?;
            Ok(Completion::Done)
        }
        Command::Enqueue(operation, selection) => {
            let summary = sender
                .enqueue_analysis(AnalysisQueueRequest {
                    generation,
                    selection,
                    operation,
                })
                .map_err(|error| error.to_string())?;
            Ok(Completion::Queued(analysis_add_summary(&summary)))
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn visible_override_preserves_all_files_default_without_selection() {
        let mut harness = Harness::builder().build_ui_state(
            |ui, result: &mut Option<AnalysisSelection>| {
                let scope = Scope {
                    selected_count: 0,
                    selected_files: &Vec::new,
                    filtered_files: Some(&[AnalysisRowId(9)]),
                    total: 42,
                    has_selection: false,
                };
                if let Some(selection) = scope.action(ui, "Convert", true, true, "Queue files") {
                    *result = Some(selection);
                }
            },
            None,
        );
        harness.get_by_label("Convert options").click();
        harness.run_steps(3);
        harness.get_by_label("Convert visible (1)").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state(),
            &Some(AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(9)]
            })
        );
        harness.get_by_label("Convert all (42)").click();
        harness.run_steps(3);
        assert_eq!(harness.state(), &Some(AnalysisSelection::AllFiles));
    }

    #[test]
    fn all_and_visible_apply_once_without_changing_the_selection() {
        let mut harness = Harness::builder().build_ui_state(
            |ui, result: &mut Option<AnalysisSelection>| {
                let scope = Scope {
                    selected_count: 1,
                    selected_files: &|| vec![AnalysisRowId(3)],
                    filtered_files: Some(&[AnalysisRowId(7), AnalysisRowId(9)]),
                    total: 42,
                    has_selection: true,
                };
                ui.horizontal(|ui| {
                    if let Some(selection) = scope.action(ui, "Scan", true, true, "Scan files") {
                        *result = Some(selection);
                    }
                });
            },
            None,
        );
        harness.get_by_label("Scan options").click();
        harness.run_steps(3);
        harness.get_by_label("Scan all (42)").click();
        harness.run_steps(3);
        assert_eq!(harness.state(), &Some(AnalysisSelection::AllFiles));
        harness.get_by_label("Scan options").click();
        harness.run_steps(3);
        harness.get_by_label("Scan visible (2)").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state(),
            &Some(AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(7), AnalysisRowId(9)]
            })
        );
        harness.get_by_label("Scan selected (1)").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state(),
            &Some(AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(3)]
            })
        );
    }
}

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::skip_reason,
    runtime::Model,
    ui::{palette, primary, secondary},
};
use crfty_core::{
    AnalysisActivity, AnalysisGeneration, AnalysisQueueExclusion, AnalysisQueueRequest,
    AnalysisRowId, AnalysisSelection, Operation,
};
use eframe::egui;

pub(super) fn choose(ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
    let enabled = model.writable() && actions.can_use_files();
    let tip = "Discover videos in one or more folders. Choosing new folders replaces this list.";
    let button = if model.analysis.current.is_some() {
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
        let start = model.snapshot.settings.last_input_folder.clone();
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

pub(crate) struct Scope<'a> {
    pub selected: &'a [AnalysisRowId],
    pub filtered_files: Option<&'a [AnalysisRowId]>,
    pub total: usize,
    pub has_selection: bool,
}

impl Scope<'_> {
    pub(crate) fn action(
        &self,
        ui: &mut egui::Ui,
        verb: &str,
        primary_action: bool,
        enabled: bool,
        tip: &str,
    ) -> Option<AnalysisSelection> {
        let all = format!("{verb} all ({})", self.total);
        let label = if self.has_selection {
            format!("{verb} selected ({})", self.selected.len())
        } else {
            all.clone()
        };
        let enabled = enabled && self.total > 0;
        let can_default = enabled && (!self.has_selection || !self.selected.is_empty());
        let mut result = None;
        ui.push_id(verb, |ui| {
            let gap = ui.spacing().item_spacing.x;
            ui.spacing_mut().item_spacing.x = gap / 4.0;
            let button = if primary_action {
                primary(ui, can_default, label, tip)
            } else {
                secondary(ui, can_default, label, tip)
            };
            if button.clicked() {
                result = Some(if self.has_selection {
                    AnalysisSelection::Selected {
                        row_ids: self.selected.to_vec(),
                    }
                } else {
                    AnalysisSelection::AllFiles
                });
            }
            let visible = self.filtered_files.filter(|ids| !ids.is_empty());
            if self.has_selection || visible.is_some() {
                let menu = ui
                    .add_enabled(enabled, egui::Button::new(crate::ui::chevron()))
                    .accessible_name(format!("{verb} options"))
                    .on_hover_text("Choose files for this action only.");
                if enabled {
                    egui::Popup::menu(&menu).show(|ui| {
                        if let Some(ids) = visible
                            && ui
                                .button(format!("{verb} visible ({})", ids.len()))
                                .clicked()
                        {
                            result = Some(AnalysisSelection::Selected {
                                row_ids: ids.to_vec(),
                            });
                            ui.close();
                        }
                        if self.has_selection && ui.button(all).clicked() {
                            result = Some(AnalysisSelection::AllFiles);
                            ui.close();
                        }
                    });
                }
            }
        });
        result
    }
}

pub(super) fn commands(
    ui: &mut egui::Ui,
    model: &Model,
    current: &AnalysisGeneration,
    actions: &mut Actions,
    scope: &Scope<'_>,
) {
    let generation = current.id;
    let can_control = model.writable() && actions.can_control();
    let busy = matches!(
        current.activity,
        AnalysisActivity::Discovering | AnalysisActivity::BasicScanning
    );
    let colors = palette(ui);
    choose(ui, model, actions);
    if busy {
        if secondary(
            ui,
            actions.can_control(),
            "Cancel scan",
            "Stop discovery or scanning. Choose folders again to start a new scan.",
        )
        .clicked()
        {
            actions.analysis_command(ui.ctx(), generation, "cancel scan", move |sender| {
                sender
                    .cancel_analysis(generation)
                    .map_err(|error| error.to_string())?;
                Ok(Completion::Done)
            });
        }
        ui.spinner();
    } else if current.activity.is_live() {
        let blocking = model.tools.blocking_summary();
        if let Some(selection) = scope.action(
            ui,
            "Scan",
            matches!(current.activity, AnalysisActivity::Discovered),
            can_control && blocking.is_none(),
            blocking.as_deref().unwrap_or(
                "Read media metadata without encoding. Reuse applicable results when possible.",
            ),
        ) {
            actions.analysis_command(ui.ctx(), generation, "basic scan", move |sender| {
                sender
                    .begin_analysis_basic_scan(generation, selection)
                    .map_err(|error| error.to_string())?;
                Ok(Completion::Done)
            });
        }
    }
    ui.separator();
    ui.colored_label(colors.muted, "Add to queue");
    for (operation, label, tip) in [
        (
            Operation::Analyze,
            "Analyze",
            "Queue a quality search to predict output size. No video is written.",
        ),
        (
            Operation::Convert,
            "Convert",
            "Queue AV1 encoding. Start the queue to run pending work.",
        ),
    ] {
        if let Some(selection) = scope.action(
            ui,
            label,
            operation == Operation::Convert && matches!(current.activity, AnalysisActivity::Ready),
            can_control && current.activity.is_live(),
            tip,
        ) {
            enqueue(
                ui,
                actions,
                AnalysisQueueRequest {
                    generation,
                    selection,
                    operation,
                },
            );
        }
    }
}

fn enqueue(ui: &egui::Ui, actions: &mut Actions, request: AnalysisQueueRequest) {
    actions.analysis_command(
        ui.ctx(),
        request.generation,
        "queue Analysis files",
        move |sender| {
            let summary = sender
                .enqueue_analysis(request)
                .map_err(|error| error.to_string())?;
            let mut message = format!("Added {} to the queue", summary.added);
            for (exclusion, count) in summary.excluded {
                use std::fmt::Write;
                let why = match &exclusion {
                    AnalysisQueueExclusion::Folder => "Folder",
                    AnalysisQueueExclusion::DuplicateIdentity => "Duplicate file",
                    AnalysisQueueExclusion::ScanFailed => "Scan failed",
                    AnalysisQueueExclusion::Policy { reason } => skip_reason(reason),
                };
                let _ = write!(message, "\n{count} skipped · {why}");
            }
            Ok(Completion::Message(message))
        },
    );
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
                    selected: &[],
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
                    selected: &[AnalysisRowId(3)],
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

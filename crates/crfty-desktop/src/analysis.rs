use crfty_core::{
    AnalysisActivity, AnalysisDirectoryFailure, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisQueueExclusion, AnalysisQueueRequest, AnalysisQueueSelection,
    AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowStatus, AnalysisScanFailure,
    ApplicableLevel, ConversionSummary, Operation, ReuseStanding, RowEligibility, VideoMeta,
};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::{MISSING, bytes, codec, duration, opt_bytes, skip_reason, status},
    runtime::Model,
};

#[derive(Default)]
pub(crate) struct AnalysisView {
    generation: Option<AnalysisGenerationId>,
    table: TableState,
    table_id: Option<egui::Id>,
    visible: Vec<AnalysisRowId>,
    revision: Option<u64>,
    filter: String,
    sort: Sort,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Sort {
    #[default]
    Discovery,
    Name,
    Largest,
}

impl AnalysisView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        let current = model.analysis.current.as_ref();
        let generation = current.map(|current| current.id);
        let filter_id = ui.make_persistent_id("analysis-filter");
        if self.generation != generation {
            self.generation = generation;
            if let Some(table_id) = self.table_id.take()
                && generation.is_some()
            {
                ui.memory_mut(|memory| {
                    if memory.has_focus(table_id) {
                        memory.request_focus(filter_id);
                    }
                });
            }
            self.table = TableState::default();
            self.revision = None;
            self.filter.clear();
        }

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    model.writable() && actions.can_use_files(),
                    egui::Button::new("Choose folders…"),
                )
                .clicked()
            {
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
            if let Some(current) = current {
                let can_scan = matches!(
                    current.activity,
                    AnalysisActivity::Discovered | AnalysisActivity::Ready
                ) && model.tools.blocking_summary().is_none();
                let busy = matches!(
                    current.activity,
                    AnalysisActivity::Discovering | AnalysisActivity::BasicScanning
                );
                if ui
                    .add_enabled(
                        can_scan && model.writable() && actions.can_control(),
                        egui::Button::new("Basic scan"),
                    )
                    .clicked()
                {
                    let generation = current.id;
                    actions.analysis_command(ui.ctx(), generation, "basic scan", move |sender| {
                        sender
                            .begin_analysis_basic_scan(generation)
                            .map_err(|error| error.to_string())?;
                        Ok(Completion::Done)
                    });
                }
                if ui
                    .add_enabled(
                        busy && actions.can_control(),
                        egui::Button::new("Cancel scan"),
                    )
                    .clicked()
                {
                    let generation = current.id;
                    actions.analysis_command(ui.ctx(), generation, "cancel scan", move |sender| {
                        sender
                            .cancel_analysis(generation)
                            .map_err(|error| error.to_string())?;
                        Ok(Completion::Done)
                    });
                }
                if busy {
                    ui.spinner();
                }
                ui.label(activity(&current.activity));
            }
        });

        let Some(current) = current else {
            ui.label("Choose folders to discover videos. Basic scan reads media metadata before you queue files.");
            return;
        };
        if let AnalysisActivity::Failed { detail } = &current.activity {
            status(ui, detail, true);
        }

        let mut needs_filter = self.revision != Some(model.analysis_revision);
        ui.horizontal_wrapped(|ui| {
            let label = ui.label("Filter");
            needs_filter |= ui
                .add(egui::TextEdit::singleline(&mut self.filter).id(filter_id))
                .labelled_by(label.id)
                .changed();
            let previous = self.sort;
            egui::ComboBox::new("analysis-sort", "Sort")
                .selected_text(sort_label(self.sort))
                .show_ui(ui, |ui| {
                    for sort in [Sort::Discovery, Sort::Name, Sort::Largest] {
                        ui.selectable_value(&mut self.sort, sort, sort_label(sort));
                    }
                });
            needs_filter |= self.sort != previous;
        });
        if needs_filter {
            self.revision = Some(model.analysis_revision);
            self.visible = visible_rows(current, &self.filter, self.sort);
        }
        let selected: Vec<_> = self
            .table
            .selection
            .keys()
            .map(AnalysisRowId)
            .filter(|id| {
                current
                    .rows
                    .get(id)
                    .is_some_and(|row| matches!(row.entry, AnalysisRowEntry::File { .. }))
            })
            .collect();
        let hidden_selected = if self.filter.trim().is_empty() || selected.is_empty() {
            0
        } else {
            let keys: std::collections::BTreeSet<_> = selected.iter().collect();
            selected.len() - self.visible.iter().filter(|id| keys.contains(id)).count()
        };
        let can_add = model.writable() && current.activity.is_live() && actions.can_control();
        ui.horizontal_wrapped(|ui| {
            for (label, operation, all_files) in [
                ("Queue analysis for selected", Operation::Analyze, false),
                ("Queue conversion for selected", Operation::Convert, false),
                ("Queue analysis for all files", Operation::Analyze, true),
                ("Queue conversion for all files", Operation::Convert, true),
            ] {
                let has_files = if all_files {
                    !current.rows.is_empty()
                } else {
                    !selected.is_empty()
                };
                if ui
                    .add_enabled(can_add && has_files, egui::Button::new(label))
                    .clicked()
                {
                    let selection = if all_files {
                        AnalysisQueueSelection::AllFiles
                    } else {
                        AnalysisQueueSelection::Selected {
                            row_ids: selected.clone(),
                        }
                    };
                    let generation = current.id;
                    actions.analysis_command(
                        ui.ctx(),
                        generation,
                        "queue Analysis files",
                        move |sender| {
                            let summary = sender
                                .enqueue_analysis(AnalysisQueueRequest {
                                    generation,
                                    selection,
                                    operation,
                                })
                                .map_err(|error| error.to_string())?;
                            let mut message = format!("Added {} to the queue", summary.added);
                            for (exclusion, count) in summary.excluded {
                                use std::fmt::Write;
                                let why = match &exclusion {
                                    AnalysisQueueExclusion::Folder => "Folder",
                                    AnalysisQueueExclusion::DuplicateIdentity => "Duplicate file",
                                    AnalysisQueueExclusion::ScanFailed => "Scan failed",
                                    AnalysisQueueExclusion::Policy { reason } => {
                                        skip_reason(reason)
                                    }
                                };
                                let _ = write!(message, "\n{count} skipped · {why}");
                            }
                            Ok(Completion::Message(message))
                        },
                    );
                }
            }
            let mut count = format!(
                "{} selected · {} visible",
                selected.len(),
                self.visible.len()
            );
            if hidden_selected > 0 {
                count.push_str(&format!(" · {hidden_selected} selected hidden by filter"));
            }
            ui.label(count);
        });

        if self.visible.is_empty() {
            ui.label("No matching rows.");
            return;
        }
        let columns = [
            Column::new("file", "File").fill().min_width(125.0),
            Column::new("folder", "Folder").fill().min_width(100.0),
            Column::new("level", "Standing").width(128.0),
            Column::new("codec", "Codec").width(68.0),
            Column::new("input", "Input size").width(85.0),
            Column::new("output", "Output size").width(125.0),
        ];
        let details = self
            .table
            .selection
            .cursor()
            .and_then(|key| current.rows.get(&AnalysisRowId(key)));
        let table = Table::new(&mut self.table, &columns)
            .id_salt(("analysis-table", current.id.0))
            .accessibility_label("Analysis files")
            .stripe(true)
            .multi_select(true)
            .max_height(
                (ui.available_height() - if details.is_some() { 106.0 } else { 12.0 }).max(100.0),
            )
            .show(
                ui,
                &mut Rows {
                    generation: current,
                    ids: &self.visible,
                },
            );
        self.table_id = Some(table.response.id);
        if let Some(row) = details {
            show_details(ui, row);
        }
    }
}

fn activity(activity: &AnalysisActivity) -> &'static str {
    match activity {
        AnalysisActivity::Discovering => "Discovering files",
        AnalysisActivity::Discovered => "Discovery complete",
        AnalysisActivity::BasicScanning => "Scanning media",
        AnalysisActivity::Ready => "Basic scan complete",
        AnalysisActivity::Cancelled => "Cancelled",
        AnalysisActivity::Failed { .. } => "Scan failed",
    }
}

fn sort_label(sort: Sort) -> &'static str {
    match sort {
        Sort::Discovery => "Discovery order",
        Sort::Name => "File name",
        Sort::Largest => "Largest input first",
    }
}

fn visible_rows(generation: &AnalysisGeneration, filter: &str, sort: Sort) -> Vec<AnalysisRowId> {
    let filter = filter.trim().to_lowercase();
    let mut rows: Vec<_> = generation
        .rows
        .values()
        .filter(|row| !matches!(row.entry, AnalysisRowEntry::Folder { failure: None }))
        .filter(|row| filter.is_empty() || row.display_path.text.to_lowercase().contains(&filter))
        .collect();
    match sort {
        Sort::Discovery => {}
        Sort::Name => rows.sort_by(|left, right| {
            left.display_name
                .text
                .cmp(&right.display_name.text)
                .then_with(|| left.id.cmp(&right.id))
        }),
        Sort::Largest => rows.sort_by_key(|row| {
            (
                std::cmp::Reverse(metadata(row).map(|media| media.size_bytes)),
                row.id,
            )
        }),
    }
    rows.into_iter().map(|row| row.id).collect()
}

fn metadata(row: &AnalysisRow) -> Option<&VideoMeta> {
    match &row.entry {
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned { metadata, .. },
        } => Some(metadata),
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::SettledOutput { metadata, .. },
        } => metadata.as_ref(),
        _ => None,
    }
}

fn standing(row: &AnalysisRow) -> Option<&AnalysisRowStatus> {
    match &row.entry {
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::Scanned { status, .. }
                | AnalysisFileScan::SettledOutput { status, .. },
        } => Some(status),
        _ => None,
    }
}

fn file_failure(row: &AnalysisRow) -> Option<&AnalysisScanFailure> {
    match &row.entry {
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Failed { failure },
        } => Some(failure),
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::Scanned {
                    refresh_failure, ..
                }
                | AnalysisFileScan::SettledOutput {
                    refresh_failure, ..
                },
        } => refresh_failure.as_deref(),
        _ => None,
    }
}

fn level(row: &AnalysisRow) -> &'static str {
    if matches!(row.entry, AnalysisRowEntry::Folder { .. }) {
        return "Folder unreadable";
    }
    if file_failure(row).is_some() {
        return "Scan failed";
    }
    match standing(row).map(|status| &status.applicable) {
        None => "Discovered",
        Some(ApplicableLevel::Scanned {
            reuse: ReuseStanding::Inapplicable,
        }) => "Scanned · stale",
        Some(ApplicableLevel::Scanned { .. }) => "Scanned",
        Some(ApplicableLevel::Analyzed { .. }) => "Analyzed",
        Some(ApplicableLevel::Converted { .. }) => "Converted",
    }
}

fn output_size(row: &AnalysisRow) -> String {
    match standing(row).map(|status| &status.applicable) {
        Some(ApplicableLevel::Analyzed { prediction }) => {
            format!("{} predicted", bytes(prediction.predicted_size))
        }
        Some(ApplicableLevel::Converted { summary }) => match summary {
            ConversionSummary::Encoded { output_size, .. }
            | ConversionSummary::Remuxed { output_size, .. } => opt_bytes(*output_size),
        },
        _ => MISSING.to_owned(),
    }
}

fn file_failure_description(failure: &AnalysisScanFailure) -> &str {
    match failure {
        AnalysisScanFailure::Missing => "File is missing",
        AnalysisScanFailure::Unavailable { detail }
        | AnalysisScanFailure::InvalidOutput { detail, .. }
        | AnalysisScanFailure::Supervision { detail, .. } => detail,
        AnalysisScanFailure::TimedOut { .. } => "Media inspection timed out",
        AnalysisScanFailure::Rejected { .. } => "ffprobe rejected the file",
        AnalysisScanFailure::ChangedAfterProbe | AnalysisScanFailure::ChangedDuringSampling => {
            "File changed during inspection"
        }
    }
}

fn directory_failure_description(failure: &AnalysisDirectoryFailure) -> &str {
    match failure {
        AnalysisDirectoryFailure::Missing => "Folder is missing",
        AnalysisDirectoryFailure::PermissionDenied => "Access to the folder was denied",
        AnalysisDirectoryFailure::NotDirectory => "The path is not a folder",
        AnalysisDirectoryFailure::TraversalRefused => "The folder could not be traversed safely",
        AnalysisDirectoryFailure::EntriesUnavailable { detail, .. }
        | AnalysisDirectoryFailure::Unavailable { detail } => detail,
    }
}

fn show_details(ui: &mut egui::Ui, row: &AnalysisRow) {
    ui.separator();
    ui.label(&row.display_path.text);
    if let Some(failure) = file_failure(row) {
        status(ui, file_failure_description(failure), true);
    }
    if let AnalysisRowEntry::Folder {
        failure: Some(failure),
    } = &row.entry
    {
        status(ui, directory_failure_description(failure), true);
    }
    if let Some(media) = metadata(row) {
        let (width, height) = media.post_rotation_dimensions();
        ui.label(format!(
            "{width} × {height} · {} · {}",
            codec(&media.codec),
            duration(media.duration_ms)
        ));
    }
    if let Some(standing) = standing(row) {
        if let ApplicableLevel::Analyzed { prediction } = &standing.applicable {
            ui.label(format!(
                "Search prediction · {} · {} · CRF {:.2} · VMAF {:.2}",
                bytes(prediction.predicted_size),
                duration(prediction.predicted_duration_ms),
                f64::from(prediction.crf.0) / 1_000.0,
                f64::from(prediction.score.0) / 100.0
            ));
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("Analyze · {}", eligibility(&standing.analyze)));
            ui.label(format!("Convert · {}", eligibility(&standing.convert)));
        });
    }
}

fn eligibility(eligibility: &RowEligibility) -> &'static str {
    match eligibility {
        RowEligibility::Eligible => "Eligible",
        RowEligibility::Remux => "Remux",
        RowEligibility::Skip { reason } => skip_reason(reason),
    }
}

struct Rows<'a> {
    generation: &'a AnalysisGeneration,
    ids: &'a [AnalysisRowId],
}

impl Rows<'_> {
    fn row(&self, index: usize) -> Option<&AnalysisRow> {
        self.ids
            .get(index)
            .and_then(|id| self.generation.rows.get(id))
    }

    fn folder(&self, row: &AnalysisRow) -> String {
        let Some(parent) = row.parent.and_then(|id| self.generation.rows.get(&id)) else {
            return MISSING.to_owned();
        };
        let path = std::path::Path::new(&parent.display_path.text);
        self.generation
            .roots
            .iter()
            .find_map(|root| {
                let relative = path.strip_prefix(&root.text).ok()?;
                Some(if relative.as_os_str().is_empty() {
                    basename_root(&root.text)
                } else {
                    relative.display().to_string()
                })
            })
            .unwrap_or_else(|| parent.display_name.text.clone())
    }
}

fn basename_root(path: &str) -> String {
    crate::display::basename(std::path::Path::new(path))
}

impl TableDelegate for Rows<'_> {
    fn row_count(&self) -> usize {
        self.ids.len()
    }

    fn row_key(&self, row: usize) -> u64 {
        self.ids.get(row).map_or(0, |id| id.0)
    }

    fn row_label(&self, row: usize) -> Option<String> {
        self.row(row).map(|row| {
            format!(
                "{}, {}, {}",
                row.display_name.text,
                level(row),
                output_size(row)
            )
        })
    }

    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(row) = self.row(cell.row) else {
            return;
        };
        match cell.key {
            "file" => cell
                .label(ui, &row.display_name.text)
                .on_hover_text(&row.display_path.text),
            "folder" => cell.label(ui, self.folder(row)),
            "level" => cell.label(ui, level(row)),
            "codec" => cell.label(
                ui,
                metadata(row).map_or_else(|| MISSING.to_owned(), |media| codec(&media.codec)),
            ),
            "input" => cell.label(ui, opt_bytes(metadata(row).map(|media| media.size_bytes))),
            "output" => cell.label(ui, output_size(row)),
            _ => return,
        };
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::mpsc};

    use crfty_core::{AnalysisDelta, AnalysisDisplayText, AnalysisSnapshot, EphemeralDelta};
    use crfty_engine::driver::{DesktopSnapshot, DriverEvent};
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    fn file(id: u64, name: &str) -> AnalysisRow {
        let display = |text: &str| AnalysisDisplayText {
            text: text.to_owned(),
            lossy: false,
        };
        AnalysisRow {
            id: AnalysisRowId(id),
            parent: None,
            entry: AnalysisRowEntry::File {
                scan: AnalysisFileScan::Discovered,
            },
            display_name: display(name),
            display_path: display(name),
        }
    }

    #[test]
    fn keyboard_selection_survives_live_rows_and_stream_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = Model::default();
        let (send, events) = mpsc::channel();
        let first = AnalysisGenerationId(1);
        let replacement = AnalysisGenerationId(2);
        let rows = (4..10_004).map(|id| (AnalysisRowId(id), file(id, &format!("video-{id}.mkv"))));
        model.analysis.current = Some(AnalysisGeneration {
            id: first,
            roots: Vec::new(),
            activity: AnalysisActivity::Discovering,
            rows: BTreeMap::from_iter(
                [
                    (AnalysisRowId(2), file(2, "alpha.mkv")),
                    (AnalysisRowId(3), file(3, "beta.mkv")),
                ]
                .into_iter()
                .chain(rows),
            ),
        });
        let mut harness = Harness::builder()
            .with_size(egui::vec2(1000.0, 700.0))
            .build_ui_state(
                move |ui, (view, model, actions): &mut (AnalysisView, Model, Actions)| {
                    model.drain_events(&events, ui.ctx());
                    view.show(ui, model, actions);
                },
                (AnalysisView::default(), model, Actions::default()),
            );
        harness
            .get_by_role_and_label(egui::Role::Row, "alpha.mkv, Discovered, —")
            .click();
        harness.run_steps(3);
        harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
        harness.run_steps(3);
        let selected = |view: &AnalysisView| {
            view.table
                .selection
                .keys()
                .collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(selected(&harness.state().0), [2, 3].into_iter().collect());
        assert!(harness.query_all_by_role(egui::Role::Row).count() < 100);

        harness
            .get_by_role_and_label(egui::Role::ComboBox, "Sort")
            .click();
        harness.run_steps(3);
        harness.get_by_label("File name").click();
        harness.run_steps(3);
        harness
            .get_by_role_and_label(egui::Role::TextInput, "Filter")
            .click();
        harness.run_steps(3);
        harness.event(egui::Event::Text("beta".to_owned()));
        send.send(DriverEvent::Ephemeral(EphemeralDelta::Analysis(
            AnalysisDelta::RowsUpserted {
                generation: first,
                rows: vec![file(10_004, "beta-added.mkv")],
            },
        )))?;
        harness.run_steps(3);
        let (view, model, _) = harness.state();
        assert_eq!(selected(view), [2, 3].into_iter().collect());
        assert_eq!(view.visible, [AnalysisRowId(10_004), AnalysisRowId(3)]);
        harness.get_by_value("2 selected · 2 visible · 1 selected hidden by filter");
        let mut recovered = model.analysis.clone();
        let recovered_generation = recovered.current.as_mut().ok_or("missing generation")?;
        recovered_generation
            .rows
            .insert(AnalysisRowId(10_005), file(10_005, "beta-added-later.mkv"));
        send.send(DriverEvent::ViewSnapshot(Box::new(DesktopSnapshot {
            app: Default::default(),
            analysis: recovered,
            tools: Default::default(),
            session: Default::default(),
            aggregates: Default::default(),
            telemetry: None,
            degraded: None,
        })))?;
        harness.run_steps(3);
        let (view, _, _) = harness.state();
        assert_eq!(selected(view), [2, 3].into_iter().collect());
        assert_eq!(
            view.visible,
            [
                AnalysisRowId(10_005),
                AnalysisRowId(10_004),
                AnalysisRowId(3)
            ]
        );

        harness
            .get_by_role_and_label(egui::Role::Row, "beta.mkv, Discovered, —")
            .click();
        harness.run_steps(3);
        let table_id = harness.state().0.table_id.ok_or("missing table")?;
        assert!(harness.ctx.memory(|memory| memory.has_focus(table_id)));
        send.send(DriverEvent::Ephemeral(EphemeralDelta::Analysis(
            AnalysisDelta::Reset {
                snapshot: Box::new(AnalysisSnapshot {
                    current: Some(AnalysisGeneration {
                        id: replacement,
                        roots: Vec::new(),
                        activity: AnalysisActivity::Discovering,
                        rows: BTreeMap::new(),
                    }),
                }),
            },
        )))?;
        harness.run_steps(3);
        assert!(selected(&harness.state().0).is_empty());
        harness.event(egui::Event::Text("new".to_owned()));
        send.send(DriverEvent::Ephemeral(EphemeralDelta::Analysis(
            AnalysisDelta::RowsUpserted {
                generation: replacement,
                rows: vec![
                    file(2, "new-a.mkv"),
                    file(3, "new-b.mkv"),
                    file(4, "other.mkv"),
                ],
            },
        )))?;
        harness.run_steps(3);
        assert_eq!(harness.state().0.filter, "new");
        assert!(
            harness
                .query_all_by_value("0 selected · 2 visible")
                .next()
                .is_some()
        );
        let table_id = harness
            .state()
            .0
            .table_id
            .ok_or("missing replacement table")?;
        harness
            .get_by_role_and_label(egui::Role::Table, "Analysis files")
            .focus();
        harness.run_steps(3);
        assert!(harness.ctx.memory(|memory| memory.has_focus(table_id)));
        harness.key_press(egui::Key::ArrowDown);
        harness.run_steps(3);
        assert_eq!(harness.state().0.table.selection.cursor(), Some(2));
        Ok(())
    }
}

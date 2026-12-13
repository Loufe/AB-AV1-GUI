mod order;
pub(crate) mod toolbar;
use order::{sort_menu, visible_rows};

use crfty_core::{
    AnalysisActivity, AnalysisDirectoryFailure, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowStatus,
    AnalysisScanFailure, ApplicableLevel, ConversionSummary, ReuseStanding, RowEligibility,
    VideoMeta,
};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

use crate::{
    app::Actions,
    display::{
        MISSING, bytes, codec, duration, opt_bytes, show_prediction, signed_bytes, skip_reason,
        status,
    },
    runtime::Model,
    ui::{palette, section, table},
};

#[derive(Default)]
pub(crate) struct AnalysisView {
    generation: Option<AnalysisGenerationId>,
    table: TableState,
    table_id: Option<egui::Id>,
    visible: Vec<AnalysisRowId>,
    filtered_files: Option<Vec<AnalysisRowId>>,
    prediction: Option<(String, String)>,
    revision: Option<u64>,
    filter: String,
    total_files: usize,
    subtitle: String,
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
            self.table.selection.clear();
            self.revision = None;
            self.filter.clear();
        }

        let Some(current) = current else {
            ui.heading("Analysis");
            crate::ui::empty(
                ui,
                fastframe_ui::Icon::Search,
                "Find videos worth converting",
                "Scan folders for metadata, then queue an optional analysis to predict output size.",
            );
            ui.vertical_centered(|ui| toolbar::choose(ui, model, actions));
            return;
        };
        let changed = self.revision != Some(model.analysis_revision);
        if changed {
            let mut files = 0;
            let mut scanned = 0;
            let mut predicted = 0;
            let mut input_bytes = 0u64;
            let mut output_bytes = 0u64;
            for row in current.rows.values() {
                if !matches!(row.entry, AnalysisRowEntry::File { .. }) {
                    continue;
                }
                files += 1;
                if let Some(status) = standing(row) {
                    scanned += 1;
                    if let ApplicableLevel::Analyzed { prediction } = &status.applicable
                        && let Some(media) = metadata(row)
                    {
                        predicted += 1;
                        input_bytes = input_bytes.saturating_add(media.size_bytes);
                        output_bytes = output_bytes.saturating_add(prediction.predicted_size);
                    }
                }
            }
            self.total_files = files;
            self.subtitle = format!(
                "{}  ·  {scanned} of {files} scanned",
                activity(&current.activity)
            );
            self.prediction = (predicted > 0).then(|| {
                let change = if output_bytes > input_bytes {
                    "growth"
                } else {
                    "savings"
                };
                (
                    format!(
                        "{} predicted {change}",
                        bytes(input_bytes.abs_diff(output_bytes))
                    ),
                    format!(
                        "{} to {}  ·  {predicted} of {files} files",
                        bytes(input_bytes),
                        bytes(output_bytes)
                    ),
                )
            });
        }
        let is_file = |id: &AnalysisRowId| {
            current
                .rows
                .get(id)
                .is_some_and(|row| matches!(row.entry, AnalysisRowEntry::File { .. }))
        };
        ui.horizontal_wrapped(|ui| {
            section(ui, "Analysis", &self.subtitle);
            let filter_changed = crate::ui::filter_field(
                ui,
                filter_id,
                &mut self.filter,
                "Filter",
                "Filter files or folders",
            );
            let sort_changed = sort_menu(ui, &mut self.table.sort);
            if changed || filter_changed || sort_changed {
                self.revision = Some(model.analysis_revision);
                self.visible = visible_rows(current, &self.filter, self.table.sort.as_ref());
                self.filtered_files = (!self.filter.trim().is_empty())
                    .then(|| self.visible.iter().copied().filter(is_file).collect());
            }
        });
        if let Some((savings, detail)) = &self.prediction {
            ui.horizontal_wrapped(|ui| {
                if self.filtered_files.is_some() {
                    ui.colored_label(palette(ui).muted, "Overall");
                }
                ui.strong(savings);
                ui.separator();
                ui.colored_label(palette(ui).muted, detail);
            });
        }
        if let AnalysisActivity::Failed { detail } = &current.activity {
            status(ui, detail, true);
        }

        let selected: Vec<_> = self
            .table
            .selection
            .keys()
            .map(AnalysisRowId)
            .filter(is_file)
            .collect();
        ui.horizontal_wrapped(|ui| {
            toolbar::commands(
                ui,
                model,
                current,
                actions,
                &toolbar::Scope {
                    selected: &selected,
                    filtered_files: self.filtered_files.as_deref(),
                    total: self.total_files,
                    has_selection: !self.table.selection.is_empty(),
                },
            );
            if let Some(visible) = &self.filtered_files {
                ui.end_row();
                let hidden_selected = if selected.is_empty() {
                    0
                } else {
                    selected.len()
                        - visible
                            .iter()
                            .filter(|id| self.table.selection.contains(id.0))
                            .count()
                };
                let mut count = format!("{} selected · {} visible", selected.len(), visible.len());
                if hidden_selected > 0 {
                    count.push_str(&format!(" · {hidden_selected} selected hidden by filter"));
                }
                let colors = palette(ui);
                ui.colored_label(
                    if hidden_selected > 0 {
                        colors.warning
                    } else {
                        colors.muted
                    },
                    count,
                );
                if self.total_files > visible.len() && self.table.selection.is_empty() {
                    ui.colored_label(colors.warning, "All includes filtered files");
                }
            }
            if !self.table.selection.is_empty() && ui.link("Clear selection").clicked() {
                self.table.selection.clear();
            }
        });

        if self.visible.is_empty() {
            ui.label(if !self.filter.trim().is_empty() {
                "No matching files. Edit the filter to show more."
            } else if current.activity == AnalysisActivity::Discovering {
                "Looking for videos…"
            } else {
                "No videos found. Check the extensions in Settings or choose another folder."
            });
            return;
        }
        let columns = columns(true);
        if let Some(row) = self
            .table
            .selection
            .cursor()
            .and_then(|key| current.rows.get(&AnalysisRowId(key)))
        {
            details(ui, row);
        }
        let table = table(ui, Table::new(&mut self.table, &columns))
            .id_salt(("analysis-table", current.id.0))
            .accessibility_label("Analysis files")
            .reorder_columns(true)
            .multi_select(true)
            .max_height(ui.available_height())
            .show(
                ui,
                &mut Rows::Local {
                    generation: current,
                    ids: &self.visible,
                },
            );
        self.table_id = Some(table.response.id);
        if table.sort_changed {
            self.revision = None;
            ui.ctx().request_repaint();
        }
    }
}

fn columns(sortable: bool) -> [Column<'static>; 8] {
    let by_key = |col: Column<'static>| if sortable { col.sortable() } else { col };
    [
        by_key(Column::new("file", "File").fill().min_width(140.0)),
        Column::new("folder", "Folder")
            .fill()
            .min_width(105.0)
            .hide_below(1010.0),
        Column::new("level", "Status").width(145.0),
        Column::new("codec", "Codec").width(80.0).hide_below(860.0),
        by_key(
            Column::new("input", "Input")
                .width(100.0)
                .text_right()
                .hide_below(650.0),
        ),
        by_key(
            Column::new("output", "Output")
                .width(100.0)
                .text_right()
                .hide_below(650.0),
        ),
        by_key(Column::new("saved", "Saved").width(110.0).text_right()),
        by_key(
            Column::new("reduction", "Reduction")
                .width(110.0)
                .text_right()
                .hide_below(740.0),
        ),
    ]
}

fn details(ui: &mut egui::Ui, row: &AnalysisRow) {
    egui::Panel::bottom("analysis-details")
        .frame(crate::ui::inspector(ui))
        .default_size(ui.spacing().interact_size.y * 4.0)
        .size_range(52.0..=ui.available_height().max(104.0) * 0.5)
        .resizable(true)
        .show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| show_details(ui, row));
        });
}

pub(crate) fn remote_table(
    ui: &mut egui::Ui,
    state: &mut TableState,
    page: &crfty_network::wire::AnalysisPage,
    filter: &str,
) {
    if let Some(row) = state
        .selection
        .cursor()
        .and_then(|id| page.rows.iter().find(|r| r.id.0 == id))
    {
        details(ui, row);
    }
    let needle = filter.trim().to_lowercase();
    let visible: Vec<_> = page
        .rows
        .iter()
        .filter(|row| needle.is_empty() || row.display_path.text.to_lowercase().contains(&needle))
        .collect();
    if visible.is_empty() {
        ui.label(if !needle.is_empty() {
            "No matching files on this page."
        } else if page.activity == AnalysisActivity::Discovering {
            "Looking for videos…"
        } else {
            "No videos found. Check file extensions in Settings."
        });
        return;
    }
    let columns = columns(false);
    table(ui, Table::new(state, &columns))
        .id_salt(("server-analysis", &page.generation, page.offset))
        .accessibility_label("Analysis files")
        .multi_select(true)
        .max_height(ui.available_height())
        .show(ui, &mut Rows::Remote(&visible));
}

pub(crate) fn activity(activity: &AnalysisActivity) -> &'static str {
    match activity {
        AnalysisActivity::Discovering => "Discovering files",
        AnalysisActivity::Discovered => "Discovery complete",
        AnalysisActivity::BasicScanning => "Scanning media",
        AnalysisActivity::Ready => "Ready",
        AnalysisActivity::Cancelled => "Cancelled",
        AnalysisActivity::Failed { .. } => "Scan failed",
    }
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
    if file_failure(row).is_some() {
        return None;
    }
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
        Some(ApplicableLevel::Analyzed { .. }) => "Analyzed · predicted",
        Some(ApplicableLevel::Converted { .. }) => "Converted",
    }
}

fn output_bytes(row: &AnalysisRow) -> Option<u64> {
    match &standing(row)?.applicable {
        ApplicableLevel::Analyzed { prediction } => Some(prediction.predicted_size),
        ApplicableLevel::Converted {
            summary:
                ConversionSummary::Encoded { output_size, .. }
                | ConversionSummary::Remuxed { output_size, .. },
        } => *output_size,
        _ => None,
    }
}

fn input_bytes(row: &AnalysisRow) -> Option<u64> {
    match standing(row).map(|status| &status.applicable) {
        Some(ApplicableLevel::Converted {
            summary:
                ConversionSummary::Encoded { input_size, .. }
                | ConversionSummary::Remuxed { input_size, .. },
        }) => *input_size,
        _ => metadata(row).map(|media| media.size_bytes),
    }
}

fn saved_bytes(row: &AnalysisRow) -> Option<i128> {
    Some(i128::from(input_bytes(row)?) - i128::from(output_bytes(row)?))
}

fn reduction(row: &AnalysisRow) -> Option<f64> {
    let input = input_bytes(row)?;
    let output = output_bytes(row)?;
    (input > 0).then(|| 100.0 * (1.0 - output as f64 / input as f64))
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
    ui.strong(&row.display_path.text);
    if row.display_path.lossy {
        ui.colored_label(
            palette(ui).warning,
            "Some characters in this path cannot be displayed.",
        );
    }
    if let Some(failure) = file_failure(row) {
        status(ui, file_failure_description(failure), true);
        if metadata(row).is_some() {
            ui.colored_label(
                palette(ui).warning,
                "Previous metadata shown. Scan again to refresh.",
            );
        }
        if let AnalysisScanFailure::TimedOut { diagnostic }
        | AnalysisScanFailure::Rejected { diagnostic }
        | AnalysisScanFailure::InvalidOutput { diagnostic, .. }
        | AnalysisScanFailure::Supervision { diagnostic, .. } = failure
            && !diagnostic.text.is_empty()
        {
            ui.collapsing("Diagnostic details", |ui| {
                ui.label(&diagnostic.text);
            });
        }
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
            ui.horizontal_wrapped(|ui| {
                ui.strong("Analyzed");
                show_prediction(ui, prediction);
            });
        }
        ui.horizontal_wrapped(|ui| {
            if standing.analyze == standing.convert {
                ui.label(format!(
                    "Analyze and convert · {}",
                    eligibility(&standing.analyze)
                ));
            } else {
                ui.label(format!("Analyze · {}", eligibility(&standing.analyze)));
                ui.separator();
                ui.label(format!("Convert · {}", eligibility(&standing.convert)));
            }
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

enum Rows<'a> {
    Remote(&'a [&'a AnalysisRow]),
    Local {
        generation: &'a AnalysisGeneration,
        ids: &'a [AnalysisRowId],
    },
}

impl Rows<'_> {
    fn row(&self, index: usize) -> Option<&AnalysisRow> {
        match self {
            Self::Local { generation, ids } => {
                ids.get(index).and_then(|id| generation.rows.get(id))
            }
            Self::Remote(rows) => rows.get(index).copied(),
        }
    }

    fn folder(&self, row: &AnalysisRow) -> String {
        let Self::Local { generation, .. } = self else {
            return row
                .display_path
                .text
                .rsplit_once('/')
                .map_or(MISSING, |(folder, _)| folder)
                .to_owned();
        };
        let Some(parent) = row.parent.and_then(|id| generation.rows.get(&id)) else {
            return MISSING.to_owned();
        };
        let path = std::path::Path::new(&parent.display_path.text);
        generation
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
        match self {
            Self::Local { ids, .. } => ids.len(),
            Self::Remote(rows) => rows.len(),
        }
    }

    fn row_key(&self, row: usize) -> u64 {
        self.row(row).map_or(0, |row| row.id.0)
    }

    fn row_label(&self, row: usize) -> Option<String> {
        self.row(row).map(|row| {
            let mut label = format!(
                "{}, {}, {}",
                row.display_name.text,
                level(row),
                opt_bytes(output_bytes(row))
            );
            if let Some(saved) = saved_bytes(row) {
                label.push_str(&format!(", {} saved", signed_bytes(saved)));
            }
            label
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
            "level" => {
                let colors = palette(ui);
                let (label, color) = match level(row) {
                    failure @ ("Scan failed" | "Folder unreadable") => (failure, colors.danger),
                    stale @ "Scanned · stale" => (stale, colors.warning),
                    "Converted" => ("Converted", colors.success),
                    "Analyzed · predicted" => ("Predicted", colors.active),
                    "Discovered" => ("Discovered", colors.muted),
                    other => (other, ui.visuals().text_color()),
                };
                cell.label(ui, egui::RichText::new(label).color(color))
            }
            "saved" | "reduction" => {
                let colors = palette(ui);
                let value = if cell.key == "saved" {
                    saved_bytes(row).map(|value| (signed_bytes(value), value < 0))
                } else {
                    reduction(row).map(|value| (format!("{value:.1}%"), value < 0.0))
                };
                let Some((value, growth)) = value else {
                    cell.label(ui, MISSING);
                    return;
                };
                let color = if growth {
                    colors.warning
                } else if cell.key == "reduction" {
                    colors.muted
                } else if matches!(
                    standing(row).map(|status| &status.applicable),
                    Some(ApplicableLevel::Analyzed { .. })
                ) {
                    colors.active
                } else {
                    colors.success
                };
                cell.label(ui, egui::RichText::new(value).color(color))
            }
            "codec" => cell.label(
                ui,
                metadata(row).map_or_else(|| MISSING.to_owned(), |media| codec(&media.codec)),
            ),
            "input" => {
                let value = opt_bytes(input_bytes(row));
                if metadata(row).is_some() && file_failure(row).is_some() {
                    cell.label(
                        ui,
                        egui::RichText::new(format!("{value} old")).color(palette(ui).warning),
                    )
                } else {
                    cell.label(ui, value)
                }
            }
            "output" => cell.label(ui, opt_bytes(output_bytes(row))),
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

    fn analyzed(id: u64, name: &str, input: u64, output: u64) -> AnalysisRow {
        use crfty_core::{
            ContentKey, Crf, HistoricalLevel, MediaContainer, QualityMetric, QualityScore,
            QualityTarget, SearchPrediction, VideoCodec,
        };

        let mut row = file(id, name);
        row.entry = AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned {
                content_key: ContentKey(format!("source-{id}")),
                metadata: VideoMeta {
                    codec: VideoCodec::H264,
                    container: MediaContainer::Matroska,
                    width: 1920,
                    height: 1080,
                    rotation_degrees: 0,
                    duration_ms: 180_000,
                    size_bytes: input,
                    audio: Vec::new(),
                    subtitle_count: 0,
                },
                refresh_failure: None,
                status: Box::new(AnalysisRowStatus {
                    applicable: ApplicableLevel::Analyzed {
                        prediction: SearchPrediction {
                            metric: QualityMetric::Vmaf,
                            crf: Crf(31_250),
                            score: QualityScore(9_650),
                            predicted_size: output,
                            predicted_percent_basis_points: (output as f64 * 10_000. / input as f64)
                                as u32,
                            predicted_duration_ms: 45_000,
                            requested_target: QualityTarget(95),
                            successful_target: QualityTarget(95),
                        },
                    },
                    historical: HistoricalLevel::Analyzed,
                    analyze: RowEligibility::Eligible,
                    convert: RowEligibility::Eligible,
                }),
            },
        };
        row
    }

    fn converted(id: u64, input_size: Option<u64>, output_size: Option<u64>) -> AnalysisRow {
        let mut row = file(id, "settled.mkv");
        row.entry = AnalysisRowEntry::File {
            scan: AnalysisFileScan::SettledOutput {
                source_content_key: crfty_core::ContentKey("input".into()),
                output_content_key: crfty_core::ContentKey("output".into()),
                metadata: None,
                refresh_failure: None,
                status: Box::new(AnalysisRowStatus {
                    applicable: ApplicableLevel::Converted {
                        summary: ConversionSummary::Remuxed {
                            input_size,
                            output_size,
                            decided_at: crfty_core::UnixMillis(0),
                            source_run: crfty_core::RunId(1),
                        },
                    },
                    historical: crfty_core::HistoricalLevel::Converted,
                    analyze: RowEligibility::Eligible,
                    convert: RowEligibility::Eligible,
                }),
            },
        };
        row
    }

    #[test]
    fn saved_bytes_sort_predictions_and_measurements_by_amount() {
        let generation = AnalysisGeneration {
            id: AnalysisGenerationId(1),
            roots: Vec::new(),
            activity: AnalysisActivity::Ready,
            rows: [
                converted(1, None, Some(300)),
                converted(2, Some(400), Some(100)),
                analyzed(3, "large.mkv", 10_000, 9_000),
                analyzed(4, "growth.mkv", 300, 500),
            ]
            .into_iter()
            .map(|row| (row.id, row))
            .collect(),
        };
        for (sort, expected) in [
            (fastframe_ui::ColumnSort::Ascending, [4, 2, 3, 1]),
            (fastframe_ui::ColumnSort::Descending, [3, 2, 4, 1]),
        ] {
            let sort = fastframe_ui::TableSort {
                column: "saved".to_owned(),
                sort,
            };
            assert_eq!(
                visible_rows(&generation, "", Some(&sort)),
                expected.map(AnalysisRowId)
            );
        }
    }

    #[test]
    fn reductions_use_source_measurements_and_leave_sparse_facts_last() {
        let small = converted(2, Some(400), Some(100));
        let larger = converted(3, Some(200), Some(300));
        assert_eq!(input_bytes(&small), Some(400));
        assert_eq!(input_bytes(&larger), Some(200));
        assert_eq!(reduction(&small), Some(75.0));
        assert_eq!(reduction(&larger), Some(-50.0));
        assert_eq!(reduction(&converted(1, None, Some(20))), None);
        assert_eq!(reduction(&converted(1, Some(0), Some(20))), None);
        let generation = AnalysisGeneration {
            id: AnalysisGenerationId(1),
            roots: Vec::new(),
            activity: AnalysisActivity::Ready,
            rows: [file(1, "unknown.mkv"), small, larger]
                .into_iter()
                .map(|row| (row.id, row))
                .collect(),
        };
        for column in ["input", "reduction"] {
            for (direction, expected) in [
                (fastframe_ui::ColumnSort::Ascending, [3, 2, 1]),
                (fastframe_ui::ColumnSort::Descending, [2, 3, 1]),
            ] {
                let sort = fastframe_ui::TableSort {
                    column: column.to_owned(),
                    sort: direction,
                };
                assert_eq!(
                    visible_rows(&generation, "", Some(&sort)),
                    expected.map(AnalysisRowId)
                );
            }
        }
    }

    #[test]
    fn filtered_scope_excludes_unreadable_folders_and_keeps_full_prediction_coverage() {
        let mut folder = file(1, "matches-folder");
        folder.entry = AnalysisRowEntry::Folder {
            failure: Some(AnalysisDirectoryFailure::PermissionDenied),
        };
        let mut model = Model::default();
        model.analysis.current = Some(AnalysisGeneration {
            id: AnalysisGenerationId(1),
            roots: Vec::new(),
            activity: AnalysisActivity::Ready,
            rows: [
                folder,
                analyzed(2, "matches-growth.mkv", 200, 500),
                converted(3, Some(1_000), Some(200)),
            ]
            .into_iter()
            .map(|row| (row.id, row))
            .collect(),
        });
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780.0, 520.0))
            .build_ui_state(
                |ui, (view, model, actions): &mut (AnalysisView, Model, Actions)| {
                    view.show(ui, model, actions);
                },
                (AnalysisView::default(), model, Actions::default()),
            );
        harness
            .get_by_role_and_label(egui::Role::TextInput, "Filter")
            .click();
        harness.run_steps(3);
        harness.event(egui::Event::Text("matches".to_owned()));
        harness.run_steps(3);
        let view = &harness.state().0;
        assert_eq!(view.visible, [AnalysisRowId(1), AnalysisRowId(2)]);
        assert_eq!(
            view.filtered_files.as_deref(),
            Some([AnalysisRowId(2)].as_slice())
        );
        for value in [
            "0 selected · 1 visible",
            "All includes filtered files",
            "Overall",
            "300 B predicted growth",
            "200 B to 500 B  ·  1 of 2 files",
        ] {
            harness.get(
                egui_kittest::kittest::By::new()
                    .role(egui::Role::Label)
                    .value(value),
            );
        }
        harness.get_by_role_and_label(
            egui::Role::Row,
            "matches-growth.mkv, Analyzed · predicted, 500 B, −300 B saved",
        );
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
        assert!(
            harness
                .query_all_by_value("2 selected · 2 visible · 1 selected hidden by filter")
                .next()
                .is_some()
        );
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
            telemetry: Default::default(),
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
        harness.get_by_label("Clear filter").click();
        harness.run_steps(3);
        assert!(harness.state().0.filter.is_empty());
        assert_eq!(harness.state().0.visible.len(), 3);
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

#[cfg(test)]
mod large_folder_tests;
mod order;
mod summary;
pub(crate) mod toolbar;
use order::visible_rows;

use crfty_core::{
    AnalysisActivity, AnalysisDirectoryFailure, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowStatus,
    AnalysisScanFailure, ApplicableLevel, ConversionSummary, ReuseStanding, RowEligibility,
    VideoMeta, display_file_name,
};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

use crate::{
    app::Actions,
    display::{
        MISSING, codec, duration, opt_bytes, show_prediction, signed_bytes, skip_kind, status,
    },
    runtime::Model,
    ui::{Palette, palette, section, table},
};

#[derive(Default)]
pub(crate) struct AnalysisView {
    generation: Option<AnalysisGenerationId>,
    table: TableState,
    table_id: Option<egui::Id>,
    visible: Vec<AnalysisRowId>,
    filtered_files: Option<Vec<AnalysisRowId>>,
    summary: summary::Summary,
    revision: Option<u64>,
    filter: String,
}

#[derive(Clone, Copy)]
pub(crate) enum Source<'a> {
    Local(&'a AnalysisGeneration),
    Remote(&'a crfty_network::wire::AnalysisPage),
}

impl<'a> Source<'a> {
    fn row(self, id: AnalysisRowId) -> Option<&'a AnalysisRow> {
        match self {
            Self::Local(generation) => generation.rows.get(&id),
            Self::Remote(page) => {
                // File pages preserve the generation's row-ID order.
                let index = page.rows.binary_search_by_key(&id, |row| row.id).ok()?;
                page.rows.get(index)
            }
        }
    }

    fn is_file(self, id: AnalysisRowId) -> bool {
        self.row(id)
            .is_some_and(|row| matches!(row.entry, AnalysisRowEntry::File { .. }))
    }

    fn folder(self, row: &AnalysisRow) -> String {
        let Self::Local(generation) = self else {
            return row
                .display_path
                .text
                .rsplit_once('/')
                .and_then(|(folder, _)| display_file_name(std::path::Path::new(folder)))
                .unwrap_or_else(|| MISSING.to_owned());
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
    display_file_name(std::path::Path::new(path)).unwrap_or_else(|| path.to_owned())
}

impl AnalysisView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        let current = model.read.analysis.current.as_ref();
        let generation = current.map(|current| current.id);
        if self.generation != generation {
            self.generation = generation;
            self.reset(ui);
        }
        let Some(current) = current else {
            Self::empty(ui, |ui| toolbar::choose(ui, model, actions));
            return;
        };
        let blocking = model.read.tools.blocking_summary();
        let access = toolbar::Access {
            can_cancel: actions.can_control(),
            can_control: model.writable() && actions.can_control(),
            scan_blocked: blocking.as_deref(),
        };
        if self.revision != Some(model.analysis_revision) {
            self.summary = summary::Summary::from_generation(current);
            self.revision = Some(model.analysis_revision);
            self.rebuild(Source::Local(current));
        }
        if let Some(command) = self.render(
            ui,
            Source::Local(current),
            access,
            |_| {},
            |ui| toolbar::choose(ui, model, actions),
        ) {
            toolbar::submit(ui, actions, current.id, command);
        }
    }

    pub(crate) fn empty(ui: &mut egui::Ui, choose: impl FnOnce(&mut egui::Ui)) {
        ui.heading("Analysis");
        crate::ui::empty(
            ui,
            fastframe_ui::Icon::Search,
            "Find videos worth converting",
            "Scan folders for metadata, then queue an optional analysis to predict output size.",
        );
        ui.vertical_centered(choose);
    }

    pub(crate) fn reset(&mut self, ui: &egui::Ui) -> bool {
        self.table.selection.clear();
        self.revision = None;
        self.filter.clear();
        let focused = self
            .table_id
            .take()
            .is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
        if focused {
            ui.memory_mut(|memory| memory.request_focus(ui.make_persistent_id("analysis-filter")));
        }
        focused
    }

    fn rebuild(&mut self, source: Source<'_>) {
        self.visible = match source {
            Source::Local(generation) => visible_rows(
                generation.rows.values(),
                &self.filter,
                self.table.sort.as_ref(),
            ),
            Source::Remote(page) => visible_rows(page.rows.iter(), &self.filter, None),
        };
        // An unfiltered page is still a subset of the server generation.
        let partial_page =
            matches!(source, Source::Remote(page) if page.total > page.rows.len() as u64);
        self.filtered_files =
            (partial_page || !self.filter.trim().is_empty()).then(|| match source {
                Source::Remote(_) => self.visible.clone(),
                Source::Local(_) => self
                    .visible
                    .iter()
                    .copied()
                    .filter(|&id| source.is_file(id))
                    .collect(),
            });
    }

    pub(crate) fn render(
        &mut self,
        ui: &mut egui::Ui,
        source: Source<'_>,
        access: toolbar::Access<'_>,
        notices: impl FnOnce(&mut egui::Ui),
        controls: impl FnOnce(&mut egui::Ui),
    ) -> Option<toolbar::Command> {
        let remote = matches!(source, Source::Remote(_));
        let filter_id = ui.make_persistent_id("analysis-filter");

        let (state, total, subtitle) = match source {
            Source::Local(generation) => (
                &generation.activity,
                self.summary.files,
                std::borrow::Cow::Borrowed(self.summary.subtitle.as_str()),
            ),
            Source::Remote(page) => (
                &page.activity,
                usize::try_from(page.total).unwrap_or(usize::MAX),
                std::borrow::Cow::Owned(format!(
                    "{} · {} files",
                    activity(&page.activity),
                    page.total
                )),
            ),
        };
        let changed = ui
            .horizontal_wrapped(|ui| {
                section(ui, "Analysis", &subtitle);
                order::controls(
                    ui,
                    filter_id,
                    &mut self.filter,
                    (!remote).then_some(&mut self.table.sort),
                )
            })
            .inner;
        if changed || remote {
            self.rebuild(source);
        }
        self.summary
            .show_prediction(ui, self.filtered_files.is_some());
        if let AnalysisActivity::Failed { detail } = state {
            status(ui, detail, true);
        }
        notices(ui);
        let selection = &self.table.selection;
        let selected_count = match source {
            Source::Local(_) => {
                selection.len()
                    - self
                        .summary
                        .unreadable_folders
                        .iter()
                        .filter(|id| selection.contains(id.0))
                        .count()
            }
            Source::Remote(page) => page
                .rows
                .iter()
                .filter(|row| selection.contains(row.id.0))
                .count(),
        };
        let scope = toolbar::Scope {
            selected_count,
            selected_files: &|| {
                selection
                    .keys()
                    .map(AnalysisRowId)
                    .filter(|&id| source.is_file(id))
                    .collect()
            },
            filtered_files: self.filtered_files.as_deref(),
            total,
            has_selection: !selection.is_empty(),
        };
        let (command, clear) = ui
            .horizontal_wrapped(|ui| {
                controls(ui);
                let command = toolbar::commands(ui, state, access, &scope, remote);
                scope.status(ui, &self.table, remote);
                (
                    command,
                    scope.has_selection && ui.link("Clear selection").clicked(),
                )
            })
            .inner;
        if clear {
            self.table.selection.clear();
        }
        self.show_rows(ui, source, state);
        command
    }

    fn show_rows(&mut self, ui: &mut egui::Ui, source: Source<'_>, activity: &AnalysisActivity) {
        let detail_row = self
            .table
            .selection
            .cursor()
            .and_then(|key| source.row(AnalysisRowId(key)));
        if let Some(row) = detail_row {
            details(ui, row);
        }
        if self.visible.is_empty() {
            ui.label(if !self.filter.trim().is_empty() {
                "No matching files. Edit the filter to show more."
            } else if *activity == AnalysisActivity::Discovering {
                "Looking for videos…"
            } else {
                "No videos found. Check the extensions in Settings or choose another folder."
            });
            return;
        }
        let columns = columns(matches!(source, Source::Local(_)));
        let salt = match source {
            Source::Local(generation) => egui::IdSalt::new(("analysis-table", generation.id.0)),
            Source::Remote(page) => {
                egui::IdSalt::new(("server-analysis", &page.generation, page.offset))
            }
        };
        let table = table(ui, Table::new(&mut self.table, &columns))
            .id_salt(salt)
            .accessibility_label("Analysis files")
            .reorder_columns(true)
            .multi_select(true)
            .max_height(ui.available_height())
            .show(
                ui,
                &mut Rows {
                    source,
                    ids: &self.visible,
                },
            );
        self.table_id = Some(table.response.id);
        reveal_with_inspector(
            ui,
            detail_row,
            &table,
            self.table.selection.cursor(),
            self.visible.iter().map(|id| id.0),
        );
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
    crate::ui::inspector::show(ui, "analysis", 1060., 4., |ui| {
        egui::ScrollArea::vertical().show(ui, |ui| show_details(ui, row));
    });
}

fn reveal_with_inspector(
    ui: &egui::Ui,
    detail_row: Option<&AnalysisRow>,
    table: &fastframe_ui::TableResponse,
    cursor: Option<u64>,
    mut keys: impl Iterator<Item = u64>,
) {
    // The inspector may reduce the table height on the frame after the first pick.
    if detail_row.is_none()
        && table.selection_changed
        && let Some(cursor) = cursor
        && let Some(index) = keys.position(|key| key == cursor)
    {
        table.scroll_to_row(ui, index, None);
    }
}

fn activity(activity: &AnalysisActivity) -> &'static str {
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

#[derive(Clone, Copy)]
enum Level {
    FolderUnreadable,
    ScanFailed,
    Discovered,
    Stale,
    Scanned,
    Predicted,
    Converted,
}

impl Level {
    fn of(row: &AnalysisRow) -> Self {
        if matches!(row.entry, AnalysisRowEntry::Folder { .. }) {
            return Self::FolderUnreadable;
        }
        if file_failure(row).is_some() {
            return Self::ScanFailed;
        }
        match standing(row).map(|status| &status.applicable) {
            None => Self::Discovered,
            Some(ApplicableLevel::Scanned {
                reuse: ReuseStanding::Inapplicable,
            }) => Self::Stale,
            Some(ApplicableLevel::Scanned { .. }) => Self::Scanned,
            Some(ApplicableLevel::Analyzed { .. }) => Self::Predicted,
            Some(ApplicableLevel::Converted { .. }) => Self::Converted,
        }
    }

    /// The row's accessible label spells out what the cell abbreviates.
    const fn label(self) -> &'static str {
        match self {
            Self::Predicted => "Analyzed · predicted",
            other => other.short(),
        }
    }

    const fn short(self) -> &'static str {
        match self {
            Self::FolderUnreadable => "Folder unreadable",
            Self::ScanFailed => "Scan failed",
            Self::Discovered => "Discovered",
            Self::Stale => "Scanned · stale",
            Self::Scanned => "Scanned",
            Self::Predicted => "Predicted",
            Self::Converted => "Converted",
        }
    }

    const fn color(self, colors: &Palette) -> egui::Color32 {
        match self {
            Self::FolderUnreadable | Self::ScanFailed => colors.danger,
            Self::Stale => colors.warning,
            Self::Converted => colors.success,
            Self::Predicted => colors.active,
            Self::Discovered => colors.muted,
            Self::Scanned => colors.text,
        }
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
    if matches!(
        standing(row).map(|s| &s.applicable),
        Some(ApplicableLevel::Analyzed { .. })
    ) {
        ui.strong(format!("{}  ·  Analyzed", row.display_path.text));
    } else {
        ui.strong(&row.display_path.text);
    }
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
        match &standing.applicable {
            ApplicableLevel::Analyzed { prediction } => show_prediction(ui, prediction),
            ApplicableLevel::Scanned {
                reuse: ReuseStanding::Inapplicable,
            } => {
                status(
                    ui,
                    "The earlier quality search cannot be reused for this file.",
                    false,
                );
                if standing.analyze == RowEligibility::Eligible {
                    ui.label("Queue Analyze to get a current prediction.");
                }
            }
            _ => {}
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
        RowEligibility::Skip { reason } => skip_kind(reason.into()),
    }
}

struct Rows<'a> {
    source: Source<'a>,
    ids: &'a [AnalysisRowId],
}

impl Rows<'_> {
    fn row(&self, index: usize) -> Option<&AnalysisRow> {
        self.source.row(*self.ids.get(index)?)
    }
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
            let mut label = format!(
                "{}, {}, {}",
                row.display_path.text,
                Level::of(row).label(),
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
            "folder" => cell.label(ui, self.source.folder(row)),
            "level" => {
                let level = Level::of(row);
                cell.label(
                    ui,
                    egui::RichText::new(level.short()).color(level.color(&palette(ui))),
                )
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
    use crfty_engine::driver::{DriverEvent, ViewSnapshot};
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    pub(super) fn file(id: u64, name: &str) -> AnalysisRow {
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
    fn server_page_limits_visible_commands_without_changing_all_or_disclosing_roots() {
        use crfty_core::AnalysisSelection;
        use crfty_network::wire::AnalysisPage;
        let page = AnalysisPage {
            generation: "server-4".into(),
            activity: AnalysisActivity::Discovered,
            offset: 0,
            total: 300,
            unreadable_folders: 0,
            unavailable_entries: 0,
            rows: vec![file(4, "Films/2026/scene.mkv"), file(8, r"clip\one.mkv")],
        };
        let source = Source::Remote(&page);
        assert_eq!(
            source
                .row(AnalysisRowId(4))
                .map(|row| source.folder(row))
                .as_deref(),
            Some("2026")
        );
        assert_eq!(
            source
                .row(AnalysisRowId(8))
                .map(|row| source.folder(row))
                .as_deref(),
            Some(MISSING)
        );
        let mut view = AnalysisView::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, selected: &mut Option<AnalysisSelection>| {
                    if let Some(toolbar::Command::Scan(selection)) = view.render(
                        ui,
                        source,
                        toolbar::Access {
                            can_control: true,
                            can_cancel: true,
                            scan_blocked: None,
                        },
                        |_| {},
                        |_| {},
                    ) {
                        *selected = Some(selection);
                    }
                },
                None,
            );
        assert!(
            harness
                .query_all_by_value("All includes files outside this view")
                .next()
                .is_some()
        );
        harness.get_by_label("Scan options").click();
        harness.run_steps(3);
        harness.get_by_label("Scan visible (2)").click();
        harness.run_steps(3);
        assert_eq!(
            harness.state(),
            &Some(AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(4), AnalysisRowId(8)]
            })
        );
        harness.get_by_label("Scan all (300)").click();
        harness.run_steps(3);
        assert_eq!(harness.state(), &Some(AnalysisSelection::AllFiles));
    }

    pub(super) fn analyzed(id: u64, name: &str, input: u64, output: u64) -> AnalysisRow {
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
                            predicted_duration_ms: Some(45_000),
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

    pub(super) fn converted(
        id: u64,
        input_size: Option<u64>,
        output_size: Option<u64>,
    ) -> AnalysisRow {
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
                converted(5, Some(800), Some(500)),
                file(6, "unknown.mkv"),
            ]
            .into_iter()
            .map(|row| (row.id, row))
            .collect(),
        };
        for (sort, expected) in [
            (fastframe_ui::ColumnSort::Ascending, [4, 2, 5, 3, 1, 6]),
            (fastframe_ui::ColumnSort::Descending, [3, 2, 5, 4, 1, 6]),
        ] {
            let sort = fastframe_ui::TableSort {
                column: "saved".to_owned(),
                sort,
            };
            assert_eq!(
                visible_rows(generation.rows.values(), "", Some(&sort)),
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
                    visible_rows(generation.rows.values(), "", Some(&sort)),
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
        model.read.analysis.current = Some(AnalysisGeneration {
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
        model.read.analysis.current = Some(AnalysisGeneration {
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
        let mut recovered = model.read.analysis.clone();
        let recovered_generation = recovered.current.as_mut().ok_or("missing generation")?;
        recovered_generation
            .rows
            .insert(AnalysisRowId(10_005), file(10_005, "beta-added-later.mkv"));
        send.send(DriverEvent::ViewSnapshot(Box::new(ViewSnapshot {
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

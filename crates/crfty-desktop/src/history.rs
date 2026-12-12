use std::{collections::BTreeSet, path::Path};

use crfty_core::{
    FailureKind, HistoryBrowseFacts, HistoryOutcome, MetricScore, Observation, ObservedOutcome,
    QualityMetric, SourceAssessment, TranslatedOutcome,
};
use crfty_engine::{
    coordinator::EngineRuntime,
    history_store::{BrowsePage, Cursor, Direction, Entry, Order, PageRequest},
    os_actions::{open_path, reveal_path},
};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

use crate::{
    app::{Actions, View},
    display::{MISSING, codec, duration, opt_bytes, status},
    runtime::Task,
    ui::{palette, secondary, table},
};

pub(crate) mod import;

const PAGE_SIZE: usize = 50;
const OUTCOMES: [HistoryOutcome; 7] = [
    HistoryOutcome::Converted,
    HistoryOutcome::Remuxed,
    HistoryOutcome::NotWorthwhile,
    HistoryOutcome::Analyzed,
    HistoryOutcome::Failed,
    HistoryOutcome::Stopped,
    HistoryOutcome::Incomplete,
];

#[derive(Default)]
pub(crate) struct HistoryView {
    task: Option<Task<BrowsePage>>,
    requested: bool,
    page: Option<BrowsePage>,
    page_starts: Vec<Cursor>,
    page_revision: Option<u64>,
    scroll_to_start: bool,
    search: String,
    outcome: Option<HistoryOutcome>,
    sort: Sort,
    table: TableState,
    error: Option<String>,
}

impl HistoryView {
    pub(crate) fn reading(&self) -> bool {
        self.task.is_some()
    }

    pub(crate) fn poll(
        &mut self,
        context: &egui::Context,
        engine: Option<&EngineRuntime>,
        changed: bool,
        active: bool,
    ) {
        if changed {
            self.restart();
        }
        if let Some(task) = self.task.as_mut()
            && let Some(result) = task.poll(context)
        {
            self.task = None;
            if self.requested {
                match result {
                    Ok(page) => self.accept_page(page),
                    Err(error) => self.error = Some(error),
                }
            }
        }
        if active
            && !self.requested
            && self.task.is_none()
            && let Some(engine) = engine
        {
            self.requested = true;
            let reader = engine.history_reader();
            let search = self.search.clone();
            let outcomes = self.outcome.map(|outcome| BTreeSet::from([outcome]));
            let (order, direction) = self.sort.order();
            let after = self.page_starts.last().cloned();
            match Task::spawn(context, "read History", move || {
                reader
                    .browse(PageRequest {
                        order,
                        direction,
                        outcomes,
                        search: Some(search),
                        after: after.as_ref(),
                        limit: PAGE_SIZE,
                    })
                    .map_err(|error| {
                        tracing::warn!(%error, "Could not read History page");
                        format!("Could not read History. {error}")
                    })
            }) {
                Ok(task) => self.task = Some(task),
                Err(error) => {
                    tracing::warn!(%error, "Could not start History reader");
                    self.error = Some(error);
                }
            }
        }
    }

    fn accept_page(&mut self, page: BrowsePage) {
        if !self.page_starts.is_empty() && self.page_revision != Some(page.revision) {
            self.restart();
            return;
        }
        if self
            .table
            .selection
            .cursor()
            .is_some_and(|key| !page.entries.iter().any(|entry| entry.seq == key))
        {
            self.table.selection.clear();
        }
        self.page_revision = Some(page.revision);
        self.page = Some(page);
    }

    fn restart(&mut self) {
        self.page_starts.clear();
        self.page_revision = None;
        self.request_page();
    }

    fn request_page(&mut self) {
        self.requested = false;
        self.page = None;
        self.error = None;
        self.scroll_to_start = true;
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, actions: &mut Actions, can_import: bool) {
        let (mut previous, mut next) = (false, false);
        let filter_id = ui.make_persistent_id("history-filter");
        ui.horizontal_wrapped(|ui| {
            ui.heading("History");
            if let Some(page) = &self.page
                && !page.entries.is_empty()
            {
                let offset = self.page_starts.len() * PAGE_SIZE;
                if !self.page_starts.is_empty() || page.next.is_some() {
                    previous = crate::ui::tool(
                        ui,
                        fastframe_ui::Icon::ChevronLeft,
                        "Previous page",
                        "Show the previous page",
                        !self.page_starts.is_empty(),
                        false,
                    )
                    .clicked();
                    next = crate::ui::tool(
                        ui,
                        fastframe_ui::Icon::ChevronRight,
                        "Next page",
                        "Show the next page",
                        page.next.is_some(),
                        false,
                    )
                    .clicked();
                }
                ui.colored_label(
                    palette(ui).muted,
                    if offset == 0 && page.next.is_none() {
                        if page.matched == 1 {
                            "1 record".to_owned()
                        } else {
                            format!("{} records", page.matched)
                        }
                    } else {
                        format!(
                            "{}–{} of {} records",
                            offset + 1,
                            offset + page.entries.len(),
                            page.matched
                        )
                    },
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary(
                    ui,
                    can_import && actions.can_use_files(),
                    "Import V2 History…",
                    "Choose a V2 History export to add imported records.",
                )
                .clicked()
                {
                    import::pick(ui, actions);
                }
            });
        });
        let previous_outcome = self.outcome;
        let previous_sort = self.sort;
        let mut search_changed = false;
        ui.horizontal_wrapped(|ui| {
            search_changed = crate::ui::filter_field(
                ui,
                filter_id,
                &mut self.search,
                "Search file names",
                "Filter file names",
            );
            let label = ui.label("Status");
            egui::ComboBox::from_id_salt("history-status")
                .selected_text(self.outcome.map_or("Completed work", outcome_label))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.outcome, None, "Completed work");
                    for outcome in OUTCOMES {
                        ui.selectable_value(
                            &mut self.outcome,
                            Some(outcome),
                            outcome_label(outcome),
                        );
                    }
                })
                .response
                .labelled_by(label.id);
            let label = ui.label("Sort");
            egui::ComboBox::from_id_salt("history-sort")
                .selected_text(self.sort.label())
                .show_ui(ui, |ui| {
                    for sort in [Sort::Recent, Sort::Name, Sort::Input] {
                        ui.selectable_value(&mut self.sort, sort, sort.label());
                    }
                })
                .response
                .labelled_by(label.id);
            if (!self.search.is_empty() || self.outcome.is_some())
                && secondary(
                    ui,
                    true,
                    "Reset filters",
                    "Clear the name and return to completed work.",
                )
                .clicked()
            {
                self.search.clear();
                self.outcome = None;
                search_changed = true;
            }
        });
        if search_changed || self.outcome != previous_outcome || self.sort != previous_sort {
            self.table.selection.clear();
            self.restart();
            ui.ctx().request_repaint();
        }
        if let Some(error) = &self.error {
            status(ui, error, true);
            if secondary(ui, true, "Refresh History", "Retry the current search.").clicked() {
                self.restart();
                ui.ctx().request_repaint();
            }
            return;
        }
        let Some(page) = &self.page else {
            ui.spinner();
            ui.label("Reading History");
            return;
        };
        if page.entries.is_empty() {
            if self.search.is_empty() && self.outcome.is_none() {
                crate::ui::empty(
                    ui,
                    fastframe_ui::Icon::Clock,
                    "No completed work yet",
                    "Use the status filter to see failed, stopped or interrupted runs.",
                );
            } else {
                crate::ui::empty(
                    ui,
                    fastframe_ui::Icon::Clock,
                    "No matching records",
                    "Try another file name or reset the filters.",
                );
            }
            return;
        }
        if previous || next {
            if previous {
                self.page_starts.pop();
            } else if let Some(cursor) = &page.next {
                self.page_starts.push(cursor.clone());
            }
            self.table.selection.clear();
            self.request_page();
            ui.ctx().request_repaint();
            return;
        }

        let columns = [
            Column::new("name", "Source").fill().min_width(130.0),
            Column::new("status", "Status").width(143.0),
            Column::new("date", "Date").width(106.0),
            Column::new("codec", "Codec").width(75.0).hide_below(680.),
            Column::new("input", "Input").width(95.0).text_right(),
            Column::new("output", "Output").width(95.0).text_right(),
        ];
        let selected = self.table.selection.cursor();
        if let Some(entry) =
            selected.and_then(|key| page.entries.iter().find(|entry| entry.seq == key))
        {
            let control = ui.spacing().interact_size.y;
            let limit = (ui.available_height() / 2.0).max(control * 2.0);
            egui::Panel::bottom("history-inspector")
                .frame(crate::ui::inspector(ui))
                .resizable(true)
                .default_size((control * 6.0).min(limit))
                .size_range(control * 2.0..=limit)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.strong(format!(
                            "Record {}  ·  {}",
                            entry.seq,
                            outcome_label(HistoryOutcome::of(&entry.observation))
                        ));
                        if crate::ui::tool(
                            ui,
                            fastframe_ui::Icon::X,
                            "Close details",
                            "Return to the full table.",
                            true,
                            false,
                        )
                        .clicked()
                        {
                            self.table.selection.clear();
                        }
                    });
                    egui::ScrollArea::vertical()
                        .id_salt(("history-record", entry.seq))
                        .show(ui, |ui| show_detail(ui, entry, actions));
                });
        }
        let mut table = table(ui, Table::new(&mut self.table, &columns))
            .id_salt("history-table")
            .accessibility_label("Conversion history")
            .max_height(ui.available_height());
        if std::mem::take(&mut self.scroll_to_start) {
            table = table.scroll_to_row(0, Some(egui::Align::TOP));
        }
        table.show(ui, &mut Rows(&page.entries));
        if selected != self.table.selection.cursor() {
            ui.ctx().request_repaint();
        }
    }
}

fn show_detail(ui: &mut egui::Ui, entry: &Entry, actions: &mut Actions) {
    match &entry.paths {
        Some(paths) => ui.strong(paths.source.to_string_lossy()),
        None => ui.label("Source path unavailable"),
    };
    let prediction = match &entry.observation {
        Observation::Native(native) => match &native.outcome {
            ObservedOutcome::Analyzed { search } | ObservedOutcome::Converted { search, .. } => {
                Some(&search.analysis.measurement)
            }
            ObservedOutcome::Failed { kind, .. } => {
                status(ui, failure_label(*kind), true);
                None
            }
            ObservedOutcome::NotWorthwhile {
                requested, floor, ..
            } => {
                ui.label(format!(
                    "No worthwhile result between VMAF {} and {}",
                    requested.0, floor.0
                ));
                None
            }
            _ => None,
        },
        Observation::Translated(_) => {
            ui.label("Imported from V2 History");
            None
        }
    };
    let source = Source::of(&entry.observation);
    let facts = HistoryBrowseFacts::of(&entry.observation);
    ui.horizontal_wrapped(|ui| {
        if let (Some(width), Some(height)) = (source.width, source.height) {
            ui.label(format!("{width} × {height}"));
        }
        if let Some(time) = source.duration {
            ui.label(format!("Duration {}", duration(time)));
        }
        if let Some(score) = score(&entry.observation) {
            let label = match score.metric {
                QualityMetric::Vmaf => "VMAF",
            };
            ui.label(format!("{label} {:.2}", f64::from(score.score.0) / 100.0));
        }
        if let Some(crf) = facts.quality {
            ui.label(format!("CRF {:.2}", crf as f64 / 1_000.0));
        }
        if let Some(prediction) = prediction {
            ui.label(format!(
                "Predicted output {}  ·  Encode time {}",
                opt_bytes(Some(prediction.predicted_size)),
                duration(prediction.predicted_duration_ms)
            ));
        }
        if facts.after.is_some() || facts.took.is_some() {
            ui.strong(format!(
                "Measured output {}  ·  Encode time {}",
                opt_bytes(facts.after),
                facts.took.map_or_else(|| MISSING.to_owned(), duration)
            ));
        }
    });
    if let Some(path) = native_source_path(entry) {
        ui.horizontal(|ui| {
            if secondary(
                ui,
                actions.can_use_files(),
                "Open source",
                "Open the current file at the recorded source path.",
            )
            .clicked()
            {
                actions.open_path(ui.ctx(), View::History, path.to_path_buf(), open_path);
            }
            if secondary(
                ui,
                actions.can_use_files(),
                "Show source folder",
                "Reveal the recorded source in the file manager.",
            )
            .clicked()
            {
                actions.open_path(ui.ctx(), View::History, path.to_path_buf(), reveal_path);
            }
        });
    }
}

fn native_source_path(entry: &Entry) -> Option<&Path> {
    match (&entry.observation, &entry.paths) {
        (Observation::Native(_), Some(paths)) => Some(&paths.source),
        _ => None,
    }
}

fn score(observation: &Observation) -> Option<MetricScore> {
    match observation {
        Observation::Native(native) => match &native.outcome {
            ObservedOutcome::Analyzed { search } | ObservedOutcome::Converted { search, .. } => {
                Some(MetricScore {
                    metric: search.analysis.profile.metric,
                    score: search.analysis.measurement.score,
                })
            }
            _ => None,
        },
        Observation::Translated(translated) => match &translated.outcome {
            TranslatedOutcome::Analyzed { quality }
            | TranslatedOutcome::Converted { quality, .. } => {
                quality.score.map(|score| MetricScore {
                    metric: translated.origin.quality_metric(),
                    score,
                })
            }
            TranslatedOutcome::NotWorthwhile { .. } => None,
        },
    }
}

fn failure_label(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SearchStart => "Could not start the quality search.",
        FailureKind::SearchRun => "The quality search failed.",
        FailureKind::EncodeStart => "Could not start encoding.",
        FailureKind::EncodeRun => "Encoding failed.",
        FailureKind::RemuxStart => "Could not start remuxing.",
        FailureKind::RemuxRun => "Remuxing failed.",
        FailureKind::AdapterPanicked { .. } => "The media worker stopped unexpectedly.",
        FailureKind::OutputPrepare => "Could not prepare the output.",
        FailureKind::OutputPromote => "Could not move the output into place.",
        FailureKind::OutputConflict => {
            "The output could not be settled because its destination changed."
        }
        FailureKind::SourceConflict { assessment } => match assessment {
            SourceAssessment::IdentityDiffers | SourceAssessment::PropertiesChanged => {
                "The source changed during processing."
            }
            SourceAssessment::Absent => "The source disappeared during processing.",
            SourceAssessment::Matched | SourceAssessment::Unassessable => {
                "The source could not be verified."
            }
        },
        FailureKind::Internal => "An internal error interrupted the run.",
    }
}

fn outcome_label(outcome: HistoryOutcome) -> &'static str {
    match outcome {
        HistoryOutcome::Converted => "Converted",
        HistoryOutcome::Remuxed => "Remuxed",
        HistoryOutcome::NotWorthwhile => "Not worthwhile",
        HistoryOutcome::Analyzed => "Analyzed",
        HistoryOutcome::Failed => "Failed",
        HistoryOutcome::Stopped => "Stopped",
        HistoryOutcome::Incomplete => "Interrupted",
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Sort {
    #[default]
    Recent,
    Name,
    Input,
}

impl Sort {
    fn label(self) -> &'static str {
        match self {
            Self::Recent => "Newest first",
            Self::Name => "File name",
            Self::Input => "Largest input first",
        }
    }

    fn order(self) -> (Order, Direction) {
        match self {
            Self::Recent => (Order::Date, Direction::Descending),
            Self::Name => (Order::File, Direction::Ascending),
            Self::Input => (Order::Before, Direction::Descending),
        }
    }
}

#[derive(Default)]
struct Source<'a> {
    codec: Option<&'a crfty_core::VideoCodec>,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<u64>,
}

impl<'a> Source<'a> {
    fn of(observation: &'a Observation) -> Self {
        match observation {
            Observation::Native(native) => {
                native
                    .source
                    .as_ref()
                    .map_or_else(Self::default, |source| Self {
                        codec: Some(&source.codec),
                        width: Some(source.width),
                        height: Some(source.height),
                        duration: Some(source.duration_ms),
                    })
            }
            Observation::Translated(translated) => Self {
                codec: translated.source.codec.as_ref(),
                width: translated.source.width,
                height: translated.source.height,
                duration: translated.source.duration_ms,
            },
        }
    }
}

fn file_name(entry: &Entry) -> String {
    entry.paths.as_ref().map_or_else(
        || "Path unavailable".to_owned(),
        |paths| {
            let source = paths.source.to_string_lossy();
            source
                .rsplit(['/', '\\'])
                .next()
                .filter(|name| !name.is_empty())
                .map_or_else(|| "Path unavailable".to_owned(), str::to_owned)
        },
    )
}

struct Rows<'a>(&'a [Entry]);

impl TableDelegate for Rows<'_> {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn row_key(&self, row: usize) -> u64 {
        self.0.get(row).map_or(0, |entry| entry.seq)
    }

    fn row_label(&self, row: usize) -> Option<String> {
        self.0.get(row).map(|entry| {
            format!(
                "{}, {}",
                file_name(entry),
                outcome_label(HistoryOutcome::of(&entry.observation))
            )
        })
    }

    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(entry) = self.0.get(cell.row) else {
            return;
        };
        let observation = &entry.observation;
        match cell.key {
            "name" => cell.label(ui, file_name(entry)),
            "status" => {
                let colors = palette(ui);
                let outcome = HistoryOutcome::of(observation);
                let color = match outcome {
                    HistoryOutcome::Failed => colors.danger,
                    HistoryOutcome::Stopped | HistoryOutcome::Incomplete => colors.warning,
                    HistoryOutcome::Converted | HistoryOutcome::Remuxed => colors.success,
                    HistoryOutcome::Analyzed => colors.active,
                    HistoryOutcome::NotWorthwhile => colors.muted,
                };
                cell.label(
                    ui,
                    egui::RichText::new(outcome_label(outcome))
                        .color(color)
                        .strong(),
                )
            }
            "date" => cell.label(
                ui,
                observation
                    .dated_at()
                    .and_then(|at| i64::try_from(at.0).ok())
                    .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
                    .map_or_else(
                        || MISSING.to_owned(),
                        |time| {
                            time.to_zoned_datetime(jiff::tz::TimeZone::system())
                                .date()
                                .to_string()
                        },
                    ),
            ),
            "codec" => cell.label(
                ui,
                Source::of(observation)
                    .codec
                    .map_or_else(|| MISSING.to_owned(), codec),
            ),
            "input" => cell.label(ui, opt_bytes(HistoryBrowseFacts::of(observation).before)),
            "output" => cell.label(ui, opt_bytes(HistoryBrowseFacts::of(observation).after)),
            _ => return,
        };
    }
}

#[cfg(test)]
mod tests;

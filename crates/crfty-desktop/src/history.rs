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
            let search = self.search.trim().to_owned();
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

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, actions: &mut Actions) {
        let find = crate::ui::shortcut(ui, egui::Modifiers::COMMAND, egui::Key::F);
        ui.heading("History");
        let previous_outcome = self.outcome;
        let previous_sort = self.sort;
        let mut search_changed = false;
        ui.horizontal_wrapped(|ui| {
            let label = ui.label("Search file names");
            let search = ui
                .add(egui::TextEdit::singleline(&mut self.search).hint_text("Filter by name…"))
                .labelled_by(label.id)
                .on_hover_text("Find a literal part of the file name  ·  Ctrl+F");
            if find {
                search.request_focus();
            }
            search_changed = search.changed();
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
                }).response.labelled_by(label.id);
            let label = ui.label("Sort");
            egui::ComboBox::from_id_salt("history-sort")
                .selected_text(self.sort.label())
                .show_ui(ui, |ui| {
                    for sort in [Sort::Recent, Sort::Name, Sort::Input] {
                        ui.selectable_value(&mut self.sort, sort, sort.label());
                    }
                }).response.labelled_by(label.id);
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
            if self.search.trim().is_empty() && self.outcome.is_none() {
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
        let offset = self.page_starts.len() * PAGE_SIZE;
        let (mut previous, mut next) = (false, false);
        ui.horizontal_wrapped(|ui| {
            previous = secondary(
                ui,
                !self.page_starts.is_empty(),
                "Previous page",
                "Show the previous set of records.",
            )
            .clicked();
            next = secondary(
                ui,
                page.next.is_some(),
                "Next page",
                "Show the next set of records.",
            )
            .clicked();
            ui.colored_label(
                palette(ui).muted,
                format!(
                    "{}–{} of {} records",
                    offset + 1,
                    offset + page.entries.len(),
                    page.matched
                ),
            );
        });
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
                        if secondary(ui, true, "Close details", "Return to the full table.")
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
        Some(paths) => ui.label(paths.source.to_string_lossy()),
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
        Observation::Translated(_) => None,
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
mod tests {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use crfty_core::{
        ExecutionSettings, NativeObservation, ObservationId, ObservationPaths, Operation, RunId,
        ToolRevisions, UnixMillis,
    };
    use crfty_engine::{
        coordinator::{EngineConfig, ToolsConfig},
        history_store::HistoryStore,
        tools::discovery::DiscoveryEnvironment,
    };
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    use super::*;

    #[test]
    fn shortcut_focuses_search_and_reset_clears_filters() {
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 480.0))
            .build_ui_state(
                |ui, view: &mut HistoryView| view.show(ui, &mut actions),
                HistoryView {
                    outcome: Some(HistoryOutcome::Failed),
                    ..HistoryView::default()
                },
            );
        harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
        harness.step();
        harness.event(egui::Event::Text("demo".to_owned()));
        harness.step();
        assert_eq!(harness.state().search, "demo");
        harness.get_by_label("Reset filters").click();
        harness.step();
        assert!(harness.state().search.is_empty());
        assert_eq!(harness.state().outcome, None);
    }

    struct Fixture {
        view: HistoryView,
        engine: EngineRuntime,
        actions: Actions,
        changed: bool,
    }

    fn wait_for_page(
        harness: &mut Harness<'_, Fixture>,
        ready: impl Fn(&BrowsePage) -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            harness.step();
            let view = &harness.state().view;
            if let Some(error) = &view.error {
                return Err(error.clone());
            }
            if view.page.as_ref().is_some_and(&ready) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("History did not show the expected page".to_owned())
    }

    #[test]
    fn desktop_browses_persisted_pages_and_hides_actions_for_sparse_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let last = u64::try_from(PAGE_SIZE)? + 1;
        let mut store = HistoryStore::open(directory.path())?;
        for seq in 1..=last {
            let path = (seq != last).then(|| ObservationPaths {
                source: directory.path().join(format!("movie-{seq:03}.mkv")),
                output: None,
            });
            store.record(
                Observation::Native(Box::new(NativeObservation {
                    run_id: RunId(seq),
                    operation: Operation::Convert,
                    source: None,
                    revisions: ToolRevisions {
                        ab_av1: "fixture".to_owned(),
                        ffmpeg: "fixture".to_owned(),
                        encoder: "fixture".to_owned(),
                    },
                    outcome: ObservedOutcome::Stopped,
                    started_at: None,
                    finished_at: Some(UnixMillis(seq)),
                })),
                path,
                false,
            )?;
        }
        drop(store);
        let engine = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?;
        let fixture = Fixture {
            view: HistoryView {
                outcome: Some(HistoryOutcome::Stopped),
                ..HistoryView::default()
            },
            engine,
            actions: Actions::default(),
            changed: false,
        };
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 520.0))
            .build_ui_state(
                |ui, fixture: &mut Fixture| {
                    fixture.view.poll(
                        ui.ctx(),
                        Some(&fixture.engine),
                        std::mem::take(&mut fixture.changed),
                        true,
                    );
                    fixture.view.show(ui, &mut fixture.actions);
                },
                fixture,
            );
        let first_page = |page: &BrowsePage| {
            page.entries.first().is_some_and(|entry| {
                entry.seq == last && entry.observation.id() == ObservationId::Native(RunId(last))
            })
        };
        wait_for_page(&mut harness, first_page)?;
        harness.get_by_label(&format!("1–{PAGE_SIZE} of {last} records"));
        harness
            .get_by_role_and_label(egui::Role::Row, "Path unavailable, Stopped")
            .click();
        harness.run();
        harness.get_by_label("Source path unavailable");
        assert!(harness.query_by_label("Open source").is_none());
        assert!(harness.query_by_label("Show source folder").is_none());

        harness
            .get_by_role_and_label(egui::Role::Button, "Next page")
            .click();
        wait_for_page(&mut harness, |page| page.entries.len() == 1)?;
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Button, "Next page")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_label(&format!("{last}–{last} of {last} records"));

        harness
            .get_by_role_and_label(egui::Role::Button, "Previous page")
            .click();
        wait_for_page(&mut harness, first_page)?;
        harness
            .get_by_role_and_label(egui::Role::Button, "Next page")
            .click();
        wait_for_page(&mut harness, |page| page.entries.len() == 1)?;
        harness.state_mut().changed = true;
        wait_for_page(&mut harness, first_page)?;

        let reader = harness.state().engine.history_reader();
        let context = harness.ctx.clone();
        let (loaded, loaded_page) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let view = &mut harness.state_mut().view;
        view.request_page();
        view.requested = true;
        view.task = Some(Task::spawn(
            &context,
            "read stale History page",
            move || {
                let page = reader
                    .browse(PageRequest {
                        order: Order::Date,
                        direction: Direction::Descending,
                        outcomes: Some(BTreeSet::from([HistoryOutcome::Stopped])),
                        search: Some("movie-002".to_owned()),
                        after: None,
                        limit: PAGE_SIZE,
                    })
                    .map_err(|error| error.to_string())?;
                loaded
                    .send(page.matched)
                    .map_err(|error| error.to_string())?;
                wait.recv_timeout(Duration::from_secs(3))
                    .map_err(|error| error.to_string())?;
                Ok(page)
            },
        )?);
        assert_eq!(loaded_page.recv_timeout(Duration::from_secs(3))?, 1);
        harness
            .get_by_role_and_label(egui::Role::TextInput, "Search file names")
            .click();
        harness.event(egui::Event::Text("MOVIE-001".to_owned()));
        harness.step();
        assert_eq!(harness.state().view.search, "MOVIE-001");
        assert!(harness.state().view.page.is_none());
        assert!(harness.state().view.reading());
        release.send(())?;
        wait_for_page(&mut harness, |page| page.matched == 1)?;
        harness.get_by_role_and_label(egui::Role::Row, "movie-001.mkv, Stopped");

        let view = &mut harness.state_mut().view;
        view.page = None;
        view.error = Some("Could not read History".to_owned());
        harness.run();
        harness.get_by_label("Could not read History");
        harness
            .get_by_role_and_label(egui::Role::Button, "Refresh History")
            .click();
        harness.step();
        wait_for_page(&mut harness, |page| page.matched == 1)?;
        Ok(())
    }
}

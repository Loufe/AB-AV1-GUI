use std::{collections::BTreeSet, path::Path};

use crfty_core::queue_projection::Status;
use crfty_core::{
    DurationMs, FailureKind, HistoryBrowseFacts, HistoryOutcome, Observation, ObservedOutcome,
    QualityMetric, SourceAssessment, TranslatedOutcome, UnixMillis, display_file_name,
};
use crfty_engine::{
    coordinator::UserCommandSender,
    history_store::{BrowsePage, Cursor, Direction, Entry, Order, PageRequest},
    os_actions::{open_path, reveal_path},
};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

use crate::{
    app::{Actions, View},
    display::{
        MISSING, codec, crf, duration, opt_bytes, outcome, outcome_color, show_measurements,
        show_native_run_evidence, status,
    },
    runtime::Task,
    ui::{palette, secondary, table},
};

pub(crate) mod import;
pub(crate) mod results;

use results::Results;

const PAGE_SIZE: usize = crfty_core::DISPLAY_PAGE_SIZE as usize;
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
    results: Results<Entry, Cursor>,
    error: Option<String>,
}

impl HistoryView {
    pub(crate) fn reading(&self) -> bool {
        self.task.is_some()
    }

    pub(crate) fn poll(
        &mut self,
        context: &egui::Context,
        commands: Option<&UserCommandSender>,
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
                    Ok(page) => {
                        self.requested = self.results.receive(
                            page.entries,
                            page.matched,
                            page.revision,
                            page.next,
                        )
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        }
        if active
            && !self.requested
            && self.task.is_none()
            && let Some(commands) = commands
        {
            self.requested = true;
            let commands = commands.clone();
            let search = self.results.search.clone();
            let outcomes = self
                .results
                .outcome
                .map(|outcome| BTreeSet::from([outcome]));
            let (order, direction) = self.results.sort.order();
            let after = self.results.cursor().cloned();
            match Task::spawn(context, "read History", move || {
                commands
                    .read_history(PageRequest {
                        order,
                        direction,
                        outcomes,
                        search: Some(search),
                        after: after.as_ref(),
                        limit: PAGE_SIZE,
                    })
                    .map_err(|error| error.to_string())
            }) {
                Ok(task) => self.task = Some(task),
                Err(error) => {
                    tracing::warn!(%error, "Could not start History reader");
                    self.error = Some(error);
                }
            }
        }
    }

    fn restart(&mut self) {
        self.results.restart();
        self.requested = false;
        self.error = None;
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, actions: &mut Actions, can_import: bool) {
        if self.results.controls(ui, true, usize::MAX, |ui| {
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
            false
        }) {
            self.requested = false;
            self.error = None;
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
        self.results.show(ui, Some(actions));
    }
}

fn filter_id(ui: &egui::Ui) -> egui::Id {
    ui.make_persistent_id("history-filter")
}

fn filters(
    ui: &mut egui::Ui,
    text: &mut String,
    search_limit: usize,
    status: &mut Option<HistoryOutcome>,
    sort_by: &mut Sort,
) -> bool {
    let filter_id = filter_id(ui);
    let previous_outcome = *status;
    let previous_sort = *sort_by;
    let mut search_changed = false;
    ui.horizontal_wrapped(|ui| {
        search_changed = crate::ui::filter_field(
            ui,
            filter_id,
            text,
            search_limit,
            "Search file names",
            "Filter file names",
        );
        let label = ui.label("Status");
        egui::ComboBox::from_id_salt("history-status")
            .selected_text(status.map_or("Completed work", |choice| outcome(choice.into())))
            .show_ui(ui, |ui| {
                ui.selectable_value(status, None, "Completed work");
                for choice in OUTCOMES {
                    ui.selectable_value(status, Some(choice), outcome(choice.into()));
                }
            })
            .response
            .labelled_by(label.id);
        let label = ui.label("Sort");
        egui::ComboBox::from_id_salt("history-sort")
            .selected_text(sort_by.label())
            .show_ui(ui, |ui| {
                for sort in [Sort::Recent, Sort::Name, Sort::Input] {
                    ui.selectable_value(sort_by, sort, sort.label());
                }
            })
            .response
            .labelled_by(label.id);
        if (!text.is_empty() || status.is_some())
            && secondary(
                ui,
                true,
                "Reset filters",
                "Clear the name and return to completed work.",
            )
            .clicked()
        {
            text.clear();
            *status = None;
            search_changed = true;
        }
    });
    search_changed || *status != previous_outcome || *sort_by != previous_sort
}

fn show_page(
    ui: &mut egui::Ui,
    state: &mut TableState,
    reset_scroll: &mut bool,
    entries: &[impl Record],
    actions: Option<&mut Actions>,
) -> egui::Response {
    let columns = [
        Column::new("name", "Source").fill().min_width(130.0),
        Column::new("status", "Status").width(143.0),
        Column::new("date", "Date").width(106.0),
        Column::new("codec", "Codec").width(75.0).hide_below(680.),
        Column::new("input", "Input").width(95.0).text_right(),
        Column::new("output", "Output").width(95.0).text_right(),
    ];
    let selected = state.selection.cursor();
    let selection =
        selected.and_then(|key| entries.iter().enumerate().find(|(_, row)| row.seq() == key));
    if let Some((_, entry)) = selection {
        crate::ui::inspector::show(ui, "history", 910., 6., |ui| {
            ui.horizontal(|ui| {
                ui.strong(format!(
                    "Record {}  ·  {}",
                    entry.seq(),
                    outcome(HistoryOutcome::of(entry.observation()).into())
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
                    state.selection.clear();
                }
            });
            egui::ScrollArea::vertical()
                .id_salt(("history-record", entry.seq()))
                .show(ui, |ui| show_detail(ui, entry, actions));
        });
    }
    let mut table = table(ui, Table::new(state, &columns))
        .id_salt("history-table")
        .accessibility_label("Conversion history")
        .max_height(ui.available_height());
    if std::mem::take(reset_scroll) {
        table = match selection {
            Some((index, _)) => table.scroll_to_row(index, None),
            None => table.scroll_to_row(0, Some(egui::Align::TOP)),
        };
    }
    let response = table.show(ui, &mut Rows(entries));
    crate::ui::inspector::reveal_cursor(
        ui,
        &response,
        state.selection.cursor(),
        entries,
        Record::seq,
    );
    if selected != state.selection.cursor() {
        ui.ctx().request_repaint();
    }
    response.response
}

fn show_audio(ui: &mut egui::Ui, streams: &[crfty_core::AudioStreamMeta]) {
    use crfty_core::AudioCodec;
    for (index, stream) in streams.iter().enumerate() {
        let mut fields = vec![format!("Audio {}", index + 1)];
        if let Some(codec) = &stream.codec {
            fields.push(
                match codec {
                    AudioCodec::Aac => "AAC",
                    AudioCodec::Ac3 => "AC-3",
                    AudioCodec::Eac3 => "E-AC-3",
                    AudioCodec::Dts => "DTS",
                    AudioCodec::Opus => "Opus",
                    AudioCodec::Flac => "FLAC",
                    AudioCodec::Mp3 => "MP3",
                    AudioCodec::Other(name) => name,
                }
                .to_owned(),
            );
        }
        if let Some(code) = &stream.language {
            fields.push(code.clone());
        }
        if let Some(channels) = stream.channels {
            fields.push(format!("{channels} ch"));
        }
        if let Some(rate) = stream.sample_rate_hz {
            fields.push(format!("{rate} Hz"));
        }
        if let Some(rate) = stream.bitrate_bps {
            fields.push(format!("{rate} bit/s"));
        }
        if fields.len() == 1 {
            fields.push(MISSING.to_owned());
        }
        ui.label(fields.join(" · "));
    }
}

fn show_source_evidence(ui: &mut egui::Ui, observation: &Observation) {
    let (time, audio) = match observation {
        Observation::Native(native) => {
            let time = match &native.outcome {
                ObservedOutcome::Analyzed { search }
                | ObservedOutcome::Converted { search, .. } => search.duration,
                ObservedOutcome::NotWorthwhile { duration, .. } => *duration,
                _ => None,
            };
            (
                time,
                native.source.as_ref().map(|source| source.audio.as_slice()),
            )
        }
        Observation::Translated(imported) => {
            for (label, stamp) in [
                ("First seen", imported.first_seen),
                ("Updated", imported.updated_at),
            ] {
                if let Some(date) = stamp.and_then(|at| date(at, jiff::tz::TimeZone::UTC)) {
                    ui.label(format!("{label} {date} UTC"));
                }
            }
            if let Some(rate) = imported.source.bitrate_bps {
                ui.label(format!("Recorded container bitrate {rate} bit/s"));
            }
            (imported.search_duration, imported.source.audio.as_deref())
        }
    };
    if let Some(elapsed) = time {
        ui.label(format!("Quality search {}", duration(elapsed.0)));
    }
    if let Some(streams) = audio {
        show_audio(ui, streams);
    }
}

fn show_detail(ui: &mut egui::Ui, entry: &impl Record, actions: Option<&mut Actions>) {
    if let Some(path) = entry.source() {
        ui.strong(path.to_string_lossy());
    } else if let Some(name) = entry.file_name() {
        ui.strong(name);
    } else {
        ui.label("Source path unavailable");
    }
    let source = Source::of(entry.observation());
    ui.horizontal_wrapped(|ui| {
        if let (Some(width), Some(height)) = (source.width, source.height) {
            ui.label(format!("{width} × {height}"));
        }
        if let Some(time) = source.duration {
            ui.label(format!("Duration {}", duration(time)));
        }
    });
    match entry.observation() {
        Observation::Native(native) => match &native.outcome {
            ObservedOutcome::Failed { kind, .. } => status(ui, failure_label(*kind), true),
            ObservedOutcome::NotWorthwhile {
                fallback, attempts, ..
            } => {
                ui.label(format!(
                    "No worthwhile result between VMAF {} and {}",
                    fallback.requested().0,
                    fallback.floor().0
                ));
                if let Some(best) = crfty_core::AnalysisAttempt::best_prediction(attempts) {
                    ui.label(format!(
                        "Smallest predicted output {}",
                        crate::display::bytes(best.predicted_size)
                    ));
                }
            }
            outcome => show_native_run_evidence(ui, outcome),
        },
        Observation::Translated(translated) => {
            ui.label("Imported from V2 History");
            if let TranslatedOutcome::Analyzed { quality }
            | TranslatedOutcome::Converted { quality, .. } = &translated.outcome
            {
                ui.horizontal_wrapped(|ui| {
                    if let Some(value) = quality.crf {
                        ui.label(format!("CRF {}", crf(value)));
                    }
                    if let Some(score) = quality.score {
                        let metric = translated.origin.quality_metric();
                        let label = match metric {
                            QualityMetric::Vmaf => "VMAF",
                        };
                        ui.label(format!("{label} {:.2}", metric.normalize(score)));
                    }
                });
            }
            let facts = HistoryBrowseFacts::of(entry.observation());
            show_measurements(ui, facts.after, facts.took.map(DurationMs));
        }
    }
    show_source_evidence(ui, entry.observation());
    if let (Some(actions), Some(path), Observation::Native(_)) =
        (actions, entry.source(), entry.observation())
    {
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

fn failure_label(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::SearchStart => "Could not start the quality search.",
        FailureKind::SearchRun => "The quality search failed.",
        FailureKind::EncodeStart => "Could not start encoding.",
        FailureKind::EncodeRun => "Encoding failed.",
        FailureKind::RemuxStart => "Could not start remuxing.",
        FailureKind::RemuxRun => "Remuxing failed.",
        FailureKind::AdapterPanicked { .. } => "The media worker stopped unexpectedly.",
        FailureKind::LibraryAccess => "Could not access the server library.",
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
        FailureKind::RemoteUnsettled { .. } => "The previous worker has not confirmed shutdown.",
        FailureKind::Internal => "An internal error interrupted the run.",
    }
}

fn date(at: UnixMillis, zone: jiff::tz::TimeZone) -> Option<jiff::civil::Date> {
    let time = jiff::Timestamp::from_millisecond(i64::try_from(at.0).ok()?).ok()?;
    Some(time.to_zoned_datetime(zone).date())
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Sort {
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

    pub(crate) fn order(self) -> (Order, Direction) {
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

pub(crate) trait Record {
    fn seq(&self) -> u64;
    fn observation(&self) -> &Observation;
    fn file_name(&self) -> Option<String>;
    fn name(&self) -> String {
        self.file_name()
            .unwrap_or_else(|| format!("Record {} · Path unavailable", self.seq()))
    }
    fn source(&self) -> Option<&Path> {
        None
    }
}

impl Record for Entry {
    fn seq(&self) -> u64 {
        self.seq
    }
    fn observation(&self) -> &Observation {
        &self.observation
    }
    fn source(&self) -> Option<&Path> {
        self.paths.as_ref().map(|paths| paths.source.as_path())
    }
    fn file_name(&self) -> Option<String> {
        self.source().and_then(display_file_name)
    }
}

struct Rows<'a, R>(&'a [R]);

impl<R: Record> TableDelegate for Rows<'_, R> {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn row_key(&self, row: usize) -> u64 {
        self.0.get(row).map_or(0, |entry| entry.seq())
    }

    fn row_label(&self, row: usize) -> Option<String> {
        self.0.get(row).map(|entry| {
            format!(
                "{}, {}",
                entry.name(),
                outcome(HistoryOutcome::of(entry.observation()).into())
            )
        })
    }

    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(entry) = self.0.get(cell.row) else {
            return;
        };
        let observation = entry.observation();
        match cell.key {
            "name" => cell.label(ui, entry.name()),
            "status" => {
                let status = Status::from(HistoryOutcome::of(observation));
                cell.label(
                    ui,
                    egui::RichText::new(outcome(status))
                        .color(outcome_color(status, &palette(ui)))
                        .strong(),
                )
            }
            "date" => cell.label(
                ui,
                observation
                    .dated_at()
                    .and_then(|at| date(at, jiff::tz::TimeZone::system()))
                    .map_or_else(|| MISSING.to_owned(), |date| date.to_string()),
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
pub(crate) mod tests;

mod chrome;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crfty_core::{AnalysisGenerationId, SessionState, ToolsCommand};
use crfty_engine::{
    coordinator::{EngineConnection, EngineOwner, EngineRuntime, UserCommandSender},
    os_actions::OsActionError,
};
use eframe::egui;

use crate::{
    analysis::AnalysisView,
    history::{HistoryView, import::ImportSummary},
    queue::QueueView,
    runtime::{EventDrain, Health, Model, NoticeSeverity, Task, accepted, start_engine},
    settings::{PathField, SettingsView},
    statistics::{Statistics, StatisticsView},
};

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum View {
    #[default]
    Queue,
    Analysis,
    History,
    Statistics,
    Settings,
}

impl View {
    fn label(self) -> &'static str {
        match self {
            Self::Queue => "Queue",
            Self::Analysis => "Analysis",
            Self::History => "History",
            Self::Statistics => "Statistics",
            Self::Settings => "Settings",
        }
    }
}

pub(crate) enum Completion {
    Done,
    Message(String),
    Path(PathField, Option<PathBuf>),
    Queued(crfty_core::QueueAddSummary),
    HistoryImport(Result<ImportSummary, &'static str>),
    Statistics(Statistics),
}

enum ActionSuccess {
    Message(String),
    HistoryImport(ImportSummary),
}

struct ActionTask {
    view: View,
    lane: Lane,
    task: Task<Completion>,
}

struct Feedback {
    lane: Lane,
    result: Result<ActionSuccess, String>,
}

#[derive(Clone, Copy)]
enum Lane {
    Control,
    Analysis(AnalysisGenerationId),
    Statistics(u64),
    Files,
    HistoryScrub,
}

impl Lane {
    fn applies_to(self, model: &Model) -> bool {
        match self {
            Self::Analysis(generation) => model
                .analysis
                .current
                .as_ref()
                .is_some_and(|current| current.id == generation),
            Self::Statistics(revision) => model.history_revision == revision,
            _ => true,
        }
    }
}

#[derive(Default)]
pub(crate) struct Actions {
    commands: Option<UserCommandSender>,
    control: Option<ActionTask>,
    files: Option<ActionTask>,
    feedback: BTreeMap<View, Feedback>,
}

impl Actions {
    pub(crate) fn can_control(&self) -> bool {
        self.commands.is_some() && self.control.is_none()
    }

    pub(crate) fn can_use_files(&self) -> bool {
        self.commands.is_some() && self.files.is_none()
    }

    pub(crate) fn command(
        &mut self,
        ctx: &egui::Context,
        view: View,
        name: &'static str,
        work: impl FnOnce(UserCommandSender) -> Result<Completion, String> + Send + 'static,
    ) -> bool {
        self.submit(Lane::Control, ctx, view, name, work)
    }

    pub(crate) fn recheck_tools(&mut self, ctx: &egui::Context, view: View) {
        self.command(ctx, view, "discover media tools", |sender| {
            accepted(sender.submit_tools(ToolsCommand::Rediscover))?;
            Ok(Completion::Done)
        });
    }

    pub(crate) fn scrub_history(&mut self, context: &egui::Context) {
        self.submit(
            Lane::HistoryScrub,
            context,
            View::Settings,
            "scrub History",
            |sender| {
                let report = sender.scrub_history().map_err(|error| error.to_string())?;
                let message = match report.observations_scrubbed {
                    0 => "History had no stored paths.".to_owned(),
                    1 => "Removed paths from 1 History record.".to_owned(),
                    count => format!("Removed paths from {count} History records."),
                };
                Ok(Completion::Message(message))
            },
        );
    }

    fn history_scrub_pending(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|action| matches!(action.lane, Lane::HistoryScrub))
    }

    pub(crate) fn analysis_command(
        &mut self,
        ctx: &egui::Context,
        generation: AnalysisGenerationId,
        name: &'static str,
        work: impl FnOnce(UserCommandSender) -> Result<Completion, String> + Send + 'static,
    ) {
        self.submit(Lane::Analysis(generation), ctx, View::Analysis, name, work);
    }

    pub(crate) fn statistics_command(
        &mut self,
        ctx: &egui::Context,
        revision: u64,
        work: impl FnOnce(UserCommandSender) -> Result<Completion, String> + Send + 'static,
    ) -> bool {
        self.submit(
            Lane::Statistics(revision),
            ctx,
            View::Statistics,
            "read statistics",
            work,
        )
    }

    pub(crate) fn files(
        &mut self,
        ctx: &egui::Context,
        view: View,
        name: &'static str,
        work: impl FnOnce(UserCommandSender) -> Result<Completion, String> + Send + 'static,
    ) {
        self.submit(Lane::Files, ctx, view, name, work);
    }

    pub(crate) fn open_path(
        &mut self,
        ctx: &egui::Context,
        view: View,
        path: PathBuf,
        action: fn(&Path) -> Result<(), OsActionError>,
    ) {
        self.files(ctx, view, "open path", move |_| {
            action(&path).map_err(|error| error.to_string())?;
            Ok(Completion::Done)
        });
    }

    fn submit(
        &mut self,
        lane: Lane,
        ctx: &egui::Context,
        view: View,
        name: &'static str,
        work: impl FnOnce(UserCommandSender) -> Result<Completion, String> + Send + 'static,
    ) -> bool {
        let slot = match lane {
            Lane::Control | Lane::Analysis(_) | Lane::Statistics(_) | Lane::HistoryScrub => {
                &mut self.control
            }
            Lane::Files => &mut self.files,
        };
        if slot.is_some() {
            return false;
        }
        let Some(sender) = self.commands.clone() else {
            return false;
        };
        self.feedback.remove(&view);
        match Task::spawn(ctx, name, move || work(sender)) {
            Ok(task) => {
                *slot = Some(ActionTask { view, lane, task });
                true
            }
            Err(error) => {
                tracing::warn!(%error, name, "Could not start desktop action");
                self.feedback.insert(
                    view,
                    Feedback {
                        lane,
                        result: Err(format!("Could not start {name}. Try again.")),
                    },
                );
                false
            }
        }
    }

    fn settle(
        &mut self,
        context: &egui::Context,
        settings: &mut SettingsView,
        model: &mut Model,
        events_current: bool,
    ) {
        self.feedback
            .retain(|_, feedback| feedback.lane.applies_to(model));
        for slot in [&mut self.control, &mut self.files] {
            let Some(action) = slot.as_mut() else {
                continue;
            };
            let lane = action.lane;
            if !events_current && matches!(lane, Lane::Analysis(_) | Lane::Statistics(_)) {
                continue;
            }
            let Some(result) = action.task.poll(context) else {
                continue;
            };
            let view = action.view;
            *slot = None;
            if !lane.applies_to(model) {
                continue;
            }
            let mut show_result = |result| {
                self.feedback.insert(view, Feedback { lane, result });
            };
            match result {
                Ok(Completion::Done) => {}
                Ok(Completion::Message(message)) => {
                    show_result(Ok(ActionSuccess::Message(message)))
                }
                Ok(Completion::Path(field, path)) => settings.choose_path(field, path),
                Ok(Completion::Queued(summary)) => {
                    use std::fmt::Write as _;
                    let mut message = format!("Added {} to the queue", summary.added);
                    for (reason, count) in summary.skipped {
                        let _ = write!(
                            message,
                            "\n{count} skipped · {}",
                            crate::display::skip_reason(&reason)
                        );
                    }
                    model.notice("Queue", NoticeSeverity::Info, message);
                }
                Ok(Completion::HistoryImport(Ok(summary))) => {
                    let severity = if summary.has_conflicts() {
                        NoticeSeverity::Warning
                    } else {
                        NoticeSeverity::Info
                    };
                    model.notice("History", severity, summary.message());
                    show_result(Ok(ActionSuccess::HistoryImport(summary)));
                }
                Ok(Completion::HistoryImport(Err(message))) => {
                    model.notice("History", NoticeSeverity::Warning, message.to_owned());
                    show_result(Err(message.to_owned()));
                }
                Ok(Completion::Statistics(statistics)) => model.statistics = Some(statistics),
                Err(error) => {
                    show_result(Err(error));
                    model.notice(
                        view.label(),
                        NoticeSeverity::Warning,
                        format!("A request failed in the {} view.", view.label()),
                    );
                }
            }
        }
    }

    fn show_feedback(&self, ui: &mut egui::Ui, view: View) {
        match self.feedback.get(&view).map(|feedback| &feedback.result) {
            Some(Ok(ActionSuccess::Message(message))) => crate::display::status(ui, message, false),
            Some(Ok(ActionSuccess::HistoryImport(summary))) => summary.show(ui),
            Some(Err(message)) => crate::display::status(ui, message, true),
            None if [&self.control, &self.files]
                .into_iter()
                .flatten()
                .any(|action| action.view == view) =>
            {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Working…");
                });
            }
            None => {}
        }
    }
}

pub(crate) fn file_dialog(start: Option<PathBuf>) -> rfd::FileDialog {
    let dialog = rfd::FileDialog::new();
    match start {
        Some(path) => dialog.set_directory(path),
        None => dialog,
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Close {
    #[default]
    Open,
    Confirm,
    StopAfterFile,
    ForceStop,
    WaitingForWorkers,
    Ready,
}

#[derive(Default)]
pub(crate) struct Desktop {
    actions: Actions,
    startup: Option<Task<EngineRuntime>>,
    model: Model,
    view: View,
    queue: QueueView,
    analysis: AnalysisView,
    history: HistoryView,
    statistics: StatisticsView,
    settings: SettingsView,
    close: Close,
    notices_open: bool,
    help_open: bool,
    #[cfg(debug_assertions)]
    gallery_open: bool,
    connection: Option<EngineConnection>,
    // Join desktop tasks before dropping the local host.
    owner: Option<EngineOwner>,
}

impl Desktop {
    fn attach(&mut self, connection: EngineConnection, owner: Option<EngineOwner>) {
        self.actions.commands = Some(connection.commands.clone());
        self.connection = Some(connection);
        self.owner = owner;
    }

    pub(crate) fn new(context: &egui::Context) -> Self {
        let (startup, model) = match start_engine(context) {
            Ok(startup) => (Some(startup), Model::default()),
            Err(error) => (
                None,
                Model {
                    health: Health::Fatal(error),
                    ..Default::default()
                },
            ),
        };
        crate::ui::Density::default().apply(context);
        Self {
            startup,
            model,
            ..Self::default()
        }
    }

    fn poll(&mut self, context: &egui::Context) {
        if let Some(startup) = self.startup.as_mut()
            && let Some(result) = startup.poll(context)
        {
            match result {
                Ok(engine) => {
                    let (owner, connection) = engine.into_parts();
                    self.attach(connection, Some(owner));
                }
                Err(error) => self.model.health = Health::Fatal(error),
            }
            self.startup = None;
        }
        let events_current = self.poll_engine_events(context);
        // The command can finish before its event reaches the desktop.
        let scrubbing = self.actions.history_scrub_pending();
        self.actions
            .settle(context, &mut self.settings, &mut self.model, events_current);
        self.settings.submit_tool_edit(context, &mut self.actions);
        self.history.poll(
            context,
            self.connection.as_ref().map(|engine| &engine.commands),
            std::mem::take(&mut self.model.history_browse_changed) || scrubbing,
            self.view == View::History
                && !self.actions.history_scrub_pending()
                && self.close == Close::Open
                && !context.input(|input| input.viewport().close_requested()),
        );
        self.poll_close(context, events_current);
    }

    fn poll_engine_events(&mut self, context: &egui::Context) -> bool {
        let Some(engine) = &mut self.connection else {
            return true;
        };
        let drained = self.model.drain_events(&engine.events, context);
        if matches!(drained, EventDrain::Disconnected)
            && !matches!(self.model.health, Health::Fatal(_))
        {
            self.model.health = Health::Reconnecting;
            match engine.reconnect_events() {
                Ok(true) => {}
                Ok(false) => context.request_repaint_after(std::time::Duration::from_millis(50)),
                Err(error) => {
                    tracing::error!(%error, "Engine event stream could not reconnect");
                    self.model.health =
                        Health::Fatal("The engine stopped unexpectedly.".to_owned());
                }
            }
        }
        if matches!(self.model.health, Health::Fatal(_)) {
            self.actions.commands = None;
            return true;
        }
        matches!(drained, EventDrain::CaughtUp)
            && !matches!(self.model.health, Health::Reconnecting)
    }

    fn poll_close(&mut self, context: &egui::Context, events_current: bool) {
        let requested =
            self.close != Close::Ready && context.input(|input| input.viewport().close_requested());
        if !events_current {
            if requested {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if self.close == Close::Open {
                    self.close = Close::WaitingForWorkers;
                }
            }
            return;
        }
        // Startup cannot accept user work yet. Let the native close proceed.
        // Dropping its Task joins the worker and drops any unpublished engine.
        let working = self.actions.control.is_some()
            || self.actions.files.is_some()
            || self.history.reading();
        let session_running = self.owner.is_some()
            && self.model.session != SessionState::Idle
            && !matches!(self.model.health, Health::Fatal(_));
        if requested {
            if session_running {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                if matches!(self.close, Close::Open | Close::WaitingForWorkers) {
                    self.close = Close::Confirm;
                }
            } else if working {
                context.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.close = Close::WaitingForWorkers;
            }
        }
        match self.close {
            Close::Confirm if !session_running => self.close = Close::Open,
            Close::StopAfterFile | Close::ForceStop if !session_running => {
                self.close = Close::WaitingForWorkers;
            }
            Close::StopAfterFile | Close::ForceStop
                if self
                    .actions
                    .feedback
                    .get(&View::Queue)
                    .is_some_and(|feedback| feedback.result.is_err()) =>
            {
                self.close = Close::Open;
                self.view = View::Queue;
            }
            _ => {}
        }
        if self.close == Close::WaitingForWorkers {
            if session_running {
                self.close = Close::Confirm;
            } else if !working {
                self.close = Close::Ready;
                context.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn health(&mut self, ui: &mut egui::Ui) {
        match &self.model.health {
            Health::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Opening application data…");
                });
            }
            Health::Ready => {}
            Health::Reconnecting => {
                ui.label("Refreshing engine state…");
            }
            Health::Fatal(message) => crate::display::status(ui, message, true),
            Health::Degraded(reason) => crate::display::status(
                ui,
                &format!("Queue and conversion are unavailable. {reason}"),
                true,
            ),
        }
    }

    fn show_notices(&mut self, context: &egui::Context) {
        egui::Window::new("Notices")
            .open(&mut self.notices_open)
            .default_width(420.0)
            .show(context, |ui| {
                if self.model.notices.is_empty() {
                    ui.label("No notices yet");
                    return;
                }
                if ui.button("Clear notices").clicked() {
                    self.model.notices.clear();
                    self.model.show_notice = false;
                    return;
                }
                let zone = jiff::tz::TimeZone::system();
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .show(ui, |ui| {
                        for notice in self.model.notices.iter().rev() {
                            let severity = match notice.severity {
                                NoticeSeverity::Info => "Info",
                                NoticeSeverity::Warning => "Warning",
                                NoticeSeverity::Error => "Error",
                            };
                            let at = notice.at.to_zoned_datetime(zone.clone());
                            ui.strong(format!(
                                "{} · {severity} · {}",
                                notice.source,
                                at.strftime("%H:%M:%S")
                            ));
                            ui.label(&notice.message);
                            ui.separator();
                        }
                    });
            });
    }

    fn close_dialog(&mut self, ui: &mut egui::Ui) {
        if self.close == Close::WaitingForWorkers {
            let response =
                egui::Modal::new(egui::Id::unique("close-after-workers")).show(ui.ctx(), |ui| {
                    ui.heading("Finishing the current operation");
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("CRFty will close when the operation finishes.");
                    });
                    if ui.button("Keep open").clicked() {
                        ui.close();
                    }
                });
            if response.should_close() {
                self.close = Close::Open;
            }
            return;
        }
        if self.close != Close::Confirm {
            return;
        }
        let response =
            egui::Modal::new(egui::Id::unique("close-during-session")).show(ui.ctx(), |ui| {
                ui.heading("A queue session is running");
                ui.label("Choose when to close CRFty.");
                ui.horizontal(|ui| {
                    if ui.button("Keep open").clicked() {
                        ui.close();
                    }
                    let enabled = self.model.writable() && self.actions.can_control();
                    for (label, command, close) in [
                        (
                            "Close after this file",
                            crfty_core::SessionCommand::StopAfterCurrent,
                            Close::StopAfterFile,
                        ),
                        (
                            "Stop now and close",
                            crfty_core::SessionCommand::ForceStop,
                            Close::ForceStop,
                        ),
                    ] {
                        if ui.add_enabled(enabled, egui::Button::new(label)).clicked()
                            && self.actions.command(
                                ui.ctx(),
                                View::Queue,
                                "stop queue",
                                move |sender| {
                                    accepted(sender.submit_session(command))?;
                                    Ok(Completion::Done)
                                },
                            )
                        {
                            self.close = close;
                        }
                    }
                });
            });
        if self.close == Close::Confirm && response.should_close() {
            self.close = Close::Open;
        }
    }
}

impl eframe::App for Desktop {
    fn logic(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        if context.input_mut(|input| input.consume_shortcut(&crate::ui::keys::QUIT)) {
            context.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.poll(context);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render(ui);
    }
}

impl Desktop {
    fn render(&mut self, ui: &mut egui::Ui) {
        self.chrome(ui);
        let frame = egui::Frame::central_panel(ui.style())
            .inner_margin(crate::ui::Density::current(ui.ctx()).margin());
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            self.health(ui);
            self.actions.show_feedback(ui, self.view);
            if self.model.show_notice
                && let Some(notice) = self.model.notices.back()
            {
                let dismiss = ui
                    .horizontal_wrapped(|ui| {
                        ui.label(&notice.message);
                        ui.small_button("Dismiss").clicked()
                    })
                    .inner;
                if dismiss {
                    self.model.show_notice = false;
                }
            }
            match self.view {
                View::Queue => self.queue.show(ui, &self.model, &mut self.actions),
                View::Analysis => self.analysis.show(ui, &self.model, &mut self.actions),
                View::History if self.connection.is_some() => self.history.show(
                    ui,
                    &mut self.actions,
                    self.model.writable() && self.model.session == SessionState::Idle,
                ),
                View::History => {}
                View::Statistics => self.statistics.show(ui, &self.model, &mut self.actions),
                View::Settings => self.settings.show(ui, &self.model, &mut self.actions),
            }
            if self.notices_open {
                self.show_notices(ui.ctx());
            }
            self.close_dialog(ui);
        });
    }
}

#[cfg(test)]
mod history_import_tests;

#[cfg(test)]
mod notice_tests;

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod tests {
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };

    use super::*;

    #[test]
    fn startup_failure_does_not_prompt_for_undiscovered_tools() {
        use egui_kittest::{Harness, kittest::Queryable};

        let desktop = Desktop {
            model: Model {
                health: Health::Fatal("Another instance holds the data lock".into()),
                ..Model::default()
            },
            ..Desktop::default()
        };
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780.0, 520.0))
            .build_ui_state(|ui, desktop| desktop.render(ui), desktop);
        harness.run();
        harness.get_by_label("Another instance holds the data lock");
        assert!(harness.query_by_label("Media tools needed").is_none());
        assert!(harness.query_by_label("Recheck tools").is_none());
    }

    #[test]
    fn analysis_replacement_clears_feedback_and_ignores_a_late_cancellation_rejection()
    -> Result<(), Box<dyn std::error::Error>> {
        use crfty_core::{AnalysisActivity, AnalysisCommand, AnalysisDisplayText, Command, Reply};
        use crfty_engine::driver::DriverHandle;

        let directory = tempfile::tempdir()?;
        let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
        let events = driver.events().ok_or("missing driver events")?;
        let begin =
            |root: &str| match driver
                .commands
                .submit(Command::Analysis(AnalysisCommand::Begin {
                    roots: vec![AnalysisDisplayText {
                        text: root.to_owned(),
                        lossy: false,
                    }],
                })) {
                Ok(Reply::AnalysisStarted { generation }) => Ok(generation),
                other => Err(format!("could not start Analysis fixture: {other:?}")),
            };
        let mut actions = Actions::default();
        let context = egui::Context::default();
        let first = begin("first")?;
        let mut model = Model::default();
        model.drain_events(events, &context);
        let mut settings = SettingsView::default();
        actions.feedback.insert(
            View::Analysis,
            Feedback {
                lane: Lane::Analysis(first),
                result: Ok(ActionSuccess::Message("Added 1 to the queue".to_owned())),
            },
        );
        actions.settle(&context, &mut settings, &mut model, true);
        assert!(actions.feedback.contains_key(&View::Analysis));

        let replacement = begin("replacement")?;
        let reply = driver
            .commands
            .submit(Command::Analysis(AnalysisCommand::SetActivity {
                generation: first,
                activity: AnalysisActivity::Cancelled,
            }))?;
        assert!(matches!(reply, Reply::Rejected { .. }));
        actions.control = Some(ActionTask {
            view: View::Analysis,
            lane: Lane::Analysis(first),
            task: Task::spawn(&context, "cancel scan fixture", move || {
                accepted(Ok(reply))?;
                Ok(Completion::Done)
            })?,
        });
        model.drain_events(events, &context);
        settle_control(&mut actions, &context, &mut settings, &mut model);
        assert_eq!(
            model.analysis.current.as_ref().map(|current| current.id),
            Some(replacement),
        );
        assert!(!actions.feedback.contains_key(&View::Analysis));
        assert!(model.notices.is_empty());
        assert!(!model.show_notice);
        Ok(())
    }

    #[test]
    fn current_analysis_failure_keeps_details_in_the_submitting_view()
    -> Result<(), Box<dyn std::error::Error>> {
        use crfty_core::{AnalysisActivity, AnalysisGeneration, EphemeralDelta};
        use crfty_engine::driver::DriverEvent;

        const REASON: &str = "could not read /tmp/private-media.mkv";
        let context = egui::Context::default();
        let generation = AnalysisGenerationId(1);
        let mut model = Model::default();
        model.analysis.current = Some(AnalysisGeneration {
            id: generation,
            activity: AnalysisActivity::Discovered,
            roots: Vec::new(),
            rows: BTreeMap::new(),
        });
        let mut actions = Actions {
            control: Some(ActionTask {
                view: View::Analysis,
                lane: Lane::Analysis(generation),
                task: Task::spawn(&context, "basic scan fixture", || Err(REASON.to_owned()))?,
            }),
            ..Actions::default()
        };
        let (send_event, events) = mpsc::channel();
        send_event.send(DriverEvent::Ephemeral(EphemeralDelta::CommandRejected {
            reason: REASON.to_owned(),
        }))?;
        model.drain_events(&events, &context);
        settle_control(
            &mut actions,
            &context,
            &mut SettingsView::default(),
            &mut model,
        );
        let feedback = actions
            .feedback
            .get(&View::Analysis)
            .ok_or("missing feedback")?;
        assert_eq!(
            feedback.result.as_ref().err().map(String::as_str),
            Some(REASON)
        );
        assert_eq!(model.notices.len(), 1);
        let notice = model.notices.front().ok_or("missing action notice")?;
        assert_eq!(notice.source, "Analysis");
        assert!(matches!(notice.severity, NoticeSeverity::Warning));
        assert_eq!(notice.message, "A request failed in the Analysis view.");
        assert!(model.show_notice);
        Ok(())
    }

    fn settle_control(
        actions: &mut Actions,
        context: &egui::Context,
        settings: &mut SettingsView,
        model: &mut Model,
    ) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while actions.control.is_some() && Instant::now() < deadline {
            actions.settle(context, settings, model, true);
            std::thread::yield_now();
        }
        assert!(actions.control.is_none());
    }

    #[test]
    fn committing_tool_paths_and_rechecking_enable_queue_in_the_same_session()
    -> Result<(), Box<dyn std::error::Error>> {
        use crfty_core::{AnalysisIntent, ExecutionSettings, Operation};
        use crfty_engine::{
            coordinator::{EngineConfig, ToolsConfig},
            tools::discovery::DiscoveryEnvironment,
        };
        use egui_kittest::{
            Harness,
            kittest::{NodeT, Queryable},
        };
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir()?;
        let engine = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?;
        let source = directory.path().join("synthetic.mkv");
        std::fs::write(&source, b"queue fixture")?;
        let added = engine.commands.queue_add_paths(
            vec![source],
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        assert_eq!(added.added, 1);
        let desktop = super::stream_tests::desktop(engine);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 520.0))
            .build_ui_state(
                |ui, desktop: &mut Desktop| {
                    desktop.poll(ui.ctx());
                    match desktop.view {
                        View::Settings => {
                            desktop
                                .settings
                                .show(ui, &desktop.model, &mut desktop.actions);
                        }
                        _ => desktop.queue.show(ui, &desktop.model, &mut desktop.actions),
                    }
                },
                desktop,
            );
        let wait_for = |harness: &mut Harness<'_, Desktop>, ready: &dyn Fn(&Desktop) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                harness.step();
                if ready(harness.state()) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("desktop did not receive the expected tool state")
        };
        let ready = |desktop: &Desktop| {
            desktop.model.tools.blocking_summary().is_none() && desktop.actions.can_control()
        };
        wait_for(&mut harness, &|desktop| {
            desktop.model.writable() && desktop.model.snapshot.durable.queue.len() == 1
        })?;
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Button, "Start queue")
                .accesskit_node()
                .is_disabled()
        );

        harness.state_mut().view = View::Settings;
        harness.run();
        let starting_folder = directory.path().join("media");
        harness
            .state_mut()
            .settings
            .choose_path(PathField::Input, Some(starting_folder));
        let ffprobe = directory.path().join("ffprobe");
        for (label, key, path) in [
            (
                "ab-av1 executable",
                egui::Key::Enter,
                directory.path().join("ab-av1"),
            ),
            (
                "FFmpeg executable",
                egui::Key::Tab,
                directory.path().join("ffmpeg"),
            ),
            ("ffprobe executable", egui::Key::Enter, ffprobe.clone()),
        ] {
            std::fs::write(&path, b"tool discovery fixture")?;
            harness
                .get_by_role_and_label(egui::Role::TextInput, label)
                .click();
            harness.run();
            harness.event(egui::Event::Text(path.to_string_lossy().into_owned()));
            harness.run();
            harness.key_press(key);
            wait_for(&mut harness, &|desktop| {
                let tools = &desktop.model.snapshot.settings.tools;
                [
                    tools.ab_av1.as_ref(),
                    tools.ffmpeg.as_ref(),
                    tools.ffprobe.as_ref(),
                ]
                .contains(&Some(&path))
                    && desktop.actions.can_control()
            })?;
        }
        wait_for(&mut harness, &ready)?;
        assert!(
            harness
                .state()
                .model
                .snapshot
                .settings
                .last_input_folder
                .is_none()
        );
        assert!(
            !harness
                .get_by_role_and_label(egui::Role::Button, "Save settings")
                .accesskit_node()
                .is_disabled()
        );

        std::fs::remove_file(&ffprobe)?;
        harness
            .get_by_role_and_label(egui::Role::Button, "Recheck tool locations")
            .click();
        wait_for(&mut harness, &|desktop| {
            desktop.model.tools.blocking_summary().is_some() && desktop.actions.can_control()
        })?;

        harness.state_mut().view = View::Queue;
        harness.run();
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Button, "Start queue")
                .accesskit_node()
                .is_disabled()
        );
        std::fs::write(ffprobe, b"restored tool discovery fixture")?;
        harness
            .get_by_role_and_label(egui::Role::Button, "Recheck tools")
            .click();
        wait_for(&mut harness, &ready)?;
        assert!(
            !harness
                .get_by_role_and_label(egui::Role::Button, "Start queue")
                .accesskit_node()
                .is_disabled()
        );
        Ok(())
    }

    #[test]
    fn closing_waits_for_an_in_flight_file_action() -> Result<(), String> {
        let context = egui::Context::default();
        let mut desktop = Desktop::default();
        let (release, wait) = mpsc::channel();
        desktop.actions.files = Some(ActionTask {
            view: View::History,
            lane: Lane::Files,
            task: Task::spawn(&context, "fixture", move || {
                wait.recv().map_err(|error| error.to_string())?;
                Ok(Completion::Done)
            })?,
        });

        let mut input = egui::RawInput::default();
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        let during = context.run_logic(&input, |ctx| desktop.poll(ctx));
        assert!(desktop.close == Close::WaitingForWorkers);
        let commands = during
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .ok_or("Missing viewport")?;
        assert!(commands.contains(&egui::ViewportCommand::CancelClose));
        assert!(!commands.contains(&egui::ViewportCommand::Close));

        release.send(()).map_err(|error| error.to_string())?;
        let timeout = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < timeout {
            let settled = context.run_logic(&egui::RawInput::default(), |ctx| desktop.poll(ctx));
            if desktop.close == Close::Ready {
                let commands = settled
                    .viewport_commands
                    .get(&egui::ViewportId::ROOT)
                    .ok_or("Missing viewport")?;
                assert!(commands.contains(&egui::ViewportCommand::Close));
                assert!(desktop.actions.files.is_none());
                return Ok(());
            }
            std::thread::yield_now();
        }
        Err("Desktop did not close after the file action settled".to_owned())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn blocked_filesystem_read_allows_control_repaint_and_defers_close()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::{
            fs::{self, File, OpenOptions},
            io::{Read, Write},
            process::Command,
            thread,
            time::{Duration, Instant},
        };

        use crfty_core::{AnalysisIntent, ExecutionSettings, Operation};
        use crfty_engine::{
            coordinator::{EngineConfig, ToolsConfig},
            tools::discovery::DiscoveryEnvironment,
        };
        use egui_kittest::{Harness, kittest::Queryable};

        const FILES: usize = 128;
        const TIMEOUT: Duration = Duration::from_secs(5);
        let directory = tempfile::tempdir()?;
        let folder = directory.path().join("media");
        fs::create_dir(&folder)?;
        for index in 0..FILES {
            fs::write(folder.join(format!("fixture-{index}.mkv")), b"video")?;
        }
        let fifo = directory.path().join("io-gate");
        assert!(Command::new("mkfifo").arg(&fifo).status()?.success());

        let config = EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        };
        let engine = EngineRuntime::start(config.clone())?;
        let desktop = super::stream_tests::desktop(engine);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 520.0))
            .build_ui_state(
                |ui, desktop: &mut Desktop| {
                    desktop.poll(ui.ctx());
                    desktop.render(ui);
                },
                desktop,
            );
        let ctx = harness.ctx.clone();
        let (repaint, repaints) = mpsc::channel();
        let renderer = thread::current().id();
        ctx.set_repaint_observer(move |_| {
            if thread::current().id() != renderer {
                let _ = repaint.send(());
            }
        });
        let (opened, reading) = mpsc::channel();
        // A read/write endpoint keeps the FIFO open without a second worker.
        // Dropping it on test failure releases the reader with EOF.
        let mut writer = OpenOptions::new().read(true).write(true).open(&fifo)?;
        let mut reader = File::open(fifo)?;
        harness.state_mut().actions.files(
            &ctx,
            View::Queue,
            "expand folder fixture",
            move |sender| {
                opened.send(()).map_err(|error| error.to_string())?;
                reader
                    .read_exact(&mut [0])
                    .map_err(|error| error.to_string())?;
                sender
                    .queue_add_paths(
                        vec![folder],
                        Operation::Convert,
                        AnalysisIntent::ReuseIfFresh,
                    )
                    .map(Completion::Queued)
            },
        );
        reading.recv_timeout(TIMEOUT)?;
        harness.step();
        harness.get_by_label("Working…");
        harness.get_by_label("Statistics").click();
        harness.step();
        repaints.recv_timeout(TIMEOUT)?;
        let deadline = Instant::now() + TIMEOUT;
        while harness.state().model.statistics.is_none() && Instant::now() < deadline {
            harness.step();
            thread::yield_now();
        }
        assert!(harness.state().model.statistics.is_some());
        assert!(harness.state().actions.files.is_some());
        assert!(harness.state().model.snapshot.durable.queue.is_empty());

        harness
            .input_mut()
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .events
            .push(egui::ViewportEvent::Close);
        harness.step();
        assert!(harness.state().close == Close::WaitingForWorkers);
        assert!(
            harness
                .output()
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|output| output
                    .commands
                    .contains(&egui::ViewportCommand::CancelClose))
        );
        harness.step();
        assert!(harness.state().close == Close::WaitingForWorkers);
        harness.get_by_label("Finishing the current operation");

        writer.write_all(&[1])?;
        repaints.recv_timeout(TIMEOUT)?;
        let deadline = Instant::now() + TIMEOUT;
        while harness.state().close != Close::Ready && Instant::now() < deadline {
            harness.step();
            thread::yield_now();
        }
        assert!(harness.state().close == Close::Ready);
        assert!(harness.state().actions.files.is_none());
        assert!(
            harness
                .output()
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|output| output.commands.contains(&egui::ViewportCommand::Close))
        );

        drop(harness);
        let restarted = EngineRuntime::start(config)?;
        let mut model = Model::default();
        model.drain_events(&restarted.events, &ctx);
        assert_eq!(model.snapshot.durable.queue.len(), FILES);
        restarted.shutdown()?;
        Ok(())
    }
}

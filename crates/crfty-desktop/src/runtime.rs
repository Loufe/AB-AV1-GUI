use std::{
    collections::{BTreeMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::mpsc,
    thread,
    time::Duration,
};

use crfty_core::{
    AnalysisProfile, AnalysisSnapshot, AppSnapshot, DurableDelta, EphemeralDelta,
    ExecutionSettings, Reply, RunId, SessionAggregates, SessionState, Telemetry, ToolAvailability,
    fold, fold_analysis, fold_config,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    driver::{DriverEvent, SubmitError},
    tools::discovery::DiscoveryEnvironment,
};
use eframe::egui;

use crate::statistics::Statistics;

const MAX_EVENTS_PER_FRAME: usize = 256;
const NOTICE_LIMIT: usize = 8;
const WORKER_SETTLE_REPAINT: Duration = Duration::from_millis(16);

pub(crate) struct Task<T> {
    output: mpsc::Receiver<Result<T, String>>,
    result: Option<Result<T, String>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Task<T> {
    pub(crate) fn spawn(
        context: &egui::Context,
        name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        let context = context.clone();
        let (sender, output) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(format!("crfty-{name}"))
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
                    tracing::error!(name, "desktop worker panicked");
                    Err(format!("{name} failed unexpectedly"))
                });
                if sender.send(result).is_ok() {
                    context.request_repaint();
                }
            })
            .map_err(|error| format!("Could not start {name}: {error}"))?;
        Ok(Self {
            output,
            result: None,
            thread: Some(thread),
        })
    }

    pub(crate) fn poll(&mut self, context: &egui::Context) -> Option<Result<T, String>> {
        if self.result.is_none() {
            self.result = Some(match self.output.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("Desktop worker disconnected".to_owned())
                }
            });
        }
        // The wake runs on the worker after publishing the result. A frame
        // may observe the result before the event-loop callback returns.
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            context.request_repaint_after(WORKER_SETTLE_REPAINT);
            return None;
        }
        self.join();
        self.result.take()
    }
}

impl<T> Task<T> {
    fn join(&mut self) {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("Desktop worker failed to settle");
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.join();
    }
}

pub(crate) fn start_engine(context: &egui::Context) -> Result<Task<EngineRuntime>, String> {
    let repaint = context.clone();
    Task::spawn(context, "startup", move || {
        let data_dir = match std::env::var_os("CRFTY_DATA_DIR") {
            Some(path) => PathBuf::from(path),
            None => directories::BaseDirs::new()
                .ok_or("No application data directory")?
                .data_dir()
                .join(crate::APP_ID),
        };
        if !data_dir.is_absolute() {
            return Err("The CRFTY_DATA_DIR override must be an absolute path".to_owned());
        }
        std::fs::create_dir_all(&data_dir)
            .map_err(|error| format!("Could not create application data directory: {error}"))?;
        let config_path = data_dir.join("config.json");
        EngineRuntime::start_with_event_waker(
            EngineConfig {
                data_dir: data_dir.clone(),
                config_path,
                tools: ToolsConfig::Discover(DiscoveryEnvironment::from_process()),
                execution: ExecutionSettings::production(AnalysisProfile::production(), false),
            },
            Some(&data_dir.join("logs")),
            move || repaint.request_repaint(),
        )
        .map_err(|error| error.to_string())
    })
}

#[derive(Default)]
pub(crate) enum Health {
    #[default]
    Starting,
    Ready,
    Reconnecting,
    Degraded(String),
    Fatal(String),
}

#[derive(Clone, Copy)]
pub(crate) enum NoticeSeverity {
    Info,
    Warning,
    Error,
}

pub(crate) struct Notice {
    pub(crate) source: &'static str,
    pub(crate) severity: NoticeSeverity,
    pub(crate) message: String,
    pub(crate) at: jiff::Timestamp,
}

#[derive(Default)]
pub(crate) struct Model {
    pub(crate) health: Health,
    pub(crate) snapshot: AppSnapshot,
    pub(crate) analysis: AnalysisSnapshot,
    pub(crate) tools: ToolAvailability,
    pub(crate) session: SessionState,
    pub(crate) aggregates: SessionAggregates,
    pub(crate) telemetry: BTreeMap<RunId, Telemetry>,
    pub(crate) statistics: Option<Statistics>,
    pub(crate) queue_revision: u64,
    pub(crate) history_revision: u64,
    pub(crate) history_browse_changed: bool,
    pub(crate) analysis_revision: u64,
    pub(crate) notices: VecDeque<Notice>,
    pub(crate) show_notice: bool,
}

pub(crate) enum EventDrain {
    CaughtUp,
    Backlog,
    Disconnected,
}

impl Model {
    pub(crate) fn drain_events(
        &mut self,
        events: &mpsc::Receiver<DriverEvent>,
        context: &egui::Context,
    ) -> EventDrain {
        for _ in 0..MAX_EVENTS_PER_FRAME {
            match events.try_recv() {
                Ok(event) => self.apply(event),
                Err(mpsc::TryRecvError::Empty) => return EventDrain::CaughtUp,
                Err(mpsc::TryRecvError::Disconnected) => return EventDrain::Disconnected,
            }
        }
        context.request_repaint();
        EventDrain::Backlog
    }

    fn apply(&mut self, event: DriverEvent) {
        match event {
            DriverEvent::Snapshot(snapshot) => {
                self.snapshot = snapshot;
                self.queue_revision = self.queue_revision.wrapping_add(1);
                self.health = Health::Ready;
                self.history_changed();
            }
            DriverEvent::ViewSnapshot(snapshot) => {
                self.snapshot = snapshot.app;
                self.analysis = snapshot.analysis;
                self.tools = snapshot.tools;
                self.session = snapshot.session;
                self.aggregates = snapshot.aggregates;
                self.telemetry = snapshot
                    .telemetry
                    .into_iter()
                    .map(|update| (update.run_id, update))
                    .collect();
                self.health = snapshot.degraded.map_or(Health::Ready, Health::Degraded);
                self.queue_revision = self.queue_revision.wrapping_add(1);
                self.history_changed();
                self.analysis_revision = self.analysis_revision.wrapping_add(1);
            }
            DriverEvent::Durable(delta) => {
                if matches!(
                    delta,
                    DurableDelta::QueueAdded { .. }
                        | DurableDelta::QueueItemsRemoved { .. }
                        | DurableDelta::QueueReordered { .. }
                        | DurableDelta::QueueRetried { .. }
                        | DurableDelta::ItemReserved { .. }
                        | DurableDelta::ReservationReleased { .. }
                        | DurableDelta::ItemFinished { .. }
                ) {
                    self.queue_revision = self.queue_revision.wrapping_add(1);
                }
                match delta {
                    DurableDelta::ItemFinished { .. } => self.history_changed(),
                    DurableDelta::Output(_) => self.invalidate_statistics(),
                    _ => {}
                }
                fold(&mut self.snapshot.durable, &delta);
            }
            DriverEvent::HistoryChanged => self.history_changed(),
            DriverEvent::Config(delta) => fold_config(&mut self.snapshot.settings, &delta),
            DriverEvent::Ephemeral(delta) => self.apply_ephemeral(delta),
            DriverEvent::Degraded(report) => self.health = Health::Degraded(report),
            DriverEvent::AbnormalShutdown => {
                self.notice(
                    "Startup",
                    NoticeSeverity::Warning,
                    "CRFty recovered after an interrupted shutdown.".to_owned(),
                );
            }
            DriverEvent::Fatal { message } => self.health = Health::Fatal(message),
            DriverEvent::Effect(_) => {}
        }
    }

    fn history_changed(&mut self) {
        self.history_browse_changed = true;
        self.invalidate_statistics();
    }

    fn invalidate_statistics(&mut self) {
        self.history_revision = self.history_revision.wrapping_add(1);
        self.statistics = None;
    }

    fn apply_ephemeral(&mut self, delta: EphemeralDelta) {
        match delta {
            EphemeralDelta::Analysis(delta) => {
                fold_analysis(&mut self.analysis, &delta);
                self.analysis_revision = self.analysis_revision.wrapping_add(1);
            }
            EphemeralDelta::SessionChanged(session) => self.session = session,
            EphemeralDelta::SessionAggregates(aggregates) => self.aggregates = aggregates,
            EphemeralDelta::Telemetry(telemetry) => {
                self.telemetry.insert(telemetry.run_id, telemetry);
            }
            EphemeralDelta::TelemetryCleared { run_id } => {
                self.telemetry.remove(&run_id);
            }
            EphemeralDelta::ToolsChanged(tools) => self.tools = tools,
            EphemeralDelta::WorkerCrashed { .. } => self.notice(
                "Engine",
                NoticeSeverity::Error,
                "The worker stopped unexpectedly. Reopen CRFty before resuming the queue."
                    .to_owned(),
            ),
            // Desktop actions report failures with the submitting view and generation.
            EphemeralDelta::CommandRejected { .. } => {}
        }
    }

    pub(crate) fn notice(
        &mut self,
        source: &'static str,
        severity: NoticeSeverity,
        message: String,
    ) {
        if self.notices.len() == NOTICE_LIMIT {
            self.notices.pop_front();
        }
        self.notices.push_back(Notice {
            source,
            severity,
            message,
            at: jiff::Timestamp::now(),
        });
        self.show_notice = true;
    }

    pub(crate) fn writable(&self) -> bool {
        matches!(self.health, Health::Ready)
    }
}

pub(crate) fn accepted(reply: Result<Reply, SubmitError>) -> Result<(), String> {
    match reply.map_err(|error| error.to_string())? {
        Reply::Accepted => Ok(()),
        Reply::Rejected { reason } => Err(reason),
        Reply::DurabilityUnknown { reason } => {
            Err(format!("Commit could not be verified. {reason}"))
        }
        other => {
            tracing::error!(?other, "Unexpected reply to a desktop command");
            Err("The engine returned an unexpected reply".to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use crfty_core::{AnalysisIntent, Operation, SessionCommand};

    use super::*;

    #[test]
    fn published_result_waits_for_thread_exit_without_waiting_in_poll() -> Result<(), String> {
        let context = egui::Context::default();
        let (publish, output) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        publish.send(Ok(42)).map_err(|error| error.to_string())?;
        let thread = thread::spawn(move || {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let mut task = Task {
            output,
            result: None,
            thread: Some(thread),
        };
        let pending = task.poll(&context);
        release.send(()).map_err(|error| error.to_string())?;
        assert!(pending.is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(result) = task.poll(&context) {
                assert_eq!(result, Ok(42));
                return Ok(());
            }
            thread::yield_now();
        }
        Err("Published result did not settle".to_owned())
    }

    #[test]
    fn engine_events_wake_the_desktop_and_pending_work_survives_restart() -> Result<(), String> {
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let config = EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::production(AnalysisProfile::production(), false),
        };
        let context = egui::Context::default();
        let (notify, wake) = mpsc::channel();
        let engine = EngineRuntime::start_with_event_waker(config.clone(), None, move || {
            let _ = notify.send(());
        })
        .map_err(|error| error.to_string())?;
        let second_log_dir = directory.path().join("second-instance-logs");
        assert!(matches!(
            EngineRuntime::start_with_event_waker(config.clone(), Some(&second_log_dir), || {}),
            Err(crfty_engine::coordinator::EngineStartError::AlreadyRunning { .. })
        ));
        assert!(!second_log_dir.exists());

        let mut model = Model::default();
        settle(&engine, &wake, &mut model, &context, |model| {
            matches!(model.health, Health::Ready)
                && matches!(model.tools, ToolAvailability::Missing { .. })
        })?;

        let source = directory.path().join("fixture.mkv");
        std::fs::write(&source, b"desktop queue fixture").map_err(|error| error.to_string())?;
        let sender = &engine.commands;
        let summary = sender.queue_add_paths(
            vec![source.clone()],
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        assert_eq!(summary.added, 1);
        assert!(summary.skipped.is_empty());
        wake.recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("The queue change did not wake the desktop: {error}"))?;
        settle(&engine, &wake, &mut model, &context, |model| {
            model.snapshot.durable.queue.len() == 1
        })?;
        let item = model
            .snapshot
            .durable
            .queue
            .first()
            .ok_or("Missing queued fixture")?;
        assert_eq!(item.input, source);
        let item_id = item.id;

        let reply = sender
            .submit_session(SessionCommand::Start)
            .map_err(|error| error.to_string())?;
        assert!(matches!(reply, Reply::Rejected { .. }));
        let statistics = sender.read_statistics(60)?;
        assert_eq!(statistics.utc_offset_minutes, 60);
        assert_eq!(statistics.converted_files, 0);
        engine.shutdown().map_err(|error| error.to_string())?;

        let engine = EngineRuntime::start(config).map_err(|error| error.to_string())?;
        let mut restarted = Model::default();
        restarted.drain_events(&engine.events, &context);
        assert_eq!(
            restarted.snapshot.durable.queue.first().map(|item| item.id),
            Some(item_id)
        );
        Ok(())
    }

    #[test]
    fn notices_stay_bounded_and_omit_raw_engine_diagnostics() {
        let mut model = Model::default();
        for _ in 0..NOTICE_LIMIT + 3 {
            model.apply(DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed {
                message: "could not read /tmp/private-media.mkv".to_owned(),
            }));
        }
        model.apply(DriverEvent::Snapshot(AppSnapshot::default()));
        assert_eq!(model.notices.len(), NOTICE_LIMIT);
        assert!(model.notices.iter().all(|notice| {
            matches!(notice.severity, NoticeSeverity::Error)
                && !notice.message.contains("private-media")
        }));
    }

    #[test]
    fn a_fresh_view_replaces_active_progress_and_health() -> Result<(), Box<dyn std::error::Error>>
    {
        use crfty_core::{
            ClaimId, JobPhase, JobProgress, OutputTarget, OverwriteDecision, QueueItem,
            QueueItemId, QueueItemState,
        };
        use crfty_engine::driver::DesktopSnapshot;

        let run_id = RunId(2);
        let telemetry = Telemetry {
            run_id,
            sequence: 4,
            phase: JobPhase::Encoding,
            progress: JobProgress::OutputPositionMs(200),
            fps_centi: Some(500),
            eta_ms: Some(1000),
        };
        let mut model = Model {
            health: Health::Reconnecting,
            ..Model::default()
        };
        let mut app = AppSnapshot::default();
        app.durable.queue.push(QueueItem {
            id: QueueItemId(2),
            input: PathBuf::from("synthetic.mkv"),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Running {
                claim_id: ClaimId(2),
                run_id,
            },
        });
        let aggregates = SessionAggregates {
            completed: 1,
            ..SessionAggregates::default()
        };
        let context = egui::Context::default();
        let (stream, events) = mpsc::channel();
        let mut snapshot = DesktopSnapshot {
            app,
            analysis: AnalysisSnapshot::default(),
            tools: ToolAvailability::default(),
            session: SessionState::Running,
            aggregates,
            telemetry: Some(telemetry.clone()),
            degraded: None,
        };
        stream.send(DriverEvent::ViewSnapshot(Box::new(snapshot.clone())))?;
        assert!(matches!(
            model.drain_events(&events, &context),
            EventDrain::CaughtUp
        ));
        assert!(model.writable());
        assert_eq!(model.snapshot.durable.queue, snapshot.app.durable.queue);
        assert_eq!(model.session, SessionState::Running);
        assert_eq!(model.aggregates, aggregates);
        assert_eq!(model.telemetry.get(&run_id), Some(&telemetry));

        let update = Telemetry {
            sequence: 5,
            progress: JobProgress::OutputPositionMs(300),
            ..telemetry
        };
        stream.send(DriverEvent::Ephemeral(EphemeralDelta::Telemetry(
            update.clone(),
        )))?;
        model.drain_events(&events, &context);
        assert_eq!(model.telemetry.get(&run_id), Some(&update));
        stream.send(DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared {
            run_id,
        }))?;
        model.drain_events(&events, &context);
        assert!(model.telemetry.is_empty());

        snapshot.session = SessionState::Idle;
        snapshot.app.durable.queue.clear();
        snapshot.telemetry = None;
        snapshot.degraded = Some("Synthetic degraded report".to_owned());
        stream.send(DriverEvent::ViewSnapshot(Box::new(snapshot)))?;
        model.drain_events(&events, &context);
        assert!(
            matches!(&model.health, Health::Degraded(report) if report == "Synthetic degraded report")
        );
        assert!(!model.writable());
        assert!(model.telemetry.is_empty());
        Ok(())
    }

    fn settle(
        engine: &EngineRuntime,
        wake: &mpsc::Receiver<()>,
        model: &mut Model,
        context: &egui::Context,
        ready: impl Fn(&Model) -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            model.drain_events(&engine.events, context);
            if let Health::Fatal(message) = &model.health {
                return Err(message.clone());
            }
            if ready(model) {
                return Ok(());
            }
            wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| format!("Could not wait for a desktop engine event: {error}"))?;
        }
    }
}

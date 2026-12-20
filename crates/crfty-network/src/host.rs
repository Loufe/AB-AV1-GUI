//! The server holds the engine subscription across client connections.

mod analysis;
mod files;
mod history;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crfty_core::{
    QueueCommand, QueueItemId, SessionCommand, SettingsCommand,
    queue_projection::{moved_pending_order, operation_change, queue_page},
};
use crfty_engine::{
    coordinator::EngineConnection,
    driver::{
        CommandError, DriverEvent, Reply,
        read_model::{ReadHealth, ReadModel, ReadNotice},
    },
};

use crate::wire::{Health, QueueEdit, QueueView, Request, Response, ServerSettings};

const PENDING_REQUEST_CAPACITY: usize = 16;
const EVENT_BATCH: usize = 256;
/// How often the host drains engine events while it waits for a call or for
/// the snapshot a command reply requested.
const ENGINE_EVENT_POLL: Duration = Duration::from_millis(20);
const VIEW_DEADLINE: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub enum HostError {
    Randomness,
    Start(std::io::Error),
    LostEngine,
    Panicked,
}

impl std::fmt::Display for HostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Randomness => f.write_str("Server randomness unavailable"),
            Self::Start(error) => write!(f, "Could not start server queue view: {error}"),
            Self::LostEngine => f.write_str("Server lost the engine connection"),
            Self::Panicked => f.write_str("Server queue view panicked"),
        }
    }
}

impl std::error::Error for HostError {}

fn random_key() -> Result<String, HostError> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|error| {
        tracing::error!(%error, "Cannot issue a server reference");
        HostError::Randomness
    })?;
    Ok(format!("{:032x}", u128::from_ne_bytes(random)))
}

enum Control {
    Analysis(u64),
    CheckGeneration(crfty_core::AnalysisGenerationId),
    Edit(QueueEdit),
    View(u64),
    Session(SessionCommand),
    CheckReady,
    CheckPrivacy,
    Refresh,
}

struct Call {
    request: Control,
    reply: mpsc::SyncSender<Response>,
}

pub struct Host {
    adds: files::Adds,
    cursors: Mutex<history::Cursors>,
    namespace: String,
    browser: Mutex<files::Browser>,
    commands: crfty_engine::coordinator::UserCommandSender,
    requests: mpsc::SyncSender<Call>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<Result<(), HostError>>>,
}

impl Host {
    pub fn start(connection: EngineConnection) -> Result<Self, HostError> {
        let (requests, incoming) = mpsc::sync_channel(PENDING_REQUEST_CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let commands = connection.commands.clone();
        let namespace = random_key()?;
        let worker_namespace = namespace.clone();
        let worker = thread::Builder::new()
            .name("crfty-server-view".to_owned())
            .spawn(move || serve(connection, incoming, &stop, worker_namespace))
            .map_err(HostError::Start)?;
        Ok(Self {
            adds: files::Adds::default(),
            browser: Mutex::default(),
            cursors: Mutex::default(),
            namespace,
            commands,
            requests,
            stopping,
            worker: Some(worker),
        })
    }

    pub fn handle(&self, request: Request) -> Response {
        // The HTTP callback already runs on a blocking worker. Keep the
        // engine subscriber and stop controls responsive during directory I/O.
        match request {
            Request::View { offset } => self.view(offset),
            Request::Analysis { offset } => self.control(Control::Analysis(offset)),
            Request::Discover { source } => self.discover(&source),
            Request::BasicScan {
                generation,
                selection,
            } => self.scan(&generation, Some(selection)),
            Request::CancelScan { generation } => self.scan(&generation, None),
            Request::Enqueue {
                generation,
                selection,
                operation,
                destination,
            } => self.enqueue(&generation, selection, operation, destination.as_ref()),
            Request::Edit(edit) => self.control(Control::Edit(edit)),
            Request::History { cursor, filter } => self.history(cursor, filter),
            Request::Statistics { utc_offset_minutes } => self.statistics(utc_offset_minutes),
            Request::Settings => self.settings(None),
            Request::SaveSettings(settings) => self.settings(Some(settings)),
            Request::CancelRun { run_id } => {
                self.control(Control::Session(SessionCommand::CancelRun { run_id }))
            }
            Request::Start => self.control(Control::Session(SessionCommand::Start)),
            Request::Drain => self.control(Control::Session(SessionCommand::StopAfterCurrent)),
            Request::Browse {
                role,
                directory,
                offset,
            } => {
                let Some(mut browser) = crfty_engine::sync::try_lock(&self.browser) else {
                    return Response::Rejected;
                };
                browser
                    .list(&self.commands, role, directory, offset)
                    .unwrap_or_else(Response::FileError)
            }
            Request::Add {
                source,
                destination,
            } => self.add(&source, &destination),
        }
    }

    fn view(&self, offset: u64) -> Response {
        // A finished add has already refreshed the model, so reading its
        // status first guarantees the page below includes the added rows.
        let add = self.adds.status();
        match self.control(Control::View(offset)) {
            Response::View(page) => Response::View(QueueView { add, ..page }),
            other => other,
        }
    }

    fn after_change(&self, result: Response) -> Response {
        if matches!(
            result,
            Response::Accepted | Response::Added(_) | Response::Unknown
        ) && self.control(Control::Refresh) != Response::Accepted
        {
            return Response::Unknown;
        }
        result
    }

    fn settings(&self, changes: Option<ServerSettings>) -> Response {
        let Ok(mut settings) = self.commands.read_settings().inspect_err(|error| {
            tracing::warn!(%error, "Server could not read settings for a controller");
        }) else {
            return Response::Unavailable;
        };
        let current = ServerSettings::from(&settings);
        let Some(changes) = changes else {
            return Response::Settings(current);
        };
        let command = if changes.same_processing(&current) {
            if self.control(Control::CheckPrivacy) != Response::Accepted {
                return Response::Rejected;
            }
            SettingsCommand::SetPrivacy {
                privacy: changes.privacy,
            }
        } else {
            if changes.scan_extensions.is_empty()
                || self.control(Control::CheckReady) != Response::Accepted
            {
                return Response::Rejected;
            }
            settings.scan_extensions = changes.scan_extensions;
            settings.hardware_decode = changes.hardware_decode;
            settings.background_analysis_cores = changes.background_analysis_cores;
            settings.privacy = changes.privacy;
            SettingsCommand::SetPreferences { settings }
        };
        self.after_change(command_result(self.commands.submit_settings(command)))
    }

    fn control(&self, request: Control) -> Response {
        call(&self.requests, request)
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn shutdown(mut self) -> Result<(), HostError> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Result<(), HostError> {
        // An add refreshes through the queue view, so it settles first.
        self.adds.join();
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker.join().map_err(|_| HostError::Panicked)??;
        }
        Ok(())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            tracing::error!(%error, "Could not shut down server queue view");
        }
    }
}

fn call(requests: &mpsc::SyncSender<Call>, request: Control) -> Response {
    let (reply, received) = mpsc::sync_channel(1);
    if requests.try_send(Call { request, reply }).is_err() {
        return Response::Rejected;
    }
    received.recv().unwrap_or(Response::Unknown)
}

fn serve(
    mut connection: EngineConnection,
    calls: mpsc::Receiver<Call>,
    stopping: &AtomicBool,
    namespace: String,
) -> Result<(), HostError> {
    let mut model = HostModel {
        namespace,
        ..Default::default()
    };
    while !stopping.load(Ordering::Relaxed) {
        model.pump(&mut connection);
        if model.health() == Health::Unavailable {
            return Err(HostError::LostEngine);
        }
        match calls.recv_timeout(ENGINE_EVENT_POLL) {
            Ok(call) => {
                model.pump(&mut connection);
                let response = match call.request {
                    Control::View(offset) => Response::View(model.page(offset)),
                    Control::Analysis(offset) => Response::Analysis(
                        model
                            .read
                            .analysis
                            .current
                            .as_ref()
                            .map(|current| analysis::page(current, &model.namespace, offset)),
                    ),
                    Control::Session(command) => model.mutate(&mut connection, |_, commands| {
                        commands.submit_session(command)
                    }),
                    Control::Edit(edit) => model.mutate(&mut connection, |model, commands| {
                        let Some(command) = model.queue_edit(edit) else {
                            return Err(CommandError::Rejected {
                                reason: "Invalid queue edit".to_owned(),
                            });
                        };
                        commands.submit_queue(command)
                    }),
                    Control::CheckReady if model.health() == Health::Ready => Response::Accepted,
                    Control::CheckPrivacy
                        if matches!(model.health(), Health::Ready | Health::Degraded) =>
                    {
                        Response::Accepted
                    }
                    Control::CheckGeneration(id)
                        if model.health() == Health::Ready
                            && model
                                .read
                                .analysis
                                .current
                                .as_ref()
                                .is_some_and(|current| current.id == id) =>
                    {
                        Response::Accepted
                    }
                    Control::CheckReady | Control::CheckPrivacy | Control::CheckGeneration(_) => {
                        Response::Rejected
                    }
                    Control::Refresh => {
                        model.refresh_after_command(&mut connection);
                        Response::Accepted
                    }
                };
                let _ = call.reply.send(response);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[derive(Default)]
struct HostModel {
    namespace: String,
    read: ReadModel,
    subscribe: bool,
}

impl HostModel {
    fn health(&self) -> Health {
        match self.read.health {
            ReadHealth::Starting => Health::Starting,
            ReadHealth::Ready => Health::Ready,
            ReadHealth::Reconnecting => Health::Reconnecting,
            ReadHealth::Degraded(_) => Health::Degraded,
            ReadHealth::Fatal(_) => Health::Unavailable,
        }
    }

    fn pump(&mut self, connection: &mut EngineConnection) {
        if self.subscribe {
            match connection.reconnect_events() {
                Ok(true) => self.subscribe = false,
                Ok(false) => return,
                Err(error) => {
                    self.subscribe = false;
                    self.read.health = ReadHealth::Fatal(error.to_string());
                    tracing::warn!(%error, "Server queue view lost its engine connection");
                    return;
                }
            }
        }
        for _ in 0..EVENT_BATCH {
            match connection.events.try_recv() {
                Ok(event) => self.apply(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.health() != Health::Unavailable {
                        self.refresh();
                    }
                    break;
                }
            }
        }
    }

    fn apply(&mut self, event: DriverEvent) {
        if self.read.apply(event).notice == Some(ReadNotice::WorkerCrashed) {
            self.read.health =
                ReadHealth::Fatal("The engine worker stopped unexpectedly.".to_owned());
        }
    }

    fn refresh(&mut self) {
        self.read.health = ReadHealth::Reconnecting;
        self.subscribe = true;
    }

    fn queue_edit(&self, edit: QueueEdit) -> Option<QueueCommand> {
        Some(match edit {
            QueueEdit::ClearCompleted => QueueCommand::ClearCompleted,
            QueueEdit::Remove { id } => QueueCommand::RemoveMany {
                item_ids: vec![QueueItemId(id)],
            },
            QueueEdit::Retry { id } => QueueCommand::Retry {
                item_id: QueueItemId(id),
                patch: None,
            },
            QueueEdit::Operation { id, operation } => {
                let item = self
                    .read
                    .snapshot
                    .durable
                    .queue
                    .iter()
                    .find(|item| item.id.0 == id)?;
                if operation_change(&self.read.session, item) != Some(operation) {
                    return None;
                }
                QueueCommand::Edit {
                    item_id: item.id,
                    patch: crfty_core::QueueItemEdit {
                        operation: Some(operation),
                        ..Default::default()
                    },
                }
            }
            QueueEdit::Move { id, up } => QueueCommand::ReorderPending {
                pending_order: moved_pending_order(
                    &self.read.snapshot.durable.queue,
                    QueueItemId(id),
                    up,
                )?,
            },
        })
    }

    fn mutate(
        &mut self,
        connection: &mut EngineConnection,
        submit: impl FnOnce(&Self, &crfty_engine::coordinator::UserCommandSender) -> Reply<()>,
    ) -> Response {
        if self.health() != Health::Ready {
            return Response::Rejected;
        }
        let response = command_result(submit(self, &connection.commands));
        match response {
            Response::Accepted => self.after_edit(connection),
            Response::Unknown => self.refresh_after_command(connection),
            _ => {}
        }
        response
    }

    fn after_edit(&mut self, connection: &mut EngineConnection) {
        // The driver publishes before acknowledging, but the forwarder may
        // still be delivering the edit. No other call runs while we drain.
        let requested = connection.request_view_marker().unwrap_or_else(|error| {
            tracing::warn!(%error, "Server could not request a view marker");
            false
        });
        if requested {
            let deadline = Instant::now() + VIEW_DEADLINE;
            while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                match connection.events.recv_timeout(left) {
                    Ok(DriverEvent::ViewMarker) => return,
                    Ok(event) => self.apply(event),
                    Err(error) => {
                        tracing::warn!(%error, "Server lost its view marker");
                        break;
                    }
                }
                if self.health() == Health::Unavailable {
                    return;
                }
            }
        }
        // A late marker must never satisfy another command on this stream.
        self.refresh_after_command(connection);
    }

    fn refresh_after_command(&mut self, connection: &mut EngineConnection) {
        self.refresh();
        let deadline = Instant::now() + VIEW_DEADLINE;
        loop {
            self.pump(connection);
            if self.health() != Health::Reconnecting || Instant::now() >= deadline {
                return;
            }
            thread::sleep(ENGINE_EVENT_POLL);
        }
    }

    fn page(&self, offset: u64) -> QueueView {
        QueueView {
            namespace: self.namespace.clone(),
            revisions: self.read.revisions,
            queue: queue_page(
                &self.read.snapshot.durable,
                &self.read.session,
                &self.read.tools,
                &self.read.telemetry,
                Instant::now(),
                offset,
            ),
            health: self.health(),
            add: None,
        }
    }
}

fn command_result(reply: Reply<()>) -> Response {
    match reply {
        Ok(()) => Response::Accepted,
        Err(CommandError::Rejected { .. }) => Response::Rejected,
        Err(CommandError::DurabilityUnknown { .. } | CommandError::Submit(_)) => {
            tracing::warn!("Could not confirm server command outcome");
            Response::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crfty_core::{
        AnalysisIntent, AppSnapshot, EphemeralDelta, ExecutionSettings, Operation, SessionState,
        ToolAvailability, queue_projection::Tools,
    };
    use crfty_engine::{
        coordinator::{EngineConfig, EngineRuntime, FixedTools, ToolsConfig},
        driver::ViewSnapshot,
        tools::discovery::DiscoveryEnvironment,
    };

    use super::*;

    /// How often a test checks whether the host reached the state it awaits.
    const HOST_STATE_POLL: Duration = Duration::from_millis(20);

    #[test]
    fn queue_response_reports_degraded_health_without_engine_diagnostics()
    -> Result<(), serde_json::Error> {
        let mut model = HostModel::default();
        model
            .read
            .apply(DriverEvent::ViewSnapshot(Box::new(ViewSnapshot {
                app: AppSnapshot::default(),
                analysis: Default::default(),
                tools: ToolAvailability::default(),
                session: SessionState::StopAfterCurrent,
                aggregates: Default::default(),
                telemetry: Default::default(),
                degraded: Some("engine-secret error".to_owned()),
            })));
        let page = model.page(0);
        assert_eq!(page.health, Health::Degraded);
        let response = Response::View(page);
        let json = serde_json::to_string(&response)?;
        assert!(!json.contains("engine-secret"));
        assert!(json.contains("\"session\":\"stop_after_current\""));
        assert_eq!(serde_json::from_str::<Response>(&json)?, response);
        Ok(())
    }

    #[test]
    fn worker_crash_marks_the_host_unavailable() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (owner, mut connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let (sender, events) = mpsc::channel();
        connection.events = events;
        sender.send(DriverEvent::Snapshot(AppSnapshot::default()))?;
        sender.send(DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed {
            message: "Fixture worker failure".to_owned(),
        }))?;
        let mut model = HostModel::default();
        model.pump(&mut connection);
        assert_eq!(model.page(0).health, Health::Unavailable);
        owner.shutdown()?;
        Ok(())
    }

    #[test]
    fn terminal_engine_loss_stops_the_service() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (owner, connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let host = Host::start(connection)?;
        await_view(&host, |page| page.health == Health::Ready)?;
        owner.shutdown()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.is_finished() && Instant::now() < deadline {
            thread::sleep(HOST_STATE_POLL);
        }
        assert!(host.is_finished());
        let history = |cursor| {
            host.handle(Request::History {
                cursor,
                filter: crate::wire::HistoryFilter {
                    search: String::new(),
                    outcome: None,
                    order: crfty_engine::history_store::Order::Date,
                    direction: crfty_engine::history_store::Direction::Descending,
                },
            })
        };
        assert_eq!(history(Some("expired".into())), Response::Rejected);
        assert_eq!(history(None), Response::Unavailable);
        assert!(matches!(host.shutdown(), Err(HostError::LostEngine)));
        Ok(())
    }

    #[test]
    fn host_recovers_the_view_after_a_disconnected_stream() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("synthetic.mkv");
        fs::write(&source, b"fixture")?;
        let (owner, mut connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let added = connection.commands.queue_add_paths(
            vec![source],
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        assert_eq!(added.added, 1);
        connection.events = mpsc::channel().1;
        let host = Host::start(connection)?;
        let page = await_view(&host, |page| {
            page.health == Health::Ready && page.queue.pending == 1
        })?;
        {
            let _busy = crfty_engine::sync::lock(&host.browser);
            assert!(matches!(
                host.handle(Request::View { offset: 0 }),
                Response::View(_)
            ));
            assert_eq!(
                host.handle(Request::Browse {
                    role: crfty_engine::libraries::LibraryRole::Input,
                    directory: None,
                    offset: 0,
                }),
                Response::Rejected
            );
        }
        assert_eq!(page.queue.tools, Tools::Missing);
        assert_eq!(page.queue.session, SessionState::Idle);
        assert_eq!(host.handle(Request::Start), Response::Rejected);
        host.shutdown()?;
        owner.shutdown()?;
        Ok(())
    }

    #[test]
    fn confirmed_command_drains_past_a_batch_and_stops_at_its_marker()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (owner, mut connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let (sender, events) = mpsc::channel();
        connection.events = events;
        let mut model = HostModel::default();
        model.apply(DriverEvent::Snapshot(AppSnapshot::default()));
        for _ in 0..EVENT_BATCH {
            sender.send(DriverEvent::HistoryChanged)?;
        }
        let session = |state| DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(state));
        sender.send(session(SessionState::Running))?;
        sender.send(DriverEvent::ViewMarker)?;
        sender.send(session(SessionState::Idle))?;
        assert_eq!(
            model.mutate(&mut connection, |_, _| Ok(())),
            Response::Accepted
        );
        assert_eq!(model.page(0).queue.session, SessionState::Running);
        model.pump(&mut connection);
        assert_eq!(model.page(0).queue.session, SessionState::Idle);
        owner.shutdown()?;
        Ok(())
    }

    #[test]
    fn lost_marker_and_lost_reply_recover_committed_edits_without_resubmission()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let (owner, mut connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let sources = ["a.mkv", "b.mkv"].map(|name| directory.path().join(name));
        for source in &sources {
            fs::write(source, b"fixture")?;
        }
        connection.commands.queue_add_paths(
            sources.into(),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        let mut model = HostModel::default();
        model.refresh_after_command(&mut connection);
        let initial = model.page(0);
        let [a, b] = initial.queue.rows.as_slice() else {
            return Err("expected two queued files".into());
        };
        let (first, second) = (a.id, b.id);

        // An overflowing subscriber retains its backlog but loses the sender.
        let (sender, events) = mpsc::channel();
        for _ in 0..=EVENT_BATCH {
            sender.send(DriverEvent::HistoryChanged)?;
        }
        drop(sender);
        connection.events = events;
        let move_up = QueueEdit::Move {
            id: second,
            up: true,
        };
        let command = model.queue_edit(move_up).ok_or("cannot move")?;
        assert_eq!(
            model.mutate(&mut connection, |_, commands| commands
                .submit_queue(command)),
            Response::Accepted
        );
        assert_eq!(model.health(), Health::Ready);
        assert_eq!(
            model.page(0).queue.rows.first().map(|row| row.id),
            Some(second)
        );

        // Even a committed command can lose its reply before reaching the host.
        let command = model
            .queue_edit(QueueEdit::Remove { id: first })
            .ok_or("cannot remove")?;
        assert_eq!(
            model.mutate(&mut connection, |_, commands| {
                commands.submit_queue(command)?;
                Err(CommandError::Submit(
                    crfty_engine::driver::SubmitError::ReplyDisconnected,
                ))
            }),
            Response::Unknown
        );
        assert_eq!(model.health(), Health::Ready);
        let page = model.page(0);
        assert_eq!(page.queue.total, 1);
        assert_eq!(page.queue.rows.first().map(|row| row.id), Some(second));
        owner.shutdown()?;
        Ok(())
    }

    #[test]
    fn a_confirmed_start_is_visible_through_the_same_host_connection()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("missing.mkv");
        fs::write(&source, b"fixture")?;
        let absent_tool = crfty_core::LocatedTool {
            source: crfty_core::ToolSource::Settings,
            path: directory.path().join("missing-program"),
        };
        let (owner, connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Fixed(FixedTools {
                tools: crfty_core::LocatedTools {
                    ab_av1: absent_tool.clone(),
                    ffmpeg: absent_tool.clone(),
                    ffprobe: absent_tool,
                },
                revisions: crfty_core::ToolRevisions {
                    ab_av1: "fixture".to_owned(),
                    ffmpeg: "fixture".to_owned(),
                    encoder: "fixture".to_owned(),
                },
                hardware_decoders: Default::default(),
            }),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let added = connection.commands.queue_add_paths(
            vec![source.clone()],
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        assert_eq!(added.added, 1);
        fs::remove_file(source)?;
        let host = Host::start(connection)?;
        assert_eq!(host.handle(Request::Start), Response::Accepted);
        let Response::View(page) = host.handle(Request::View { offset: 0 }) else {
            return Err("Expected view after Start".into());
        };
        assert!(page.queue.session == SessionState::Running || page.queue.pending == 0);
        let _ = await_view(&host, |page| {
            page.queue.session == SessionState::Idle && page.queue.pending == 0
        })?;
        host.shutdown()?;
        owner.shutdown()?;
        Ok(())
    }

    fn await_view(host: &Host, ready: impl Fn(&QueueView) -> bool) -> Result<QueueView, String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Response::View(page) = host.handle(Request::View { offset: 0 })
                && ready(&page)
            {
                return Ok(page);
            }
            thread::sleep(HOST_STATE_POLL);
        }
        Err("Server queue view did not settle".to_owned())
    }

    #[test]
    fn degraded_host_rejects_mixed_settings_and_allows_privacy_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use crfty_engine::history_store::workload;

        let directory = tempfile::tempdir()?;
        workload::seed_degraded_history(directory.path())?;
        let (owner, connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let host = Host::start(connection)?;
        await_view(&host, |page| page.health == Health::Degraded)?;
        let Response::Settings(saved) = host.handle(Request::Settings) else {
            return Err("server settings unavailable".into());
        };
        let mut updated = saved.clone();
        updated.privacy.anonymize_history = true;
        updated.privacy.anonymize_logs = true;
        let mut decoding = updated.clone();
        decoding.hardware_decode = !saved.hardware_decode;
        let mut capacity = updated.clone();
        capacity.background_analysis_cores = std::num::NonZeroU16::new(2);
        let mut extensions = updated.clone();
        extensions.scan_extensions = [crfty_core::VideoExtension::Mkv].into();
        for mixed in [decoding, capacity, extensions] {
            assert_eq!(
                host.handle(Request::SaveSettings(mixed)),
                Response::Rejected
            );
            assert_eq!(
                host.handle(Request::Settings),
                Response::Settings(saved.clone())
            );
        }
        assert_eq!(
            host.handle(Request::SaveSettings(updated.clone())),
            Response::Accepted
        );
        assert_eq!(host.handle(Request::Settings), Response::Settings(updated));
        assert_eq!(host.handle(Request::Start), Response::Rejected);
        host.shutdown()?;
        owner.shutdown()?;
        workload::verify_degraded_history(directory.path())
    }

    #[cfg(unix)]
    #[test]
    fn server_settings_lock_processing_during_session_start()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let tool = directory.path().join("waiting-probe");
        fs::write(&tool, b"#!/bin/sh\nexec sleep 600\n")?;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o700))?;
        let (owner, connection) = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment {
                ab_av1_override: Some(tool.clone().into_os_string()),
                ffmpeg_override: Some(tool.clone().into_os_string()),
                ffprobe_override: Some(tool.into_os_string()),
                search_path: None,
            }),
            execution: ExecutionSettings::default(),
        })?
        .into_parts();
        let host = Host::start(connection)?;
        assert_eq!(host.handle(Request::Start), Response::Accepted);
        let _running = await_view(&host, |page| page.queue.session == SessionState::Running)?;
        let Response::Settings(saved) = host.handle(Request::Settings) else {
            return Err("server settings unavailable".into());
        };
        let mut changed = saved.clone();
        changed.hardware_decode = !saved.hardware_decode;
        changed.privacy.anonymize_history = true;
        assert_eq!(
            host.handle(Request::SaveSettings(changed.clone())),
            Response::Rejected,
        );
        assert_eq!(
            host.handle(Request::Settings),
            Response::Settings(saved.clone())
        );

        changed.hardware_decode = saved.hardware_decode;
        assert_eq!(
            host.handle(Request::SaveSettings(changed.clone())),
            Response::Accepted,
        );
        assert_eq!(host.handle(Request::Settings), Response::Settings(changed));
        host.shutdown()?;
        owner.shutdown()?;
        Ok(())
    }
}

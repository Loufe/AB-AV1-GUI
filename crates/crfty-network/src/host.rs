//! The server holds the engine subscription across client connections.

mod analysis;
mod files;
mod history;

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisSnapshot, DurableState, EphemeralDelta, QueueCommand, QueueItemId, QueueItemState,
    Reply, RunId, SessionCommand, SessionState, Telemetry, ToolAvailability, ToolVerification,
    fold,
};
use crfty_engine::{coordinator::EngineConnection, driver::DriverEvent};

use crate::{
    projection::{active_rows, queue_row},
    wire::{
        Health, PAGE_SIZE, QueueEdit, QueueView, Request, Response, ServerSettings, Session, Tools,
    },
};

const PENDING_REQUEST_CAPACITY: usize = 16;
const EVENT_BATCH: usize = 256;
/// How often the host drains engine events while it waits for a call or for
/// the snapshot a command reply requested.
const ENGINE_EVENT_POLL: Duration = Duration::from_millis(20);
const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(1);

fn random_key() -> Result<String, String> {
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|error| {
        tracing::error!(%error, "Cannot issue a server reference");
        "Server randomness unavailable".to_owned()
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
    worker: Option<JoinHandle<Result<(), String>>>,
}

impl Host {
    pub fn start(connection: EngineConnection) -> Result<Self, String> {
        let (requests, incoming) = mpsc::sync_channel(PENDING_REQUEST_CAPACITY);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        let commands = connection.commands.clone();
        let namespace = random_key()?;
        let worker_namespace = namespace.clone();
        let worker = thread::Builder::new()
            .name("crfty-server-view".to_owned())
            .spawn(move || serve(connection, incoming, &stop, &worker_namespace))
            .map_err(|error| format!("Could not start server queue view: {error}"))?;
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
        let Some(changes) = changes else {
            return Response::Settings(ServerSettings {
                scan_extensions: settings.scan_extensions,
                hardware_decode: settings.hardware_decode,
                background_analysis_cores: settings.background_analysis_cores,
                privacy: settings.privacy,
            });
        };
        if changes.scan_extensions.is_empty()
            || self.control(Control::CheckReady) != Response::Accepted
        {
            return Response::Rejected;
        }
        settings.scan_extensions = changes.scan_extensions;
        settings.hardware_decode = changes.hardware_decode;
        settings.background_analysis_cores = changes.background_analysis_cores;
        settings.privacy = changes.privacy;
        self.after_change(command_result(self.commands.submit_settings(
            crfty_core::SettingsCommand::SetPreferences { settings },
        )))
    }

    fn control(&self, request: Control) -> Response {
        call(&self.requests, request)
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn shutdown(mut self) -> Result<(), String> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Result<(), String> {
        // An add refreshes through the queue view, so it settles first.
        self.adds.join();
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| "Server queue view panicked".to_owned())??;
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
    namespace: &str,
) -> Result<(), String> {
    let mut model = ReadModel::default();
    while !stopping.load(Ordering::Relaxed) {
        model.pump(&mut connection);
        if model.health == Health::Unavailable {
            return Err("Server lost the engine connection".to_owned());
        }
        match calls.recv_timeout(ENGINE_EVENT_POLL) {
            Ok(call) => {
                model.pump(&mut connection);
                let response = match call.request {
                    Control::View(offset) => Response::View(model.page(offset)),
                    Control::Analysis(offset) => Response::Analysis(
                        model
                            .analysis
                            .current
                            .as_ref()
                            .map(|current| analysis::page(current, namespace, offset)),
                    ),
                    Control::Session(command) => model.mutate(&mut connection, |_, commands| {
                        commands.submit_session(command)
                    }),
                    Control::Edit(edit) => model.mutate(&mut connection, |model, commands| {
                        let Some(command) = model.queue_edit(edit) else {
                            return Ok(Reply::Rejected {
                                reason: "Invalid queue edit".to_owned(),
                            });
                        };
                        commands.submit_queue(command)
                    }),
                    Control::CheckReady if model.health == Health::Ready => Response::Accepted,
                    Control::CheckGeneration(id)
                        if model.health == Health::Ready
                            && model
                                .analysis
                                .current
                                .as_ref()
                                .is_some_and(|current| current.id == id) =>
                    {
                        Response::Accepted
                    }
                    Control::CheckReady | Control::CheckGeneration(_) => Response::Rejected,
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

struct ReadModel {
    analysis: AnalysisSnapshot,
    durable: DurableState,
    session: Session,
    health: Health,
    tools: Tools,
    telemetry: BTreeMap<RunId, Telemetry>,
    subscribe: bool,
}

impl Default for ReadModel {
    fn default() -> Self {
        Self {
            durable: DurableState::default(),
            analysis: AnalysisSnapshot::default(),
            session: Session::Idle,
            health: Health::Starting,
            tools: Tools::Missing,
            telemetry: BTreeMap::new(),
            subscribe: false,
        }
    }
}

impl ReadModel {
    fn apply(&mut self, event: DriverEvent) {
        match event {
            DriverEvent::Snapshot(snapshot) => {
                self.durable = snapshot.durable;
                self.health = Health::Ready;
            }
            DriverEvent::ViewSnapshot(snapshot) => {
                self.durable = snapshot.app.durable;
                self.analysis = snapshot.analysis;
                self.session = session(&snapshot.session);
                self.tools = tools(&snapshot.tools);
                self.telemetry = snapshot.telemetry;
                self.health = if snapshot.degraded.is_some() {
                    Health::Degraded
                } else {
                    Health::Ready
                };
            }
            DriverEvent::Durable(delta) => fold(&mut self.durable, &delta),
            DriverEvent::Ephemeral(EphemeralDelta::Analysis(delta)) => {
                crfty_core::fold_analysis(&mut self.analysis, &delta)
            }
            DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(next)) => {
                self.session = session(&next);
            }
            DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(next)) => {
                self.tools = tools(&next);
            }
            DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update)) => {
                self.telemetry.insert(update.run_id, update);
            }
            DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared { run_id }) => {
                self.telemetry.remove(&run_id);
            }
            DriverEvent::Degraded(_) => self.health = Health::Degraded,
            DriverEvent::Fatal { .. }
            | DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed { .. }) => {
                self.health = Health::Unavailable;
            }
            _ => {}
        }
    }

    fn pump(&mut self, connection: &mut EngineConnection) {
        if self.subscribe {
            match connection.reconnect_events() {
                Ok(true) => self.subscribe = false,
                Ok(false) => return,
                Err(_) => {
                    self.subscribe = false;
                    self.health = Health::Unavailable;
                    tracing::warn!("Server queue view lost its engine connection");
                    return;
                }
            }
        }
        for _ in 0..EVENT_BATCH {
            match connection.events.try_recv() {
                Ok(event) => self.apply(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.health != Health::Unavailable {
                        self.refresh();
                    }
                    break;
                }
            }
        }
    }

    fn refresh(&mut self) {
        self.health = Health::Reconnecting;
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
                let item = self.durable.queue.iter().find(|item| item.id.0 == id)?;
                // An analysis-only submission may have no approved output.
                if operation == crfty_core::Operation::Convert
                    && !(item.overwrite == crfty_core::OverwriteDecision::Deny
                        && matches!(
                            item.output_target,
                            crfty_core::OutputTarget::SeparateFolder { .. }
                        ))
                {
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
            QueueEdit::Move { id, up } => {
                let mut pending_order: Vec<_> = self
                    .durable
                    .queue
                    .iter()
                    .filter(|item| item.state == QueueItemState::Queued)
                    .map(|item| item.id)
                    .collect();
                let current = pending_order.iter().position(|item| item.0 == id)?;
                let target = if up {
                    current.checked_sub(1)?
                } else {
                    current.checked_add(1)?
                };
                pending_order.get(target)?;
                pending_order.swap(current, target);
                QueueCommand::ReorderPending { pending_order }
            }
        })
    }

    fn mutate(
        &mut self,
        connection: &mut EngineConnection,
        submit: impl FnOnce(
            &Self,
            &crfty_engine::coordinator::UserCommandSender,
        ) -> Result<Reply, crfty_engine::driver::SubmitError>,
    ) -> Response {
        if self.health != Health::Ready {
            return Response::Rejected;
        }
        let response = command_result(submit(self, &connection.commands));
        if response != Response::Rejected {
            self.refresh_after_command(connection);
        }
        response
    }

    fn refresh_after_command(&mut self, connection: &mut EngineConnection) {
        // A command reply guarantees driver publication. The forwarder may
        // still be delivering those events. A fresh subscriber fences the
        // committed state so a reconnect cannot receive a stale ready view.
        self.refresh();
        let deadline = Instant::now() + SNAPSHOT_DEADLINE;
        loop {
            self.pump(connection);
            if self.health != Health::Reconnecting || Instant::now() >= deadline {
                return;
            }
            thread::sleep(ENGINE_EVENT_POLL);
        }
    }

    fn page(&self, offset: u64) -> QueueView {
        let queue = &self.durable.queue;
        let total = queue.len() as u64;
        let last_offset = total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE;
        let offset = offset.min(last_offset);
        let rows = queue
            .iter()
            .skip(offset as usize)
            .take(PAGE_SIZE as usize)
            .map(queue_row)
            .collect();
        QueueView {
            offset,
            total,
            pending: queue
                .iter()
                .filter(|item| item.state == QueueItemState::Queued)
                .count() as u64,
            rows,
            active: active_rows(&self.durable, &self.telemetry).collect(),
            health: self.health,
            session: self.session,
            tools: self.tools,
            add: None,
        }
    }
}

fn command_result(reply: Result<Reply, crfty_engine::driver::SubmitError>) -> Response {
    match reply {
        Ok(Reply::Accepted) => Response::Accepted,
        Ok(Reply::Rejected { .. }) => Response::Rejected,
        _ => {
            tracing::warn!("Could not confirm server command outcome");
            Response::Unknown
        }
    }
}

fn session(value: &SessionState) -> Session {
    match value {
        SessionState::Idle => Session::Idle,
        SessionState::Running => Session::Running,
        SessionState::StopAfterCurrent => Session::Draining,
        SessionState::ForceStopping => Session::Stopping,
    }
}

fn tools(value: &ToolAvailability) -> Tools {
    match value {
        ToolAvailability::Missing { .. } => Tools::Missing,
        ToolAvailability::Located { verification, .. } => match verification {
            ToolVerification::Pending => Tools::Pending,
            ToolVerification::Failed(_) => Tools::Failed,
            ToolVerification::Verified { .. } => Tools::Verified,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use crfty_core::{
        AnalysisIntent, AppSnapshot, ClaimId, DurableDelta, ExecutionSettings, ExecutionSlotId,
        JobAction, JobPhase, JobProgress, JobSpec, Operation, OutputTarget, OverwriteDecision,
        QualityTarget, QueueItem, QueueItemId, UnixMillis,
    };
    use crfty_engine::{
        coordinator::{EngineConfig, EngineRuntime, FixedTools, ToolsConfig},
        driver::DesktopSnapshot,
        tools::discovery::DiscoveryEnvironment,
    };

    use super::*;
    use crate::wire::{Activity, Status};

    /// How often a test checks whether the host reached the state it awaits.
    const HOST_STATE_POLL: Duration = Duration::from_millis(20);

    #[test]
    fn projection_bounds_pages_and_drops_paths_and_engine_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = ReadModel::default();
        model.durable.queue = (1..=PAGE_SIZE + 1)
            .map(|id| QueueItem {
                id: QueueItemId(id),
                input: PathBuf::from(format!("private-directory/clip-{id}.mkv")),
                operation: Operation::Analyze,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
                state: QueueItemState::Queued,
            })
            .collect();
        for id in 1..=2 {
            let item = model
                .durable
                .queue
                .iter()
                .find(|item| item.id.0 == id)
                .ok_or("missing job")?;
            let spec = JobSpec {
                slot: ExecutionSlotId(id - 1),
                remote_platform: None,
                background_cores: None,
                item_id: item.id,
                claim_id: ClaimId(2 * id - 1),
                run_id: RunId(2 * id),
                input: item.input.clone(),
                source: None,
                operation: item.operation,
                intent: item.intent,
                output_target: item.output_target.clone(),
                execution: ExecutionSettings::default(),
                action: JobAction::Analyze {
                    selected_analysis: None,
                },
            };
            fold(
                &mut model.durable,
                &DurableDelta::ItemPrepared {
                    spec: Box::new(spec),
                },
            );
        }
        let a = Telemetry {
            run_id: RunId(2),
            sequence: 8,
            phase: JobPhase::Analyzing,
            progress: JobProgress::Search {
                target: QualityTarget(89),
                started_at: Instant::now() - Duration::from_secs(1),
                last_trial: None,
            },
            fps_centi: None,
            eta_ms: None,
        };
        let b = Telemetry {
            run_id: RunId(4),
            sequence: 3,
            phase: JobPhase::Finalizing,
            progress: JobProgress::Phase,
            fps_centi: None,
            eta_ms: None,
        };
        let app = AppSnapshot {
            durable: std::mem::take(&mut model.durable),
            ..AppSnapshot::default()
        };
        model.apply(DriverEvent::ViewSnapshot(Box::new(DesktopSnapshot {
            app,
            analysis: Default::default(),
            tools: ToolAvailability::default(),
            session: SessionState::Running,
            aggregates: Default::default(),
            telemetry: [(a.run_id, a), (b.run_id, b)].into(),
            degraded: Some("engine-secret error".to_owned()),
        })));

        assert_eq!(model.page(0).rows.len(), PAGE_SIZE as usize);
        let page = model.page(u64::MAX);
        assert_eq!(page.offset, PAGE_SIZE);
        assert_eq!(page.total, PAGE_SIZE + 1);
        assert_eq!(page.pending, PAGE_SIZE - 1);
        assert_eq!(page.rows.len(), 1);
        let [a, b] = page.active.as_slice() else {
            return Err("Both active jobs should be present on every queue page".into());
        };
        assert_eq!(a.row.name, "clip-1.mkv");
        assert_eq!((a.run_id, b.run_id), (RunId(2), RunId(4)));
        assert_eq!(a.row.status, Status::Active);
        assert_eq!(a.slot, Some(ExecutionSlotId::LOCAL));
        assert!(matches!(
            a.progress.activity,
            Activity::Search {
                elapsed_ms: 1000..,
                target_vmaf: 89,
                last_trial: None,
            }
        ));
        assert_eq!(b.row.name, "clip-2.mkv");
        assert_eq!(b.progress.phase, JobPhase::Finalizing);
        assert_eq!(b.slot, Some(ExecutionSlotId(1)));

        let json = serde_json::to_string(&Response::View(page))?;
        assert!(!json.contains("private-directory"));
        assert!(!json.contains("engine-secret"));
        assert!(!json.contains("claim_id"));
        assert_eq!(json.matches("\"run_id\"").count(), 2);

        model.apply(DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared {
            run_id: RunId(4),
        }));
        model.apply(DriverEvent::Durable(DurableDelta::ItemFinished {
            item_id: QueueItemId(2),
            claim_id: ClaimId(3),
            run_id: RunId(4),
            outcome: crfty_core::ItemOutcome::Incomplete,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
        }));
        let page = model.page(0);
        assert!(page.active.iter().map(|active| active.row.id).eq([1]));
        assert!(
            page.rows
                .iter()
                .any(|row| row.id == 2 && row.status == Status::Incomplete)
        );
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
        assert!(host.shutdown().is_err());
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
            page.health == Health::Ready && page.pending == 1
        })?;
        {
            let _busy = crfty_engine::sync::lock(&host.browser);
            assert!(matches!(
                host.handle(Request::View { offset: 0 }),
                Response::View(_)
            ));
            assert_eq!(
                host.handle(Request::Browse {
                    role: crate::wire::Role::Input,
                    directory: None,
                    offset: 0,
                }),
                Response::Rejected
            );
        }
        assert_eq!(page.tools, Tools::Missing);
        assert_eq!(page.session, Session::Idle);
        assert_eq!(host.handle(Request::Start), Response::Rejected);
        host.shutdown()?;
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
        assert!(page.session == Session::Running || page.pending == 0);
        let _ = await_view(&host, |page| {
            page.session == Session::Idle && page.pending == 0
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
}

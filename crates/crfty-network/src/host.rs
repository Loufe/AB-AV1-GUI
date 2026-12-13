//! The server holds the engine subscription across client connections.

mod files;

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
    DurableState, EphemeralDelta, QueueItemState, Reply, RunId, SessionCommand, SessionState,
    Telemetry, ToolAvailability, ToolVerification, fold,
};
use crfty_engine::{coordinator::EngineConnection, driver::DriverEvent};

use crate::{
    projection::{active_rows, queue_row},
    wire::{Health, PAGE_SIZE, QueueView, Request, Response, Session, Tools},
};

const PENDING_REQUEST_CAPACITY: usize = 16;
const EVENT_BATCH: usize = 256;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const SNAPSHOT_DEADLINE: Duration = Duration::from_secs(1);

enum Control {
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
        let worker = thread::Builder::new()
            .name("crfty-server-view".to_owned())
            .spawn(move || serve(connection, incoming, &stop))
            .map_err(|error| format!("Could not start server queue view: {error}"))?;
        Ok(Self {
            browser: Mutex::default(),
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
            Request::View { offset } => self.control(Control::View(offset)),
            Request::Start => self.control(Control::Session(SessionCommand::Start)),
            Request::Drain => self.control(Control::Session(SessionCommand::StopAfterCurrent)),
            Request::Browse {
                role,
                directory,
                offset,
            } => {
                let Ok(mut browser) = self.browser.try_lock() else {
                    return Response::Rejected;
                };
                browser
                    .list(&self.commands, role, directory, offset)
                    .unwrap_or_else(Response::FileError)
            }
            Request::Add {
                source,
                destination,
            } => {
                let Ok(browser) = self.browser.try_lock() else {
                    return Response::Rejected;
                };
                if self.control(Control::CheckReady) != Response::Accepted {
                    return Response::Rejected;
                }
                let result = browser
                    .add(&self.commands, &source, &destination)
                    .unwrap_or_else(Response::FileError);
                if matches!(result, Response::Added { .. } | Response::Unknown)
                    && self.control(Control::Refresh) != Response::Accepted
                {
                    return Response::Unknown;
                }
                result
            }
        }
    }

    fn control(&self, request: Control) -> Response {
        let (reply, received) = mpsc::sync_channel(1);
        if self.requests.try_send(Call { request, reply }).is_err() {
            return Response::Rejected;
        }
        received.recv().unwrap_or(Response::Unknown)
    }

    pub fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn shutdown(mut self) -> Result<(), String> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Result<(), String> {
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

fn serve(
    mut connection: EngineConnection,
    calls: mpsc::Receiver<Call>,
    stopping: &AtomicBool,
) -> Result<(), String> {
    let mut model = ReadModel::default();
    while !stopping.load(Ordering::Relaxed) {
        model.pump(&mut connection);
        if model.health == Health::Unavailable {
            return Err("Server lost the engine connection".to_owned());
        }
        match calls.recv_timeout(POLL_INTERVAL) {
            Ok(call) => {
                model.pump(&mut connection);
                let response = match call.request {
                    Control::View(offset) => Response::View(model.page(offset)),
                    Control::Session(command) => model.mutate(&mut connection, command),
                    Control::CheckReady if model.health == Health::Ready => Response::Accepted,
                    Control::CheckReady => Response::Rejected,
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

    fn mutate(&mut self, connection: &mut EngineConnection, command: SessionCommand) -> Response {
        if self.health != Health::Ready {
            return Response::Rejected;
        }
        let response = match connection.commands.submit_session(command) {
            Ok(Reply::Accepted) => Response::Accepted,
            Ok(Reply::Rejected { .. }) => return Response::Rejected,
            Ok(Reply::DurabilityUnknown { .. }) | Err(_) => {
                tracing::warn!("Could not confirm the server queue command outcome");
                Response::Unknown
            }
            Ok(_) => {
                tracing::error!("Unexpected engine reply to a server queue command");
                Response::Unknown
            }
        };

        self.refresh_after_command(connection);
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
            thread::sleep(POLL_INTERVAL);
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
        assert!(!json.contains("run_id"));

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
            thread::sleep(POLL_INTERVAL);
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
            let _busy = host.browser.lock().map_err(|_| "browser poisoned")?;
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
            thread::sleep(POLL_INTERVAL);
        }
        Err("Server queue view did not settle".to_owned())
    }
}

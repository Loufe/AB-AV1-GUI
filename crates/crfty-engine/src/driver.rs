pub mod read_model;
mod resources;

use std::{
    collections::BTreeMap,
    fmt,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use crfty_core::{
    AnalysisSnapshot, AppSnapshot, AppState, Applied, COMPACTION_IDLE_MIN_JOURNAL_BYTES, Command,
    ConfigDelta, DurableDelta, DurableState, Effect, EphemeralDelta, Rejection, RunId, Settings,
    SuccessReply, SystemCommand, Telemetry, ToolAvailability, ToolPathSettings,
    apply_with_resources, compaction_due, compaction_quiescent,
};

use crate::{
    config::ConfigStore,
    coordinator::{EngineStartError, ImportFailure, ScrubFailure},
    history_store::{HistoryStore, OperationalState, ScrubReport, StoreError},
    lock::{DataLock, DataLockError},
    sentinel::CrashSentinel,
};

const DRIVER_CHANNEL_CAPACITY: usize = 64;
const COMMAND_REPLY_CHANNEL_CAPACITY: usize = 0;
/// Longest the driver waits for a command before forwarding the latest
/// published telemetry. Each idle tick also counts down compaction retries.
const TELEMETRY_FLUSH_TICK: Duration = Duration::from_millis(20);
/// Idle ticks to wait before re-attempting a failed compaction (about 10 s of
/// [`TELEMETRY_FLUSH_TICK`]), so a persistent failure never becomes a tight
/// retry loop.
const COMPACTION_RETRY_TICKS: u32 = 500;

#[derive(Debug, Clone, PartialEq)]
pub enum DriverEvent {
    Snapshot(AppSnapshot),
    ViewSnapshot(Box<ViewSnapshot>),
    /// All events published before the subscriber requested this marker precede it.
    ViewMarker,
    Durable(DurableDelta),
    Config(ConfigDelta),
    Ephemeral(EphemeralDelta),
    Degraded(String),
    /// The previous run left the crash sentinel behind: it died without a
    /// clean driver shutdown. This report applies to the current boot.
    AbnormalShutdown,
    HistoryChanged,
    Fatal {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewSnapshot {
    pub app: AppSnapshot,
    pub analysis: crfty_core::AnalysisSnapshot,
    pub tools: crfty_core::ToolAvailability,
    pub session: crfty_core::SessionState,
    pub aggregates: crfty_core::SessionAggregates,
    pub telemetry: BTreeMap<RunId, Telemetry>,
    pub degraded: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    Disconnected,
    ReplyDisconnected,
}

impl fmt::Display for SubmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disconnected => formatter.write_str("driver command channel disconnected"),
            Self::ReplyDisconnected => formatter.write_str("driver reply channel disconnected"),
        }
    }
}

impl std::error::Error for SubmitError {}

/// The answer to a submitted command. `S` is the payload that command
/// succeeds with, so a submitter never matches another command's success.
pub type Reply<S> = Result<S, CommandError>;

/// Why a submitted command has no confirmed success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError {
    /// Refused before anything changed.
    Rejected { reason: String },
    /// The driver may have persisted part of the command before stopping.
    DurabilityUnknown { reason: String },
    /// The command or its answer did not cross the driver channel.
    Submit(SubmitError),
}

impl fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected { reason } | Self::DurabilityUnknown { reason } => {
                formatter.write_str(reason)
            }
            Self::Submit(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<SubmitError> for CommandError {
    fn from(error: SubmitError) -> Self {
        Self::Submit(error)
    }
}

/// A mismatched success is a reducer defect. Its effects may already have
/// committed, so the requester cannot safely retry the command.
fn unexpected_reply(reply: SuccessReply) -> CommandError {
    tracing::error!(
        kind = ?std::mem::discriminant(&reply),
        "The writer answered a command with another command's reply"
    );
    CommandError::DurabilityUnknown {
        reason: "The engine returned an unexpected reply".to_owned(),
    }
}

fn accepted(reply: SuccessReply) -> Reply<()> {
    match reply {
        SuccessReply::Accepted => Ok(()),
        other => Err(unexpected_reply(other)),
    }
}

/// Reads and History transactions observe only committed state, so each runs
/// alone between operational batches.
enum DriverCommand<B = BatchCommand> {
    Read(DriverRead),
    MarkView,
    History(HistoryWrite),
    Batch(B),
}

/// A command that shares an operational batch with its neighbours.
enum BatchCommand {
    PublishViewSnapshot,
    Write {
        resources: crfty_core::ResourceFacts,
        command: CoreRequest,
        reply: mpsc::SyncSender<Reply<SuccessReply>>,
    },
}

enum DriverRead {
    Resources {
        inspection: resources::Inspection,
        reply: mpsc::SyncSender<Vec<std::path::PathBuf>>,
    },
    /// Durable state while interrupted work awaits recovery: replay
    /// succeeded, no session runs, and some item is still active.
    Recovery {
        reply: mpsc::SyncSender<Option<DurableState>>,
    },
    Settings {
        reply: mpsc::SyncSender<Settings>,
    },
    Snapshot {
        reply: mpsc::SyncSender<AppSnapshot>,
    },
}

/// A request the reducer decides. The driver resolves path and Analysis
/// requests against committed state first. `Core` is boxed: Windows path
/// representations make core commands far larger than the other variants.
enum CoreRequest {
    Core(Box<Command>),
    QueuePaths {
        files: Vec<crate::scan::ScannedFile>,
        destination: Option<std::path::PathBuf>,
        operation: crfty_core::Operation,
        intent: crfty_core::AnalysisIntent,
    },
    AnalysisQueue {
        request: crfty_core::AnalysisQueueRequest,
        registry: Arc<Mutex<crate::analysis::AnalysisGenerationRegistry>>,
    },
}

enum HistoryWrite {
    ResetJournal {
        result: mpsc::SyncSender<Result<(), String>>,
    },
    Import {
        records: Vec<crfty_core::ImportCandidate>,
        result: mpsc::SyncSender<Result<crfty_core::ImportReport, ImportFailure>>,
    },
    Scrub {
        result: mpsc::SyncSender<Result<ScrubReport, ScrubFailure>>,
    },
}

impl HistoryWrite {
    fn commit(
        self,
        state: &AppState,
        store: &mut HistoryStore,
        degraded: bool,
        events: &mpsc::Sender<DriverEvent>,
    ) {
        let requester_disconnected = match self {
            Self::Import { records, result } => result
                .send(commit_import(state, store, degraded, events, records))
                .is_err(),
            Self::ResetJournal { result } => {
                // This session keeps its degraded view. Only a fresh startup
                // can establish a writer and recovery state from the new snapshot.
                let reset = if degraded && !state.closing {
                    store
                        .reset_unavailable_journal(crate::clock::now_millis())
                        .map_err(|error| {
                            tracing::error!(%error, "Could not confirm journal reset");
                            "Could not confirm the reset. Restart CRFty to check the queue."
                                .to_owned()
                        })
                } else {
                    Err("Journal reset is unavailable".to_owned())
                };
                result.send(reset).is_err()
            }
            Self::Scrub { result } => {
                // Scrubbing touches only History path rows and their revision.
                let scrubbed = if state.closing {
                    Err(ScrubFailure::Unavailable)
                } else {
                    store
                        .scrub()
                        .inspect(|report| {
                            if report.observations_scrubbed > 0 {
                                notify_history_changed(events);
                            }
                        })
                        .map_err(|error| {
                            tracing::error!(%error, "Could not confirm History scrub");
                            ScrubFailure::Uncertain
                        })
                };
                result.send(scrubbed).is_err()
            }
        };
        if requester_disconnected {
            tracing::warn!("History write requester disconnected");
        }
    }
}

impl DriverRead {
    fn answer(self, state: &AppState, degraded: bool) {
        match self {
            Self::Resources { inspection, reply } => {
                if reply.send(inspection.paths(&state.durable)).is_err() {
                    tracing::warn!("resource inspection requester disconnected");
                }
            }
            Self::Recovery { reply } => {
                let pending = !degraded
                    && state.session == crfty_core::SessionState::Idle
                    && state.durable.has_active_item();
                if reply.send(pending.then(|| state.durable.clone())).is_err() {
                    tracing::warn!("output recovery reader disconnected");
                }
            }
            Self::Settings { reply } => {
                if reply.send(state.settings.clone()).is_err() {
                    tracing::warn!("committed Settings reader disconnected");
                }
            }
            Self::Snapshot { reply } => {
                let snapshot = AppSnapshot {
                    durable: state.durable.clone(),
                    settings: state.settings.clone(),
                };
                if reply.send(snapshot).is_err() {
                    tracing::warn!("committed snapshot reader disconnected");
                }
            }
        }
    }
}

impl From<Command> for CoreRequest {
    fn from(command: Command) -> Self {
        Self::Core(Box::new(command))
    }
}

impl BatchCommand {
    fn is_settings(&self) -> bool {
        matches!(
            self,
            Self::Write { command: CoreRequest::Core(command), .. } if matches!(**command, Command::Settings(_))
        )
    }
}

impl CoreRequest {
    /// Fails only when committed state refuses the request: an output
    /// default that cannot apply, or a superseded Analysis generation.
    fn into_core(self, state: &AppState) -> Result<Command, &'static str> {
        match self {
            Self::Core(command) => Ok(*command),
            Self::QueuePaths {
                files,
                destination,
                operation,
                intent,
            } => {
                let requests = files
                    .into_iter()
                    .map(|file| {
                        Ok(crfty_core::QueueAddRequest {
                            input: file.path,
                            path_hash: file.path_hash,
                            identity: file.identity,
                            timestamp_reliability: file.timestamp_reliability,
                            parameters: crfty_core::JobParameters::for_enqueue(
                                operation,
                                intent,
                                &state.settings,
                                destination.clone(),
                                file.source_root,
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>, &'static str>>()?;
                Ok(Command::AddToQueue { requests })
            }
            Self::AnalysisQueue { request, registry } => {
                let registry = crate::sync::lock(&registry);
                if registry.generation != request.generation {
                    return Err("queue action names a stale Analysis generation");
                }
                let files = registry.queue_files(&request.selection);
                Ok(Command::EnqueueAnalysis { request, files })
            }
        }
    }
}

/// Work the driver hands to the job supervisor once a batch commits.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SupervisorEffect {
    StartWorker,
    QueueChanged,
    Drain,
    ForceStop,
    CancelRun {
        run_id: RunId,
    },
    DiscoverTools {
        request: u64,
        configured: ToolPathSettings,
    },
    /// Stop supervising: the engine is closing or the driver is stopping.
    Stop,
}

/// An applied command with its effects split by performer. The driver
/// writes settings before publication and stops itself; the supervisor
/// receives everything else.
struct Routed {
    durable: Option<DurableDelta>,
    recording: Option<Box<crfty_core::NativeRecording>>,
    config: Vec<ConfigDelta>,
    ephemeral: Vec<EphemeralDelta>,
    reply: SuccessReply,
    write_settings: Option<Settings>,
    stop_driver: bool,
    supervisor: Vec<SupervisorEffect>,
}

impl From<Applied> for Routed {
    fn from(applied: Applied) -> Self {
        let Applied {
            durable,
            recording,
            config,
            ephemeral,
            effects,
            reply,
        } = applied;
        let mut routed = Self {
            durable,
            recording,
            config,
            ephemeral,
            reply,
            write_settings: None,
            stop_driver: false,
            supervisor: Vec::with_capacity(effects.len()),
        };
        for effect in effects {
            let handed_over = match effect {
                Effect::WriteSettings { settings } => {
                    routed.write_settings = Some(settings);
                    continue;
                }
                Effect::StopDriver => {
                    routed.stop_driver = true;
                    SupervisorEffect::Stop
                }
                Effect::StopWorkers => SupervisorEffect::Stop,
                Effect::StartWorker => SupervisorEffect::StartWorker,
                Effect::QueueChanged => SupervisorEffect::QueueChanged,
                Effect::Drain => SupervisorEffect::Drain,
                Effect::ForceStop => SupervisorEffect::ForceStop,
                Effect::CancelRun { run_id } => SupervisorEffect::CancelRun { run_id },
                Effect::DiscoverTools {
                    request,
                    configured,
                } => SupervisorEffect::DiscoverTools {
                    request,
                    configured,
                },
            };
            routed.supervisor.push(handed_over);
        }
        routed
    }
}

struct DriverPersistence {
    store: HistoryStore,
    config: ConfigStore,
    /// Armed for the driver's lifetime and disarmed only on clean exit; a
    /// leftover sentinel is what the next boot reports as an abnormal
    /// shutdown.
    sentinel: CrashSentinel,
}

#[derive(Clone)]
pub struct CommandSender {
    pub(crate) libraries: crate::libraries::Libraries,
    pub(crate) workers: crate::worker::WorkerPool,
    sender: mpsc::SyncSender<DriverCommand>,
    admission: Arc<Mutex<()>>,
    telemetry: Arc<Mutex<BTreeMap<RunId, Telemetry>>>,
}

impl CommandSender {
    /// Submits any command and answers with whatever it succeeded with.
    /// A caller that knows its command uses that command's typed method.
    pub fn submit(&self, command: Command) -> Reply<SuccessReply> {
        self.submit_write(command.into())
    }

    pub fn submit_analysis(&self, command: crfty_core::AnalysisCommand) -> Reply<()> {
        accepted(self.submit(Command::Analysis(command))?)
    }

    pub fn submit_worker(&self, command: crfty_core::WorkerCommand) -> Reply<()> {
        accepted(self.submit(Command::Worker(command))?)
    }

    pub fn submit_system(&self, command: crfty_core::SystemCommand) -> Reply<()> {
        accepted(self.submit(Command::System(command))?)
    }

    pub fn submit_session(&self, command: crfty_core::SessionCommand) -> Reply<()> {
        accepted(self.submit(Command::Session(command))?)
    }

    /// Queue edits only. [`Self::add_to_queue`] returns the admission summary.
    ///
    /// ```compile_fail,E0308
    /// # fn edit(sender: &crfty_engine::driver::CommandSender) {
    /// sender.submit_queue(crfty_core::Command::AddToQueue { requests: vec![] });
    /// # }
    /// ```
    pub fn submit_queue(&self, command: crfty_core::QueueCommand) -> Reply<()> {
        accepted(self.submit(Command::Queue(command))?)
    }

    pub(crate) fn submit_settings(&self, command: crfty_core::SettingsCommand) -> Reply<()> {
        accepted(self.submit(Command::Settings(command))?)
    }

    pub(crate) fn submit_tools(&self, command: crfty_core::ToolsCommand) -> Reply<()> {
        accepted(self.submit(Command::Tools(command))?)
    }

    pub fn begin_analysis(
        &self,
        roots: Vec<crfty_core::AnalysisDisplayText>,
    ) -> Reply<crfty_core::AnalysisGenerationId> {
        match self.submit(Command::BeginAnalysis { roots })? {
            SuccessReply::AnalysisStarted(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    pub(crate) fn inspect_analysis_file(
        &self,
        generation: crfty_core::AnalysisGenerationId,
        row_id: crfty_core::AnalysisRowId,
        path_hash: crfty_core::PathHash,
        current: crfty_core::CurrentFileIdentity,
        timestamp_reliability: crfty_core::TimestampReliability,
    ) -> Reply<crfty_core::BasicScanDisposition> {
        match self.submit(Command::InspectAnalysisFile {
            generation,
            row_id,
            path_hash,
            current,
            timestamp_reliability,
        })? {
            SuccessReply::BasicScan(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    pub fn reserve_next(
        &self,
        filter: crfty_core::ReservationFilter,
    ) -> Reply<Option<Box<crfty_core::ReservedJob>>> {
        match self.submit(Command::ReserveNext(filter))? {
            SuccessReply::Reserved(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    /// Only local and remote preparation requests can yield a preparation.
    ///
    /// ```compile_fail,E0308
    /// # fn prepare(sender: &crfty_engine::driver::CommandSender) {
    /// sender.prepare(crfty_core::WorkerCommand::Crashed { message: String::new() });
    /// # }
    /// ```
    pub fn prepare(
        &self,
        preparation: crfty_core::PrepareCommand,
    ) -> Reply<crfty_core::Preparation> {
        match self.submit(Command::Prepare(preparation))? {
            SuccessReply::Prepared(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    pub fn finish_session(&self) -> Reply<crfty_core::SessionFinish> {
        match self.submit(Command::FinishSession)? {
            SuccessReply::Finished(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    pub(crate) fn request_view_snapshot(&self) -> Result<bool, SubmitError> {
        self.try_send(DriverCommand::Batch(BatchCommand::PublishViewSnapshot))
    }

    pub(crate) fn request_view_marker(&self) -> Result<bool, SubmitError> {
        self.try_send(DriverCommand::MarkView)
    }

    fn try_send(&self, command: DriverCommand) -> Result<bool, SubmitError> {
        match self.sender.try_send(command) {
            Ok(()) => Ok(true),
            Err(mpsc::TrySendError::Full(_)) => Ok(false),
            Err(mpsc::TrySendError::Disconnected(_)) => Err(SubmitError::Disconnected),
        }
    }

    pub(crate) fn import(
        &self,
        records: Vec<crfty_core::ImportCandidate>,
    ) -> Result<crfty_core::ImportReport, ImportFailure> {
        self.send_driver(|result| DriverCommand::History(HistoryWrite::Import { records, result }))
            .map_err(|error| match error {
                SubmitError::Disconnected => ImportFailure::Unavailable,
                SubmitError::ReplyDisconnected => ImportFailure::Uncertain,
            })?
    }

    pub(crate) fn reset_unavailable_journal(&self) -> Result<(), String> {
        self.send_driver(|result| DriverCommand::History(HistoryWrite::ResetJournal { result }))
            .map_err(|error| match error {
                SubmitError::Disconnected => "The engine has stopped",
                SubmitError::ReplyDisconnected => {
                    "Reset outcome unknown. Restart CRFty to check the queue."
                }
            })?
    }

    pub(crate) fn scrub_history(&self) -> Result<ScrubReport, ScrubFailure> {
        self.send_driver(|result| DriverCommand::History(HistoryWrite::Scrub { result }))
            .map_err(|error| match error {
                SubmitError::Disconnected => ScrubFailure::Unavailable,
                SubmitError::ReplyDisconnected => ScrubFailure::Uncertain,
            })?
    }

    pub(crate) fn recovery_snapshot(&self) -> Result<Option<DurableState>, SubmitError> {
        self.read(|reply| DriverRead::Recovery { reply })
    }

    /// Read settings at the writer boundary after preceding writes commit or roll back.
    pub(crate) fn committed_settings(&self) -> Result<Settings, SubmitError> {
        self.read(|reply| DriverRead::Settings { reply })
    }

    /// Read the state the driver owns after preceding writes commit or roll back.
    pub(crate) fn committed_snapshot(&self) -> Result<AppSnapshot, SubmitError> {
        self.read(|reply| DriverRead::Snapshot { reply })
    }

    pub fn add_to_queue(
        &self,
        requests: Vec<crfty_core::QueueAddRequest>,
    ) -> Reply<crfty_core::QueueAddSummary> {
        match self.submit(Command::AddToQueue { requests })? {
            SuccessReply::QueueAdded(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    pub(crate) fn enqueue_paths(
        &self,
        files: Vec<crate::scan::ScannedFile>,
        destination: Option<std::path::PathBuf>,
        operation: crfty_core::Operation,
        intent: crfty_core::AnalysisIntent,
    ) -> Reply<crfty_core::QueueAddSummary> {
        match self.submit_write(CoreRequest::QueuePaths {
            files,
            destination,
            operation,
            intent,
        })? {
            SuccessReply::QueueAdded(summary) => Ok(summary),
            other => Err(unexpected_reply(other)),
        }
    }

    pub(crate) fn enqueue_analysis(
        &self,
        request: crfty_core::AnalysisQueueRequest,
        registry: Arc<Mutex<crate::analysis::AnalysisGenerationRegistry>>,
    ) -> Reply<crfty_core::AnalysisQueueSummary> {
        match self.submit_write(CoreRequest::AnalysisQueue { request, registry })? {
            SuccessReply::AnalysisQueued(summary) => Ok(summary),
            other => Err(unexpected_reply(other)),
        }
    }

    /// Enqueues Analysis rows whose native paths the caller already resolved.
    #[cfg(target_os = "linux")]
    pub(crate) fn enqueue_analysis_files(
        &self,
        request: crfty_core::AnalysisQueueRequest,
        files: Vec<crfty_core::AnalysisQueueFile>,
    ) -> Reply<crfty_core::AnalysisQueueSummary> {
        match self.submit(Command::EnqueueAnalysis { request, files })? {
            SuccessReply::AnalysisQueued(value) => Ok(value),
            other => Err(unexpected_reply(other)),
        }
    }

    fn submit_write(&self, command: CoreRequest) -> Reply<SuccessReply> {
        // Two simultaneous reservations must not inspect the same old set
        // of paths. Only resource acquisitions serialize here. Cancellation,
        // settlement and the writer itself never wait for this guard.
        let inspection = resources::Inspection::for_request(&command);
        let _admission = inspection
            .as_ref()
            .map(|_| crate::sync::lock(&self.admission));
        let resources = match inspection {
            Some(inspection) => self.inspect(&command, inspection)?,
            None => Default::default(),
        };
        self.send_driver(|reply| {
            DriverCommand::Batch(BatchCommand::Write {
                resources,
                command,
                reply,
            })
        })?
    }

    fn read<T>(
        &self,
        request: impl FnOnce(mpsc::SyncSender<T>) -> DriverRead,
    ) -> Result<T, SubmitError> {
        self.send_driver(|reply| DriverCommand::Read(request(reply)))
    }

    fn send_driver<T>(
        &self,
        request: impl FnOnce(mpsc::SyncSender<T>) -> DriverCommand,
    ) -> Result<T, SubmitError> {
        let (reply, receiver) = mpsc::sync_channel(COMMAND_REPLY_CHANNEL_CAPACITY);
        self.sender
            .send(request(reply))
            .map_err(|_| SubmitError::Disconnected)?;
        receiver.recv().map_err(|_| SubmitError::ReplyDisconnected)
    }

    pub fn publish_telemetry(&self, telemetry: Telemetry) {
        let mut slot = crate::sync::lock(&self.telemetry);
        let replace = slot
            .get(&telemetry.run_id)
            .is_none_or(|current| telemetry.sequence > current.sequence);
        if replace {
            slot.insert(telemetry.run_id, telemetry);
        }
    }
}

pub struct DriverHandle {
    pub commands: CommandSender,
    events: Option<mpsc::Receiver<DriverEvent>>,
    effects: Option<mpsc::Receiver<SupervisorEffect>>,
    worker: Option<thread::JoinHandle<()>>,
    pub(crate) lock: Arc<DataLock>,
}

impl DriverHandle {
    pub fn start(
        data_dir: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<Self, EngineStartError> {
        Self::start_with_logging(data_dir.as_ref(), config_path.as_ref(), None)
    }

    pub(crate) fn start_with_logging(
        data_dir: &Path,
        config_path: &Path,
        log_directory: Option<&Path>,
    ) -> Result<Self, EngineStartError> {
        let lock = DataLock::acquire(data_dir)
            .map_err(|error| match error {
                DataLockError::AlreadyHeld { path } => {
                    EngineStartError::AlreadyRunning { lock_path: path }
                }
                DataLockError::Io { .. } => {
                    start_failed(format_args!("failed to lock data directory: {error}"))
                }
            })
            .map(Arc::new)?;
        if data_dir
            .join("journal.jsonl")
            .try_exists()
            .map_err(|error| {
                start_failed(format_args!(
                    "could not inspect the data directory: {error}"
                ))
            })?
        {
            return Err(start_failed(
                "This directory holds a pre-release journal. Settle any pending work in the previous build before starting CRFty with a fresh data directory.",
            ));
        }
        // Armed while holding the lock and before any durable state is
        // touched: whatever happens from here on, dying without a
        // clean shutdown leaves the sentinel for the next boot to report.
        let sentinel = CrashSentinel::arm(data_dir);
        let config = ConfigStore::new(config_path.to_path_buf());
        let loaded = config
            .load()
            .map_err(|error| start_failed(format_args!("failed to load settings: {error}")))?;
        if let Some(directory) = log_directory {
            crate::logging::init(directory, &loaded.settings);
        }
        if let Some(quarantine) = &loaded.quarantined {
            tracing::warn!(
                reason = %quarantine.reason,
                moved_to = %quarantine.path.file_name().unwrap_or_default().to_string_lossy(),
                "settings file was invalid and was set aside; starting with defaults"
            );
        }
        let mut store = HistoryStore::open_locked(data_dir, Arc::clone(&lock))
            .map_err(|error| start_failed(format_args!("failed to open CRFty data: {error}")))?;
        let (durable, degraded) = match store.operations().map_err(|error| {
            start_failed(format_args!("failed to read CRFty operations: {error}"))
        })? {
            OperationalState::Ready(replay) => (replay.state, None),
            OperationalState::Unavailable {
                reason,
                runtime_high_water,
                ..
            } => {
                tracing::error!(%reason, "operational state unavailable; queue writes suspended");
                let durable = DurableState {
                    runtime_id_high_water: runtime_high_water,
                    ..DurableState::default()
                };
                (durable, Some(reason.to_string()))
            }
        };
        let state = AppState {
            durable,
            settings: loaded.settings,
            ..AppState::default()
        };
        let (command_tx, command_rx) = mpsc::sync_channel(DRIVER_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel();
        // Effects turn into commands submitted back to the driver's bounded
        // queue. Bounding the effect channel could deadlock that cycle.
        let (effect_tx, effect_rx) = mpsc::channel();
        let telemetry = Arc::new(Mutex::new(BTreeMap::new()));
        let driver_telemetry = Arc::clone(&telemetry);
        let worker = thread::Builder::new()
            .name("crfty-driver".to_owned())
            .spawn(move || {
                run_driver(
                    state,
                    DriverPersistence {
                        store,
                        config,
                        sentinel,
                    },
                    degraded,
                    command_rx,
                    event_tx,
                    driver_telemetry,
                    effect_tx,
                );
            })
            .map_err(|error| start_failed(format_args!("failed to spawn driver: {error}")))?;
        Ok(Self {
            commands: CommandSender {
                libraries: Default::default(),
                workers: Default::default(),
                sender: command_tx,
                admission: Arc::default(),
                telemetry,
            },
            events: Some(event_rx),
            effects: Some(effect_rx),
            worker: Some(worker),
            lock,
        })
    }

    pub fn events(&self) -> Option<&mpsc::Receiver<DriverEvent>> {
        self.events.as_ref()
    }

    pub(crate) fn take_events(&mut self) -> Option<mpsc::Receiver<DriverEvent>> {
        self.events.take()
    }

    pub(crate) fn take_effects(&mut self) -> Option<mpsc::Receiver<SupervisorEffect>> {
        self.effects.take()
    }

    pub fn shutdown(mut self) -> Result<(), EngineStartError> {
        self.stop_and_join()
    }

    fn stop_and_join(&mut self) -> Result<(), EngineStartError> {
        if self.worker.is_some()
            && let Err(CommandError::Submit(error)) =
                self.commands.submit_system(SystemCommand::Shutdown)
        {
            tracing::warn!(%error, "driver disconnected during shutdown");
        }
        self.join()
    }

    fn join(&mut self) -> Result<(), EngineStartError> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| EngineStartError::Failed("driver thread panicked".to_owned()))?;
        }
        Ok(())
    }
}

fn start_failed(reason: impl fmt::Display) -> EngineStartError {
    EngineStartError::Failed(format!("driver error: {reason}"))
}

impl Drop for DriverHandle {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            tracing::error!(%error, "driver shutdown failed");
        }
    }
}

fn run_driver(
    mut state: AppState,
    mut persistence: DriverPersistence,
    degraded: Option<String>,
    receiver: mpsc::Receiver<DriverCommand>,
    events: mpsc::Sender<DriverEvent>,
    telemetry: Arc<Mutex<BTreeMap<RunId, Telemetry>>>,
    effect_sink: mpsc::Sender<SupervisorEffect>,
) {
    let _result = events.send(DriverEvent::Snapshot(AppSnapshot {
        durable: state.durable.clone(),
        settings: state.settings.clone(),
    }));
    if let Some(report) = &degraded {
        let _result = events.send(DriverEvent::Degraded(report.clone()));
    }
    if persistence.sentinel.previous_run_abnormal() {
        let _result = events.send(DriverEvent::AbnormalShutdown);
    }
    let mut compaction_backoff: u32 = 0;
    let mut compaction_not_due_at = None;
    let mut clean_shutdown = false;
    'running: loop {
        let first = match receiver.recv_timeout(TELEMETRY_FLUSH_TICK) {
            Ok(envelope) => envelope,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                emit_latest_telemetry(&mut state, &events, &telemetry);
                if compaction_backoff > 0 {
                    compaction_backoff = compaction_backoff.saturating_sub(1);
                } else {
                    match maybe_compact(
                        &state,
                        &mut persistence,
                        degraded.is_some(),
                        &mut compaction_not_due_at,
                    ) {
                        CompactionOutcome::Compacted | CompactionOutcome::Skipped => {}
                        CompactionOutcome::Failed => compaction_backoff = COMPACTION_RETRY_TICKS,
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break 'running,
        };
        emit_latest_telemetry(&mut state, &events, &telemetry);
        let mut pending = vec![first];
        pending.extend(receiver.try_iter());
        for group in split_batches(pending) {
            let batch = match group {
                Group::MarkView => {
                    let _result = events.send(DriverEvent::ViewMarker);
                    continue;
                }
                Group::Read(read) => {
                    read.answer(&state, degraded.is_some());
                    continue;
                }
                // History writes own a transaction between operational batches.
                // Preceding privacy edits have already committed or rolled back.
                Group::History(write) => {
                    write.commit(&state, &mut persistence.store, degraded.is_some(), &events);
                    continue;
                }
                Group::Batch(batch) => batch,
            };
            let outcome = process_batch(
                &mut state,
                &mut persistence.store,
                &mut persistence.config,
                degraded.as_deref(),
                batch,
                &events,
                &effect_sink,
            );

            if outcome.should_stop {
                clean_shutdown =
                    outcome.explicit_shutdown && state.session == crfty_core::SessionState::Idle;
                break 'running;
            }
            if outcome.publish_view_snapshot {
                emit_latest_telemetry(&mut state, &events, &telemetry);
                let _result = events.send(DriverEvent::ViewSnapshot(Box::new(ViewSnapshot {
                    app: AppSnapshot {
                        durable: state.durable.clone(),
                        settings: state.settings.clone(),
                    },
                    analysis: state.analysis.clone(),
                    tools: state.tools.clone(),
                    session: state.session.clone(),
                    aggregates: state.aggregates,
                    telemetry: state.telemetry.clone(),
                    degraded: degraded.clone(),
                })));
            }
        }
    }
    if clean_shutdown {
        persistence.sentinel.disarm();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionOutcome {
    /// A snapshot replaced the covered operational rows.
    Compacted,
    /// Nothing to do: degraded, not quiescent, or not due by size policy.
    Skipped,
    /// A compaction was attempted and failed; the caller backs off.
    Failed,
}

/// Applies the size policy at `journal_bytes`. `not_due_at` holds the log
/// size at which the policy last declined: durable state changes only by
/// appending to that log, so an unchanged size means an unchanged verdict and
/// the live state, whose measurement serializes all of it, is not measured
/// again until the log grows.
fn compaction_wanted<E>(
    journal_bytes: u64,
    not_due_at: &mut Option<u64>,
    live_bytes: impl FnOnce() -> Result<u64, E>,
) -> Result<bool, E> {
    if journal_bytes < COMPACTION_IDLE_MIN_JOURNAL_BYTES || *not_due_at == Some(journal_bytes) {
        return Ok(false);
    }
    let due = compaction_due(journal_bytes, live_bytes()?);
    *not_due_at = (!due).then_some(journal_bytes);
    Ok(due)
}

fn maybe_compact(
    state: &AppState,
    persistence: &mut DriverPersistence,
    degraded: bool,
    not_due_at: &mut Option<u64>,
) -> CompactionOutcome {
    if degraded || !compaction_quiescent(state) {
        return CompactionOutcome::Skipped;
    }
    let journal_bytes = match persistence.store.operational_tail_bytes() {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "could not measure the operational log");
            return CompactionOutcome::Failed;
        }
    };
    let wanted = compaction_wanted(journal_bytes, not_due_at, || {
        serde_json::to_vec(&state.durable)
            .map(|encoded| u64::try_from(encoded.len()).unwrap_or(u64::MAX))
    });
    match wanted {
        Ok(true) => {}
        Ok(false) => return CompactionOutcome::Skipped,
        Err(error) => {
            tracing::warn!("skipping compaction; failed to measure live state: {error}");
            return CompactionOutcome::Failed;
        }
    }
    match persistence
        .store
        .compact_operations(state.session.clone(), crate::clock::now_millis())
    {
        Ok(()) => CompactionOutcome::Compacted,
        Err(error) => {
            tracing::warn!(
                "operational compaction failed; will retry at a later idle barrier: {error}"
            );
            CompactionOutcome::Failed
        }
    }
}

fn commit_import(
    state: &AppState,
    store: &mut HistoryStore,
    degraded: bool,
    events: &mpsc::Sender<DriverEvent>,
    records: Vec<crfty_core::ImportCandidate>,
) -> Result<crfty_core::ImportReport, ImportFailure> {
    if degraded
        || state.closing
        || state.session != crfty_core::SessionState::Idle
        || state.durable.has_active_item()
    {
        Err(ImportFailure::Unavailable)
    } else {
        match store.import(records, !state.settings.privacy.anonymize_history) {
            Ok(report) => {
                if report.inserted > 0 {
                    notify_history_changed(events);
                }
                Ok(report)
            }
            Err(crate::history_store::ImportError::Rejected(rejection)) => {
                tracing::warn!(
                    index = rejection.index,
                    reason = rejection.reason,
                    "History import rejected"
                );
                Err(ImportFailure::Rejected)
            }
            Err(crate::history_store::ImportError::Storage(error)) => {
                tracing::error!(%error,"History import commit could not be confirmed");
                Err(ImportFailure::Uncertain)
            }
        }
    }
}

fn notify_history_changed(events: &mpsc::Sender<DriverEvent>) {
    if events.send(DriverEvent::HistoryChanged).is_err() {
        tracing::warn!("History change subscriber disconnected");
    }
}

type Group = DriverCommand<Vec<BatchCommand>>;

/// Settings writes form their own batches so a failed write discards only
/// provisional settings work. Consecutive settings writes coalesce.
fn split_batches(pending: Vec<DriverCommand>) -> Vec<Group> {
    let mut groups = Vec::new();
    for command in pending {
        match command {
            DriverCommand::MarkView => groups.push(Group::MarkView),
            DriverCommand::Read(read) => groups.push(Group::Read(read)),
            DriverCommand::History(write) => groups.push(Group::History(write)),
            DriverCommand::Batch(command) => match groups.last_mut() {
                Some(Group::Batch(batch))
                    if batch
                        .first()
                        .is_some_and(|first| first.is_settings() == command.is_settings()) =>
                {
                    batch.push(command);
                }
                _ => groups.push(Group::Batch(vec![command])),
            },
        }
    }
    groups
}

struct BatchOutcome {
    should_stop: bool,
    explicit_shutdown: bool,
    publish_view_snapshot: bool,
}

type Decided = (
    mpsc::SyncSender<Reply<SuccessReply>>,
    Result<Routed, Rejection>,
);

struct SettingsRollback {
    settings: Settings,
    analysis: AnalysisSnapshot,
    tools: ToolAvailability,
    tool_discovery_high_water: u64,
}

fn process_batch(
    state: &mut AppState,
    writer: &mut impl BatchStore,
    config: &mut impl ConfigSink,
    degraded: Option<&str>,
    batch: Vec<BatchCommand>,
    events: &mpsc::Sender<DriverEvent>,
    effect_sink: &mpsc::Sender<SupervisorEffect>,
) -> BatchOutcome {
    let settings_before = batch
        .iter()
        .any(BatchCommand::is_settings)
        .then(|| SettingsRollback {
            settings: state.settings.clone(),
            analysis: state.analysis.clone(),
            tools: state.tools.clone(),
            tool_discovery_high_water: state.tool_discovery_high_water,
        });
    let mut applied_batch: Vec<Decided> = Vec::with_capacity(batch.len());
    let mut publish_view_snapshot = false;
    let mut explicit_shutdown = false;
    for entry in batch {
        let BatchCommand::Write {
            resources,
            command,
            reply,
        } = entry
        else {
            publish_view_snapshot = true;
            continue;
        };
        let command = match command.into_core(state) {
            Ok(command) => command,
            Err(reason) => {
                applied_batch.push((reply, Err(Rejection::new(reason))));
                continue;
            }
        };
        explicit_shutdown |= matches!(command, Command::System(SystemCommand::Shutdown));
        let independent_of_journal = matches!(
            command,
            Command::System(_) | Command::Settings(crfty_core::SettingsCommand::SetPrivacy { .. })
        );
        let applied = match degraded {
            Some(reason) if !independent_of_journal => Err(Rejection::new(reason)),
            _ => apply_with_resources(state, command, &resources).map(Routed::from),
        };
        applied_batch.push((reply, applied));
    }

    let transitions = applied_batch
        .iter_mut()
        .filter_map(|(_, result)| {
            let applied = result.as_mut().ok()?;
            Some(DriverTransition {
                delta: applied.durable.as_ref()?,
                recording: applied.recording.take(),
            })
        })
        .collect::<Vec<_>>();
    if !transitions.is_empty()
        && let Err(error) = writer.append(transitions)
    {
        fail_batch(applied_batch, events, error);
        return BatchOutcome {
            should_stop: true,
            explicit_shutdown: false,
            publish_view_snapshot: false,
        };
    }
    if let Some(before) = settings_before {
        persist_settings(state, config, before, &mut applied_batch);
    }
    let should_stop = emit_batch(applied_batch, state, events, effect_sink);
    BatchOutcome {
        should_stop,
        explicit_shutdown,
        publish_view_snapshot,
    }
}

trait ConfigSink {
    fn write(&mut self, settings: &Settings) -> Result<(), String>;
}

impl ConfigSink for ConfigStore {
    fn write(&mut self, settings: &Settings) -> Result<(), String> {
        ConfigStore::write(self, settings).map_err(|error| error.to_string())
    }
}

fn persist_settings(
    state: &mut AppState,
    config: &mut impl ConfigSink,
    before: SettingsRollback,
    applied_batch: &mut [Decided],
) {
    let final_write =
        applied_batch
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, (_reply, applied))| {
                let settings = applied.as_ref().ok()?.write_settings.clone()?;
                Some((index, settings))
            });
    let Some((final_write_index, final_settings)) = final_write else {
        return;
    };
    let write_result = config.write(&final_settings);
    for (_reply, outcome) in applied_batch.iter_mut() {
        let Ok(applied) = outcome else {
            continue;
        };
        let wrote_settings = applied.write_settings.take().is_some();
        applied.config.clear();
        if !wrote_settings {
            continue;
        }
        if let Err(reason) = &write_result {
            // The settings stay as they were, so effects derived from the
            // rejected values (tool rediscovery) must not run either.
            *outcome = Err(Rejection::new(reason.clone()));
        }
    }
    match write_result {
        Ok(()) => {
            crate::logging::reconfigure(&final_settings);
            if before.settings != final_settings
                && let Some((_reply, Ok(applied))) = applied_batch.get_mut(final_write_index)
            {
                applied.config.push(ConfigDelta::SettingsChanged {
                    settings: final_settings,
                });
            }
        }
        Err(reason) => {
            tracing::error!("settings persistence failed; restoring committed settings: {reason}");
            state.settings = before.settings;
            state.analysis = before.analysis;
            state.tools = before.tools;
            state.tool_discovery_high_water = before.tool_discovery_high_water;
        }
    }
}

/// Only the driver can pair an accepted delta with its terminal evidence.
/// Publication still owns the delta until the transaction commits.
pub(crate) struct DriverTransition<'a> {
    delta: &'a DurableDelta,
    recording: Option<Box<crfty_core::NativeRecording>>,
}

impl<'a> DriverTransition<'a> {
    pub(crate) fn into_parts(self) -> (&'a DurableDelta, Option<Box<crfty_core::NativeRecording>>) {
        (self.delta, self.recording)
    }
}

trait BatchStore {
    fn append(&mut self, transitions: Vec<DriverTransition<'_>>) -> Result<(), StoreError>;
}

impl BatchStore for HistoryStore {
    fn append(&mut self, transitions: Vec<DriverTransition<'_>>) -> Result<(), StoreError> {
        #[cfg(test)]
        if transitions
            .iter()
            .any(|entry| matches!(entry.delta, DurableDelta::ItemFinished { .. }))
            && let Ok(cut) = std::env::var(tests::TERMINAL_COMMIT_CUT)
        {
            self.append_driver(transitions, || {
                if cut == "before" {
                    tests::abort_at("before");
                }
            })?;
            tests::abort_at("after");
        }
        self.append_driver(transitions, || {})
    }
}

/// Publishes each applied command in fold order as config, then ephemeral,
/// then durable deltas, followed by its reply. Ephemerals precede durables so
/// terminal state is never followed by stale progress: a finishing item is
/// observed as final telemetry, telemetry-cleared, then `ItemFinished`. The
/// standing read-model exceptions are `SessionAggregates` and Analysis:
/// both can summarize durable facts from the same command, so they publish
/// after the durables and never lead their source. Discovery-only Analysis
/// commands have no durable deltas, making the same ordering harmless there.
/// The caller reaches publication only after any durable append commits.
fn emit_batch(
    applied_batch: Vec<Decided>,
    state: &AppState,
    events: &mpsc::Sender<DriverEvent>,
    effect_sink: &mpsc::Sender<SupervisorEffect>,
) -> bool {
    let mut effects = Vec::new();
    let mut should_stop = false;
    for (reply, outcome) in applied_batch {
        let applied = match outcome {
            Ok(applied) => applied,
            Err(rejection) => {
                emit_rejection(reply, rejection, events);
                continue;
            }
        };
        for delta in applied.config {
            let _result = events.send(DriverEvent::Config(delta));
        }
        let (post_durable, ephemerals): (Vec<_>, Vec<_>) =
            applied.ephemeral.into_iter().partition(|delta| {
                matches!(
                    delta,
                    EphemeralDelta::Analysis(_) | EphemeralDelta::SessionAggregates(_)
                )
            });
        for delta in ephemerals {
            let _result = events.send(DriverEvent::Ephemeral(delta));
        }
        if let Some(delta) = applied.durable {
            let _result = events.send(DriverEvent::Durable(delta));
        }
        for delta in post_durable {
            let _result = events.send(DriverEvent::Ephemeral(delta));
        }
        effects.extend(applied.supervisor);
        should_stop |= applied.stop_driver;
        let _result = reply.send(Ok(applied.reply));
    }
    for effect in reconcile_effects(effects, state) {
        if effect_sink.send(effect).is_err() {
            let _result = events.send(DriverEvent::Fatal {
                message: "job supervisor effect channel disconnected".to_owned(),
            });
            return true;
        }
    }
    should_stop
}

fn emit_rejection(
    reply: mpsc::SyncSender<Reply<SuccessReply>>,
    rejection: Rejection,
    events: &mpsc::Sender<DriverEvent>,
) {
    let _result = events.send(DriverEvent::Ephemeral(EphemeralDelta::CommandRejected {
        reason: rejection.reason.clone(),
    }));
    let _result = reply.send(Err(CommandError::Rejected {
        reason: rejection.reason,
    }));
}

fn reconcile_effects(effects: Vec<SupervisorEffect>, state: &AppState) -> Vec<SupervisorEffect> {
    use crfty_core::SessionState;

    let mut reconciled = Vec::new();
    for effect in effects {
        match effect {
            SupervisorEffect::StartWorker => {
                // A preceding session may have finished in this batch. Its
                // stop latch must not cross the supervisor's session reset.
                reconciled.retain(|kept| {
                    !matches!(
                        kept,
                        SupervisorEffect::StartWorker
                            | SupervisorEffect::QueueChanged
                            | SupervisorEffect::Drain
                            | SupervisorEffect::ForceStop
                            | SupervisorEffect::CancelRun { .. }
                    )
                });
                // Even an immediate drain or force needs a dispatcher to
                // acknowledge Finished and return the session to idle.
                if state.session != SessionState::Idle {
                    reconciled.push(SupervisorEffect::StartWorker);
                }
            }
            // Each discovery replaces the whole result, so only the last
            // request in a batch needs to run.
            SupervisorEffect::DiscoverTools { .. } => {
                reconciled.retain(|kept| !matches!(kept, SupervisorEffect::DiscoverTools { .. }));
                reconciled.push(effect);
            }
            SupervisorEffect::QueueChanged if state.session != SessionState::Running => {}
            SupervisorEffect::Drain if state.session != SessionState::StopAfterCurrent => {}
            SupervisorEffect::ForceStop if state.session != SessionState::ForceStopping => {}
            SupervisorEffect::CancelRun { run_id }
                if !state.cancelled_runs.contains_key(&run_id) => {}
            SupervisorEffect::QueueChanged
            | SupervisorEffect::Drain
            | SupervisorEffect::ForceStop
            | SupervisorEffect::CancelRun { .. }
            | SupervisorEffect::Stop => {
                if !reconciled.contains(&effect) {
                    reconciled.push(effect);
                }
            }
        }
    }
    reconciled
}

fn fail_batch(applied_batch: Vec<Decided>, events: &mpsc::Sender<DriverEvent>, error: StoreError) {
    let message = format!("durable driver failure: {error}");
    for (reply, outcome) in applied_batch {
        match outcome {
            Ok(_) => {
                let _result = reply.send(Err(CommandError::DurabilityUnknown {
                    reason: message.clone(),
                }));
            }
            Err(rejection) => emit_rejection(reply, rejection, events),
        }
    }
    let _result = events.send(DriverEvent::Fatal { message });
}

fn emit_latest_telemetry(
    state: &mut AppState,
    events: &mpsc::Sender<DriverEvent>,
    telemetry: &Mutex<BTreeMap<RunId, Telemetry>>,
) {
    let updates = std::mem::take(&mut *crate::sync::lock(telemetry));
    for (run_id, update) in updates {
        // Only prepared runs publish progress. A terminal commit clears the
        // sample and makes any later report for the same run ineligible.
        if state
            .durable
            .conversion_runs
            .get(&run_id)
            .is_some_and(|run| run.finished().is_none())
            && state
                .telemetry
                .get(&run_id)
                .is_none_or(|latest| update.sequence > latest.sequence)
        {
            state.telemetry.insert(run_id, update.clone());
            let _result = events.send(DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update)));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, sync::mpsc};

    use crfty_core::{
        AnalysisDelta, AnalysisIntent, AnalysisSnapshot, ClaimId, Command, ConfigDelta,
        DurableDelta, Effect, EphemeralDelta, ItemOutcome, JobPhase, JobProgress, Operation,
        OutputTarget, OverwriteDecision, PrepareCommand, QueueAddRequest, QueueCommand,
        QueueItemId, ResourceFacts, RunId, SessionCommand, SessionFinish, SessionState, Settings,
        SettingsCommand, SuccessReply, SystemCommand, Telemetry, ToolAvailability, ToolRevisions,
        UnixMillis, WorkerCommand, apply_with_resources,
    };

    #[test]
    fn a_wrong_success_from_the_reducer_leaves_commit_uncertain() {
        assert_eq!(super::accepted(SuccessReply::Accepted), Ok(()));
        assert!(matches!(
            super::accepted(SuccessReply::Finished(SessionFinish::Continue)),
            Err(CommandError::DurabilityUnknown { .. })
        ));
    }

    #[test]
    fn lost_history_replies_are_uncertain_only_after_delivery() {
        use super::{CommandSender, ImportFailure, ScrubFailure, SubmitError};

        let (sender, receiver) = mpsc::sync_channel(0);
        let commands = CommandSender {
            libraries: Default::default(),
            workers: Default::default(),
            sender,
            admission: Default::default(),
            telemetry: Default::default(),
        };
        std::thread::scope(|scope| {
            scope.spawn(move || {
                for _ in 0..3 {
                    assert!(
                        receiver
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .is_ok()
                    );
                }
            });
            assert!(matches!(
                commands.import(vec![]),
                Err(ImportFailure::Uncertain)
            ));
            assert_eq!(commands.scrub_history(), Err(ScrubFailure::Uncertain));
            assert_eq!(
                commands.committed_settings(),
                Err(SubmitError::ReplyDisconnected)
            );
        });
        assert!(matches!(
            commands.import(vec![]),
            Err(ImportFailure::Unavailable)
        ));
        assert_eq!(commands.scrub_history(), Err(ScrubFailure::Unavailable));
        assert_eq!(
            commands.committed_settings(),
            Err(SubmitError::Disconnected)
        );
    }

    #[test]
    fn a_command_failure_reads_as_its_reason() {
        let reason = || "the engine is shutting down".to_owned();
        assert_eq!(
            CommandError::Rejected { reason: reason() }.to_string(),
            reason()
        );
        assert_eq!(
            CommandError::DurabilityUnknown { reason: reason() }.to_string(),
            reason()
        );
        assert_eq!(
            CommandError::from(super::SubmitError::Disconnected).to_string(),
            "driver command channel disconnected"
        );
    }

    fn add_command(input: &str) -> Command {
        Command::AddToQueue {
            requests: vec![QueueAddRequest {
                input: PathBuf::from(input),
                path_hash: None,
                identity: None,
                timestamp_reliability: crfty_core::TimestampReliability::Unknown,
                parameters: crfty_core::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
            }],
        }
    }

    use super::{
        AppState, BatchCommand, BatchStore, CommandError, CompactionOutcome, ConfigSink,
        CoreRequest, DriverCommand, DriverEvent, DriverPersistence, Group, SupervisorEffect,
        compaction_wanted, emit_batch, maybe_compact, process_batch, reconcile_effects,
        split_batches,
    };

    fn pending_write(command: Command) -> DriverCommand {
        let (reply, _receiver) = mpsc::sync_channel(1);
        DriverCommand::Batch(BatchCommand::Write {
            resources: Default::default(),
            command: command.into(),
            reply,
        })
    }

    fn group_sizes(groups: &[Group]) -> Vec<usize> {
        groups
            .iter()
            .map(|group| match group {
                Group::MarkView | Group::Read(_) | Group::History(_) => 1,
                Group::Batch(batch) => batch.len(),
            })
            .collect()
    }
    use crate::{
        config::ConfigStore,
        history_store::{HistoryStore, OperationalState, StoreError},
        sentinel::CrashSentinel,
    };

    pub(super) const TERMINAL_COMMIT_CUT: &str = "CRFTY_TEST_TERMINAL_COMMIT_CUT";

    pub(super) fn abort_at(cut: &str) -> ! {
        use std::io::Write as _;

        println!("reached terminal commit boundary: {cut}");
        if let Err(error) = std::io::stdout().flush() {
            tracing::error!(%error, "could not report terminal commit boundary");
            std::process::exit(1);
        }
        std::process::abort()
    }

    #[test]
    fn terminal_commit_is_atomic_across_process_abort() -> Result<(), Box<dyn std::error::Error>> {
        use crfty_core::ObservationId;

        // The child runs this same test through the production driver.
        if std::env::var_os(TERMINAL_COMMIT_CUT).is_some() {
            let directory = PathBuf::from(
                std::env::var_os("CRFTY_TEST_TERMINAL_DIRECTORY").ok_or("missing fixture path")?,
            );
            let driver = super::DriverHandle::start(&directory, directory.join("config.json"))?;
            record_fixture_failure(&driver)?;
            return Err("child returned from the terminal commit".into());
        }

        for cut in ["before", "after"] {
            let committed = cut == "after";
            let directory = tempfile::tempdir()?;
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "driver::tests::terminal_commit_is_atomic_across_process_abort",
                    "--nocapture",
                ])
                .env(TERMINAL_COMMIT_CUT, cut)
                .env("CRFTY_TEST_TERMINAL_DIRECTORY", directory.path())
                .output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{cut}: {stdout} {stderr}");
            assert!(
                stdout.contains(&format!("reached terminal commit boundary: {cut}")),
                "{cut}: {stdout} {stderr}"
            );

            let driver =
                super::DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
            let events = driver.events().ok_or("missing events")?;
            let DriverEvent::Snapshot(snapshot) = events.recv()? else {
                return Err("missing restarted snapshot".into());
            };
            let run = snapshot
                .durable
                .conversion_runs
                .get(&RunId(2))
                .ok_or("missing restarted run")?;
            assert_eq!(run.finished().is_some(), committed);
            assert_eq!(snapshot.durable.runtime_id_high_water, 2);
            assert_eq!(events.recv()?, DriverEvent::AbnormalShutdown);
            driver.shutdown()?;

            let mut store = HistoryStore::open(directory.path())?;
            let observation = store.detail(&ObservationId::Native(RunId(2)))?;
            assert_eq!(observation.is_some(), committed);
            if let Some(entry) = observation {
                assert_eq!(entry.seq, 1);
                assert!(entry.paths.is_some());
            }
        }
        Ok(())
    }

    fn failure_commands() -> [Command; 6] {
        use crfty_core::{FailureFacts, FailureKind};

        [
            add_command("synthetic.mkv"),
            Command::System(SystemCommand::ToolsDiscovered {
                availability: fixture_tools(),
            }),
            Command::Session(SessionCommand::Start),
            Command::ReserveNext(Default::default()),
            Command::Prepare(PrepareCommand::Local {
                slot: crfty_core::ExecutionSlotId::LOCAL,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                observation: None,
            }),
            Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::Internal,
                    "could not read synthetic.mkv",
                )),
                at: UnixMillis(123),
                phase_spans: Vec::new(),
                searches: Vec::new(),
                final_telemetry: None,
            }),
        ]
    }

    #[test]
    fn driver_batch_commits_terminal_evidence_before_queue_removal()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut store = HistoryStore::open(directory.path())?;
        let mut state = AppState::default();
        state.settings.privacy.anonymize_history = false;
        let (events, _events) = mpsc::channel();
        let (effects, _effects) = mpsc::channel();
        let (reply, replies) = mpsc::sync_channel(7);
        let batch = failure_commands()
            .into_iter()
            .chain([Command::Queue(QueueCommand::RemoveMany {
                item_ids: vec![QueueItemId(1)],
            })])
            .map(|command| BatchCommand::Write {
                resources: Default::default(),
                command: command.into(),
                reply: reply.clone(),
            })
            .collect();
        let outcome = process_batch(
            &mut state,
            &mut store,
            &mut AcceptingConfig,
            None,
            batch,
            &events,
            &effects,
        );
        assert!(!outcome.should_stop);
        assert_eq!(replies.try_iter().filter(Result::is_ok).count(), 7);
        assert!(state.durable.queue.is_empty());
        drop(store);
        let mut reopened = HistoryStore::open(directory.path())?;
        let OperationalState::Ready(replayed) = reopened.operations()? else {
            return Err("could not replay committed batch".into());
        };
        assert_eq!(replayed.state, state.durable);
        assert_eq!(replayed.next_sequence, crfty_core::JournalSequence(5));
        let entry = reopened
            .detail(&crfty_core::ObservationId::Native(RunId(2)))?
            .ok_or("missing failure")?;
        assert!(entry.paths.is_some());
        Ok(())
    }

    fn record_fixture_failure(
        driver: &super::DriverHandle,
    ) -> Result<(), Box<dyn std::error::Error>> {
        for command in failure_commands() {
            let reply = driver.commands.submit(command);
            assert!(reply.is_ok(), "{reply:?}");
        }
        Ok(())
    }

    #[test]
    fn native_recording_uses_committed_privacy_after_a_rejected_change_and_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::history_store::{Direction, HistoryReader, Order, OutcomeClass, PageRequest};
        use crfty_core::{FailureKind, Observation, ObservationId, ObservedOutcome};
        use std::{collections::BTreeSet, fs, sync::Arc};

        for anonymized in [false, true] {
            let directory = tempfile::tempdir()?;
            let config = directory.path().join("config.json");
            let saved = directory.path().join("saved-config.json");
            let start = || super::DriverHandle::start(directory.path(), &config);
            let driver = start()?;
            let mut settings = Settings::default();
            settings.privacy.anonymize_history = anonymized;
            assert_eq!(
                driver
                    .commands
                    .submit(Command::Settings(SettingsCommand::Set {
                        settings: settings.clone(),
                    }))?,
                SuccessReply::Accepted
            );
            fs::rename(&config, &saved)?;
            fs::create_dir(&config)?;
            settings.privacy.anonymize_history = !anonymized;
            assert!(matches!(
                driver
                    .commands
                    .submit(Command::Settings(SettingsCommand::Set { settings })),
                Err(CommandError::Rejected { .. })
            ));
            fs::remove_dir(&config)?;
            fs::rename(saved, &config)?;
            assert_eq!(
                driver
                    .commands
                    .committed_settings()?
                    .privacy
                    .anonymize_history,
                anonymized
            );
            record_fixture_failure(&driver)?;

            let reader = HistoryReader::new(directory.path(), Arc::clone(&driver.lock));
            let request = || PageRequest {
                order: Order::Recorded,
                direction: Direction::Ascending,
                outcomes: Some(BTreeSet::from([OutcomeClass::Failed])),
                search: None,
                after: None,
                limit: 10,
            };
            let recorded = reader.browse(request())?;
            let entry = recorded
                .entries
                .first()
                .ok_or("missing live failure record")?;
            assert_eq!(entry.paths.is_none(), anonymized);
            assert!(matches!(
                &entry.observation,
                Observation::Native(native) if native.outcome == ObservedOutcome::Failed {
                    kind: FailureKind::Internal,
                }
            ));
            assert!(!serde_json::to_string(&entry.observation)?.contains("synthetic.mkv"));
            assert_eq!(
                driver.commands.scrub_history()?.observations_scrubbed,
                u64::from(!anonymized)
            );
            assert_eq!(driver.commands.scrub_history()?.observations_scrubbed, 0);
            let scrubbed = reader.browse(request())?;
            assert_eq!(
                scrubbed.revision,
                recorded.revision + u64::from(!anonymized)
            );
            drop(reader);
            driver.shutdown()?;

            let restarted = start()?;
            assert_eq!(
                restarted
                    .commands
                    .committed_settings()?
                    .privacy
                    .anonymize_history,
                anonymized
            );
            restarted.shutdown()?;
            let mut store = HistoryStore::open(directory.path())?;
            let reopened = store
                .detail(&ObservationId::Native(RunId(2)))?
                .ok_or("missing reopened record")?;
            assert_eq!(
                (reopened.seq, reopened.observation),
                (entry.seq, entry.observation.clone())
            );
            assert_eq!(reopened.paths, None);
            let OperationalState::Ready(operations) = store.operations()? else {
                return Err("missing operational state".into());
            };
            assert_eq!(
                operations
                    .state
                    .queue
                    .first()
                    .map(|item| item.input.as_path()),
                Some(std::path::Path::new("synthetic.mkv"))
            );
        }
        Ok(())
    }

    fn fixture_tools() -> ToolAvailability {
        ToolAvailability::Located {
            tools: crfty_core::LocatedTools {
                ab_av1: fixture_tool("ab-av1"),
                ffmpeg: fixture_tool("ffmpeg"),
                ffprobe: fixture_tool("ffprobe"),
            },
            verification: crfty_core::ToolVerification::Verified {
                revisions: ToolRevisions {
                    ab_av1: "fixture".to_owned(),
                    ffmpeg: "fixture".to_owned(),
                    encoder: "fixture".to_owned(),
                },
                hardware_decoders: Default::default(),
            },
        }
    }

    fn fixture_tool(name: &str) -> crfty_core::LocatedTool {
        crfty_core::LocatedTool {
            source: crfty_core::ToolSource::SearchPath,
            path: PathBuf::from(name),
        }
    }

    #[test]
    fn standalone_driver_delivers_effects_to_the_supervisor_channel()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut driver =
            super::DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
        let effects = driver.take_effects().ok_or("missing effects")?;
        driver.shutdown()?;
        assert_eq!(effects.recv()?, SupervisorEffect::Stop);
        assert_eq!(effects.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        Ok(())
    }

    #[test]
    fn pre_release_journal_is_preserved_and_requires_a_fresh_directory()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("journal.jsonl");
        let previous = b"synthetic pending work";
        std::fs::write(&path, previous)?;
        assert!(matches!(
            super::DriverHandle::start(directory.path(), directory.path().join("config.json")),
            Err(crate::coordinator::EngineStartError::Failed(reason)) if reason.contains("fresh data directory")
        ));
        assert_eq!(std::fs::read(path)?, previous);
        assert!(!directory.path().join("history.db").exists());
        Ok(())
    }

    struct FailingStore;
    struct AcceptingConfig;

    impl ConfigSink for AcceptingConfig {
        fn write(&mut self, _settings: &Settings) -> Result<(), String> {
            Ok(())
        }
    }

    impl BatchStore for FailingStore {
        fn append(
            &mut self,
            _transitions: Vec<super::DriverTransition<'_>>,
        ) -> Result<(), StoreError> {
            Err(StoreError::context(
                "injected commit failure",
                "sync failed",
            ))
        }
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn commit_failure_emits_no_durable_delta_and_stops_driver() {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let envelope = BatchCommand::Write {
            resources: Default::default(),
            command: add_command("video.mkv").into(),
            reply: reply_tx,
        };
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, effect_rx) = mpsc::channel();
        let mut state = AppState::default();
        let stopped = process_batch(
            &mut state,
            &mut FailingStore,
            &mut AcceptingConfig,
            None,
            vec![envelope],
            &event_tx,
            &effect_tx,
        )
        .should_stop;
        assert!(stopped);
        assert!(matches!(
            reply_rx.recv().expect("failure reply"),
            Err(CommandError::DurabilityUnknown { .. })
        ));
        assert!(matches!(
            event_rx.recv().expect("fatal event"),
            DriverEvent::Fatal { .. }
        ));
        assert!(event_rx.try_recv().is_err());
        assert!(effect_rx.try_recv().is_err());
    }

    struct NoopStore;

    impl BatchStore for NoopStore {
        fn append(
            &mut self,
            _transitions: Vec<super::DriverTransition<'_>>,
        ) -> Result<(), StoreError> {
            Ok(())
        }
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn standing_analysis_publishes_after_durable_facts_from_the_same_command() {
        let mut state = AppState::default();
        let Ok(mut applied) =
            apply_with_resources(&mut state, add_command("video.mkv"), &ResourceFacts::new())
        else {
            panic!("queue fixture rejected");
        };
        applied
            .ephemeral
            .push(EphemeralDelta::Analysis(AnalysisDelta::Reset {
                snapshot: Box::new(AnalysisSnapshot::default()),
            }));
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, _effect_rx) = mpsc::channel();

        assert!(!emit_batch(
            vec![(reply_tx, Ok(applied.into()))],
            &state,
            &event_tx,
            &effect_tx,
        ));
        assert!(matches!(
            reply_rx.recv().expect("reply"),
            Ok(SuccessReply::QueueAdded(_))
        ));
        let observed: Vec<&'static str> = event_rx
            .try_iter()
            .map(|event| match event {
                DriverEvent::Durable(DurableDelta::QueueAdded { .. }) => "durable",
                DriverEvent::Ephemeral(EphemeralDelta::Analysis(_)) => "analysis",
                _ => "other",
            })
            .collect();
        assert_eq!(observed, ["durable", "analysis"]);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn terminal_orders_progress_before_and_aggregates_after_the_durable_finish() {
        let mut state = AppState::default();
        for command in [
            add_command("video.mkv"),
            Command::System(SystemCommand::ToolsDiscovered {
                availability: ToolAvailability::Located {
                    tools: crfty_core::LocatedTools {
                        ab_av1: (crfty_core::LocatedTool {
                            source: crfty_core::ToolSource::SearchPath,
                            path: PathBuf::from("fixture-ffmpeg"),
                        })
                        .clone(),
                        ffmpeg: crfty_core::LocatedTool {
                            source: crfty_core::ToolSource::SearchPath,
                            path: PathBuf::from("fixture-ffmpeg"),
                        },
                        ffprobe: crfty_core::LocatedTool {
                            source: crfty_core::ToolSource::SearchPath,
                            path: PathBuf::from("fixture-ffprobe"),
                        },
                    },
                    verification: crfty_core::ToolVerification::Verified {
                        revisions: ToolRevisions {
                            ab_av1: "fixture".to_owned(),
                            ffmpeg: "fixture".to_owned(),
                            encoder: "fixture".to_owned(),
                        },
                        hardware_decoders: std::collections::BTreeSet::new(),
                    },
                },
            }),
            Command::Session(SessionCommand::Start),
            Command::ReserveNext(Default::default()),
            Command::Prepare(PrepareCommand::Local {
                slot: crfty_core::ExecutionSlotId::LOCAL,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                observation: None,
            }),
        ] {
            assert!(apply_with_resources(&mut state, command, &ResourceFacts::new()).is_ok());
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let envelope = BatchCommand::Write {
            resources: Default::default(),
            command: (Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Failed(crfty_core::FailureFacts::new(
                    crfty_core::FailureKind::Internal,
                    "fixture",
                )),
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
                final_telemetry: Some(Telemetry {
                    run_id: RunId(2),
                    sequence: 7,
                    phase: JobPhase::Finalizing,
                    progress: JobProgress::OutputPositionMs(100),
                    fps_centi: None,
                    eta_ms: None,
                }),
            }))
            .into(),
            reply: reply_tx,
        };
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, _effect_rx) = mpsc::channel();
        assert!(
            !process_batch(
                &mut state,
                &mut NoopStore,
                &mut AcceptingConfig,
                None,
                vec![envelope],
                &event_tx,
                &effect_tx,
            )
            .should_stop
        );
        assert_eq!(
            reply_rx.recv().expect("terminal reply"),
            Ok(SuccessReply::Accepted)
        );
        let observed: Vec<&'static str> = event_rx
            .try_iter()
            .map(|event| match event {
                DriverEvent::Ephemeral(EphemeralDelta::Telemetry(_)) => "telemetry",
                DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared { .. }) => "cleared",
                DriverEvent::Ephemeral(EphemeralDelta::SessionAggregates(_)) => "aggregates",
                DriverEvent::Durable(DurableDelta::ItemFinished { .. }) => "finished",
                _ => "other",
            })
            .collect();
        assert_eq!(observed, ["telemetry", "cleared", "finished", "aggregates"]);
    }

    struct RecordingConfig {
        writes: Vec<Settings>,
        failure: Option<String>,
    }

    #[test]
    fn settings_reads_and_expanded_adds_follow_persistence_barriers()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::DriverRead;
        use crfty_core::{DefaultOutputMode, VideoExtension};

        for persistence_fails in [false, true] {
            let mut state = AppState::default();
            let before = state.settings.clone();
            let mut changed = before.clone();
            changed.scan_extensions = [VideoExtension::Mkv].into_iter().collect();
            changed.output.default_mode = DefaultOutputMode::Suffix;
            changed.output.suffix = "_committed".to_owned();
            let (captured_tx, captured_rx) = mpsc::sync_channel(1);
            let (settings_tx, settings_rx) = mpsc::sync_channel(1);
            let (snapshot_tx, snapshot_rx) = mpsc::sync_channel(1);
            let (add_tx, add_rx) = mpsc::sync_channel(1);
            let (events, _) = mpsc::channel();
            let (effect_tx, _effect_rx) = mpsc::channel();
            let mut config = RecordingConfig {
                writes: Vec::new(),
                failure: persistence_fails.then(|| "settings sync failed".to_owned()),
            };
            let batch = vec![
                DriverCommand::Read(DriverRead::Settings { reply: captured_tx }),
                DriverCommand::Batch(BatchCommand::Write {
                    resources: Default::default(),
                    command: Command::Settings(SettingsCommand::Set {
                        settings: changed.clone(),
                    })
                    .into(),
                    reply: settings_tx,
                }),
                DriverCommand::Read(DriverRead::Settings { reply: snapshot_tx }),
                DriverCommand::Batch(BatchCommand::Write {
                    resources: Default::default(),
                    command: CoreRequest::QueuePaths {
                        destination: None,
                        files: vec![crate::scan::ScannedFile {
                            path: "source/movie.mkv".into(),
                            path_hash: None,
                            identity: None,
                            timestamp_reliability: crfty_core::TimestampReliability::Unknown,
                            source_root: Some("source".into()),
                        }],
                        operation: Operation::Convert,
                        intent: AnalysisIntent::ReuseIfFresh,
                    },
                    reply: add_tx,
                }),
            ];
            for group in split_batches(batch) {
                match group {
                    Group::Read(read) => read.answer(&state, false),
                    Group::MarkView | Group::History(_) => panic!("expected only reads and writes"),
                    Group::Batch(batch) => assert!(
                        !process_batch(
                            &mut state,
                            &mut NoopStore,
                            &mut config,
                            None,
                            batch,
                            &events,
                            &effect_tx,
                        )
                        .should_stop
                    ),
                }
            }
            assert_eq!(captured_rx.recv()?, before);
            let expected = if persistence_fails { before } else { changed };
            assert_eq!(snapshot_rx.recv()?, expected);
            assert_eq!(
                add_rx.recv()?,
                Ok(SuccessReply::QueueAdded(crfty_core::QueueAddSummary {
                    added: 1,
                    skipped: Vec::new()
                }))
            );
            assert_eq!(
                state
                    .durable
                    .queue
                    .first()
                    .map(|item| &item.parameters.output_target),
                Some(&expected.output.target(Some("source".into()))?)
            );
            assert_eq!(state.durable.queue.first().map(|item| item.id.0), Some(1));
            assert_eq!(
                matches!(settings_rx.recv()?, Err(CommandError::Rejected { .. })),
                persistence_fails
            );
        }
        Ok(())
    }

    fn state_with_reusable_analysis() -> Result<AppState, String> {
        use crfty_core::{
            AnalysisCommand, AnalysisDisplayText, AnalysisGenerationId, AnalysisResult,
            AnalysisRowId, ContentKey, Crf, DestructiveIdentity, DiscoveredEntry, DiscoveredKind,
            DiscoveryOrigin, FileRecord, FileSystemId, FileTimeNs, HardwareDecoder, LocatedTool,
            LocatedTools, MediaContainer, MediaObservation, PathBinding, PathHash, QualityScore,
            SearchMeasurement, ToolSource, ToolVerification, VideoCodec, VideoMeta,
            compose_execution,
        };

        let mut state = AppState {
            tools: ToolAvailability::Located {
                tools: LocatedTools {
                    ab_av1: (LocatedTool {
                        source: ToolSource::SearchPath,
                        path: PathBuf::from("fixture-ffmpeg"),
                    })
                    .clone(),
                    ffmpeg: LocatedTool {
                        source: ToolSource::SearchPath,
                        path: PathBuf::from("fixture-ffmpeg"),
                    },
                    ffprobe: LocatedTool {
                        source: ToolSource::SearchPath,
                        path: PathBuf::from("fixture-ffprobe"),
                    },
                },
                verification: ToolVerification::Verified {
                    revisions: ToolRevisions {
                        ab_av1: "fixture".into(),
                        ffmpeg: "fixture".into(),
                        encoder: "fixture".into(),
                    },
                    hardware_decoders: [HardwareDecoder::H264Cuvid].into_iter().collect(),
                },
            },
            ..AppState::default()
        };
        let metadata = VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 1_000,
            audio: Vec::new(),
            subtitle_count: 0,
        };
        let execution = compose_execution(
            &state.execution,
            state
                .tools
                .verified_facts()
                .map_err(|reason| reason.summary().to_owned())?,
            &state.settings,
            OverwriteDecision::FollowSettings,
            Some(&metadata.codec),
        );
        let key = ContentKey("fixture".into());
        let mut record = FileRecord::new(metadata.clone(), crfty_core::UnixMillis(10));
        let result = AnalysisResult {
            fallback: execution.fallback,
            successful_target: execution.fallback.requested(),

            failed_attempts: Vec::new(),
            measurement: SearchMeasurement {
                crf: Crf(30_000),
                score: QualityScore(9_500),
                predicted_size: 500,
                predicted_percent_basis_points: 5_000,
                predicted_duration_ms: 30_000,
                background_cores: None,
                from_cache: false,
            },
            profile: execution.profile,
        };
        record.analyses = std::collections::BTreeMap::from([(
            result.profile.clone(),
            std::collections::BTreeMap::from([(result.successful_target, result)]),
        )]);
        state.durable.records.insert(key.clone(), record);
        let display = |text: &str| AnalysisDisplayText {
            text: text.into(),
            lossy: false,
        };
        let generation = AnalysisGenerationId(1);
        let root_id = AnalysisRowId(1);
        let file_id = AnalysisRowId(2);
        apply_with_resources(
            &mut state,
            Command::BeginAnalysis {
                roots: vec![display("fixture")],
            },
            &ResourceFacts::new(),
        )
        .map_err(|rejection| rejection.reason)?;
        for command in [
            AnalysisCommand::DiscoverEntries {
                generation,
                entries: vec![DiscoveredEntry {
                    id: root_id,
                    origin: DiscoveryOrigin::Root,
                    display_name: display("fixture"),
                    display_path: display("fixture"),
                }],
            },
            AnalysisCommand::DiscoverEntries {
                generation,
                entries: vec![DiscoveredEntry {
                    id: file_id,
                    origin: DiscoveryOrigin::Child {
                        parent: root_id,
                        kind: DiscoveredKind::File,
                    },
                    display_name: display("video.mkv"),
                    display_path: display("fixture/video.mkv"),
                }],
            },
            AnalysisCommand::FinishDiscovery { generation },
            AnalysisCommand::BeginBasicScan { generation },
            AnalysisCommand::ObserveFile {
                generation,
                row_id: file_id,
                observation: Box::new(MediaObservation {
                    observed_at: crfty_core::UnixMillis(10),
                    changed_ns: None,
                    path_hash: PathHash("fixture-path".into()),
                    binding: PathBinding {
                        content_key: key,
                        identity: DestructiveIdentity {
                            file_id: FileSystemId::Unix {
                                device: 1,
                                inode: 1,
                            },
                            size: 1_000,
                            modified_ns: Some(FileTimeNs(1)),
                        },
                    },
                    metadata,
                }),
            },
        ] {
            apply_with_resources(
                &mut state,
                Command::Analysis(command),
                &ResourceFacts::new(),
            )
            .map_err(|rejection| rejection.reason)?;
        }
        Ok(state)
    }

    #[test]
    fn failed_settings_batch_restores_analysis_and_discards_provisional_work()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let mut state = state_with_reusable_analysis()?;
        let before = state.clone();
        let mut changed = state.settings.clone();
        changed.hardware_decode = false;
        changed.tools.ffmpeg = Some(directory.path().join("fixture-ffmpeg"));
        let mut provisional = state.clone();
        let applied = apply_with_resources(
            &mut provisional,
            Command::Settings(SettingsCommand::Set {
                settings: changed.clone(),
            }),
            &ResourceFacts::new(),
        )
        .map_err(|rejection| rejection.reason)?;
        assert_ne!(provisional.analysis, before.analysis);
        assert!(
            applied
                .ephemeral
                .iter()
                .any(|delta| matches!(delta, EphemeralDelta::Analysis(_)))
        );
        assert!(
            applied
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::DiscoverTools { .. }))
        );

        let mut final_settings = changed.clone();
        final_settings.output.overwrite_existing = true;
        let (first_tx, first_rx) = mpsc::sync_channel(1);
        let (last_tx, last_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, effect_rx) = mpsc::channel();
        let mut config = RecordingConfig {
            writes: Vec::new(),
            failure: Some("config sync failed".into()),
        };
        let outcome = process_batch(
            &mut state,
            &mut NoopStore,
            &mut config,
            None,
            vec![
                BatchCommand::Write {
                    resources: Default::default(),
                    command: Command::Settings(SettingsCommand::Set { settings: changed }).into(),
                    reply: first_tx,
                },
                BatchCommand::Write {
                    resources: Default::default(),
                    command: Command::Settings(SettingsCommand::Set {
                        settings: final_settings.clone(),
                    })
                    .into(),
                    reply: last_tx,
                },
            ],
            &event_tx,
            &effect_tx,
        );
        assert!(!outcome.should_stop);
        assert_eq!(state, before);
        assert_eq!(config.writes, [final_settings]);
        let reason = "config sync failed".to_owned();
        for reply in [first_rx, last_rx] {
            assert_eq!(
                reply.recv()?,
                Err(CommandError::Rejected {
                    reason: reason.clone()
                })
            );
        }
        assert_eq!(
            event_rx.try_iter().collect::<Vec<_>>(),
            vec![
                DriverEvent::Ephemeral(EphemeralDelta::CommandRejected {
                    reason: reason.clone()
                }),
                DriverEvent::Ephemeral(EphemeralDelta::CommandRejected { reason }),
            ]
        );
        assert!(effect_rx.try_recv().is_err());
        Ok(())
    }

    fn check_mixed_batch(
        journal: &mut impl BatchStore,
        persistence_fails: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (first_tx, first_rx) = mpsc::sync_channel(1);
        let (rejected_tx, rejected_rx) = mpsc::sync_channel(1);
        let (last_tx, last_rx) = mpsc::sync_channel(1);
        let (finish_tx, finish_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, effect_rx) = mpsc::channel();
        let mut state = AppState {
            session: SessionState::Running,
            tools: fixture_tools(),
            ..AppState::default()
        };
        let outcome = process_batch(
            &mut state,
            journal,
            &mut AcceptingConfig,
            None,
            vec![
                BatchCommand::Write {
                    resources: Default::default(),
                    command: add_command("first.mkv").into(),
                    reply: first_tx,
                },
                BatchCommand::Write {
                    resources: Default::default(),
                    command: Command::Queue(QueueCommand::RemoveMany {
                        item_ids: vec![QueueItemId(9)],
                    })
                    .into(),
                    reply: rejected_tx,
                },
                BatchCommand::Write {
                    resources: Default::default(),
                    command: add_command("second.mkv").into(),
                    reply: last_tx,
                },
                BatchCommand::Write {
                    resources: Default::default(),
                    command: Command::FinishSession.into(),
                    reply: finish_tx,
                },
            ],
            &event_tx,
            &effect_tx,
        );
        assert_eq!(outcome.should_stop, persistence_fails);
        for reply in [first_rx, last_rx] {
            let reply = reply.recv()?;
            if persistence_fails {
                assert!(matches!(reply, Err(CommandError::DurabilityUnknown { .. })));
            } else {
                assert!(matches!(reply, Ok(SuccessReply::QueueAdded(_))));
            }
        }
        let reason = "queue item does not exist".to_owned();
        assert_eq!(
            rejected_rx.recv()?,
            Err(CommandError::Rejected {
                reason: reason.clone()
            })
        );
        let events: Vec<_> = event_rx.try_iter().collect();
        assert_eq!(events.iter().filter(|event| matches!(event,
            DriverEvent::Ephemeral(EphemeralDelta::CommandRejected { reason: actual }) if *actual == reason)).count(), 1);
        let order: Vec<_> = events
            .iter()
            .map(|event| match event {
                DriverEvent::Durable(DurableDelta::QueueAdded { .. }) => "durable",
                DriverEvent::Ephemeral(EphemeralDelta::CommandRejected { .. }) => "rejected",
                DriverEvent::Fatal { .. } => "fatal",
                _ => "unexpected",
            })
            .collect();
        if persistence_fails {
            assert_eq!(order, ["rejected", "fatal"]);
            assert!(matches!(
                finish_rx.recv()?,
                Err(CommandError::DurabilityUnknown { .. })
            ));
        } else {
            assert_eq!(order, ["durable", "rejected", "durable"]);
            assert_eq!(
                finish_rx.recv()?,
                Ok(SuccessReply::Finished(SessionFinish::Continue))
            );
            assert_eq!(effect_rx.try_recv()?, SupervisorEffect::QueueChanged);
        }
        assert!(effect_rx.try_recv().is_err());
        Ok(())
    }

    #[test]
    fn mixed_batch_preserves_rejection_order_beside_committed_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        check_mixed_batch(&mut NoopStore, false)
    }

    #[test]
    fn commit_failure_preserves_an_already_decided_rejection()
    -> Result<(), Box<dyn std::error::Error>> {
        check_mixed_batch(&mut FailingStore, true)
    }

    impl ConfigSink for RecordingConfig {
        fn write(&mut self, settings: &Settings) -> Result<(), String> {
            self.writes.push(settings.clone());
            self.failure.clone().map_or(Ok(()), Err)
        }
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn settings_are_written_once_before_the_coalesced_config_event() {
        let first = Settings {
            hardware_decode: false,
            ..Settings::default()
        };
        let mut second = first.clone();
        second.output.overwrite_existing = true;
        let (first_reply_tx, first_reply_rx) = mpsc::sync_channel(1);
        let (second_reply_tx, second_reply_rx) = mpsc::sync_channel(1);
        let batch = vec![
            BatchCommand::Write {
                resources: Default::default(),
                command: (Command::Settings(SettingsCommand::Set { settings: first })).into(),
                reply: first_reply_tx,
            },
            BatchCommand::Write {
                resources: Default::default(),
                command: (Command::Settings(SettingsCommand::Set {
                    settings: second.clone(),
                }))
                .into(),
                reply: second_reply_tx,
            },
        ];
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, _effect_rx) = mpsc::channel();
        let mut state = AppState::default();
        let mut config = RecordingConfig {
            writes: Vec::new(),
            failure: None,
        };
        assert!(
            !process_batch(
                &mut state,
                &mut NoopStore,
                &mut config,
                None,
                batch,
                &event_tx,
                &effect_tx,
            )
            .should_stop
        );
        assert_eq!(config.writes, vec![second.clone()]);
        assert_eq!(state.settings, second.clone());
        assert_eq!(
            first_reply_rx.recv().expect("first reply"),
            Ok(SuccessReply::Accepted)
        );
        assert_eq!(
            second_reply_rx.recv().expect("second reply"),
            Ok(SuccessReply::Accepted)
        );
        assert_eq!(
            event_rx.recv().expect("config event"),
            DriverEvent::Config(ConfigDelta::SettingsChanged { settings: second })
        );
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn settings_write_failure_rolls_back_state_and_emits_no_config_delta() {
        let changed = Settings {
            hardware_decode: false,
            ..Settings::default()
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let envelope = BatchCommand::Write {
            resources: Default::default(),
            command: (Command::Settings(SettingsCommand::Set { settings: changed })).into(),
            reply: reply_tx,
        };
        let (event_tx, event_rx) = mpsc::channel();
        let (effect_tx, _effect_rx) = mpsc::channel();
        let mut state = AppState::default();
        let mut config = RecordingConfig {
            writes: Vec::new(),
            failure: Some("config sync failed".to_owned()),
        };
        assert!(
            !process_batch(
                &mut state,
                &mut NoopStore,
                &mut config,
                None,
                vec![envelope],
                &event_tx,
                &effect_tx,
            )
            .should_stop
        );
        assert_eq!(state.settings, Settings::default());
        assert!(matches!(
            reply_rx.recv().expect("rejected reply"),
            Err(CommandError::Rejected { .. })
        ));
        assert!(matches!(
            event_rx.recv().expect("rejection event"),
            DriverEvent::Ephemeral(crfty_core::EphemeralDelta::CommandRejected { .. })
        ));
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn settings_writes_and_driver_stops_stay_with_the_driver() {
        let first = Settings::default();
        let last = Settings {
            hardware_decode: false,
            ..Settings::default()
        };
        let configured = last.tools.clone();
        let routed = super::Routed::from(crfty_core::Applied {
            effects: vec![
                Effect::WriteSettings { settings: first },
                Effect::DiscoverTools {
                    request: 1,
                    configured: configured.clone(),
                },
                Effect::WriteSettings {
                    settings: last.clone(),
                },
                Effect::StopWorkers,
                Effect::StopDriver,
            ],
            ..crfty_core::Applied::accepted()
        });
        assert_eq!(routed.write_settings, Some(last));
        assert!(routed.stop_driver);
        assert_eq!(
            routed.supervisor,
            [
                SupervisorEffect::DiscoverTools {
                    request: 1,
                    configured,
                },
                SupervisorEffect::Stop,
                SupervisorEffect::Stop,
            ]
        );
        assert!(!super::Routed::from(crfty_core::Applied::accepted()).stop_driver);
    }

    #[test]
    fn effect_reconciliation_suppresses_obsolete_start() {
        assert!(
            reconcile_effects(vec![SupervisorEffect::StartWorker], &AppState::default()).is_empty()
        );
    }

    #[test]
    fn immediate_stop_still_runs_a_dispatcher_to_acknowledge_completion() {
        for (session, stop) in [
            (SessionState::StopAfterCurrent, SupervisorEffect::Drain),
            (SessionState::ForceStopping, SupervisorEffect::ForceStop),
        ] {
            let state = AppState {
                session,
                ..AppState::default()
            };
            let effects = vec![
                stop.clone(),
                SupervisorEffect::StartWorker,
                SupervisorEffect::QueueChanged,
                stop.clone(),
            ];
            assert_eq!(
                reconcile_effects(effects, &state),
                [SupervisorEffect::StartWorker, stop]
            );
        }
    }

    #[test]
    fn only_live_cancellations_and_one_queue_wakeup_survive_the_batch() {
        let state = AppState {
            session: SessionState::Running,
            cancelled_runs: [(RunId(2), crfty_core::CancellationOrigin::Controller)].into(),
            ..AppState::default()
        };
        let cancel = SupervisorEffect::CancelRun { run_id: RunId(2) };
        let effects = vec![
            SupervisorEffect::QueueChanged,
            cancel.clone(),
            SupervisorEffect::CancelRun { run_id: RunId(4) },
            SupervisorEffect::QueueChanged,
        ];
        assert_eq!(
            reconcile_effects(effects, &state),
            [SupervisorEffect::QueueChanged, cancel]
        );
    }

    fn add_item(state: &mut AppState, id: u64) -> Vec<DurableDelta> {
        let Ok(applied) = apply_with_resources(
            state,
            add_command(&format!("video-{id}.mkv")),
            &ResourceFacts::new(),
        ) else {
            panic!("queue fixture rejected");
        };
        assert_eq!(
            applied.reply,
            SuccessReply::QueueAdded(crfty_core::QueueAddSummary {
                added: 1,
                skipped: Vec::new()
            })
        );
        applied.durable.into_iter().collect()
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn idle_compaction_checks_health_activity_and_size() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut store = HistoryStore::open(directory.path()).expect("operational store");
        let mut state = AppState::default();
        let durable = add_item(&mut state, 1);
        store
            .append_operations(&durable, true)
            .expect("initial append");
        let mut persistence = DriverPersistence {
            store,
            config: ConfigStore::new(directory.path().join("config.json")),
            sentinel: CrashSentinel::arm(directory.path()),
        };

        assert_eq!(
            maybe_compact(&state, &mut persistence, true, &mut None),
            CompactionOutcome::Skipped
        );
        state.session = SessionState::Running;
        assert_eq!(
            maybe_compact(&state, &mut persistence, false, &mut None),
            CompactionOutcome::Skipped
        );
        state.session = SessionState::Idle;
        assert_eq!(
            maybe_compact(&state, &mut persistence, false, &mut None),
            CompactionOutcome::Skipped
        );
        persistence
            .store
            .compact_operations(state.session.clone(), UnixMillis(1))
            .expect("compact");
        let OperationalState::Ready(replayed) = persistence.store.operations().expect("replay")
        else {
            panic!("operations unavailable after compaction");
        };
        assert_eq!(replayed.state, state.durable);
        assert_eq!(replayed.next_sequence.0, 1);
        assert_eq!(replayed.delta_bytes, 0);
        assert!(replayed.valid_prefix_len > 0);

        let durable = add_item(&mut state, 2);
        persistence
            .store
            .append_operations(&durable, true)
            .expect("append after compaction");
        let OperationalState::Ready(replayed) = persistence.store.operations().expect("replay")
        else {
            panic!("operations unavailable after append");
        };
        assert_eq!(replayed.state, state.durable);
        assert_eq!(replayed.next_sequence.0, 2);
        assert!(replayed.delta_bytes > 0);
        assert!(replayed.delta_bytes < replayed.valid_prefix_len);
    }

    #[test]
    fn idle_compaction_measures_live_state_once_per_log_size() {
        let floor = crfty_core::COMPACTION_IDLE_MIN_JOURNAL_BYTES;
        let mut not_due_at = None;
        let mut measurements = 0_u32;
        let mut wanted = |journal_bytes, not_due_at: &mut Option<u64>, live_bytes| {
            compaction_wanted(journal_bytes, not_due_at, || {
                measurements += 1;
                Ok::<_, std::convert::Infallible>(live_bytes)
            })
        };

        assert_eq!(wanted(floor - 1, &mut not_due_at, 0), Ok(false));
        assert_eq!(wanted(floor, &mut not_due_at, floor), Ok(false));
        assert_eq!(not_due_at, Some(floor));
        assert_eq!(wanted(floor, &mut not_due_at, 0), Ok(false));
        assert_eq!(wanted(floor + 1, &mut not_due_at, floor), Ok(false));
        assert_eq!(wanted(floor + 2, &mut not_due_at, 0), Ok(true));
        assert_eq!(not_due_at, None);
        assert_eq!(measurements, 3);
    }

    #[test]
    fn settings_form_ordered_batch_barriers_but_consecutive_writes_coalesce() {
        let settings = Settings::default();
        let groups = split_batches(vec![
            pending_write(add_command("one.mkv")),
            pending_write(Command::Settings(SettingsCommand::Set {
                settings: settings.clone(),
            })),
            pending_write(Command::Settings(SettingsCommand::Set { settings })),
            pending_write(Command::Session(crfty_core::SessionCommand::Start)),
        ]);
        assert_eq!(group_sizes(&groups), [1, 2, 1]);
    }

    #[test]
    fn reads_and_history_writes_separate_operational_batches() {
        use super::{DriverRead, resources::Inspection};

        let (resources, _paths) = mpsc::sync_channel(1);
        let (recovery, _state) = mpsc::sync_channel(1);
        let (result, _report) = mpsc::sync_channel(1);
        let groups = split_batches(vec![
            pending_write(add_command("first.mkv")),
            DriverCommand::Read(DriverRead::Resources {
                inspection: Inspection::Add,
                reply: resources,
            }),
            pending_write(add_command("second.mkv")),
            DriverCommand::History(super::HistoryWrite::Scrub { result }),
            pending_write(add_command("third.mkv")),
            DriverCommand::Read(DriverRead::Recovery { reply: recovery }),
        ]);
        assert_eq!(group_sizes(&groups), [1, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn analysis_paths_are_captured_when_the_driver_handles_the_action()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::analysis::AnalysisGenerationRegistry;
        use crfty_core::{
            AnalysisCommand, AnalysisDisplayText, AnalysisGenerationId, AnalysisQueueRequest,
            AnalysisQueueSummary, AnalysisSelection, DiscoveredEntry, DiscoveredKind,
            DiscoveryOrigin,
        };
        use std::sync::{Arc, Mutex};

        let generation = AnalysisGenerationId(1);
        let registry = Arc::new(Mutex::new(AnalysisGenerationRegistry::new(generation)));
        let command = CoreRequest::AnalysisQueue {
            request: AnalysisQueueRequest {
                generation,
                selection: AnalysisSelection::AllFiles,
                operation: Operation::Analyze,
            },
            registry: Arc::clone(&registry),
        };
        let mut state = AppState::default();
        let root_display = AnalysisDisplayText {
            text: "native".to_owned(),
            lossy: false,
        };
        apply_with_resources(
            &mut state,
            Command::BeginAnalysis {
                roots: vec![root_display.clone()],
            },
            &ResourceFacts::new(),
        )
        .map_err(|rejection| rejection.reason)?;
        let mut registry = crate::sync::lock(&registry);
        let root_id = registry
            .insert("native".into(), "native".into(), DiscoveredKind::Folder)
            .map_err(|()| "row ID exhausted")?;
        let id = registry
            .insert(
                "native/new.mkv".into(),
                "native".into(),
                DiscoveredKind::File,
            )
            .map_err(|()| "row ID exhausted")?;
        registry
            .insert(
                "native/unpublished.mkv".into(),
                "native".into(),
                DiscoveredKind::File,
            )
            .map_err(|()| "row ID exhausted")?;
        drop(registry);
        apply_with_resources(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation,
                entries: vec![DiscoveredEntry {
                    id: root_id,
                    origin: DiscoveryOrigin::Root,
                    display_name: root_display.clone(),
                    display_path: root_display,
                }],
            }),
            &ResourceFacts::new(),
        )
        .map_err(|rejection| rejection.reason)?;
        let display = AnalysisDisplayText {
            text: "display only".to_owned(),
            lossy: false,
        };
        apply_with_resources(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation,
                entries: vec![DiscoveredEntry {
                    id,
                    origin: DiscoveryOrigin::Child {
                        parent: root_id,
                        kind: DiscoveredKind::File,
                    },
                    display_name: display.clone(),
                    display_path: display,
                }],
            }),
            &ResourceFacts::new(),
        )
        .map_err(|rejection| rejection.reason)?;
        let command = command.into_core(&state)?;
        let applied = apply_with_resources(&mut state, command, &ResourceFacts::new())
            .map_err(|rejection| rejection.reason)?;
        assert_eq!(
            applied.reply,
            SuccessReply::AnalysisQueued(AnalysisQueueSummary {
                added: 1,
                excluded: Vec::new()
            })
        );
        assert_eq!(
            state.durable.queue.first().map(|item| &item.input),
            Some(&PathBuf::from("native/new.mkv"))
        );
        Ok(())
    }
}

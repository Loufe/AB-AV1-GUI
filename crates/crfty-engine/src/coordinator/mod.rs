//! Engine runtime lifecycle: starting the driver, wiring tool discovery
//! around it, and the command surface callers hold.
//!
//! The work itself lives in the submodules: startup recovery, supervision,
//! the session and job pipeline, and output settlement.

mod attempt;
mod dispatch;
mod job;
mod output_flow;
mod output_path;
mod recovery;
mod session;
mod source;
mod supervision;
pub(crate) mod telemetry;

#[cfg(test)]
mod active_run_tests;

use std::{
    collections::BTreeSet,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use crfty_core::{
    AnalysisGenerationId, AnalysisSelection, AppSnapshot, Command, ExecutionSettings,
    HardwareDecoder, LocatedTools, ProjectionCommand, QueueCommand, Reply, SessionCommand,
    SettingsCommand, SystemCommand, ToolAvailability, ToolRevisions, ToolVerification,
    ToolsCommand,
};

use crate::{
    ab_av1::AbAv1Runtime,
    driver::{CommandSender, DriverEvent, DriverHandle, DriverStartError},
    history_store::{BrowsePage, HistoryReader, PageRequest, ScrubReport},
    tools::discovery::{self, DiscoveryEnvironment},
};

use self::recovery::recover_startup;
use self::supervision::supervise;

/// Bound on queued events for a stalled consumer. A bulk queue addition
/// publishes one event for the whole command.
pub const PUBLIC_EVENT_CHANNEL_CAPACITY: usize = 1024;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub config_path: PathBuf,
    pub tools: ToolsConfig,
    /// Base execution settings, handed to the reducer at start
    /// (`SystemCommand::ConfigureExecution`). The profile carries no tool
    /// facts — the reducer composes the verified revisions and decoders in
    /// at each claim — so only [`ExecutionSettings::validate_base`] applies.
    pub execution: ExecutionSettings,
}

#[derive(Debug, Clone)]
pub enum ToolsConfig {
    /// Locate tools from the environment and the persisted Settings paths at
    /// startup and on every rediscovery; verify them by probing at each
    /// session start (ADR-023).
    Discover(DiscoveryEnvironment),
    /// Injected, already-verified tools. Tests and the contract fixture pin
    /// binaries, revisions, and decoder availability without touching the
    /// process environment, and no probe runs.
    Fixed(FixedTools),
}

#[derive(Debug, Clone)]
pub struct FixedTools {
    pub tools: LocatedTools,
    pub revisions: ToolRevisions,
    pub hardware_decoders: BTreeSet<HardwareDecoder>,
}

#[derive(Debug)]
pub enum EngineStartError {
    /// Another process holds the data-directory lock: a second instance. The
    /// shell surfaces this distinctly instead of a generic degraded state.
    AlreadyRunning {
        lock_path: PathBuf,
    },
    Failed(String),
}

impl fmt::Display for EngineStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning { lock_path } => write!(
                formatter,
                "another instance holds the data lock at {}",
                lock_path.display()
            ),
            Self::Failed(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for EngineStartError {}

#[derive(Clone, Copy)]
pub enum SleepPolicy {
    Allow,
    Inhibit,
}

pub struct EngineRuntime {
    pub commands: UserCommandSender,
    pub events: mpsc::Receiver<DriverEvent>,
    owner: EngineOwner,
    reconnect: Arc<Mutex<Option<mpsc::SyncSender<DriverEvent>>>>,
}

#[derive(Default)]
struct RuntimeWorkers {
    driver: Option<DriverHandle>,
    supervisor: Option<thread::JoinHandle<Result<(), String>>>,
    event_forwarder: Option<thread::JoinHandle<()>>,
    analysis: Option<Arc<crate::analysis::AnalysisRuntime>>,
    runtimes: Vec<Arc<AbAv1Runtime>>,
    recovery: crate::job::CancellationSource,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LocalSlots {
    #[default]
    One,
    Two,
}

#[derive(Default)]
pub struct EngineOptions {
    pub local_slots: LocalSlots,
    pub libraries: crate::libraries::Libraries,
    pub recovery: crate::job::CancellationSource,
}

impl EngineRuntime {
    pub fn start(config: EngineConfig) -> Result<Self, EngineStartError> {
        Self::start_with_options(config, None, SleepPolicy::Allow, Default::default(), || {})
    }

    /// Wake a consumer after live event delivery or disconnection.
    /// The callback runs on the event forwarder and must return promptly.
    pub fn start_with_options(
        config: EngineConfig,
        log_directory: Option<&Path>,
        sleep: SleepPolicy,
        options: EngineOptions,
        wake: impl Fn() + Send + 'static,
    ) -> Result<Self, EngineStartError> {
        RuntimeWorkers::start(|workers| {
            Self::start_inner(config, log_directory, sleep, options, wake, workers)
        })
    }

    fn start_inner(
        config: EngineConfig,
        log_directory: Option<&Path>,
        sleep: SleepPolicy,
        options: EngineOptions,
        wake: impl Fn() + Send + 'static,
        workers: &mut RuntimeWorkers,
    ) -> Result<Self, EngineStartError> {
        config.execution.validate_base().map_err(|reason| {
            EngineStartError::Failed(format!("invalid engine execution settings: {reason}"))
        })?;
        let EngineOptions {
            local_slots,
            libraries,
            recovery,
        } = options;
        workers.recovery = recovery;
        let count = match local_slots {
            LocalSlots::One => 1,
            LocalSlots::Two => 2,
        };
        for _ in 0..count {
            let runtime = AbAv1Runtime::start().map_err(|error| {
                EngineStartError::Failed(format!("failed to start encoder: {error}"))
            })?;
            workers.runtimes.push(Arc::new(runtime));
        }
        // Unbounded by design: effects form a cycle — the driver emits them,
        // the supervisor turns them into commands submitted back into the
        // driver's bounded command channel — so a bound here could deadlock
        // the driver against its own supervisor. Depth is governed by the
        // reducer, which serializes work through the session state and
        // dedups effects per batch, never by event rate.
        let (effect_tx, effect_rx) = mpsc::channel();
        let driver = DriverHandle::start_with_effects(
            &config.data_dir,
            &config.config_path,
            effect_tx,
            log_directory,
        )
        .map_err(map_driver_start)?;
        let driver = workers.driver.insert(driver);
        libraries
            .bind(&config.data_dir)
            .map_err(|error| EngineStartError::Failed(error.to_string()))?;
        driver.commands.libraries = libraries;
        let driver_events = driver.take_events().ok_or_else(|| {
            EngineStartError::Failed("driver event receiver is missing".to_owned())
        })?;
        let initial = match driver_events.recv() {
            Ok(DriverEvent::Snapshot(snapshot)) => snapshot,
            Ok(_) => {
                return Err(EngineStartError::Failed(
                    "driver did not emit its snapshot first".to_owned(),
                ));
            }
            Err(error) => {
                return Err(EngineStartError::Failed(format!(
                    "driver disconnected before startup recovery: {error}"
                )));
            }
        };
        let configured = driver
            .commands
            .submit(Command::System(SystemCommand::ConfigureExecution {
                base: config.execution.clone(),
            }))
            .map_err(|error| {
                EngineStartError::Failed(format!("failed to configure execution: {error}"))
            })?;
        if !matches!(configured, Reply::Accepted) {
            return Err(EngineStartError::Failed(format!(
                "execution configuration was not accepted: {configured:?}"
            )));
        }
        let (availability, recovery_probe) = match &config.tools {
            ToolsConfig::Discover(environment) => {
                discovery::discover_with_probe(environment, &initial.settings.tools)
            }
            ToolsConfig::Fixed(fixed) => (
                ToolAvailability::Located {
                    tools: fixed.tools.clone(),
                    verification: ToolVerification::Verified {
                        revisions: fixed.revisions.clone(),
                        hardware_decoders: fixed.hardware_decoders.clone(),
                    },
                },
                Some(fixed.tools.ffprobe.path.clone()),
            ),
        };
        let located = located_tools(&availability);
        // Availability is reported before recovery so the reducer's fail-closed
        // default is replaced by the real discovery result ahead of any
        // recovery events, and the ToolsChanged ephemeral is already queued
        // when the startup drain below forwards non-durable events.
        let discovered = driver
            .commands
            .submit(Command::System(SystemCommand::ToolsDiscovered {
                availability,
            }))
            .map_err(|error| {
                EngineStartError::Failed(format!("failed to report tool availability: {error}"))
            })?;
        if !matches!(discovered, Reply::Accepted) {
            return Err(EngineStartError::Failed(format!(
                "tool availability report was not accepted: {discovered:?}"
            )));
        }
        // The driver reports corruption before accepting startup commands.
        let startup_events: Vec<_> = driver_events.try_iter().collect();
        let degraded = startup_events
            .iter()
            .any(|event| matches!(event, DriverEvent::Degraded(_)));
        let recovered = if degraded {
            initial.durable
        } else {
            recover_startup(
                &driver.commands,
                recovery_probe.clone(),
                &workers.recovery.token(),
                initial.durable,
            )
        };
        let (public_event_tx, public_event_rx) = mpsc::sync_channel(PUBLIC_EVENT_CHANNEL_CAPACITY);
        public_event_tx
            .try_send(DriverEvent::Snapshot(AppSnapshot {
                durable: recovered,
                settings: initial.settings,
            }))
            .map_err(|error| {
                EngineStartError::Failed(format!("failed to emit startup snapshot: {error}"))
            })?;
        for pending in startup_events.into_iter().chain(driver_events.try_iter()) {
            if !matches!(pending, DriverEvent::Durable(_)) {
                public_event_tx.try_send(pending).map_err(|error| {
                    EngineStartError::Failed(format!("failed to emit startup event: {error}"))
                })?;
            }
        }
        let reconnect = Arc::new(Mutex::new(None));
        let pending_subscriber = Arc::clone(&reconnect);
        let event_forwarder = thread::Builder::new()
            .name("crfty-event-forwarder".to_owned())
            .spawn(move || {
                forward_events(driver_events, public_event_tx, &pending_subscriber, wake)
            })
            .map_err(|error| {
                EngineStartError::Failed(format!("failed to start event bridge: {error}"))
            })?;
        workers.event_forwarder = Some(event_forwarder);
        // Replaced whole by the supervisor on every rediscovery; a session
        // snapshots it once at start and a probe result names the tools it
        // was taken on, so a swap mid-session can never mislabel anything.
        let tools_slot = Arc::new(Mutex::new(located));
        let internal_commands = driver.commands.clone();
        let supervisor_commands = internal_commands.clone();
        let supervisor_runtimes = workers.runtimes.clone();
        let supervisor_tools = Arc::clone(&tools_slot);
        let supervisor_recovery = workers.recovery.token();
        let lock = Arc::clone(&driver.lock);
        let supervisor_lock = Arc::clone(&lock);
        let data_dir = config.data_dir.clone();
        let supervisor = thread::Builder::new()
            .name("crfty-job-supervisor".to_owned())
            .spawn(move || {
                let _lock = supervisor_lock;
                supervise(
                    effect_rx,
                    supervisor_commands,
                    supervisor_runtimes,
                    config,
                    supervisor_tools,
                    sleep,
                    recovery::RecoveryWorker::new(recovery_probe, supervisor_recovery),
                )
            })
            .map_err(|error| {
                EngineStartError::Failed(format!("failed to start coordinator: {error}"))
            })?;
        workers.supervisor = Some(supervisor);
        let analysis = crate::analysis::AnalysisRuntime::start(
            internal_commands.clone(),
            Arc::clone(&tools_slot),
        )
        .map_err(|error| {
            EngineStartError::Failed(format!("failed to start Analysis discovery: {error}"))
        })?;
        workers.analysis = Some(Arc::clone(&analysis));
        Ok(Self {
            commands: UserCommandSender {
                directory: data_dir,
                lock: Arc::downgrade(&lock),
                inner: internal_commands,
                analysis,
            },
            events: public_event_rx,
            owner: EngineOwner {
                workers: std::mem::take(workers),
                lock,
            },
            reconnect,
        })
    }

    /// Allow a worker to browse History, including in degraded mode.
    pub fn history_reader(&self) -> HistoryReader {
        HistoryReader::new(&self.commands.directory, Arc::clone(&self.owner.lock))
    }

    pub fn into_parts(self) -> (EngineOwner, EngineConnection) {
        (
            self.owner,
            EngineConnection {
                commands: self.commands,
                events: self.events,
                reconnect: self.reconnect,
            },
        )
    }

    pub fn shutdown(self) -> Result<(), EngineStartError> {
        self.owner.shutdown()
    }
}

/// The host retains this guard when a controller can disconnect independently.
pub struct EngineOwner {
    workers: RuntimeWorkers,
    lock: Arc<crate::lock::DataLock>,
}

pub struct EngineConnection {
    pub commands: UserCommandSender,
    pub events: mpsc::Receiver<DriverEvent>,
    reconnect: Arc<Mutex<Option<mpsc::SyncSender<DriverEvent>>>>,
}

impl EngineConnection {
    /// Replace a disconnected UI stream at a committed driver boundary.
    /// Contention on the subscriber or command queue returns false for a later frame.
    pub fn reconnect_events(&mut self) -> Result<bool, crate::driver::SubmitError> {
        use std::sync::TryLockError;

        let mut pending = match self.reconnect.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if pending.is_some() {
            return Ok(false);
        }
        let (sender, receiver) = mpsc::sync_channel(PUBLIC_EVENT_CHANNEL_CAPACITY);
        *pending = Some(sender);
        match self.commands.inner.request_view_snapshot() {
            Ok(true) => {
                self.events = receiver;
                Ok(true)
            }
            result => {
                *pending = None;
                result
            }
        }
    }
}

impl EngineOwner {
    pub fn shutdown(mut self) -> Result<(), EngineStartError> {
        self.workers.stop_and_join()
    }
}

impl RuntimeWorkers {
    fn start<T>(
        startup: impl FnOnce(&mut Self) -> Result<T, EngineStartError>,
    ) -> Result<T, EngineStartError> {
        let mut workers = Self::default();
        match startup(&mut workers) {
            Ok(result) => Ok(result),
            Err(startup) => match workers.stop_and_join() {
                Ok(()) => Err(startup),
                Err(cleanup) => Err(EngineStartError::Failed(format!(
                    "{startup}; startup cleanup failed: {cleanup}"
                ))),
            },
        }
    }

    fn stop_and_join(&mut self) -> Result<(), EngineStartError> {
        fn collect(errors: &mut Vec<String>, result: Result<(), impl fmt::Display>) {
            if let Err(error) = result {
                errors.push(error.to_string());
            }
        }

        let mut errors = Vec::new();
        self.recovery.cancel();
        let stop_driver_first = self.driver.as_ref().is_some_and(|driver| {
            match driver
                .commands
                .submit(Command::System(SystemCommand::BeginShutdown))
            {
                Ok(Reply::Accepted) => false,
                Ok(reply) => {
                    errors.push(format!("engine did not accept shutdown: {reply:?}"));
                    true
                }
                Err(error) => {
                    tracing::warn!(%error, "driver disconnected before engine shutdown");
                    true
                }
            }
        });
        if stop_driver_first && let Some(driver) = self.driver.take() {
            // Closing the effect channel is the fallback stop signal for the supervisor.
            collect(&mut errors, driver.shutdown());
        }
        if let Some(analysis) = self.analysis.take() {
            collect(
                &mut errors,
                analysis.shutdown().map_err(|_| "Analysis worker panicked"),
            );
        }
        if let Some(supervisor) = self.supervisor.take() {
            collect(
                &mut errors,
                supervisor
                    .join()
                    .map_err(|_| "job supervisor panicked".to_owned())
                    .and_then(std::convert::identity),
            );
        }
        if let Some(driver) = self.driver.take() {
            collect(&mut errors, driver.shutdown());
        }
        if let Some(forwarder) = self.event_forwarder.take() {
            collect(
                &mut errors,
                forwarder.join().map_err(|_| "event forwarder panicked"),
            );
        }
        for runtime in self.runtimes.drain(..) {
            collect(
                &mut errors,
                Arc::try_unwrap(runtime)
                    .map_err(|_| "encoder runtime still has active owners".to_owned())
                    .and_then(|runtime| runtime.shutdown().map_err(|error| error.to_string())),
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(EngineStartError::Failed(errors.join("\n")))
        }
    }
}

#[derive(Debug)]
pub enum ImportFailure {
    Invalid(crate::history_import::ImportError),
    Rejected,
    Unavailable,
    Uncertain,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScrubFailure {
    Unavailable,
    Uncertain,
}

impl std::fmt::Display for ScrubFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "History is read-only or the engine has stopped.",
            Self::Uncertain => "Could not confirm the History scrub. You can safely retry.",
        })
    }
}

impl std::error::Error for ScrubFailure {}

#[derive(Clone)]
pub struct UserCommandSender {
    directory: PathBuf,
    lock: std::sync::Weak<crate::lock::DataLock>,
    inner: CommandSender,
    analysis: Arc<crate::analysis::AnalysisRuntime>,
}

impl UserCommandSender {
    pub fn enqueue_analysis(
        &self,
        request: crfty_core::AnalysisQueueRequest,
    ) -> Result<crfty_core::AnalysisQueueSummary, crate::analysis::AnalysisError> {
        self.analysis.enqueue(request)
    }

    pub fn begin_analysis_discovery(
        &self,
        roots: Vec<PathBuf>,
    ) -> Result<AnalysisGenerationId, crate::analysis::AnalysisError> {
        self.analysis.begin(roots)
    }

    pub fn cancel_analysis(
        &self,
        generation: AnalysisGenerationId,
    ) -> Result<(), crate::analysis::AnalysisError> {
        self.analysis.cancel(generation)
    }

    pub fn begin_analysis_basic_scan(
        &self,
        generation: AnalysisGenerationId,
        selection: AnalysisSelection,
    ) -> Result<(), crate::analysis::AnalysisError> {
        self.analysis.begin_basic_scan(generation, selection)
    }

    pub fn submit_queue(&self, command: QueueCommand) -> Result<Reply, crate::driver::SubmitError> {
        self.inner.submit(Command::Queue(command))
    }

    /// Expand native paths using committed scan settings outside the state
    /// writer, then resolve committed output defaults and allocate IDs in the
    /// same reducer transaction as Analysis enqueue.
    pub fn queue_add_paths(
        &self,
        inputs: Vec<PathBuf>,
        operation: crfty_core::Operation,
        intent: crfty_core::AnalysisIntent,
    ) -> Result<crfty_core::QueueAddSummary, String> {
        let settings = self
            .inner
            .committed_settings()
            .map_err(|error| error.to_string())?;
        let files = crate::scan::expand_inputs(&inputs, &settings.scan_extensions);
        match self
            .inner
            .enqueue_paths(files, None, operation, intent)
            .map_err(|error| error.to_string())?
        {
            Reply::QueueAdded(summary) => Ok(summary),
            Reply::Rejected { reason } => Err(reason),
            Reply::DurabilityUnknown { reason } => {
                Err(format!("Commit could not be verified. {reason}"))
            }
            other => {
                tracing::error!(?other, "unexpected queue-add reply");
                Err("Queue addition returned an unexpected reply".to_owned())
            }
        }
    }

    pub fn read_settings(&self) -> Result<crfty_core::Settings, crate::driver::SubmitError> {
        self.inner.committed_settings()
    }

    #[cfg(target_os = "linux")]
    pub fn discover_library(
        &self,
        source: &crate::libraries::LibraryEntry,
    ) -> std::io::Result<AnalysisGenerationId> {
        let path = self
            .inner
            .libraries
            .selected_directory(source, crate::libraries::LibraryRole::Input)?;
        self.begin_analysis_discovery(vec![path])
            .map_err(std::io::Error::other)
    }

    #[cfg(target_os = "linux")]
    pub fn enqueue_library_analysis(
        &self,
        request: crfty_core::AnalysisQueueRequest,
        destination: Option<&crate::libraries::LibraryEntry>,
    ) -> std::io::Result<Reply> {
        use crate::libraries::LibraryRole;
        let libraries = &self.inner.libraries;
        if request.operation == crfty_core::Operation::Convert && destination.is_none() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        let directory = destination
            .map(|entry| libraries.selected_directory(entry, LibraryRole::Output))
            .transpose()?;
        // Copy only selected native paths before I/O. The reducer checks
        // the generation and row IDs again at commit, including AllFiles.
        let mut files = self
            .analysis
            .selected_files(request.generation, &request.selection)
            .map_err(std::io::Error::other)?;
        for file in &mut files {
            libraries.input(&file.input)?;
            if let Some(directory) = &directory {
                let target = crfty_core::OutputTarget::SeparateFolder {
                    directory: directory.clone(),
                    source_root: Some(file.source_root.clone()),
                };
                let (output, _) = output_path::resolve_output_for(&file.input, &target)
                    .map_err(std::io::Error::other)?;
                libraries.check_output(&output, false)?;
                file.destination = Some(directory.clone());
            }
        }
        if let Some(entry) = destination {
            libraries.selected_directory(entry, LibraryRole::Output)?;
        }
        Ok(self
            .inner
            .submit(Command::Analysis(crfty_core::AnalysisCommand::Enqueue {
                request,
                files,
            }))
            .unwrap_or_else(|error| Reply::DurabilityUnknown {
                reason: error.to_string(),
            }))
    }

    #[cfg(target_os = "linux")]
    pub fn browse_library(
        &self,
        role: crate::libraries::LibraryRole,
        directory: Option<&crate::libraries::LibraryEntry>,
    ) -> std::io::Result<Vec<crate::libraries::LibraryEntry>> {
        let settings = self
            .inner
            .committed_settings()
            .map_err(std::io::Error::other)?;
        self.inner
            .libraries
            .list(role, directory, &settings.scan_extensions)
    }

    #[cfg(target_os = "linux")]
    pub fn queue_add_selection(
        &self,
        source: &crate::libraries::LibraryEntry,
        destination: &crate::libraries::LibraryEntry,
    ) -> std::io::Result<Reply> {
        let settings = self
            .inner
            .committed_settings()
            .map_err(std::io::Error::other)?;
        let (files, directory) =
            self.inner
                .libraries
                .expand(source, destination, &settings.scan_extensions)?;
        // Reject an existing symlink or read-only subtree before the queue
        // write. Never create a directory until an encode needs one.
        for file in &files {
            let target = crfty_core::OutputTarget::SeparateFolder {
                directory: directory.clone(),
                source_root: file.source_root.clone(),
            };
            let (output, _) = output_path::resolve_output_for(&file.path, &target)
                .map_err(std::io::Error::other)?;
            self.inner.libraries.check_output(&output, false)?;
        }
        Ok(self
            .inner
            .enqueue_paths(
                files,
                Some(directory),
                crfty_core::Operation::Convert,
                crfty_core::AnalysisIntent::ReuseIfFresh,
            )
            .unwrap_or_else(|error| Reply::DurabilityUnknown {
                reason: error.to_string(),
            }))
    }

    pub fn submit_session(
        &self,
        command: SessionCommand,
    ) -> Result<Reply, crate::driver::SubmitError> {
        self.inner.submit(Command::Session(command))
    }

    pub fn submit_settings(
        &self,
        command: SettingsCommand,
    ) -> Result<Reply, crate::driver::SubmitError> {
        self.inner.submit(Command::Settings(command))
    }

    pub fn submit_tools(&self, command: ToolsCommand) -> Result<Reply, crate::driver::SubmitError> {
        self.inner.submit(Command::Tools(command))
    }

    pub fn read_statistics(
        &self,
        utc_offset_minutes: i32,
    ) -> Result<Box<crfty_core::StatisticsPayload>, String> {
        match self
            .inner
            .submit(Command::Projection(ProjectionCommand::RequestStatistics {
                utc_offset_minutes,
            }))
            .map_err(|error| error.to_string())?
        {
            Reply::Statistics(payload) => Ok(payload),
            Reply::Rejected { reason } | Reply::DurabilityUnknown { reason } => Err(reason),
            other => {
                tracing::error!(?other, "unexpected Statistics reply");
                Err("Statistics request returned an unexpected reply".to_owned())
            }
        }
    }

    pub fn import_history(&self, path: &Path) -> Result<crfty_core::ImportReport, ImportFailure> {
        let records =
            crate::history_import::load_import_file(path).map_err(ImportFailure::Invalid)?;
        self.inner.import(records)
    }

    pub fn scrub_history(&self) -> Result<ScrubReport, ScrubFailure> {
        self.inner.scrub_history()
    }

    fn history_reader(&self) -> Result<HistoryReader, String> {
        let lock = self.lock.upgrade().ok_or("The engine has stopped.")?;
        Ok(HistoryReader::new(&self.directory, lock))
    }

    pub fn read_history(&self, request: PageRequest<'_>) -> Result<BrowsePage, String> {
        self.history_reader()?.browse(request).map_err(|error| {
            tracing::warn!(%error, "Could not read History page");
            format!("Could not read History. {error}")
        })
    }

    pub fn read_imported_statistics(
        &self,
        offset: i32,
    ) -> Result<Option<Box<crfty_core::StatisticsPayload>>, String> {
        self.history_reader()?
            .imported_statistics(offset)
            .map_err(|error| {
                tracing::warn!(%error,"Could not read imported statistics");
                "Could not read imported statistics.".to_owned()
            })
    }
}

impl Drop for RuntimeWorkers {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            tracing::error!(%error, "Engine shutdown failed");
        }
    }
}

fn take_subscriber(
    pending: &Mutex<Option<mpsc::SyncSender<DriverEvent>>>,
) -> Option<mpsc::SyncSender<DriverEvent>> {
    pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn forward_events(
    events: mpsc::Receiver<DriverEvent>,
    first_subscriber: mpsc::SyncSender<DriverEvent>,
    pending: &Mutex<Option<mpsc::SyncSender<DriverEvent>>>,
    wake: impl Fn(),
) {
    let wake_desktop = || {
        if catch_unwind(AssertUnwindSafe(&wake)).is_err() {
            tracing::error!("Desktop event wake callback panicked");
        }
    };
    let mut subscriber = Some(first_subscriber);
    while let Ok(event) = events.recv() {
        if matches!(event, DriverEvent::ViewSnapshot(_))
            && let Some(sender) = take_subscriber(pending)
        {
            subscriber = Some(sender);
        }
        if let Some(sender) = &subscriber {
            match sender.try_send(event) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tracing::warn!("desktop event buffer filled; awaiting a fresh snapshot");
                    subscriber = None;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => subscriber = None,
            }
            wake_desktop();
        }
    }
    drop(subscriber);
    drop(take_subscriber(pending));
    wake_desktop();
}

fn map_driver_start(error: DriverStartError) -> EngineStartError {
    match error {
        DriverStartError::AlreadyRunning { lock_path } => {
            EngineStartError::AlreadyRunning { lock_path }
        }
        DriverStartError::Failed(message) => {
            EngineStartError::Failed(format!("driver error: {message}"))
        }
    }
}

pub(super) fn located_tools(availability: &ToolAvailability) -> Option<LocatedTools> {
    match availability {
        ToolAvailability::Located { tools, .. } => Some(tools.clone()),
        ToolAvailability::Missing { .. } => None,
    }
}

fn require_accepted(
    context: &str,
    reply: Result<Reply, crate::driver::SubmitError>,
) -> Result<(), String> {
    match reply {
        Ok(Reply::Accepted) => Ok(()),
        Ok(Reply::Rejected { reason } | Reply::DurabilityUnknown { reason }) => {
            Err(format!("{context}: {reason}"))
        }
        Ok(other) => Err(format!("{context}: invalid driver reply {other:?}")),
        Err(error) => Err(format!("{context}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLEMENT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);

    fn inject_worker_failures(workers: &mut RuntimeWorkers) -> mpsc::Receiver<()> {
        workers.supervisor = Some(thread::spawn(|| panic!("injected supervisor panic")));
        let (ended, exited) = mpsc::sync_channel(1);
        let stop = workers.recovery.token();
        workers.event_forwarder = Some(thread::spawn(move || {
            let deadline = std::time::Instant::now() + SETTLEMENT_DEADLINE;
            while !stop.is_cancelled() && std::time::Instant::now() < deadline {
                thread::park_timeout(std::time::Duration::from_millis(1));
            }
            if stop.is_cancelled() {
                let _result = ended.send(());
            }
        }));
        exited
    }

    #[test]
    fn failed_startup_joins_remaining_workers_and_retains_both_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let (ended, exited) = mpsc::sync_channel(1);
        let result = RuntimeWorkers::start(|workers| {
            ended
                .send(inject_worker_failures(workers))
                .map_err(|error| EngineStartError::Failed(error.to_string()))?;
            Err::<(), _>(EngineStartError::Failed("injected spawn failure".into()))
        });
        assert!(matches!(result, Err(error)
            if error.to_string().contains("injected spawn failure")
                && error.to_string().contains("job supervisor panicked")));
        exited.try_recv()?.try_recv()?;
        Ok(())
    }

    #[test]
    fn shutdown_joins_remaining_workers_after_one_join_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut workers = RuntimeWorkers::default();
        let exited = inject_worker_failures(&mut workers);
        assert!(
            matches!(workers.stop_and_join(), Err(error) if error.to_string().contains("job supervisor panicked"))
        );
        exited.try_recv()?;
        assert!(workers.event_forwarder.is_none());
        Ok(())
    }

    #[test]
    fn drop_joins_remaining_workers_and_logs_join_failure() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::io::{Read, Seek};

        let file = tempfile::tempfile()?;
        let mut captured = file.try_clone()?;
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Mutex::new(file))
            .finish();
        let mut workers = RuntimeWorkers::default();
        let exited = inject_worker_failures(&mut workers);
        tracing::subscriber::with_default(subscriber, || drop(workers));
        exited.try_recv()?;
        let mut messages = String::new();
        captured.rewind()?;
        captured.read_to_string(&mut messages)?;
        assert!(messages.contains("Engine shutdown failed"));
        assert!(messages.contains("job supervisor panicked"));
        Ok(())
    }

    #[test]
    fn reconnect_yields_while_the_forwarder_is_switching_subscribers()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        };
        let (owner, mut connection) = EngineRuntime::start(config)?.into_parts();
        let pending = Arc::clone(&connection.reconnect);
        let busy = thread::scope(|scope| {
            let guard = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (answered, response) = mpsc::channel();
            let connection = &mut connection;
            scope.spawn(move || answered.send(connection.reconnect_events()));
            let busy = response.recv_timeout(SETTLEMENT_DEADLINE);
            drop(guard);
            busy
        });
        assert!(!busy??);
        assert!(connection.reconnect_events()?);
        assert!(matches!(
            connection.events.recv_timeout(SETTLEMENT_DEADLINE)?,
            DriverEvent::ViewSnapshot(_)
        ));
        owner.shutdown()?;
        Ok(())
    }

    #[test]
    fn runtime_retains_the_lock_after_the_driver_exits() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let config = EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        };
        let mut engine = EngineRuntime::start(config.clone())?;
        engine
            .owner
            .workers
            .driver
            .take()
            .ok_or("missing driver")?
            .shutdown()?;
        assert!(matches!(
            DriverHandle::start(&config.data_dir, &config.config_path),
            Err(DriverStartError::AlreadyRunning { .. })
        ));
        engine.shutdown()?;
        DriverHandle::start(&config.data_dir, &config.config_path)?.shutdown()?;
        Ok(())
    }
}

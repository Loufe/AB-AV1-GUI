use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::history::prepare_import_adoptions;
use crate::state::ConversionRun;
use crate::{
    AnalysisActivity, AnalysisCommand, AnalysisDelta, AnalysisFileScan, AnalysisIntent,
    AnalysisMutationError, AnalysisResult, AnalysisRow, AnalysisRowEntry, AppState,
    BasicScanDisposition, ClaimId, ClaimedJob, CompletionEvidence, ConfigDelta, ContentKey,
    CurrentFileIdentity, DurableDelta, ExecutionSettings, FreshnessDecision, ImportPath,
    ImportedHistoryRecord, ItemOutcome, JobAction, JobSpec, LocatedTools, MediaObservation,
    MediaTool, Operation, OutputDelta, OutputTarget, OverwriteDecision, PathHash, PhaseSpan,
    QueueItem, QueueItemId, QueueItemState, ReservedJob, RunId, ScanFacts, SessionAggregates,
    SessionState, Settings, SkipReason, StatisticsPayload, Telemetry, ToolAvailability,
    ToolPathSettings, ToolVerification, UnixMillis, VideoMeta, apply_analysis_mutation,
    begin_analysis_generation, compose_execution, decide_freshness, evaluate_enqueue, fold_config,
    project_row_status, refresh_analysis_rows, refresh_scope, select_job_action, statistics,
    validate_analysis_mutation,
};

/// Sanity bound for a requester-supplied UTC offset: one day in minutes.
/// Real offsets stay within ±14 hours; anything past a day is a caller bug.
const MAX_UTC_OFFSET_MINUTES: i32 = 1_440;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Analysis(AnalysisCommand),
    Queue(QueueCommand),
    Session(SessionCommand),
    Settings(SettingsCommand),
    Worker(WorkerCommand),
    Tools(ToolsCommand),
    Projection(ProjectionCommand),
    History(HistoryCommand),
    System(SystemCommand),
}

/// Durable history-surface operations. Deliberately NOT a [`SystemCommand`]:
/// system commands emit no durable deltas and stay usable over a corrupt
/// journal, while history operations must be refused by the driver's
/// degraded gate like any other durable write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryCommand {
    /// Park a parsed import batch. Keys already parked or already adopted
    /// are skipped; an all-known batch is still accepted (a re-import is a
    /// counted no-op, not an error).
    Import {
        records: Vec<(ImportPath, ImportedHistoryRecord)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsCommand {
    Set {
        settings: Settings,
    },
    SetPreferences {
        settings: Settings,
    },
    SetToolPath {
        tool: MediaTool,
        path: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueCommand {
    /// A batch of add requests judged individually: ineligible files never
    /// become queue items (ADR-013 filter-at-add), and every disposition is
    /// counted into one [`QueueAddSummary`]. A single add is
    /// a one-element batch. Adds are append-only and allowed in every
    /// session state.
    AddMany { requests: Vec<QueueAddRequest> },
    /// Atomically removes a non-empty, distinct set of pending or finished
    /// items. The whole request rejects if any id is duplicate, unknown, or
    /// active; a one-item removal uses this same surface.
    RemoveMany { item_ids: Vec<QueueItemId> },
    /// Atomically replaces the order of every currently queued item. The
    /// submitted ids must be an exact permutation of the pending tail, so a
    /// stale grouped move is rejected rather than partially applied.
    ReorderPending { pending_order: Vec<QueueItemId> },
    /// Removes every `Queued` and `Finished` item. Idle-only — while a
    /// session runs, the queue's pending tail is the worker's feed. An empty
    /// result is an accepted no-op.
    Clear,
    /// Removes `Finished` items except `Failed(_)` — failures stay visible
    /// until addressed (V2/HandBrake parity). Allowed while running.
    ClearCompleted,
    /// Sends a finished item around again: state resets to `Queued` in place
    /// (no re-add) and the item moves to the end of the queue. A plain retry
    /// is allowed while running; a patched retry is idle-only and applies its
    /// full resolved tuple in the same durable transition as the requeue.
    Retry {
        item_id: QueueItemId,
        /// `None` is a plain retry and stays available during a running
        /// session. `Some`, including an empty patch, is an edit request and
        /// therefore idle-only; the reducer resolves it before journaling.
        patch: Option<QueueItemEdit>,
    },
    /// Rewrites a pending item's job parameters. Valid only on `Queued`
    /// items while the session is idle: a running session's rules are frozen.
    /// Bulk edits are frontend loops over this command.
    Edit {
        item_id: QueueItemId,
        patch: QueueItemEdit,
    },
}

/// A partial edit of a queued item; `None` keeps the current value. The
/// reducer resolves the full tuple before journaling, so the fold and replay
/// never see patch semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItemEdit {
    pub operation: Option<Operation>,
    pub intent: Option<AnalysisIntent>,
    pub output_target: Option<OutputTarget>,
    pub overwrite: Option<OverwriteDecision>,
}

/// One add request inside [`QueueCommand::AddMany`]. The enqueue facts
/// (`path_hash`, `identity`, and timestamp reliability) are I/O results
/// gathered by the caller — core cannot stat, hash paths, or consult a clock.
/// Either identity fact may be absent (unreadable or vanished path), in which
/// case reliability is `Unknown`; absence fails open so any real problem
/// surfaces at claim time, where content identity is authoritative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueAddRequest {
    pub input: PathBuf,
    pub path_hash: Option<PathHash>,
    pub identity: Option<crate::DestructiveIdentity>,
    pub timestamp_reliability: crate::TimestampReliability,
    pub operation: Operation,
    pub intent: AnalysisIntent,
    pub output_target: OutputTarget,
    pub overwrite: OverwriteDecision,
}

impl QueueAddRequest {
    /// The JSON journal stores paths as strings, so a non-Unicode path
    /// cannot round trip (ADR-017).
    fn persistable(&self) -> bool {
        let target = match &self.output_target {
            OutputTarget::Replace | OutputTarget::Suffix { .. } => true,
            OutputTarget::SeparateFolder {
                directory,
                source_root,
            } => {
                directory.to_str().is_some()
                    && source_root
                        .as_ref()
                        .is_none_or(|root| root.to_str().is_some())
            }
        };
        target && self.input.to_str().is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCommand {
    Start,
    StopAfterCurrent,
    ForceStop,
}

/// User-initiated tool operations. `Rediscover` re-runs discovery over the
/// current Settings paths, publishing a fresh [`ToolAvailability`] whose
/// verification starts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsCommand {
    Rediscover,
}

/// Read-model requests answered synchronously from durable state. The reply
/// is a plain `Accepted`; the computed payload travels as a sequenced
/// ephemeral delta on the one stream (ADR-006), never journaled and never
/// replayed to late subscribers — a stale-aware UI simply re-requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionCommand {
    RequestStatistics { utc_offset_minutes: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReservationDisposition {
    Stopped,
    Failed(crate::FailureFacts),
}

impl ReservationDisposition {
    fn into_outcome(self) -> ItemOutcome {
        match self {
            Self::Stopped => ItemOutcome::Stopped,
            Self::Failed(facts) => ItemOutcome::Failed(facts),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerCommand {
    ReserveNext,
    PrepareReserved {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        observation: Option<Box<MediaObservation>>,
        /// Normalized path spellings of the observed file (at most two:
        /// canonical and merely-absolute), computed by the engine with the
        /// same rule the import uses. Any that are parked resolve to
        /// adoption or retirement alongside the observation.
        import_paths: Vec<ImportPath>,
    },
    ReleaseReservation {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
    },
    AbandonReservation {
        disposition: ReservationDisposition,
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        at: UnixMillis,
    },
    Started {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        at: UnixMillis,
    },
    Output(OutputDelta),
    RecordAnalysis {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        result: Box<AnalysisResult>,
        assessment: crate::SourceAssessment,
    },
    Terminal {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        outcome: ItemOutcome,
        at: UnixMillis,
        phase_spans: Vec<PhaseSpan>,
        final_telemetry: Option<Telemetry>,
    },
    Crashed {
        message: String,
    },
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemCommand {
    BeginShutdown,
    Shutdown,
    /// Discovery facts from the engine: which tools were located and where.
    /// Replaces the whole tool picture, so any earlier verification is void.
    ToolsDiscovered {
        availability: ToolAvailability,
    },
    /// Capability probe outcome for `tools`. Applied only while those exact
    /// tools are still the located ones; a result for tools that discovery
    /// has since replaced is dropped rather than mislabelling the new ones.
    ToolsProbed {
        tools: LocatedTools,
        verification: ToolVerification,
    },
    /// The base execution every later claim composes from. Engine start
    /// submits it before reporting tool discovery; the production base is
    /// the default, so only tests and contract fixtures configure another.
    ConfigureExecution {
        base: ExecutionSettings,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum EphemeralDelta {
    Analysis(AnalysisDelta),
    SessionChanged(SessionState),
    /// The per-session aggregates after an item finished (zeroed at session
    /// start). The one post-durable ephemeral: on the stream it follows the
    /// `ItemFinished` it summarizes, so a consumer never sees counts for a
    /// finish it has not observed.
    SessionAggregates(SessionAggregates),
    Telemetry(Telemetry),
    TelemetryCleared {
        run_id: RunId,
    },
    ToolsChanged(ToolAvailability),
    WorkerCrashed {
        message: String,
    },
    CommandRejected {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueAddSummary {
    pub added: u32,
    pub skipped: Vec<(SkipReason, u32)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    StartWorker,
    KillActiveRun {
        run_id: Option<RunId>,
    },
    WriteSettings {
        settings: Settings,
    },
    /// Re-run media tool discovery over `configured`. Carries the paths so
    /// the engine never reads reducer state; the driver keeps only the last
    /// one in a batch because each run replaces the whole result.
    DiscoverTools {
        configured: ToolPathSettings,
    },
    StopWorkers,
    StopDriver,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SuccessReply {
    Statistics(Box<StatisticsPayload>),
    QueueAdded(QueueAddSummary),
    AnalysisQueued(crate::AnalysisQueueSummary),
    Accepted,
    AnalysisStarted {
        generation: crate::AnalysisGenerationId,
    },
    BasicScan(BasicScanDisposition),
    Reserved(Option<Box<ReservedJob>>),
    Claimed(Option<Box<ClaimedJob>>),
    Imported {
        parked: u32,
        skipped: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Statistics(Box<StatisticsPayload>),
    QueueAdded(QueueAddSummary),
    AnalysisQueued(crate::AnalysisQueueSummary),
    Accepted,
    AnalysisStarted {
        generation: crate::AnalysisGenerationId,
    },
    BasicScan(BasicScanDisposition),
    Reserved(Option<Box<ReservedJob>>),
    Claimed(Option<Box<ClaimedJob>>),
    Imported {
        parked: u32,
        skipped: u32,
    },
    Rejected {
        reason: String,
    },
    DurabilityUnknown {
        reason: String,
    },
}

impl From<SuccessReply> for Reply {
    fn from(reply: SuccessReply) -> Self {
        match reply {
            SuccessReply::Statistics(payload) => Self::Statistics(payload),
            SuccessReply::QueueAdded(summary) => Self::QueueAdded(summary),
            SuccessReply::AnalysisQueued(summary) => Self::AnalysisQueued(summary),
            SuccessReply::Accepted => Self::Accepted,
            SuccessReply::AnalysisStarted { generation } => Self::AnalysisStarted { generation },
            SuccessReply::BasicScan(disposition) => Self::BasicScan(disposition),
            SuccessReply::Reserved(job) => Self::Reserved(job),
            SuccessReply::Claimed(job) => Self::Claimed(job),
            SuccessReply::Imported { parked, skipped } => Self::Imported { parked, skipped },
        }
    }
}

/// A refused command carries no state changes or work to perform.
///
/// ```compile_fail,E0560
/// use crfty_core::Rejection;
/// let rejected = Rejection { reason: "refused".into(), durable: vec![] };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub reason: String,
}

impl Rejection {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl From<Rejection> for Reply {
    fn from(rejection: Rejection) -> Self {
        Self::Rejected {
            reason: rejection.reason,
        }
    }
}

/// Only successfully applied commands can carry changes and effects.
///
/// ```compile_fail,E0308
/// use crfty_core::{Applied, Reply};
/// let applied = Applied {
///     reply: Reply::Rejected { reason: "refused".into() },
///     ..Applied::accepted()
/// };
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct Applied {
    pub durable: Vec<DurableDelta>,
    pub config: Vec<ConfigDelta>,
    pub ephemeral: Vec<EphemeralDelta>,
    pub effects: Vec<Effect>,
    pub reply: SuccessReply,
}

impl Applied {
    #[must_use]
    pub fn accepted() -> Self {
        Self {
            durable: Vec::new(),
            config: Vec::new(),
            ephemeral: Vec::new(),
            effects: Vec::new(),
            reply: SuccessReply::Accepted,
        }
    }
}

fn rejected(reason: impl Into<String>) -> Result<Applied, Rejection> {
    Err(Rejection::new(reason))
}

pub fn apply(state: &mut AppState, command: Command) -> Result<Applied, Rejection> {
    if state.closing
        && !matches!(
            command,
            Command::System(_) | Command::Worker(_) | Command::Projection(_)
        )
    {
        return rejected("the engine is shutting down");
    }

    // Row statuses derive from the base execution and hardware decode
    // setting; both change outside the delta folds, so note them here.
    let refresh_everything = matches!(
        command,
        Command::System(SystemCommand::ConfigureExecution { .. })
    );
    let hardware_decode_before = state.settings.hardware_decode;
    let mut applied = match command {
        Command::Analysis(command) => apply_analysis_command(state, command),
        Command::Queue(command) => apply_queue(state, command),
        Command::Session(command) => apply_session(state, command),
        Command::Settings(command) => apply_settings(state, command),
        Command::Worker(command) => apply_worker(state, command),
        Command::Tools(ToolsCommand::Rediscover) => {
            let mut applied = Applied::accepted();
            applied.effects.push(Effect::DiscoverTools {
                configured: state.settings.tools.clone(),
            });
            Ok(applied)
        }
        Command::Projection(ProjectionCommand::RequestStatistics { utc_offset_minutes }) => {
            if !(-MAX_UTC_OFFSET_MINUTES..=MAX_UTC_OFFSET_MINUTES).contains(&utc_offset_minutes) {
                return rejected("UTC offset is outside a plausible range");
            }
            Ok(Applied {
                reply: SuccessReply::Statistics(Box::new(statistics(
                    &state.durable,
                    utc_offset_minutes,
                ))),
                ..Applied::accepted()
            })
        }
        Command::History(command) => apply_history(state, command),
        Command::System(SystemCommand::BeginShutdown) => {
            state.closing = true;
            let mut applied = if matches!(
                state.session,
                SessionState::Running | SessionState::StopAfterCurrent
            ) {
                apply_session(state, SessionCommand::ForceStop)?
            } else {
                Applied::accepted()
            };
            applied.effects.push(Effect::StopWorkers);
            Ok(applied)
        }
        Command::System(SystemCommand::Shutdown) => {
            let mut applied = Applied::accepted();
            applied.effects.push(Effect::StopDriver);
            Ok(applied)
        }
        Command::System(SystemCommand::ToolsDiscovered { availability }) => {
            tools_transition(state, availability)
        }
        Command::System(SystemCommand::ToolsProbed {
            tools,
            verification,
        }) => match &state.tools {
            ToolAvailability::Located { tools: located, .. } if *located == tools => {
                tools_transition(
                    state,
                    ToolAvailability::Located {
                        tools,
                        verification,
                    },
                )
            }
            ToolAvailability::Located { .. } | ToolAvailability::Missing { .. } => {
                Ok(Applied::accepted())
            }
        },
        Command::System(SystemCommand::ConfigureExecution { base }) => {
            if let Err(reason) = base.validate_base() {
                return rejected(format!("invalid base execution settings: {reason}"));
            }
            // Process-local configuration rather than stream state, so it is
            // the one field written outside the delta fold below.
            state.execution = base;
            Ok(Applied::accepted())
        }
    }?;
    if !applied.durable.is_empty() {
        match crate::apply_durable_batch(&state.durable, &applied.durable) {
            Ok(batch) => state.durable = batch.state,
            Err(reason) => return rejected(reason),
        }
    }
    for delta in &applied.config {
        fold_config(&mut state.settings, delta);
    }
    for delta in &applied.ephemeral {
        match delta {
            EphemeralDelta::Analysis(delta) => {
                let result = apply_analysis_mutation(&mut state.analysis, delta);
                debug_assert!(result.is_ok());
            }
            EphemeralDelta::SessionChanged(session) => state.session = session.clone(),
            EphemeralDelta::SessionAggregates(aggregates) => state.aggregates = *aggregates,
            EphemeralDelta::Telemetry(telemetry) => {
                state.telemetry.insert(telemetry.run_id, telemetry.clone());
            }
            EphemeralDelta::TelemetryCleared { run_id } => {
                state.telemetry.remove(run_id);
            }
            EphemeralDelta::ToolsChanged(tools) => state.tools = tools.clone(),
            EphemeralDelta::WorkerCrashed { .. } | EphemeralDelta::CommandRejected { .. } => {}
        }
    }
    let scope = refresh_scope(
        state,
        &applied,
        refresh_everything || state.settings.hardware_decode != hardware_decode_before,
    );
    refresh_analysis_rows(state, &mut applied, &scope);
    Ok(applied)
}

fn apply_analysis_command(
    state: &AppState,
    command: AnalysisCommand,
) -> Result<Applied, Rejection> {
    match command {
        AnalysisCommand::Enqueue { request, files } => {
            let mut plan = match crate::plan_analysis_enqueue(state, request, files) {
                Ok(plan) => plan,
                Err(reason) => return rejected(reason),
            };
            let adds = match plan_queue_adds(state, plan.requests) {
                Ok(adds) => adds,
                Err(reason) => return rejected(reason),
            };
            plan.summary.added = adds.added();
            for (reason, count) in adds.skipped {
                plan.summary
                    .exclude_many(crate::AnalysisQueueExclusion::Policy { reason }, count);
            }
            let mut applied = Applied::accepted();
            if !adds.accepted.is_empty() {
                applied.durable.push(DurableDelta::QueueAdded {
                    items: adds.accepted,
                });
            }
            applied.reply = SuccessReply::AnalysisQueued(plan.summary);
            Ok(applied)
        }
        AnalysisCommand::InspectFile {
            generation,
            row_id,
            path_hash,
            current,
            timestamp_reliability,
            import_paths,
        } => inspect_analysis_file(
            state,
            generation,
            row_id,
            path_hash,
            current,
            timestamp_reliability,
            &import_paths,
        ),
        AnalysisCommand::ObserveFile {
            generation,
            row_id,
            observation,
            import_paths,
        } => observe_analysis_file(state, generation, row_id, *observation, &import_paths),
        other => apply_analysis_state_command(state, other),
    }
}

fn apply_analysis_state_command(
    state: &AppState,
    command: AnalysisCommand,
) -> Result<Applied, Rejection> {
    let mut applied = Applied::accepted();
    let delta = match command {
        AnalysisCommand::Begin { roots } => {
            let delta = match begin_analysis_generation(&state.analysis, roots) {
                Ok(delta) => delta,
                Err(AnalysisMutationError::EmptyRoots) => {
                    return rejected("Analysis discovery requires at least one root");
                }
                Err(_) => return rejected("Analysis generation id space is exhausted"),
            };
            let generation = match &delta {
                AnalysisDelta::Reset { snapshot } => match &snapshot.current {
                    Some(generation) => generation.id,
                    None => return rejected("Analysis generation Reset is empty"),
                },
                AnalysisDelta::RowsUpserted { .. } | AnalysisDelta::ActivityChanged { .. } => {
                    return rejected("Analysis generation allocator returned a live delta");
                }
            };
            applied.reply = SuccessReply::AnalysisStarted { generation };
            delta
        }
        AnalysisCommand::UpsertRows { generation, rows } => {
            AnalysisDelta::RowsUpserted { generation, rows }
        }
        AnalysisCommand::SetActivity {
            generation,
            activity,
        } => AnalysisDelta::ActivityChanged {
            generation,
            activity,
        },
        AnalysisCommand::BeginBasicScan { generation } => {
            if let Some(summary) = state.tools.blocking_summary() {
                return rejected(format!("media tools are unavailable: {summary}"));
            }
            AnalysisDelta::ActivityChanged {
                generation,
                activity: AnalysisActivity::BasicScanning,
            }
        }
        AnalysisCommand::FinishBasicScan { generation } => AnalysisDelta::ActivityChanged {
            generation,
            activity: AnalysisActivity::Ready,
        },
        AnalysisCommand::FailFile {
            generation,
            row_id,
            failure,
        } => {
            let row = match analysis_file_with_failure(state, generation, row_id, failure) {
                Ok(row) => row,
                Err(reason) => return rejected(reason),
            };
            AnalysisDelta::RowsUpserted {
                generation,
                rows: vec![row],
            }
        }
        AnalysisCommand::Enqueue { .. }
        | AnalysisCommand::InspectFile { .. }
        | AnalysisCommand::ObserveFile { .. } => {
            return rejected("Analysis scan command reached the state-only path");
        }
    };
    if let Err(error) = validate_analysis_mutation(&state.analysis, &delta) {
        return rejected(format!("Analysis mutation rejected: {error:?}"));
    }
    applied.ephemeral.push(EphemeralDelta::Analysis(delta));
    Ok(applied)
}

fn inspect_analysis_file(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
    path_hash: PathHash,
    current: CurrentFileIdentity,
    timestamp_reliability: crate::TimestampReliability,
    import_paths: &[ImportPath],
) -> Result<Applied, Rejection> {
    if let Err(reason) = validate_analysis_file(state, generation, row_id) {
        return rejected(reason);
    }
    let settled = match &current {
        CurrentFileIdentity::Present(identity) => {
            settled_output_match(state, |artifact| artifact.destructive == *identity)
        }
        CurrentFileIdentity::Missing | CurrentFileIdentity::Unavailable => None,
    };
    let binding = state.durable.paths.get(&path_hash);
    let decision = decide_freshness(
        &current,
        binding.map(|known| &known.identity),
        settled
            .as_ref()
            .map(|(_, _, artifact)| &artifact.destructive),
        timestamp_reliability,
    );
    match decision {
        FreshnessDecision::Missing => Ok(basic_scan_reply(BasicScanDisposition::Missing)),
        FreshnessDecision::Unavailable => Ok(basic_scan_reply(BasicScanDisposition::Unavailable)),
        FreshnessDecision::Reobserve(_) => Ok(basic_scan_reply(BasicScanDisposition::Observe)),
        FreshnessDecision::RecognizeSettledOutput => {
            // Imported stamps need real output metadata before they can be
            // adopted honestly. Do not manufacture it from the source row.
            if import_paths
                .iter()
                .any(|path| state.durable.parked.contains_key(path))
            {
                return Ok(basic_scan_reply(BasicScanDisposition::Observe));
            }
            let Some((source_content_key, output_content_key, _)) = settled else {
                return rejected("settled output recognition lost its matching output");
            };
            let metadata = state
                .durable
                .records
                .get(&output_content_key)
                .map(|record| record.metadata.clone());
            upsert_scanned_row(
                state,
                generation,
                row_id,
                settled_output_scan(state, source_content_key, output_content_key, metadata),
                Vec::new(),
            )
        }
        FreshnessDecision::ReuseObservation => {
            let Some(binding) = binding else {
                return rejected("fresh Analysis binding is missing");
            };
            let Some(record) = state.durable.records.get(&binding.content_key) else {
                return Ok(basic_scan_reply(BasicScanDisposition::Observe));
            };
            let observation = MediaObservation {
                changed_ns: None,
                path_hash,
                binding: binding.clone(),
                metadata: record.metadata.clone(),
            };
            let prepared = prepare_import_adoptions(
                &state.durable,
                Some(&observation),
                import_paths,
                Some(&binding.content_key),
                Some(record),
            );
            upsert_scanned_row(
                state,
                generation,
                row_id,
                scanned_scan(state, binding.content_key.clone(), record.metadata.clone()),
                prepared.deltas,
            )
        }
    }
}

fn observe_analysis_file(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
    observation: MediaObservation,
    import_paths: &[ImportPath],
) -> Result<Applied, Rejection> {
    if let Err(reason) = validate_analysis_file(state, generation, row_id) {
        return rejected(reason);
    }
    let settled = settled_output_match(state, |artifact| {
        artifact.content_key == observation.binding.content_key
            && artifact.destructive == observation.binding.identity
    });
    let adoption_content_key = settled
        .as_ref()
        .map_or(&observation.binding.content_key, |(source, _, _)| source);
    let record = state.durable.records.get(adoption_content_key);
    let prepared = prepare_import_adoptions(
        &state.durable,
        Some(&observation),
        import_paths,
        Some(adoption_content_key),
        record,
    );
    let path_changed = state
        .durable
        .paths
        .get(&observation.path_hash)
        .is_none_or(|binding| binding != &observation.binding);
    let record_changed = state
        .durable
        .records
        .get(&observation.binding.content_key)
        .is_none_or(|record| record.metadata != observation.metadata);
    let mut durable = Vec::new();
    if path_changed || record_changed {
        durable.push(DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        });
    }
    durable.extend(prepared.deltas);
    let scan = settled.map_or_else(
        || {
            scanned_scan(
                state,
                observation.binding.content_key.clone(),
                observation.metadata.clone(),
            )
        },
        |(source_content_key, output_content_key, _)| {
            settled_output_scan(
                state,
                source_content_key,
                output_content_key,
                Some(observation.metadata.clone()),
            )
        },
    );
    upsert_scanned_row(state, generation, row_id, scan, durable)
}

/// The status projected here reads the state before this command's durable
/// deltas fold; `apply` re-projects the row once they have, so the published
/// row always reflects the facts it was published after.
fn scanned_scan(
    state: &AppState,
    content_key: ContentKey,
    metadata: VideoMeta,
) -> AnalysisFileScan {
    let status = project_row_status(
        state,
        ScanFacts::Scanned {
            content_key: &content_key,
            metadata: &metadata,
        },
    );
    AnalysisFileScan::Scanned {
        content_key,
        metadata,
        refresh_failure: None,
        status: Box::new(status),
    }
}

fn settled_output_scan(
    state: &AppState,
    source_content_key: ContentKey,
    output_content_key: ContentKey,
    metadata: Option<VideoMeta>,
) -> AnalysisFileScan {
    let status = project_row_status(
        state,
        ScanFacts::SettledOutput {
            source_content_key: &source_content_key,
            output_content_key: &output_content_key,
            metadata: metadata.as_ref(),
        },
    );
    AnalysisFileScan::SettledOutput {
        source_content_key,
        output_content_key,
        metadata,
        refresh_failure: None,
        status: Box::new(status),
    }
}

fn basic_scan_reply(disposition: BasicScanDisposition) -> Applied {
    let mut applied = Applied::accepted();
    applied.reply = SuccessReply::BasicScan(disposition);
    applied
}

fn upsert_scanned_row(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
    scan: AnalysisFileScan,
    durable: Vec<DurableDelta>,
) -> Result<Applied, Rejection> {
    let row = match analysis_file_with_scan(state, generation, row_id, scan) {
        Ok(row) => row,
        Err(reason) => return rejected(reason),
    };
    let delta = AnalysisDelta::RowsUpserted {
        generation,
        rows: vec![row],
    };
    if let Err(error) = validate_analysis_mutation(&state.analysis, &delta) {
        return rejected(format!("Analysis mutation rejected: {error:?}"));
    }
    let mut applied = basic_scan_reply(BasicScanDisposition::Complete);
    applied.durable = durable;
    applied.ephemeral.push(EphemeralDelta::Analysis(delta));
    Ok(applied)
}

fn validate_analysis_file(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
) -> Result<(), &'static str> {
    let current = state
        .analysis
        .current
        .as_ref()
        .ok_or("no Analysis generation exists")?;
    if current.id != generation {
        return Err("Basic Scan names a stale Analysis generation");
    }
    if current.activity != AnalysisActivity::BasicScanning {
        return Err("Analysis generation is not Basic Scanning");
    }
    let row = current
        .rows
        .get(&row_id)
        .ok_or("Basic Scan row does not exist")?;
    if !matches!(row.entry, AnalysisRowEntry::File { .. }) {
        return Err("Basic Scan row is not a file");
    }
    Ok(())
}

fn analysis_file_with_scan(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
    scan: AnalysisFileScan,
) -> Result<AnalysisRow, &'static str> {
    validate_analysis_file(state, generation, row_id)?;
    let current = state
        .analysis
        .current
        .as_ref()
        .ok_or("no Analysis generation exists")?;
    let mut row = current
        .rows
        .get(&row_id)
        .cloned()
        .ok_or("Basic Scan row does not exist")?;
    row.entry = AnalysisRowEntry::File { scan };
    Ok(row)
}

fn analysis_file_with_failure(
    state: &AppState,
    generation: crate::AnalysisGenerationId,
    row_id: crate::AnalysisRowId,
    failure: crate::AnalysisScanFailure,
) -> Result<AnalysisRow, &'static str> {
    validate_analysis_file(state, generation, row_id)?;
    let current = state
        .analysis
        .current
        .as_ref()
        .ok_or("no Analysis generation exists")?;
    let mut row = current
        .rows
        .get(&row_id)
        .cloned()
        .ok_or("Basic Scan row does not exist")?;
    let scan = match row.entry {
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::Scanned {
                    content_key,
                    metadata,
                    status,
                    ..
                },
        } => AnalysisFileScan::Scanned {
            content_key,
            metadata,
            refresh_failure: Some(Box::new(failure)),
            status,
        },
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::SettledOutput {
                    source_content_key,
                    output_content_key,
                    metadata,
                    status,
                    ..
                },
        } => AnalysisFileScan::SettledOutput {
            source_content_key,
            output_content_key,
            metadata,
            refresh_failure: Some(Box::new(failure)),
            status,
        },
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Discovered | AnalysisFileScan::Failed { .. },
        } => AnalysisFileScan::Failed { failure },
        AnalysisRowEntry::Folder { .. } => return Err("Basic Scan row is not a file"),
    };
    row.entry = AnalysisRowEntry::File { scan };
    Ok(row)
}

fn settled_output_match(
    state: &AppState,
    mut predicate: impl FnMut(&crate::ArtifactIdentity) -> bool,
) -> Option<(ContentKey, ContentKey, crate::ArtifactIdentity)> {
    state
        .durable
        .outputs
        .iter()
        .rev()
        .find_map(|(run_id, transaction)| {
            let artifact = transaction.settled_identity()?;
            if !predicate(artifact) {
                return None;
            }
            let source = state
                .durable
                .conversion_runs
                .get(run_id)?
                .spec
                .content_key()
                .cloned()?;
            Some((source, artifact.content_key.clone(), artifact.clone()))
        })
}

fn apply_settings(state: &AppState, command: SettingsCommand) -> Result<Applied, Rejection> {
    let recheck_tools = matches!(&command, SettingsCommand::SetToolPath { .. });
    let settings = match command {
        SettingsCommand::Set { settings } => settings,
        SettingsCommand::SetPreferences { mut settings } => {
            settings.tools.clone_from(&state.settings.tools);
            settings
        }
        SettingsCommand::SetToolPath { tool, path } => {
            let mut settings = state.settings.clone();
            match tool {
                MediaTool::AbAv1 => settings.tools.ab_av1 = path,
                MediaTool::Ffmpeg => settings.tools.ffmpeg = path,
                MediaTool::Ffprobe => settings.tools.ffprobe = path,
            }
            settings
        }
    };
    if let Err(reason) = settings.validate() {
        return rejected(reason);
    }
    let mut applied = Applied::accepted();
    if settings != state.settings {
        applied.config.push(ConfigDelta::SettingsChanged {
            settings: settings.clone(),
        });
    }
    if recheck_tools || settings.tools != state.settings.tools {
        applied.effects.push(Effect::DiscoverTools {
            configured: settings.tools.clone(),
        });
    }
    applied.effects.push(Effect::WriteSettings { settings });
    Ok(applied)
}

fn apply_queue(state: &AppState, command: QueueCommand) -> Result<Applied, Rejection> {
    match command {
        QueueCommand::AddMany { requests } => {
            let adds = match plan_queue_adds(state, requests) {
                Ok(adds) => adds,
                Err(reason) => return rejected(reason),
            };
            let mut applied = Applied::accepted();
            let added = adds.added();
            if !adds.accepted.is_empty() {
                applied.durable.push(DurableDelta::QueueAdded {
                    items: adds.accepted,
                });
            }
            applied.reply = SuccessReply::QueueAdded(QueueAddSummary {
                added,
                skipped: adds.skipped,
            });
            Ok(applied)
        }
        QueueCommand::RemoveMany { item_ids } => {
            if item_ids.is_empty() {
                return rejected("at least one queue item must be removed");
            }
            let requested = item_ids.iter().copied().collect::<BTreeSet<_>>();
            if requested.len() != item_ids.len() {
                return rejected("queue removal contains duplicate item ids");
            }
            for item_id in &requested {
                let Some(item) = find_item(state, *item_id) else {
                    return rejected("queue item does not exist");
                };
                if !matches!(
                    item.state,
                    QueueItemState::Queued | QueueItemState::Finished(_)
                ) {
                    return rejected("active queue item cannot be removed");
                }
            }
            // Canonical queue order makes the durable set deterministic while
            // retaining every unselected item's relative position.
            let item_ids = state
                .durable
                .queue
                .iter()
                .filter(|item| requested.contains(&item.id))
                .map(|item| item.id)
                .collect();
            let mut applied = Applied::accepted();
            applied
                .durable
                .push(DurableDelta::QueueItemsRemoved { item_ids });
            Ok(applied)
        }
        QueueCommand::ReorderPending { pending_order } => {
            if let Err(reason) =
                crate::state::validate_pending_order(&state.durable.queue, &pending_order)
            {
                return rejected(reason);
            }
            let current_order = state
                .durable
                .queue
                .iter()
                .filter(|item| matches!(item.state, QueueItemState::Queued))
                .map(|item| item.id)
                .collect::<Vec<_>>();
            if current_order == pending_order {
                return Ok(Applied::accepted());
            }
            let mut applied = Applied::accepted();
            applied
                .durable
                .push(DurableDelta::QueueReordered { pending_order });
            Ok(applied)
        }
        QueueCommand::Clear => {
            if state.session != SessionState::Idle {
                return rejected("queue can only be cleared while idle");
            }
            let item_ids = state
                .durable
                .queue
                .iter()
                .filter(|item| {
                    matches!(
                        item.state,
                        QueueItemState::Queued | QueueItemState::Finished(_)
                    )
                })
                .map(|item| item.id)
                .collect::<Vec<_>>();
            let mut applied = Applied::accepted();
            if !item_ids.is_empty() {
                applied
                    .durable
                    .push(DurableDelta::QueueItemsRemoved { item_ids });
            }
            Ok(applied)
        }
        QueueCommand::ClearCompleted => {
            let item_ids = state
                .durable
                .queue
                .iter()
                .filter(|item| {
                    matches!(&item.state, QueueItemState::Finished(outcome)
                        if !matches!(outcome, ItemOutcome::Failed(_) | ItemOutcome::Incomplete))
                })
                .map(|item| item.id)
                .collect::<Vec<_>>();
            let mut applied = Applied::accepted();
            if !item_ids.is_empty() {
                applied
                    .durable
                    .push(DurableDelta::QueueItemsRemoved { item_ids });
            }
            Ok(applied)
        }
        QueueCommand::Retry { item_id, patch } => {
            if patch.is_some() && state.session != SessionState::Idle {
                return rejected("queue items can only be edited while idle");
            }
            let Some(item) = find_item(state, item_id) else {
                return rejected("queue item does not exist");
            };
            if !matches!(item.state, QueueItemState::Finished(_)) {
                return rejected("only finished items can be retried");
            }
            let patch = patch.unwrap_or_default();
            let operation = patch.operation.unwrap_or(item.operation);
            let intent = patch.intent.unwrap_or(item.intent);
            let output_target = patch
                .output_target
                .unwrap_or_else(|| item.output_target.clone());
            if let Err(reason) = output_target.validate() {
                return rejected(reason);
            }
            let overwrite = patch.overwrite.unwrap_or(item.overwrite);
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::QueueRetried {
                item_id,
                operation,
                intent,
                output_target,
                overwrite,
            });
            Ok(applied)
        }
        QueueCommand::Edit { item_id, patch } => {
            if state.session != SessionState::Idle {
                return rejected("queue items can only be edited while idle");
            }
            let Some(item) = find_item(state, item_id) else {
                return rejected("queue item does not exist");
            };
            if !matches!(item.state, QueueItemState::Queued) {
                return rejected("only queued items can be edited");
            }
            let operation = patch.operation.unwrap_or(item.operation);
            let intent = patch.intent.unwrap_or(item.intent);
            let output_target = patch
                .output_target
                .unwrap_or_else(|| item.output_target.clone());
            if let Err(reason) = output_target.validate() {
                return rejected(reason);
            }
            let overwrite = patch.overwrite.unwrap_or(item.overwrite);
            if operation == item.operation
                && intent == item.intent
                && output_target == item.output_target
                && overwrite == item.overwrite
            {
                return Ok(Applied::accepted());
            }
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::QueueEdited {
                item_id,
                operation,
                intent,
                output_target,
                overwrite,
            });
            Ok(applied)
        }
    }
}

struct QueueAdds {
    accepted: Vec<QueueItem>,
    skipped: Vec<(SkipReason, u32)>,
}

impl QueueAdds {
    fn added(&self) -> u32 {
        u32::try_from(self.accepted.len()).unwrap_or(u32::MAX)
    }
}

/// Allocates ids only for accepted requests; any batch-wide rejection,
/// including id exhaustion, consumes none.
fn plan_queue_adds(
    state: &AppState,
    requests: Vec<QueueAddRequest>,
) -> Result<QueueAdds, &'static str> {
    // One item per path: a path re-add is only meaningful once the standing
    // item is finished. Changing an item's operation is Edit's job, not a
    // second add's.
    let mut queued: BTreeSet<PathBuf> = state
        .durable
        .queue
        .iter()
        .filter(|item| !matches!(item.state, QueueItemState::Finished(_)))
        .map(|item| item.input.clone())
        .collect();
    let mut adds = QueueAdds {
        accepted: Vec::new(),
        skipped: Vec::new(),
    };
    let mut next_id = state.durable.queue_item_id_high_water;
    for request in requests {
        request.output_target.validate()?;
        let skip = if !request.persistable() {
            Some(SkipReason::PathNotPersistable)
        } else if queued.contains(&request.input) {
            Some(SkipReason::AlreadyQueued)
        } else {
            request.path_hash.as_ref().and_then(|path_hash| {
                evaluate_enqueue(
                    &state.durable,
                    path_hash,
                    request.identity.as_ref(),
                    request.timestamp_reliability,
                    request.operation,
                    request.intent,
                )
            })
        };
        if let Some(reason) = skip {
            count_skip(&mut adds.skipped, reason);
            continue;
        }
        let id = QueueItemId::next_after(next_id)?;
        next_id = id.0;
        queued.insert(request.input.clone());
        adds.accepted.push(QueueItem {
            id,
            input: request.input,
            operation: request.operation,
            intent: request.intent,
            output_target: request.output_target,
            overwrite: request.overwrite,
            state: QueueItemState::Queued,
        });
    }
    Ok(adds)
}

fn count_skip(skipped: &mut Vec<(SkipReason, u32)>, reason: SkipReason) {
    if let Some((_, count)) = skipped.iter_mut().find(|(existing, _)| *existing == reason) {
        *count = count.saturating_add(1);
    } else {
        skipped.push((reason, 1));
    }
}

fn tools_transition(state: &AppState, next: ToolAvailability) -> Result<Applied, Rejection> {
    let mut applied = Applied::accepted();
    if state.tools != next {
        applied.ephemeral.push(EphemeralDelta::ToolsChanged(next));
    }
    Ok(applied)
}

fn apply_history(state: &AppState, command: HistoryCommand) -> Result<Applied, Rejection> {
    match command {
        HistoryCommand::Import { records } => {
            if let Some(reason) = records
                .iter()
                .find_map(|(_, record)| record.validate().err())
            {
                return rejected(format!("invalid imported history: {reason}"));
            }
            let mut applied = Applied::accepted();
            let mut known: std::collections::BTreeSet<ImportPath> = state
                .durable
                .parked
                .keys()
                .cloned()
                .chain(state.durable.adopted_imports.iter().cloned())
                .collect();
            let mut fresh: Vec<(ImportPath, ImportedHistoryRecord)> = Vec::new();
            let mut skipped: u32 = 0;
            for (import_path, parked) in records {
                if known.contains(&import_path) {
                    skipped = skipped.saturating_add(1);
                } else {
                    known.insert(import_path.clone());
                    fresh.push((import_path, parked));
                }
            }
            let parked = u32::try_from(fresh.len()).unwrap_or(u32::MAX);
            if !fresh.is_empty() {
                applied
                    .durable
                    .push(DurableDelta::HistoryImported { records: fresh });
            }
            applied.reply = SuccessReply::Imported { parked, skipped };
            Ok(applied)
        }
    }
}

fn apply_session(state: &AppState, command: SessionCommand) -> Result<Applied, Rejection> {
    match command {
        SessionCommand::Start if state.session == SessionState::Idle => {
            if state.durable.has_active_item() {
                return rejected("an interrupted run must settle before the queue can start");
            }
            if let Some(summary) = state.tools.blocking_summary() {
                return rejected(format!("media tools are unavailable: {summary}"));
            }
            let mut applied = Applied::accepted();
            applied
                .ephemeral
                .push(EphemeralDelta::SessionChanged(SessionState::Running));
            // A new session starts its aggregates from zero; the previous
            // session's totals are display state, not history.
            applied.ephemeral.push(EphemeralDelta::SessionAggregates(
                SessionAggregates::default(),
            ));
            applied.effects.push(Effect::StartWorker);
            Ok(applied)
        }
        SessionCommand::Start => rejected("session is already active"),
        SessionCommand::StopAfterCurrent if state.session == SessionState::Running => {
            let mut applied = Applied::accepted();
            applied.ephemeral.push(EphemeralDelta::SessionChanged(
                SessionState::StopAfterCurrent,
            ));
            Ok(applied)
        }
        SessionCommand::StopAfterCurrent => rejected("session is not running"),
        SessionCommand::ForceStop
            if matches!(
                state.session,
                SessionState::Running | SessionState::StopAfterCurrent
            ) =>
        {
            let mut applied = Applied::accepted();
            applied
                .ephemeral
                .push(EphemeralDelta::SessionChanged(SessionState::ForceStopping));
            applied.effects.push(Effect::KillActiveRun {
                run_id: active_run(state),
            });
            Ok(applied)
        }
        SessionCommand::ForceStop => rejected("session is not running"),
    }
}

fn apply_worker(state: &AppState, command: WorkerCommand) -> Result<Applied, Rejection> {
    match command {
        WorkerCommand::ReserveNext => {
            if state.closing || state.session != SessionState::Running {
                return rejected("session is not accepting another claim");
            }
            if active_run(state).is_some() {
                return rejected("another queue item is active");
            }
            let Some(item) = state
                .durable
                .queue
                .iter()
                .find(|item| matches!(item.state, QueueItemState::Queued))
            else {
                let mut applied = Applied::accepted();
                applied.reply = SuccessReply::Reserved(None);
                return Ok(applied);
            };
            let (claim_id, run_id) = match state.durable.next_runtime_ids() {
                Ok(ids) => ids,
                Err(reason) => return rejected(reason),
            };
            let job = ReservedJob {
                item_id: item.id,
                claim_id,
                run_id,
                input: item.input.clone(),
                operation: item.operation,
                intent: item.intent,
                output_target: item.output_target.clone(),
            };
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::ItemReserved {
                job: Box::new(job.clone()),
            });
            applied.reply = SuccessReply::Reserved(Some(Box::new(job)));
            Ok(applied)
        }
        WorkerCommand::PrepareReserved {
            item_id,
            claim_id,
            run_id,
            observation,
            import_paths,
        } => {
            let Some(item) = find_item(state, item_id) else {
                return rejected("queue item does not exist");
            };
            if !matches!(
                item.state,
                QueueItemState::Reserved {
                    claim_id: current_claim,
                    run_id: current_run,
                } if current_claim == claim_id && current_run == run_id
            ) {
                return rejected("worker preparation has a stale reservation");
            }
            let content_key = observation
                .as_ref()
                .map(|observed| observed.binding.content_key.clone());
            let record = content_key
                .as_ref()
                .and_then(|key| state.durable.records.get(key));
            // The claim's decode mode follows the observed codec; without an
            // observation there is no codec to pick a decoder for.
            let execution = match compose_execution(
                &state.execution,
                &state.tools,
                &state.settings,
                item.overwrite,
                observation
                    .as_ref()
                    .map(|observed| &observed.metadata.codec),
            ) {
                Ok(execution) => execution,
                Err(unavailable) => {
                    return rejected(format!(
                        "cannot compose claim execution: {}",
                        unavailable.summary()
                    ));
                }
            };
            // Compute import effects before selecting the action: replay
            // validation recomputes that action after these deltas fold, so
            // the live decision must observe the same post-adoption record.
            let prepared_imports = prepare_import_adoptions(
                &state.durable,
                observation.as_deref(),
                &import_paths,
                content_key.as_ref(),
                record,
            );
            let record_for_action = prepared_imports.effective_record.as_ref().or(record);
            let metadata = observation
                .as_ref()
                .map(|observed| &observed.metadata)
                .or_else(|| record_for_action.map(|known| &known.metadata));
            let action = select_job_action(
                metadata,
                record_for_action,
                item.operation,
                item.intent,
                &execution,
            );
            let spec = JobSpec {
                item_id,
                claim_id,
                run_id,
                input: item.input.clone(),
                source: observation.as_deref().map(crate::PreparedSource::from),
                operation: item.operation,
                intent: item.intent,
                output_target: item.output_target.clone(),
                execution,
                action,
            };
            let mut applied = Applied::accepted();
            if let Some(observation) = observation {
                let path_changed = state
                    .durable
                    .paths
                    .get(&observation.path_hash)
                    .is_none_or(|binding| binding != &observation.binding);
                let record_changed = state
                    .durable
                    .records
                    .get(&observation.binding.content_key)
                    .is_none_or(|record| record.metadata != observation.metadata);
                if path_changed || record_changed {
                    applied
                        .durable
                        .push(DurableDelta::MediaObserved { observation });
                }
                // The adoption deltas land AFTER MediaObserved so the
                // content record exists when an adoption folds.
                applied.durable.extend(prepared_imports.deltas);
            }
            applied.durable.push(DurableDelta::ItemPrepared {
                spec: Box::new(spec.clone()),
            });
            applied.reply = SuccessReply::Claimed(Some(Box::new(ClaimedJob { spec })));
            Ok(applied)
        }
        WorkerCommand::ReleaseReservation {
            item_id,
            claim_id,
            run_id,
        } => {
            if state.session != SessionState::Idle {
                return rejected("reservation release requires idle recovery");
            }
            if let Err(reason) = validate_reservation(&state.durable, item_id, claim_id, run_id) {
                return rejected(reason);
            }
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::ReservationReleased {
                item_id,
                claim_id,
                run_id,
            });
            Ok(applied)
        }
        WorkerCommand::AbandonReservation {
            item_id,
            claim_id,
            run_id,
            at,
            disposition,
        } => {
            if let Err(reason) = validate_reservation(&state.durable, item_id, claim_id, run_id) {
                return rejected(reason);
            }
            let outcome = disposition.into_outcome();
            if state.closing && matches!(outcome, ItemOutcome::Stopped) {
                let mut applied = Applied::accepted();
                applied.durable.push(DurableDelta::ReservationReleased {
                    item_id,
                    claim_id,
                    run_id,
                });
                return Ok(applied);
            }
            if matches!(outcome, ItemOutcome::Stopped)
                && state.session != SessionState::ForceStopping
            {
                return rejected("stopped outcome requires a user force stop");
            }
            if let Err(reason) = validate_reservation_outcome(&outcome) {
                return rejected(reason);
            }
            let mut applied = Applied::accepted();
            let mut aggregates = state.aggregates;
            aggregates.absorb(&outcome, &[]);
            applied
                .ephemeral
                .push(EphemeralDelta::SessionAggregates(aggregates));
            applied.durable.push(DurableDelta::ItemFinished {
                item_id,
                claim_id,
                run_id,
                outcome,
                at,
                phase_spans: Vec::new(),
            });
            Ok(applied)
        }
        WorkerCommand::Started {
            item_id,
            claim_id,
            run_id,
            at,
        } => {
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::ItemRunning {
                item_id,
                claim_id,
                run_id,
                at,
            });
            Ok(applied)
        }
        WorkerCommand::Output(output_delta) => {
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::Output(output_delta));
            Ok(applied)
        }
        WorkerCommand::RecordAnalysis {
            item_id,
            claim_id,
            run_id,
            result,
            assessment,
        } => {
            if let Err(reason) = validate_analysis_recorded(
                &state.durable,
                item_id,
                claim_id,
                run_id,
                &result,
                assessment,
            ) {
                return rejected(reason);
            }
            let mut applied = Applied::accepted();
            applied.durable.push(DurableDelta::AnalysisRecorded {
                run_id,
                result,
                assessment,
            });
            Ok(applied)
        }
        WorkerCommand::Terminal {
            item_id,
            claim_id,
            run_id,
            outcome,
            at,
            phase_spans,
            final_telemetry,
        } => {
            if matches!(outcome, ItemOutcome::Stopped)
                && state.session != SessionState::ForceStopping
            {
                return rejected("stopped outcome requires a user force stop");
            }
            if let Err(reason) =
                validate_prepared_terminal(&state.durable, item_id, claim_id, run_id, &outcome)
            {
                return rejected(reason);
            }
            let mut applied = Applied::accepted();
            if let Some(telemetry) = final_telemetry {
                applied.ephemeral.push(EphemeralDelta::Telemetry(telemetry));
            }
            applied
                .ephemeral
                .push(EphemeralDelta::TelemetryCleared { run_id });
            let mut aggregates = state.aggregates;
            aggregates.absorb(&outcome, &phase_spans);
            applied
                .ephemeral
                .push(EphemeralDelta::SessionAggregates(aggregates));
            applied.durable.push(DurableDelta::ItemFinished {
                item_id,
                claim_id,
                run_id,
                outcome,
                at,
                phase_spans,
            });
            Ok(applied)
        }
        WorkerCommand::Finished => {
            if active_run(state).is_some() {
                return rejected("worker cannot finish while an item is active");
            }
            if state.session == SessionState::Idle {
                return Ok(Applied::accepted());
            }
            let mut applied = Applied::accepted();
            applied
                .ephemeral
                .push(EphemeralDelta::SessionChanged(SessionState::Idle));
            Ok(applied)
        }
        WorkerCommand::Crashed { message } => {
            let mut applied = Applied::accepted();
            applied
                .ephemeral
                .push(EphemeralDelta::WorkerCrashed { message });
            applied.effects.push(Effect::StopDriver);
            Ok(applied)
        }
    }
}

pub(crate) fn validate_terminal_evidence(
    run: &ConversionRun,
    output: Option<&crate::OutputTransaction>,
    outcome: &ItemOutcome,
) -> Result<(), &'static str> {
    if output.is_some_and(|transaction| !transaction.is_settled()) {
        return Err("output transaction is not settled");
    }
    if let Some(crate::OutputState::Retained { artifact }) =
        output.map(|transaction| &transaction.state)
        && !matches!(outcome, ItemOutcome::Failed(facts)
            if facts.kind == crate::FailureKind::SourceConflict { assessment: artifact.assessment })
    {
        return Err("retained output requires the matching source-conflict outcome");
    }
    match outcome {
        ItemOutcome::Analyzed => {
            if !matches!(run.spec.action, JobAction::Analyze { .. })
                || run.analysis.is_none()
                || output.is_some()
            {
                return Err("analyzed outcome is incompatible with the run state");
            }
        }
        ItemOutcome::Converted(evidence) => {
            if !matches!(run.spec.action, JobAction::Encode { .. }) || run.analysis.is_none() {
                return Err("converted outcome requires a converted run with durable analysis");
            }
            if run.started_at.is_none() {
                return Err("successful outcome requires a started run");
            }
            if matches!(evidence, CompletionEvidence::LiveRemux { .. }) {
                return Err("converted outcome cannot carry remux evidence");
            }
            validate_completion_sizes(output, evidence)?;
        }
        ItemOutcome::Remuxed(evidence) => {
            if !matches!(run.spec.action, JobAction::Remux) || run.analysis.is_some() {
                return Err("remuxed outcome requires a remux run without analysis");
            }
            if run.started_at.is_none() {
                return Err("successful outcome requires a started run");
            }
            if matches!(evidence, CompletionEvidence::LiveEncode { .. }) {
                return Err("remuxed outcome cannot carry encode evidence");
            }
            validate_completion_sizes(output, evidence)?;
        }
        ItemOutcome::NotWorthwhile {
            attempts,
            assessment,
        } => {
            if *assessment != crate::SourceAssessment::Matched || run.spec.source.is_none() {
                return Err("not-worthwhile outcome requires a matching source assessment");
            }
            if run.analysis.is_some() || output.is_some() {
                return Err("not-worthwhile outcome cannot retain analysis or output state");
            }
            let execution = &run.spec.execution;
            if attempts.is_empty()
                || attempts.iter().any(|attempt| {
                    attempt.target > execution.requested_target
                        || attempt.target < execution.fallback_floor
                        || attempt
                            .last_measurement
                            .as_ref()
                            .is_some_and(|measurement| {
                                measurement.validate(execution.profile.metric).is_err()
                            })
                })
            {
                return Err("not-worthwhile attempts are inconsistent with the claimed job");
            }
        }
        ItemOutcome::Skipped { reason } => match reason {
            crate::SkipReason::LowResolution { .. }
            | crate::SkipReason::AlreadyAv1Matroska
            | crate::SkipReason::NotWorthwhile { .. }
            | crate::SkipReason::ProbableDuplicate { .. } => {
                if !matches!(&run.spec.action, JobAction::Skip { reason: expected } if expected == reason)
                    || run.analysis.is_some()
                    || output.is_some()
                {
                    return Err("policy skip does not match the prepared job");
                }
            }
            crate::SkipReason::OutputExists => {
                if !run.spec.action.produces_output() || output.is_some() {
                    return Err("output-exists skip is incompatible with the run state");
                }
            }
            crate::SkipReason::AlreadyConverted { .. }
            | crate::SkipReason::AlreadyQueued
            | crate::SkipReason::PathNotPersistable => {
                return Err("enqueue-time skip reasons are never terminal outcomes");
            }
        },
        ItemOutcome::Failed(facts) => {
            facts.validate()?;
            if facts.unqualified_search.is_some() && (run.analysis.is_some() || output.is_some()) {
                return Err(
                    "unqualified search cannot follow a qualified search or started output",
                );
            }
            if matches!(facts.kind, crate::FailureKind::OutputConflict)
                && !output.is_some_and(|transaction| {
                    matches!(transaction.state, crate::OutputState::Conflict { .. })
                })
            {
                return Err("output-conflict failure requires a conflicted output transaction");
            }
        }
        ItemOutcome::Stopped | ItemOutcome::Incomplete => {
            if output.is_some_and(|transaction| {
                !matches!(transaction.state, crate::OutputState::Abandoned)
            }) {
                return Err("interrupted outcome requires absent or abandoned output");
            }
        }
    }
    Ok(())
}

fn validate_completion_sizes(
    output: Option<&crate::OutputTransaction>,
    evidence: &CompletionEvidence,
) -> Result<(), &'static str> {
    let transaction = output.ok_or("successful outcome requires a settled output")?;
    let artifact = transaction
        .settled_identity()
        .ok_or("successful outcome requires a settled output")?;
    let (input_size, output_size) = match evidence {
        CompletionEvidence::LiveEncode {
            input_size,
            output_size,
            ..
        }
        | CompletionEvidence::LiveRemux {
            input_size,
            output_size,
        } => (*input_size, *output_size),
        CompletionEvidence::RecoveredAtStartup => return Ok(()),
    };
    if input_size != transaction.input_identity.size || output_size != artifact.destructive.size {
        return Err("completion measurements disagree with the settled output");
    }
    Ok(())
}

fn find_item(state: &AppState, item_id: QueueItemId) -> Option<&QueueItem> {
    state.durable.queue.iter().find(|item| item.id == item_id)
}

fn active_run(state: &AppState) -> Option<RunId> {
    state
        .durable
        .queue
        .iter()
        .find_map(|item| match item.state {
            QueueItemState::Claimed { run_id, .. } | QueueItemState::Running { run_id, .. } => {
                Some(run_id)
            }
            QueueItemState::Reserved { run_id, .. } => Some(run_id),
            QueueItemState::Queued | QueueItemState::Finished(_) => None,
        })
}

pub(crate) fn validate_started(
    state: &crate::DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> Result<(), &'static str> {
    let matches_claim = state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(
                item.state,
                QueueItemState::Claimed {
                    claim_id: current_claim,
                    run_id: current_run,
                } if current_claim == claim_id && current_run == run_id
            )
    });
    let matches_run = state.conversion_runs.get(&run_id).is_some_and(|run| {
        run.spec.run_id == run_id
            && run.spec.item_id == item_id
            && run.spec.claim_id == claim_id
            && run.outcome.is_none()
            && run.started_at.is_none()
    });
    if !matches_claim || !matches_run {
        return Err("running transition has a stale claim");
    }
    Ok(())
}

pub(crate) fn validate_analysis_recorded(
    state: &crate::DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    result: &AnalysisResult,
    assessment: crate::SourceAssessment,
) -> Result<(), &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("analysis references a missing run");
    };
    if !prepared_claim_is_active(state, item_id, claim_id, run_id)
        || run.spec.item_id != item_id
        || run.spec.claim_id != claim_id
        || run.spec.run_id != run_id
        || run.outcome.is_some()
    {
        return Err("analysis transition has a stale claim");
    }
    if run.analysis.is_some() {
        return Err("analysis is already recorded");
    }
    if run
        .spec
        .content_key()
        .is_some_and(|key| !state.records.contains_key(key))
    {
        return Err("analysis content record is missing");
    }
    run.validate_analysis(result, assessment)
}

/// A prepared claim stays active from `ItemPrepared` through `ItemFinished`;
/// worker events for a run outside that window are stale at both the live
/// and replay boundaries.
fn prepared_claim_is_active(
    state: &crate::DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> bool {
    state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(item.state,
        QueueItemState::Claimed { claim_id: current_claim, run_id: current_run }
        | QueueItemState::Running { claim_id: current_claim, run_id: current_run }
        if current_claim == claim_id && current_run == run_id)
    })
}

pub(crate) fn validate_reservation(
    state: &crate::DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> Result<(), &'static str> {
    if !state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(item.state,
        QueueItemState::Reserved { claim_id: current_claim, run_id: current_run }
        if current_claim == claim_id && current_run == run_id)
    }) || state.conversion_runs.contains_key(&run_id)
        || state.outputs.contains_key(&run_id)
    {
        return Err("reservation transition has a stale or prepared claim");
    }
    Ok(())
}

pub(crate) fn validate_reservation_outcome(outcome: &ItemOutcome) -> Result<(), &'static str> {
    match outcome {
        ItemOutcome::Stopped => Ok(()),
        ItemOutcome::Failed(facts) => {
            if !matches!(facts.kind, crate::FailureKind::Internal) {
                return Err("reservation failure requires internal failure facts");
            }
            facts.validate()
        }
        _ => Err("reservation terminal requires stop or preparation failure"),
    }
}

pub(crate) fn validate_prepared_terminal(
    state: &crate::DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    outcome: &ItemOutcome,
) -> Result<(), &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("terminal transition references a missing run");
    };
    if !prepared_claim_is_active(state, item_id, claim_id, run_id)
        || run.spec.item_id != item_id
        || run.spec.claim_id != claim_id
        || run.spec.run_id != run_id
    {
        return Err("terminal transition has a stale claim");
    }
    if run.outcome.is_some() {
        return Err("run already has a terminal outcome");
    }
    validate_terminal_evidence(run, state.outputs.get(&run_id), outcome)
}

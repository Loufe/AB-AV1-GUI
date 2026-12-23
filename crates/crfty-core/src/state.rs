use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisAttempt, AnalysisResult, AnalysisSnapshot, ContentKey, Crf, DecodeMode, DurationMs,
    ExecutionSettings, FailureFacts, FileRecord, HardwareDecoder, JobParameters, JobPhase, JobSpec,
    MeasuredSizes, MediaObservation, OutputDelta, PathBinding, PathHash, QualityScore,
    QualityTarget, ReservedJob, Settings, TerminalSkipReason, ToolRevisions, UnixMillis, Verdict,
    VerdictKind, phase_duration,
};

macro_rules! numeric_id {
    ($name:ident) => {
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        pub struct $name(pub u64);
    };
}

numeric_id!(QueueItemId);
numeric_id!(ClaimId);
numeric_id!(RunId);
numeric_id!(JournalSequence);
numeric_id!(ExecutionSlotId);

impl ExecutionSlotId {
    /// The first local execution slot, available even in a single-slot session.
    pub const LOCAL: Self = Self(0);
    /// Slots 0 and 1 are reserved for local runtimes, even on a single-slot host.
    pub const FIRST_REMOTE: Self = Self(2);

    #[must_use]
    pub const fn is_remote(self) -> bool {
        self.0 >= Self::FIRST_REMOTE.0
    }
}

impl QueueItemId {
    pub(crate) fn next_after(high_water: u64) -> Result<Self, &'static str> {
        high_water
            .checked_add(1)
            .filter(|id| *id <= DurableState::MAX_QUEUE_AND_RUNTIME_ID)
            .map(Self)
            .ok_or("queue item id space is exhausted")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: QueueItemId,
    /// Latest prepared run. A retry keeps its output visible until a new
    /// preparation supersedes it, even if a reservation is released.
    pub last_run: Option<RunId>,
    pub input: PathBuf,
    pub parameters: JobParameters,
    pub state: QueueItemState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueueItemState {
    Queued,
    Reserved {
        claim_id: ClaimId,
        run_id: RunId,
        pending_index: usize,
    },
    Claimed {
        claim_id: ClaimId,
        run_id: RunId,
    },
    Running {
        claim_id: ClaimId,
        run_id: RunId,
    },
    Finished(ItemOutcome),
}

impl QueueItemState {
    #[must_use]
    pub const fn active_run_id(&self) -> Option<RunId> {
        match *self {
            Self::Reserved { run_id, .. }
            | Self::Claimed { run_id, .. }
            | Self::Running { run_id, .. } => Some(run_id),
            Self::Queued | Self::Finished(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemOutcome {
    Analyzed,
    Converted(EncodeCompletion),
    Remuxed(RemuxCompletion),
    /// Reached only when the source matched across every attempt; a changed
    /// source ends the search as a source-conflict failure instead.
    NotWorthwhile {
        attempts: Vec<AnalysisAttempt>,
    },
    Stopped,
    Incomplete,
    Skipped {
        reason: TerminalSkipReason,
    },
    Failed(FailureFacts),
}

/// A live encode carries verified byte sizes and the decoder that completed
/// the encode. Startup recovery establishes success from durable output facts.
///
/// ```compile_fail,E0308
/// use crfty_core::{ItemOutcome, RemuxCompletion};
///
/// let outcome = ItemOutcome::Converted(RemuxCompletion::LiveRemux {
///     input_size: 100,
///     output_size: 70,
/// });
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EncodeCompletion {
    LiveEncode {
        input_size: u64,
        output_size: u64,
        /// The actual decoder can differ from the analysis profile after a
        /// hardware-to-software retry.
        encode_decode: DecodeMode,
    },
    RecoveredAtStartup,
}

/// A live remux carries verified byte sizes. Startup recovery establishes
/// success from durable output facts.
///
/// ```compile_fail,E0308
/// use crfty_core::{DecodeMode, EncodeCompletion, ItemOutcome};
///
/// let outcome = ItemOutcome::Remuxed(EncodeCompletion::LiveEncode {
///     input_size: 100,
///     output_size: 70,
///     encode_decode: DecodeMode::Software,
/// });
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RemuxCompletion {
    LiveRemux { input_size: u64, output_size: u64 },
    RecoveredAtStartup,
}

impl ItemOutcome {
    /// The size pair reported by live completion.
    pub(crate) fn live_sizes(&self) -> Option<MeasuredSizes> {
        match self {
            Self::Converted(EncodeCompletion::LiveEncode {
                input_size,
                output_size,
                ..
            })
            | Self::Remuxed(RemuxCompletion::LiveRemux {
                input_size,
                output_size,
            }) => Some(MeasuredSizes {
                input: *input_size,
                output: *output_size,
            }),
            Self::Converted(EncodeCompletion::RecoveredAtStartup)
            | Self::Remuxed(RemuxCompletion::RecoveredAtStartup)
            | Self::Analyzed
            | Self::NotWorthwhile { .. }
            | Self::Stopped
            | Self::Incomplete
            | Self::Skipped { .. }
            | Self::Failed(_) => None,
        }
    }
}

/// How long one job phase ran, measured monotonically by the worker and
/// delivered in the lossless terminal command — telemetry is never a durable
/// source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseSpan {
    pub phase: JobPhase,
    pub duration: DurationMs,
}

/// Rolling per-session outcome counters and byte totals. Ephemeral state:
/// zeroed when a session starts, updated as items finish, never journaled and
/// excluded from the app snapshot. The desktop reads the latest event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SessionAggregates {
    pub runs: crate::RunTotals,
    pub input_bytes: u64,
    pub output_bytes: u64,
    pub encode_duration_ms: u64,
}

impl SessionAggregates {
    /// Folds one finished item in. Byte totals come only from live evidence —
    /// a crash-recovered success measured nothing — and the encode duration
    /// sums the `Encoding` phase spans.
    pub fn absorb(&mut self, outcome: &ItemOutcome, phase_spans: &[PhaseSpan]) {
        self.runs.count(outcome);
        if let Some(sizes) = outcome.live_sizes() {
            self.input_bytes = self.input_bytes.saturating_add(sizes.input);
            self.output_bytes = self.output_bytes.saturating_add(sizes.output);
        }
        if let Some(encoding) = phase_duration(phase_spans, JobPhase::Encoding) {
            self.encode_duration_ms = self.encode_duration_ms.saturating_add(encoding.0);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionRun {
    pub spec: JobSpec,
    /// The analysis the job selected for reuse, or the one this run's search
    /// recorded. Either way its source matched across the search: a changed
    /// source never publishes an analysis.
    pub analysis: Option<AnalysisResult>,
    pub stage: RunStage,
}

/// Where a prepared run stands. Each stage owns exactly the facts that
/// exist once the run reaches it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStage {
    Claimed,
    Running { started_at: UnixMillis },
    Finished(FinishedRun),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedRun {
    /// Mirrors the owning queue item's `QueueItemState::Finished(outcome)`;
    /// both are written by the single `DurableDelta::ItemFinished` fold arm.
    /// The run keeps its own copy because it outlives the queue item (items
    /// can be removed once finished). Projections must not let the two
    /// diverge.
    pub outcome: ItemOutcome,
    /// Absent when the run ended before its process started.
    pub started_at: Option<UnixMillis>,
    pub finished_at: UnixMillis,
    pub phase_spans: Vec<PhaseSpan>,
}

impl ConversionRun {
    #[must_use]
    pub const fn finished(&self) -> Option<&FinishedRun> {
        match &self.stage {
            RunStage::Finished(finished) => Some(finished),
            RunStage::Claimed | RunStage::Running { .. } => None,
        }
    }

    #[must_use]
    pub const fn outcome(&self) -> Option<&ItemOutcome> {
        match self.finished() {
            Some(finished) => Some(&finished.outcome),
            None => None,
        }
    }

    #[must_use]
    pub const fn started_at(&self) -> Option<UnixMillis> {
        match &self.stage {
            RunStage::Claimed => None,
            RunStage::Running { started_at } => Some(*started_at),
            RunStage::Finished(finished) => finished.started_at,
        }
    }

    pub(crate) fn validate_analysis(&self, result: &AnalysisResult) -> Result<(), &'static str> {
        if self.spec.source.is_none() {
            return Err("reusable analysis requires a prepared source");
        }
        if !matches!(
            self.spec.action,
            crate::JobAction::Analyze { .. } | crate::JobAction::Encode { .. }
        ) {
            return Err("run action cannot record reusable analysis");
        }
        if let Some(selected) = self.spec.action.selected_analysis() {
            if selected != result {
                return Err("run analysis differs from the selected analysis");
            }
            selected.validate_reusable_for(&self.spec.execution)
        } else {
            if result.measurement.background_cores != self.spec.background_cores {
                return Err("search CPU limit differs from the prepared job");
            }
            result.validate_for(&self.spec.execution)
        }
    }

    /// The run-local half of the `ItemFinished` fold; validation applies it
    /// to a copy so the terminal observation is checked before any mutation.
    pub(crate) fn finish(
        &mut self,
        outcome: &ItemOutcome,
        at: UnixMillis,
        phase_spans: &[PhaseSpan],
    ) {
        self.stage = RunStage::Finished(FinishedRun {
            outcome: outcome.clone(),
            started_at: self.started_at(),
            finished_at: at,
            phase_spans: phase_spans.to_vec(),
        });
    }

    /// The content key of the output this run produced. Only a converted or
    /// remuxed run produced one, and its settled output transaction is the
    /// single record of it: a finished run's transaction never changes again.
    #[must_use]
    pub fn output_content_key<'a>(
        &self,
        output: Option<&'a crate::OutputTransaction>,
    ) -> Option<&'a ContentKey> {
        match self.outcome()? {
            ItemOutcome::Converted(_) | ItemOutcome::Remuxed(_) => output?
                .settled_identity()
                .map(|artifact| &artifact.content_key),
            ItemOutcome::Analyzed
            | ItemOutcome::NotWorthwhile { .. }
            | ItemOutcome::Stopped
            | ItemOutcome::Incomplete
            | ItemOutcome::Skipped { .. }
            | ItemOutcome::Failed(_) => None,
        }
    }

    pub(crate) fn verdict(&self, output: Option<&crate::OutputTransaction>) -> Option<Verdict> {
        let finished = self.finished()?;
        let outcome = &finished.outcome;
        let (input_size, output_size) = outcome.live_sizes().map_or((None, None), |sizes| {
            (Some(sizes.input), Some(sizes.output))
        });
        let kind = match outcome {
            ItemOutcome::Converted(_) => VerdictKind::Converted {
                output_content_key: self.output_content_key(output)?.clone(),
                input_size,
                output_size,
                encoding_time: phase_duration(&finished.phase_spans, JobPhase::Encoding),
                crf: self.analysis.as_ref().map(|found| found.measurement.crf),
                metric: self.spec.execution.profile.metric,
                score: self.analysis.as_ref().map(|found| found.measurement.score),
                target: self.analysis.as_ref().map(|found| found.successful_target),
            },
            ItemOutcome::Remuxed(_) => VerdictKind::Remuxed {
                output_content_key: self.output_content_key(output)?.clone(),
                input_size,
                output_size,
            },
            ItemOutcome::NotWorthwhile { attempts } => VerdictKind::NotWorthwhile {
                best_prediction: crate::AnalysisAttempt::best_prediction(attempts),
                metric: self.spec.execution.profile.metric,
                fallback: self.spec.execution.fallback,
            },
            ItemOutcome::Analyzed
            | ItemOutcome::Stopped
            | ItemOutcome::Incomplete
            | ItemOutcome::Skipped { .. }
            | ItemOutcome::Failed(_) => return None,
        };
        Some(Verdict {
            kind,
            source_run: self.spec.run_id,
            decided_at: finished.finished_at,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalStage {
    Reservation,
    Prepared,
    /// A settled contributor stopped this run. Keep its evidence and
    /// return the row to the pending tail in the same commit.
    WorkerRequeued,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DurableDelta {
    QueueAdded {
        items: Vec<QueueItem>,
    },
    /// One atomic removal set, resolved and validated before journaling.
    QueueItemsRemoved {
        item_ids: Vec<QueueItemId>,
    },
    /// Atomically replaces the order of the complete queued tail. Finished
    /// and active items keep their positions in the frozen prefix.
    QueueReordered {
        pending_order: Vec<QueueItemId>,
    },
    /// A finished item goes around again with the reducer-resolved complete
    /// job parameters: state resets to `Queued` and the item moves to the end of
    /// the queue atomically. The old run's lineage is untouched; fresh
    /// claim/run ids arrive at the next reservation.
    QueueRetried {
        item_id: QueueItemId,
        parameters: JobParameters,
    },
    /// A pending item's resolved job parameters. The
    /// fold stays structural and replay needs no patch semantics.
    QueueEdited {
        item_id: QueueItemId,
        parameters: JobParameters,
    },
    ItemReserved {
        job: Box<ReservedJob>,
    },
    ReservationReleased {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
    },
    MediaObserved {
        observation: Box<MediaObservation>,
    },
    ItemPrepared {
        spec: Box<JobSpec>,
        observation: Option<Box<MediaObservation>>,
    },
    RemoteSettled {
        run_id: RunId,
    },
    ItemRunning {
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        at: UnixMillis,
    },
    AnalysisRecorded {
        /// Other probes that can still claim this content. Replay has no live leases.
        other_probes: BTreeSet<String>,
        at: UnixMillis,
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        result: Box<AnalysisResult>,
    },
    ItemFinished {
        stage: TerminalStage,
        item_id: QueueItemId,
        claim_id: ClaimId,
        run_id: RunId,
        outcome: ItemOutcome,
        at: UnixMillis,
        phase_spans: Vec<PhaseSpan>,
        /// Every quality search this run performed, in order. History keeps
        /// it beside the observation; the fold leaves it out of live state.
        searches: Vec<crate::AttemptTrials>,
    },
    Output(OutputDelta),
}

impl DurableDelta {
    /// A prepared skip changes run totals without producing an observation.
    #[must_use]
    pub fn is_prepared_skip(&self) -> bool {
        matches!(
            self,
            Self::ItemFinished {
                stage: TerminalStage::Prepared,
                outcome: ItemOutcome::Skipped { .. },
                ..
            }
        )
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableState {
    /// Highest durably allocated queue ID, retained after removal.
    pub queue_item_id_high_water: u64,
    /// Highest durably reserved claim or run ID, retained after queue removal.
    pub runtime_id_high_water: u64,
    pub queue: Vec<QueueItem>,
    pub paths: BTreeMap<PathHash, PathBinding>,
    pub records: BTreeMap<ContentKey, FileRecord>,
    pub outputs: BTreeMap<RunId, crate::OutputTransaction>,
    pub conversion_runs: BTreeMap<RunId, ConversionRun>,
    /// Remote processes whose termination is unconfirmed. Source evidence
    /// lives in the run's frozen spec, independent of queue and path edits.
    pub remote_holds: BTreeSet<RunId>,
}

pub(crate) fn runtime_pair_matches(claim_id: ClaimId, run_id: RunId) -> bool {
    run_id.0.is_multiple_of(2) && claim_id.0.checked_add(1) == Some(run_id.0)
}

impl DurableState {
    /// Whether discarding this journal would leave no work in flight and
    /// lose no queue reference to a retained or conflicted output.
    ///
    /// Replay requires every unfinished run to have an active queue item
    /// and every finished run to have settled its output. This bounds the
    /// check to the queue even when the ledger spans years of finished runs.
    #[must_use]
    pub fn journal_settled(&self) -> bool {
        self.remote_holds.is_empty()
            && !self.has_active_item()
            && self
                .queue
                .iter()
                .filter_map(|item| self.outputs.get(&item.last_run?))
                .all(|output| {
                    matches!(output.state, crate::OutputState::Abandoned)
                        || output.settled_identity().is_some()
                })
    }

    #[must_use]
    pub fn has_active_item(&self) -> bool {
        self.active_run_ids().next().is_some()
    }

    pub fn active_run_ids(&self) -> impl Iterator<Item = RunId> {
        self.queue
            .iter()
            .filter_map(|item| item.state.active_run_id())
    }

    #[must_use]
    pub fn can_cancel_run(&self, session: &SessionState, run_id: RunId) -> bool {
        matches!(
            session,
            SessionState::Running | SessionState::StopAfterCurrent
        ) && self
            .conversion_runs
            .get(&run_id)
            .is_some_and(|run| run.finished().is_none())
    }

    pub(crate) fn held_source(&self, spec: &JobSpec) -> Option<RunId> {
        self.remote_holds.iter().copied().find(|id| {
            *id != spec.run_id
                && self
                    .conversion_runs
                    .get(id)
                    .is_some_and(|owner| spec.source_conflicts_with(&owner.spec))
        })
    }

    /// Only the dispatcher knows which rows are temporarily blocked. The
    /// writer resolves those IDs against the current order in one transaction.
    pub(crate) fn next_reservation(
        &self,
        eligible: impl Fn(&QueueItem) -> bool,
    ) -> Result<Option<ReservedJob>, &'static str> {
        let (_, pending) = self.queue.split_at(unassigned_start(&self.queue));
        if pending
            .first()
            .is_some_and(|item| matches!(item.state, QueueItemState::Reserved { .. }))
        {
            return Err("another item is awaiting preparation");
        }
        let Some((pending_index, item)) =
            pending.iter().enumerate().find(|(_, item)| eligible(item))
        else {
            return Ok(None);
        };
        let (claim_id, run_id) = self.next_runtime_ids()?;
        Ok(Some(ReservedJob {
            pending_index,
            item_id: item.id,
            claim_id,
            run_id,
            input: item.input.clone(),
            parameters: item.parameters.clone(),
        }))
    }

    // Journal replay enforces this bound for queue item, claim, and run IDs.
    pub(crate) const MAX_QUEUE_AND_RUNTIME_ID: u64 = (1_u64 << 53) - 1;

    pub(crate) fn next_runtime_ids(&self) -> Result<(ClaimId, RunId), &'static str> {
        let run = self
            .runtime_id_high_water
            .checked_add(2)
            .filter(|id| *id <= Self::MAX_QUEUE_AND_RUNTIME_ID)
            .ok_or("runtime id space is exhausted")?;
        Ok((ClaimId(run - 1), RunId(run)))
    }

    pub(crate) fn validate_runtime_ids(&self) -> Result<(), &'static str> {
        if self.queue_item_id_high_water > Self::MAX_QUEUE_AND_RUNTIME_ID
            || self
                .queue
                .iter()
                .any(|item| item.id.0 == 0 || item.id.0 > self.queue_item_id_high_water)
        {
            return Err("queue item id high-water mark is invalid");
        }
        let mut latest = self
            .queue
            .iter()
            .map(|item| (item.id, None))
            .collect::<HashMap<_, _>>();
        if latest.len() != self.queue.len() {
            return Err("queue item ids are not unique");
        }
        for (id, run) in &self.conversion_runs {
            if run.spec.item_id.0 == 0 || run.spec.item_id.0 > self.queue_item_id_high_water {
                return Err("queue item id high-water mark is invalid");
            }
            if let Some(last) = latest.get_mut(&run.spec.item_id) {
                *last = Some(*id);
            }
        }
        if self
            .queue
            .iter()
            .any(|item| latest.get(&item.id) != Some(&item.last_run))
        {
            return Err("queue item does not reference its latest prepared run");
        }
        let mark = self.runtime_id_high_water;
        let queued = self.queue.iter().filter_map(|item| match item.state {
            QueueItemState::Reserved {
                claim_id, run_id, ..
            }
            | QueueItemState::Claimed { claim_id, run_id }
            | QueueItemState::Running { claim_id, run_id } => Some(claim_id.0.max(run_id.0)),
            QueueItemState::Queued | QueueItemState::Finished(_) => None,
        });
        let runs = self
            .conversion_runs
            .iter()
            .map(|(id, run)| id.0.max(run.spec.claim_id.0).max(run.spec.run_id.0));
        let outputs = self
            .outputs
            .iter()
            .map(|(id, output)| id.0.max(output.run_id.0));
        let verdicts = self
            .records
            .values()
            .filter_map(|record| record.verdict.as_ref().map(|verdict| verdict.source_run.0));
        if mark > Self::MAX_QUEUE_AND_RUNTIME_ID
            || !mark.is_multiple_of(2)
            || queued
                .chain(runs)
                .chain(outputs)
                .chain(verdicts)
                .any(|id| id > mark)
        {
            return Err("runtime id high-water mark is inconsistent with durable identities");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationOrigin {
    Controller,
    Contributor,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppState {
    pub durable: DurableState,
    pub settings: Settings,
    /// Current Analysis read model. Standing and reducer-owned, but never
    /// journaled or included in [`AppSnapshot`].
    pub analysis: AnalysisSnapshot,
    pub session: SessionState,
    /// A stop request authorizes a Stopped report only until this assignment
    /// settles. Recovery has no live cancellation scopes.
    pub cancelled_runs: BTreeMap<RunId, CancellationOrigin>,
    pub closing: bool,
    pub aggregates: SessionAggregates,
    pub telemetry: BTreeMap<RunId, Telemetry>,
    pub tools: ToolAvailability,
    pub tool_discovery_high_water: u64,
    /// Base execution every claim composes from (`compose_execution`).
    /// Process-local configuration: never journaled and never streamed.
    pub execution: ExecutionSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum MediaTool {
    AbAv1,
    Ffmpeg,
    Ffprobe,
}

impl MediaTool {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AbAv1 => "ab-av1",
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }
}

/// Which discovery tier located a tool. Precedence is the environment
/// override, then the Settings path, then the search path. An explicit tier
/// that names something other than a file fails closed instead of falling
/// through, so a deliberate choice is never silently replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ToolSource {
    Environment,
    Settings,
    SearchPath,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocatedTool {
    pub source: ToolSource,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocatedTools {
    pub ab_av1: LocatedTool,
    pub ffmpeg: LocatedTool,
    pub ffprobe: LocatedTool,
}

/// Why one tool could not be located. Paths live only in typed fields so a
/// consumer can show them deliberately; [`Self::summary`] stays path-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ToolLocationFailure {
    EnvironmentPathIsNotAFile { tool: MediaTool, path: PathBuf },
    SettingsPathIsNotAFile { tool: MediaTool, path: PathBuf },
    NotOnSearchPath { tool: MediaTool },
}

impl ToolLocationFailure {
    #[must_use]
    pub const fn tool(&self) -> MediaTool {
        match self {
            Self::EnvironmentPathIsNotAFile { tool, .. }
            | Self::SettingsPathIsNotAFile { tool, .. }
            | Self::NotOnSearchPath { tool } => *tool,
        }
    }

    /// Path-free description, safe for logs and rejection reasons.
    #[must_use]
    pub fn summary(&self) -> String {
        let tool = self.tool().name();
        match self {
            Self::EnvironmentPathIsNotAFile { .. } => {
                format!("the {tool} environment override does not name a file")
            }
            Self::SettingsPathIsNotAFile { .. } => {
                format!("the configured {tool} path does not name a file")
            }
            Self::NotOnSearchPath { .. } => format!("{tool} was not found on the search path"),
        }
    }
}

/// One behaviour the probe exercises on the located tools. Every capability
/// is a real invocation judged by exit status; human-oriented output is
/// carried only as a diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ToolCapability {
    AbAv1Json,
    FfprobeVersion,
    Svtav1Encoder,
    VmafFilter,
}

impl ToolCapability {
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::AbAv1Json => "ab-av1 JSON search protocol",
            Self::FfprobeVersion => "ffprobe version report",
            Self::Svtav1Encoder => "ffmpeg libsvtav1 encoder",
            Self::VmafFilter => "ffmpeg libvmaf filter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ProbeFailure {
    CouldNotRun {
        capability: ToolCapability,
        detail: String,
    },
    TimedOut {
        capability: ToolCapability,
    },
    Unsupported {
        capability: ToolCapability,
        diagnostic: String,
    },
    InvalidVersionDocument {
        detail: String,
    },
}

impl ProbeFailure {
    /// Path-free description, safe for logs and rejection reasons.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::CouldNotRun { capability, detail } => {
                format!(
                    "the {} probe could not run: {detail}",
                    capability.describe()
                )
            }
            Self::TimedOut { capability } => {
                format!("the {} probe timed out", capability.describe())
            }
            Self::Unsupported { capability, .. } => {
                format!(
                    "the located tools do not support the {}",
                    capability.describe()
                )
            }
            Self::InvalidVersionDocument { detail } => {
                format!("ffprobe reported an unreadable version document: {detail}")
            }
        }
    }
}

/// Outcome of the capability probe on the located tools. `Pending` until a
/// session start runs the probe; every session re-probes because the files
/// behind a location can change between sessions. `hardware_decoders` are
/// the decoders the probed FFmpeg offers; claim composition picks from them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ToolVerification {
    Pending,
    Verified {
        revisions: ToolRevisions,
        hardware_decoders: BTreeSet<HardwareDecoder>,
    },
    Failed(ProbeFailure),
}

/// Whether external media tools are usable. Ephemeral: discovery and the
/// probe report filesystem and process facts, never journaled. Defaults to
/// nothing located so media work stays gated until discovery reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ToolAvailability {
    Discovering {
        request: u64,
    },
    Missing {
        failures: Vec<ToolLocationFailure>,
    },
    Located {
        tools: LocatedTools,
        verification: ToolVerification,
    },
}

impl Default for ToolAvailability {
    fn default() -> Self {
        Self::Missing {
            failures: Vec::new(),
        }
    }
}

impl ToolAvailability {
    /// Whether media work cannot proceed; `blocking_summary` explains why.
    #[must_use]
    pub const fn blocks_media_work(&self) -> bool {
        !matches!(self, Self::Located { .. })
    }

    /// Path-free reason media work cannot proceed, or `None` when it can.
    #[must_use]
    pub fn blocking_summary(&self) -> Option<String> {
        match self {
            Self::Discovering { .. } => Some("Checking media tool locations".to_owned()),
            Self::Missing { failures } if failures.is_empty() => {
                Some("media tool discovery has not reported".to_owned())
            }
            Self::Missing { failures } => Some(
                failures
                    .iter()
                    .map(ToolLocationFailure::summary)
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            Self::Located { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub durable: DurableState,
    pub settings: Settings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigDelta {
    SettingsChanged { settings: Settings },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Running,
    StopAfterCurrent,
    ForceStopping,
}

impl SessionState {
    #[must_use]
    pub const fn allows_execution_settings(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Telemetry {
    pub run_id: RunId,
    pub sequence: u64,
    pub phase: JobPhase,
    pub progress: JobProgress,
    /// Smoothed live throughput in hundredths of a frame per second, from the
    /// engine's ~3 s sliding window. Absent until the window has a
    /// sample and for phases with no frame rate (remux); never a sentinel.
    pub fps_centi: Option<u32>,
    /// Estimated milliseconds until the current phase completes, from the
    /// window's progress velocity. Absent during the engine's warm-up and
    /// whenever the remaining work is unknown; never a sentinel.
    pub eta_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobProgress {
    Phase,
    Search {
        target: QualityTarget,
        started_at: Instant,
        last_trial: Option<SearchTrial>,
    },
    OutputPositionMs(u64),
    Transfer {
        received_bytes: u64,
        total_bytes: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchTrial {
    pub completed: usize,
    pub crf: Crf,
    pub vmaf: QualityScore,
}

pub fn fold_config(state: &mut Settings, delta: &ConfigDelta) {
    match delta {
        ConfigDelta::SettingsChanged { settings } => *state = settings.clone(),
    }
}

pub fn fold(state: &mut DurableState, delta: &DurableDelta) {
    match delta {
        DurableDelta::QueueAdded { items } => {
            if let Some(last) = items.last() {
                state.queue_item_id_high_water = last.id.0;
                state.queue.extend(items.iter().cloned());
            }
        }
        DurableDelta::QueueItemsRemoved { item_ids } => {
            let removed = item_ids.iter().copied().collect::<BTreeSet<_>>();
            // A reservation freezes its position among pending rows while the
            // others can be reordered or removed during the input probe.
            if let Some((reserved, pending)) = unassigned(&mut state.queue).split_first_mut()
                && let QueueItemState::Reserved { pending_index, .. } = &mut reserved.state
            {
                *pending_index = pending
                    .iter()
                    .take(*pending_index)
                    .filter(|item| !removed.contains(&item.id))
                    .count();
            }
            state.queue.retain(|item| !removed.contains(&item.id));
        }
        DurableDelta::QueueReordered { pending_order } => {
            reorder_pending(&mut state.queue, pending_order)
        }
        DurableDelta::QueueRetried {
            item_id,
            parameters,
        } => {
            if let Some(item) = requeue(&mut state.queue, *item_id) {
                item.parameters.clone_from(parameters);
            }
        }
        DurableDelta::QueueEdited {
            item_id,
            parameters,
        } => {
            if let Some(item) = state.queue.iter_mut().find(|item| item.id == *item_id) {
                item.parameters.clone_from(parameters);
            }
        }
        DurableDelta::ItemReserved { job } => {
            state.runtime_id_high_water = job.run_id.0;
            if let Some(rows) = unassigned(&mut state.queue).get_mut(..=job.pending_index)
                && let Some(item) = rows.last_mut()
            {
                item.state = QueueItemState::Reserved {
                    claim_id: job.claim_id,
                    run_id: job.run_id,
                    pending_index: job.pending_index,
                };
                rows.rotate_right(1);
            }
        }
        DurableDelta::ReservationReleased { .. } => {
            let tail = unassigned(&mut state.queue);
            if let Some(item) = tail.first_mut()
                && let QueueItemState::Reserved { pending_index, .. } = item.state
            {
                item.state = QueueItemState::Queued;
                if let Some(rows) = tail.get_mut(..=pending_index) {
                    rows.rotate_left(1);
                }
            }
        }
        DurableDelta::MediaObserved { observation } => {
            fold_media_observation(state, observation);
        }
        DurableDelta::RemoteSettled { run_id } => {
            state.remote_holds.remove(run_id);
        }
        DurableDelta::ItemPrepared { spec, observation } => {
            if let Some(observation) = observation {
                fold_media_observation(state, observation);
            }
            if spec.slot.is_remote() {
                state.remote_holds.insert(spec.run_id);
            }
            set_item_state(
                &mut state.queue,
                spec.item_id,
                QueueItemState::Claimed {
                    claim_id: spec.claim_id,
                    run_id: spec.run_id,
                },
            );
            state.conversion_runs.insert(
                spec.run_id,
                ConversionRun {
                    spec: spec.as_ref().clone(),
                    analysis: spec.action.selected_analysis().cloned(),
                    stage: RunStage::Claimed,
                },
            );
        }
        DurableDelta::ItemRunning {
            item_id,
            claim_id,
            run_id,
            at,
        } => {
            set_item_state(
                &mut state.queue,
                *item_id,
                QueueItemState::Running {
                    claim_id: *claim_id,
                    run_id: *run_id,
                },
            );
            if let Some(run) = state.conversion_runs.get_mut(run_id) {
                run.stage = RunStage::Running { started_at: *at };
            }
        }
        DurableDelta::AnalysisRecorded {
            at,
            run_id,
            result,
            other_probes,
            ..
        } => {
            if let Some(run) = state.conversion_runs.get_mut(run_id) {
                run.analysis = Some(result.as_ref().clone());
                if let Some(content_key) = run.spec.content_key()
                    && let Some(record) = state.records.get_mut(content_key)
                {
                    record.record_analysis(result.as_ref().clone(), other_probes);
                    record.last_updated = *at;
                }
            }
        }
        DurableDelta::ItemFinished {
            stage,
            item_id,
            run_id,
            outcome,
            at,
            phase_spans,
            ..
        } => {
            if *stage == TerminalStage::WorkerRequeued {
                requeue(&mut state.queue, *item_id);
            } else {
                set_item_state(
                    &mut state.queue,
                    *item_id,
                    QueueItemState::Finished(outcome.clone()),
                );
            }
            if let Some(run) = state.conversion_runs.get_mut(run_id) {
                run.finish(outcome, *at, phase_spans);
                if let Some(verdict) = run.verdict(state.outputs.get(run_id))
                    && let Some(content_key) = run.spec.content_key()
                    && let Some(record) = state.records.get_mut(content_key)
                {
                    record.verdict = Some(verdict);
                    record.last_updated = *at;
                }
            }
        }
        DurableDelta::Output(delta) => delta.fold_into(&mut state.outputs),
    }
}

fn fold_media_observation(state: &mut DurableState, observation: &MediaObservation) {
    state
        .paths
        .insert(observation.path_hash.clone(), observation.binding.clone());
    state
        .records
        .entry(observation.binding.content_key.clone())
        .and_modify(|record| {
            if record.metadata != observation.metadata {
                record.metadata = observation.metadata.clone();
                record.last_updated = observation.observed_at;
            }
        })
        .or_insert_with(|| FileRecord::new(observation.metadata.clone(), observation.observed_at));
}

fn requeue(queue: &mut Vec<QueueItem>, item_id: QueueItemId) -> Option<&mut QueueItem> {
    let source = queue.iter().position(|item| item.id == item_id)?;
    let mut item = queue.remove(source);
    item.state = QueueItemState::Queued;
    queue.push(item);
    queue.last_mut()
}

/// The lone reservation, if any, sits between dispatched and queued rows.
fn unassigned_start(queue: &[QueueItem]) -> usize {
    queue.partition_point(|item| {
        !matches!(
            item.state,
            QueueItemState::Reserved { .. } | QueueItemState::Queued
        )
    })
}

fn unassigned(queue: &mut [QueueItem]) -> &mut [QueueItem] {
    queue.split_at_mut(unassigned_start(queue)).1
}

fn set_item_state(queue: &mut [QueueItem], item_id: QueueItemId, item_state: QueueItemState) {
    if let Some(item) = queue.iter_mut().find(|item| item.id == item_id) {
        if let QueueItemState::Claimed { run_id, .. } = item_state {
            item.last_run = Some(run_id);
        }
        item.state = item_state;
    }
}

pub(crate) fn validate_pending_order(
    queue: &[QueueItem],
    pending_order: &[QueueItemId],
) -> Result<(), &'static str> {
    let submitted = pending_order.iter().copied().collect::<HashSet<_>>();
    if submitted.len() != pending_order.len() {
        return Err("pending order contains duplicate item ids");
    }

    let mut queued_by_id = HashMap::with_capacity(queue.len());
    let mut pending_count = 0;
    for item in queue {
        let queued = matches!(item.state, QueueItemState::Queued);
        queued_by_id.insert(item.id, queued);
        pending_count += usize::from(queued);
    }
    for item_id in pending_order {
        match queued_by_id.get(item_id) {
            Some(true) => {}
            Some(false) => return Err("pending order contains a non-pending item"),
            None => return Err("pending order contains an unknown item"),
        }
    }

    if pending_order.len() != pending_count {
        return Err("pending order omits a queued item");
    }

    Ok(())
}

fn reorder_pending(queue: &mut Vec<QueueItem>, pending_order: &[QueueItemId]) {
    let mut frozen = Vec::with_capacity(queue.len());
    let mut pending = Vec::with_capacity(pending_order.len());
    let mut positions = HashMap::with_capacity(pending_order.len());
    for item in std::mem::take(queue) {
        if matches!(item.state, QueueItemState::Queued) {
            positions.insert(item.id, pending.len());
            pending.push(Some(item));
        } else {
            frozen.push(item);
        }
    }

    for item_id in pending_order {
        if let Some(item) = positions
            .get(item_id)
            .and_then(|position| pending.get_mut(*position))
            .and_then(Option::take)
        {
            frozen.push(item);
        }
    }
    frozen.extend(pending.into_iter().flatten());
    *queue = frozen;
}

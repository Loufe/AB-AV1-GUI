#![forbid(unsafe_code)]

//! Pure domain logic for CRFty.
//!
//! This crate cannot depend on processes, filesystems, clocks, async runtimes,
//! or user-interface frameworks.

mod analysis;
mod analysis_enqueue;
mod analysis_status;
mod constants;
mod display_name;
mod display_page;
#[cfg(test)]
mod estimation;
mod execution;
mod failure;
mod history_browse;
mod job;
mod journal;
mod media;
mod observation;
mod output;
mod policy;
mod projection;
mod queue_actions;
pub mod queue_projection;
mod reducer;
mod resources;
mod search_ladder;
mod search_trials;
mod settings;
mod skip;
mod state;
mod time;
mod transition;
mod translated;

pub use analysis::{
    AnalysisActivity, AnalysisCommand, AnalysisDelta, AnalysisDiagnosticTail,
    AnalysisDirectoryFailure, AnalysisDisplayText, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowRef,
    AnalysisScanFailure, AnalysisSelection, AnalysisSnapshot, BasicScanDisposition,
    CurrentFileIdentity, DiscoveredEntry, DiscoveredKind, DiscoveryOrigin, FreshnessReason,
    TimestampReliability, fold_analysis,
};
pub(crate) use analysis::{FreshnessDecision, begin_analysis_generation, decide_freshness};
pub(crate) use analysis_enqueue::plan_analysis_enqueue;
pub use analysis_enqueue::{
    AnalysisQueueExclusion, AnalysisQueueFile, AnalysisQueueRequest, AnalysisQueueSummary,
};
pub use analysis_status::{
    ANALYSIS_REFRESH_BATCH_ROWS, AnalysisRowStatus, ApplicableLevel, ConversionSummary,
    HistoricalLevel, ReuseStanding, SearchPrediction,
};
pub(crate) use analysis_status::{
    ScanFacts, project_row_status, refresh_analysis_rows, refresh_scope,
};
pub use display_name::display_file_name;
pub use display_page::{AnalysisFilePage, display_page_offset};
pub use execution::{
    ExecutionUnavailable, VerifiedToolFacts, compose_execution, decoder_candidates,
};
pub use failure::{DIAGNOSTIC_TAIL_MAX_BYTES, DiagnosticTail, FailureFacts, FailureKind};
pub use history_browse::{HistoryBrowseFacts, HistoryOutcome};
pub use job::{
    AnalysisAttempt, AnalysisIntent, AnalysisProfile, AnalysisResult, ClaimedJob, Crf, DecodeMode,
    DecodePreference, ExecutionSettings, FallbackRange, HardwareDecoder, JobAction, JobParameters,
    JobPhase, JobSpec, MetricScore, Operation, OutputTarget, OverwriteDecision, PreparedSource,
    QualityMetric, QualityScore, QualityTarget, ReservedJob, SearchMeasurement, ToolRevisions,
    WorkerArchitecture, WorkerOs, WorkerPlatform,
};
pub use journal::{
    COMPACTION_IDLE_MIN_JOURNAL_BYTES, JOURNAL_SCHEMA_VERSION, JournalEnvelope, JournalReplay,
    JournalRow, compaction_due, compaction_quiescent, encode_record, encode_snapshot, replay,
};
pub use media::{
    AudioCodec, AudioStreamMeta, FileRecord, MediaContainer, MediaObservation, PathBinding,
    PathHash, Verdict, VerdictKind, VideoCodec, VideoMeta,
};
pub(crate) use observation::phase_duration;
pub use observation::{
    DecisiveFact, DecisiveKind, EncodeEvidence, EncodeMeasurement, ImportedFact, ImportedKind,
    MeasuredSizes, NativeObservation, NativeRecording, Observation, ObservationId,
    ObservationPaths, ObservedOutcome, OutputKind, PredictionPair, RateSample, ReductionFact,
    RemoteExecution, RemuxEvidence, RemuxMeasurement, RunTotals, SearchEvidence, SourceAssessment,
    SourceFacts, StatisticsFact, observations, reduction_percent, standing,
};
pub use output::recovery::{
    FileSystemFacts, OutputRecoveryAction, RecoveryConflict, recover_output,
};
pub use output::{
    ArtifactIdentity, ConflictKind, ContentKey, DestructiveIdentity, DestructiveObservation,
    FileSystemId, OutputDelta, OutputState, OutputTransaction, Replacement, RetainedArtifact,
    RetainedLocation,
};
pub use policy::{RowEligibility, permitted_profiles, verdict_applies};
pub(crate) use policy::{evaluate_enqueue, select_job_action};
pub use projection::{ImportedStatistics, StatisticsAccumulator, StatisticsPayload};
pub use queue_actions::{
    ItemActions, QueueActions, RetryAction, StartBlocker, can_remove_selection, item_actions,
    queue_actions,
};
pub(crate) use queue_actions::{
    StartRejection, clears_as_completed, force_stops, is_pending, is_removable, retry_action,
    rewrites_pending_work, start_rejection, stops_after_current,
};
#[cfg(test)]
pub(crate) use reducer::apply;
pub use reducer::{
    Applied, Command, Effect, EphemeralDelta, Preparation, PrepareCommand, QueueAddRequest,
    QueueAddSummary, QueueCommand, QueueItemEdit, Rejection, ReservationDisposition,
    ReservationFilter, SessionCommand, SessionFinish, SettingsCommand, SuccessReply, SystemCommand,
    ToolsCommand, WorkerCommand, apply_with_resources,
};
pub use resources::{ResourceFacts, ResourceIdentity};
pub use search_ladder::SearchLadder;
pub use search_trials::{
    AttemptTerminal, AttemptTrials, MAX_SEARCH_TRIALS, RunTrials, validate_trials,
};
pub use settings::{
    DefaultOutputMode, PrivacySettings, Settings, ToolPathSettings, VideoExtension,
};
pub use skip::{
    MediaSkipReason, PolicySkipReason, QueueAddSkipReason, QueueAdmissionSkipReason, SkipKind,
    TerminalSkipReason,
};
pub use state::{
    AppSnapshot, AppState, CancellationOrigin, ClaimId, ConfigDelta, ConversionRun, DurableDelta,
    DurableState, EncodeCompletion, ExecutionSlotId, FinishedRun, ItemOutcome, JobProgress,
    JournalSequence, LocatedTool, LocatedTools, MediaTool, PhaseSpan, ProbeFailure, QueueItem,
    QueueItemId, QueueItemState, RemuxCompletion, RunId, RunStage, SearchTrial, SessionAggregates,
    SessionState, Telemetry, TerminalStage, ToolAvailability, ToolCapability, ToolLocationFailure,
    ToolSource, ToolVerification, fold, fold_config,
};
pub use time::{DurationMs, FileTimeNs, UnixMillis};
pub use transition::apply_durable_transition;
pub use translated::{
    ImportCandidate, ImportOrigin, ImportPlan, ImportRejection, ImportReport, RecordKey,
    TranslatedId, TranslatedObservation, TranslatedOutcome, TranslatedQuality, TranslatedSource,
    plan_import, validate_import,
};

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
pub use constants::{
    CRF_FIXED_SCALE, DEFAULT_VMAF_TARGET, DISPLAY_PAGE_SIZE, MAX_ENCODING_PRESET,
    MAX_PERCENT_BASIS_POINTS, MAX_VMAF_SCORE, MIN_VMAF_FALLBACK_TARGET, PERCENT_BASIS_POINTS_SCALE,
    VMAF_FALLBACK_STEP, VMAF_SCORE_FIXED_SCALE,
};
pub(crate) use constants::{
    DEFAULT_ENCODING_PRESET, DEFAULT_MAX_ENCODED_PERCENT_BASIS_POINTS, DEFAULT_SAMPLE_DURATION_MS,
};

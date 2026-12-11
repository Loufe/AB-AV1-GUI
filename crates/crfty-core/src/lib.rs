#![forbid(unsafe_code)]

//! Pure domain logic for CRFty.
//!
//! This crate cannot depend on processes, filesystems, clocks, async runtimes,
//! or user-interface frameworks.

mod analysis;
mod analysis_enqueue;
mod analysis_status;
mod constants;
mod estimation;
mod execution;
mod failure;
mod history;
mod history_browse;
mod job;
mod journal;
mod media;
mod observation;
mod output;
mod policy;
mod projection;
mod reducer;
mod settings;
mod state;
mod time;
mod translated;

pub use analysis::{
    AnalysisActivity, AnalysisCommand, AnalysisDelta, AnalysisDiagnosticTail,
    AnalysisDirectoryFailure, AnalysisDisplayText, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowRef,
    AnalysisScanFailure, AnalysisSnapshot, BasicScanDisposition, CurrentFileIdentity,
    FreshnessReason, ObservationStability, TimestampReliability, fold_analysis,
    observation_stability,
};
pub(crate) use analysis::{
    AnalysisMutationError, FreshnessDecision, apply_analysis_mutation, begin_analysis_generation,
    decide_freshness, validate_analysis_mutation,
};
pub(crate) use analysis_enqueue::plan_analysis_enqueue;
pub use analysis_enqueue::{
    AnalysisQueueExclusion, AnalysisQueueFile, AnalysisQueueRequest, AnalysisQueueSelection,
    AnalysisQueueSummary,
};
pub use analysis_status::{
    ANALYSIS_REFRESH_BATCH_ROWS, AnalysisRowStatus, ApplicableLevel, ConversionSummary,
    HistoricalLevel, ReuseStanding, RowEligibility, SearchPrediction,
};
pub(crate) use analysis_status::{
    ScanFacts, project_row_status, refresh_analysis_rows, refresh_scope,
};
pub use estimation::{
    EstimateBasis, EstimateConfidence, EstimationModel, HistoricalTier, ResolutionBucket,
    TimeEstimate,
};
pub use execution::{ExecutionUnavailable, compose_execution, decoder_candidates};
pub use failure::{
    DIAGNOSTIC_TAIL_MAX_BYTES, DiagnosticTail, FailureFacts, FailureKind, UnqualifiedSearch,
};
pub use history_browse::{HistoryBrowseFacts, HistoryOutcome};
pub use job::{
    AnalysisAttempt, AnalysisIntent, AnalysisProfile, AnalysisResult, ClaimedJob, Crf, DecodeMode,
    DecodePreference, ExecutionSettings, HardwareDecoder, JobAction, JobPhase, JobSpec,
    MetricScore, Operation, OutputTarget, OverwriteDecision, PreparedSource, QualityMetric,
    QualityScore, QualityTarget, ReservedJob, SearchMeasurement, ToolRevisions,
};
pub use journal::{
    COMPACTION_IDLE_MIN_JOURNAL_BYTES, DurableBatch, JOURNAL_SCHEMA_VERSION, JournalEnvelope,
    JournalReplay, apply_durable_batch, compaction_due, compaction_quiescent, encode_record,
    encode_snapshot, replay,
};
pub(crate) use media::FileStamp;
pub use media::{
    AudioCodec, AudioStreamMeta, FileRecord, ImportPath, ImportedHistoryRecord, ImportedProvenance,
    MediaContainer, MediaObservation, ParkedStatus, PathBinding, PathHash, Verdict, VerdictKind,
    VideoCodec, VideoMeta,
};
pub(crate) use observation::phase_duration;
pub use observation::{
    DecisiveFact, DecisiveKind, EncodeEvidence, EncodeMeasurement, ImportedFact, ImportedKind,
    MeasuredSizes, NativeObservation, NativeRecording, Observation, ObservationId,
    ObservationPaths, ObservedOutcome, OutputKind, PredictionPair, RateSample, ReductionFact,
    RemuxEvidence, RemuxMeasurement, RunTotals, SearchEvidence, SourceAssessment, SourceFacts,
    StatisticsFact, observations, standing,
};
pub use output::recovery::{
    FileSystemFacts, OutputRecoveryAction, RecoveryConflict, recover_output,
};
pub use output::{
    ArtifactIdentity, ConflictKind, ContentKey, DestructiveIdentity, DestructiveObservation,
    FileSystemId, OutputDelta, OutputState, OutputTransaction, Replacement, RetainedArtifact,
    RetainedLocation,
};
pub(crate) use policy::{ParkedResolution, evaluate_enqueue, resolve_parked, select_job_action};
pub use policy::{SkipReason, permitted_profiles, verdict_applies};
pub(crate) use projection::statistics;
pub use projection::{HistoryRow, HistoryRowKey, HistoryStatus, StatisticsPayload, history_rows};
pub use reducer::{
    Applied, Command, Effect, EphemeralDelta, HistoryCommand, ProjectionCommand, QueueAddRequest,
    QueueAddSummary, QueueCommand, QueueItemEdit, Rejection, Reply, ReservationDisposition,
    SessionCommand, SettingsCommand, SuccessReply, SystemCommand, ToolsCommand, WorkerCommand,
    apply,
};
pub use settings::{DefaultOutputMode, Settings, ToolPathSettings, VideoExtension};
pub use state::{
    AppSnapshot, AppState, ClaimId, CompletionEvidence, ConfigDelta, ConversionRun, DurableDelta,
    DurableState, ItemOutcome, JobProgress, JournalSequence, LocatedTool, LocatedTools, MediaTool,
    PhaseSpan, ProbeFailure, QueueItem, QueueItemId, QueueItemState, RunId, SearchTrial,
    SessionAggregates, SessionState, Telemetry, ToolAvailability, ToolCapability,
    ToolLocationFailure, ToolSource, ToolVerification, fold, fold_config,
};
pub use time::{DurationMs, FileTimeNs, UnixMillis};
pub use translated::{
    ImportCandidate, ImportOrigin, ImportPlan, ImportRejection, ImportReport, RecordKey,
    TranslatedId, TranslatedObservation, TranslatedOutcome, TranslatedQuality, TranslatedSource,
    plan_import,
};

#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
pub use constants::{
    CRF_FIXED_SCALE, DEFAULT_VMAF_TARGET, MAX_ENCODING_PRESET, MAX_PERCENT_BASIS_POINTS,
    MAX_VMAF_SCORE, MIN_VMAF_FALLBACK_TARGET, PERCENT_BASIS_POINTS_SCALE, VMAF_FALLBACK_STEP,
    VMAF_SCORE_FIXED_SCALE,
};
pub(crate) use constants::{
    DEFAULT_ENCODING_PRESET, DEFAULT_MAX_ENCODED_PERCENT_BASIS_POINTS, DEFAULT_SAMPLE_DURATION_MS,
    IMPORT_MTIME_TOLERANCE_NS,
};

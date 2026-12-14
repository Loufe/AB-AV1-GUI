use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
    ClaimId, DEFAULT_ENCODING_PRESET, DEFAULT_MAX_ENCODED_PERCENT_BASIS_POINTS,
    DEFAULT_SAMPLE_DURATION_MS, DEFAULT_VMAF_TARGET, MAX_ENCODING_PRESET, MAX_VMAF_SCORE,
    MIN_VMAF_FALLBACK_TARGET, QueueItemId, RunId, VMAF_FALLBACK_STEP, VMAF_SCORE_FIXED_SCALE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Analyze,
    Convert,
}

/// Whether a queued item may reuse a durable analysis that already satisfies
/// its execution settings. `Refresh` forces a fresh search even when a cached
/// result qualifies; the new result still lands in the record's analysis
/// index like any other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnalysisIntent {
    ReuseIfFresh,
    Refresh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DecodePreference {
    SoftwareOnly,
    HardwarePreferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HardwareDecoder {
    H264Cuvid,
    H264Qsv,
    HevcCuvid,
    HevcQsv,
    Vp9Cuvid,
    Vp9Qsv,
    Av1Cuvid,
    Av1Qsv,
}

impl HardwareDecoder {
    /// Every decoder the capability probe asks FFmpeg about.
    pub const ALL: [Self; 8] = [
        Self::H264Cuvid,
        Self::H264Qsv,
        Self::HevcCuvid,
        Self::HevcQsv,
        Self::Vp9Cuvid,
        Self::Vp9Qsv,
        Self::Av1Cuvid,
        Self::Av1Qsv,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DecodeMode {
    Software,
    Hardware(HardwareDecoder),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputTarget {
    Replace,
    Suffix {
        suffix: String,
    },
    SeparateFolder {
        directory: PathBuf,
        source_root: Option<PathBuf>,
    },
}

impl OutputTarget {
    /// Validate the durable destination facts before they can enter the Queue.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Replace => Ok(()),
            Self::Suffix { suffix } => {
                if suffix.is_empty() {
                    return Err("output suffix cannot be empty");
                }
                if suffix.chars().any(|character| {
                    character.is_control()
                        || matches!(
                            character,
                            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
                        )
                }) {
                    return Err(
                        "output suffix contains a path separator or invalid filename character",
                    );
                }
                if suffix.ends_with(['.', ' ']) {
                    return Err("output suffix cannot end in a dot or space");
                }
                Ok(())
            }
            Self::SeparateFolder { directory, .. } => {
                if directory.to_string_lossy().trim().is_empty() {
                    return Err("separate output folder must not be empty");
                }
                Ok(())
            }
        }
    }
}

/// Per-item override of the destination-conflict rule. `FollowSettings`
/// resolves from the output settings as they stand when the item is claimed;
/// `Allow` and `Deny` pin the item's behavior regardless of later settings
/// changes. This is how an `OutputExists` skip becomes resolvable without
/// touching an active job: edit the item to `Allow` and retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OverwriteDecision {
    FollowSettings,
    Allow,
    Deny,
}

impl OverwriteDecision {
    pub(crate) const fn resolve(self, from_settings: bool) -> bool {
        match self {
            Self::FollowSettings => from_settings,
            Self::Allow => true,
            Self::Deny => false,
        }
    }
}

/// The requested work and its output policy. Claims copy these parameters
/// unchanged and freeze the effective overwrite behavior in execution settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobParameters {
    pub operation: Operation,
    pub intent: AnalysisIntent,
    pub output_target: OutputTarget,
    pub overwrite: OverwriteDecision,
}

impl JobParameters {
    /// Build an enqueue request from the committed defaults or the approved
    /// separate folder. An explicit destination never allows overwrites.
    pub fn for_enqueue(
        operation: Operation,
        intent: AnalysisIntent,
        settings: &crate::Settings,
        destination: Option<PathBuf>,
        source_root: Option<PathBuf>,
    ) -> Result<Self, &'static str> {
        let (output_target, overwrite) = match destination {
            Some(directory) => (
                OutputTarget::SeparateFolder {
                    directory,
                    source_root,
                },
                OverwriteDecision::Deny,
            ),
            None => (
                settings.output.target(source_root)?,
                OverwriteDecision::FollowSettings,
            ),
        };
        Ok(Self {
            operation,
            intent,
            output_target,
            overwrite,
        })
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.output_target.validate()
    }

    /// The JSON journal stores paths as strings (ADR-017).
    pub(crate) fn paths_are_persistable(&self) -> bool {
        match &self.output_target {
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
        }
    }
}

/// The quality metric a search targets and its scores measure (ADR-022).
/// Bare [`QualityTarget`] and [`QualityScore`] values have units only under
/// the metric of the record that holds them, so each record names its metric
/// once: an analysis through its profile, a verdict or observation on itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum QualityMetric {
    Vmaf,
}

/// A requested quality level in whole points of the enclosing metric.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct QualityTarget(pub u8);

/// A measured quality in the enclosing metric's fixed-point scale: VMAF
/// scores are hundredths of a point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityScore(pub u16);

/// A score read outside the record that measured it, carrying that record's
/// metric with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MetricScore {
    pub metric: QualityMetric,
    pub score: QualityScore,
}

impl QualityMetric {
    pub fn validate_target(self, target: QualityTarget) -> Result<(), &'static str> {
        match self {
            Self::Vmaf if u16::from(target.0) > MAX_VMAF_SCORE => {
                Err("VMAF targets must be in 0..=100")
            }
            Self::Vmaf => Ok(()),
        }
    }

    pub fn validate_score(self, score: QualityScore) -> Result<(), &'static str> {
        match self {
            Self::Vmaf if score.0 > MAX_VMAF_SCORE.saturating_mul(VMAF_SCORE_FIXED_SCALE) => {
                Err("VMAF score is outside the supported range")
            }
            Self::Vmaf => Ok(()),
        }
    }

    /// Whether the floor-to-requested range is valid under this metric.
    pub fn validate_range(
        self,
        requested: QualityTarget,
        floor: QualityTarget,
    ) -> Result<(), &'static str> {
        self.validate_target(requested)?;
        self.validate_target(floor)?;
        if floor > requested {
            return Err("quality fallback floor exceeds the requested target");
        }
        Ok(())
    }

    /// The score on the metric's human scale.
    #[must_use]
    pub fn normalize(self, score: QualityScore) -> f64 {
        match self {
            Self::Vmaf => f64::from(score.0) / f64::from(VMAF_SCORE_FIXED_SCALE),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crf(pub u32);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AnalysisProfile {
    pub preset: u8,
    pub max_encoded_percent_basis_points: u32,
    pub samples: Option<u64>,
    pub sample_duration_ms: u64,
    pub thorough: bool,
    /// Part of the analysis identity (ADR-022): every target and score in
    /// an analysis or execution built on this profile is in this metric, so
    /// a result recorded under one metric is never reused for another.
    pub metric: QualityMetric,
    /// The decode mode the search actually ran with — part of the analysis
    /// identity (ADR-007): hardware and software decoders can
    /// produce different decoded frames, so their VMAF measurements are not
    /// interchangeable. The pin is decoder-granular: a Cuvid-recorded
    /// analysis is not returned for a Qsv execution and re-searches instead.
    /// Requested-vs-actual provenance lives on the run (`decode_preference`,
    /// this field, and the terminal evidence's `encode_decode`).
    pub decode_mode: DecodeMode,
    pub ab_av1_revision: String,
    pub ffmpeg_revision: String,
    pub encoder_revision: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRevisions {
    pub ab_av1: String,
    pub ffmpeg: String,
    pub encoder: String,
}

impl AnalysisProfile {
    /// Production base profile. Tool revisions start empty: the reducer
    /// composes the verified revisions in when it prepares a claim, so a
    /// base profile satisfies [`Self::validate_base`] but not
    /// [`Self::validate`].
    #[must_use]
    pub fn production() -> Self {
        Self {
            preset: DEFAULT_ENCODING_PRESET,
            max_encoded_percent_basis_points: DEFAULT_MAX_ENCODED_PERCENT_BASIS_POINTS,
            samples: None,
            sample_duration_ms: DEFAULT_SAMPLE_DURATION_MS,
            thorough: false,
            metric: QualityMetric::Vmaf,
            decode_mode: DecodeMode::Software,
            ab_av1_revision: String::new(),
            ffmpeg_revision: String::new(),
            encoder_revision: String::new(),
        }
    }

    /// Structural checks that a base profile must satisfy before tool
    /// revisions are composed in at claim time. A base carries no claim-time
    /// facts: revisions come from the probe and the decode mode from the
    /// probed decoders, so a base that already names them is a caller bug.
    pub fn validate_base(&self) -> Result<(), &'static str> {
        if !self.ab_av1_revision.is_empty()
            || !self.ffmpeg_revision.is_empty()
            || !self.encoder_revision.is_empty()
        {
            return Err("base profile must not carry tool revisions");
        }
        if self.decode_mode != DecodeMode::Software {
            return Err("base profile must not carry a hardware decode mode");
        }
        self.validate_structure()
    }

    fn validate_structure(&self) -> Result<(), &'static str> {
        if self.preset > MAX_ENCODING_PRESET {
            return Err("encoding preset is outside the supported range");
        }
        if self.max_encoded_percent_basis_points == 0 {
            return Err("maximum encoded percent must be positive");
        }
        if self.samples == Some(0) {
            return Err("sample count must be positive when specified");
        }
        if self.sample_duration_ms == 0 {
            return Err("sample duration must be positive");
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_structure()?;
        if self.ab_av1_revision.is_empty()
            || self.ffmpeg_revision.is_empty()
            || self.encoder_revision.is_empty()
        {
            return Err("tool revisions must not be empty");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionSettings {
    pub requested_target: QualityTarget,
    pub fallback_floor: QualityTarget,
    pub fallback_step: u8,
    pub overwrite_existing: bool,
    pub decode_preference: DecodePreference,
    pub profile: AnalysisProfile,
}

/// The production base: what a claim composes from when nothing else was
/// configured (`SystemCommand::ConfigureExecution`).
impl Default for ExecutionSettings {
    fn default() -> Self {
        Self::production(AnalysisProfile::production(), false)
    }
}

impl ExecutionSettings {
    #[must_use]
    pub fn production(profile: AnalysisProfile, overwrite_existing: bool) -> Self {
        Self {
            requested_target: DEFAULT_VMAF_TARGET,
            fallback_floor: MIN_VMAF_FALLBACK_TARGET,
            fallback_step: VMAF_FALLBACK_STEP,
            overwrite_existing,
            decode_preference: DecodePreference::HardwarePreferred,
            profile,
        }
    }

    /// Validates a base: the targets, plus a profile that carries no
    /// claim-time tool facts (`AnalysisProfile::validate_base`).
    pub fn validate_base(&self) -> Result<(), &'static str> {
        self.validate_targets()?;
        self.profile.validate_base()
    }

    /// Validates a composed claim execution.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_targets()?;
        self.profile.validate()
    }

    fn validate_targets(&self) -> Result<(), &'static str> {
        self.profile
            .metric
            .validate_range(self.requested_target, self.fallback_floor)?;
        if self.fallback_step == 0 {
            return Err("quality fallback step must be positive");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMeasurement {
    pub crf: Crf,
    pub score: QualityScore,
    pub predicted_size: u64,
    pub predicted_percent_basis_points: u32,
    pub predicted_duration_ms: u64,
    /// A restricted search can predict quality and size for a normal encode,
    /// but its wall-clock prediction describes the restricted process tree.
    pub background_cores: Option<std::num::NonZeroU16>,
    pub from_cache: bool,
}

impl AnalysisAttempt {
    /// The smallest predicted output for the same input saves the most bytes.
    #[must_use]
    pub fn best_prediction(attempts: &[Self]) -> Option<SearchMeasurement> {
        attempts
            .iter()
            .filter_map(|attempt| attempt.last_measurement)
            .min_by_key(|measurement| measurement.predicted_size)
    }
}

impl SearchMeasurement {
    #[must_use]
    pub fn foreground_duration_ms(&self) -> Option<u64> {
        (self.background_cores.is_none() && self.predicted_duration_ms > 0)
            .then_some(self.predicted_duration_ms)
    }

    pub fn validate(&self, metric: QualityMetric) -> Result<(), &'static str> {
        metric.validate_score(self.score)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisAttempt {
    pub target: QualityTarget,
    pub last_measurement: Option<SearchMeasurement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisResult {
    pub requested_target: QualityTarget,
    pub successful_target: QualityTarget,
    pub fallback_floor: QualityTarget,
    pub fallback_step: u8,
    pub failed_attempts: Vec<AnalysisAttempt>,
    pub measurement: SearchMeasurement,
    pub profile: AnalysisProfile,
}

impl AnalysisResult {
    /// Consistency that holds for an analysis on its own, independent of
    /// any job it is claimed for: the achieved target sits inside its own
    /// fallback range, every failed attempt targeted above it, and the
    /// measurement is in range.
    pub fn validate_consistent(&self) -> Result<(), &'static str> {
        let metric = self.profile.metric;
        metric.validate_range(self.requested_target, self.fallback_floor)?;
        metric.validate_target(self.successful_target)?;
        if self.successful_target > self.requested_target
            || self.successful_target < self.fallback_floor
        {
            return Err("successful quality target is outside the requested fallback range");
        }
        if self.fallback_step == 0 {
            return Err("quality fallback step must be positive");
        }
        if self
            .failed_attempts
            .iter()
            .any(|attempt| attempt.target <= self.successful_target)
        {
            return Err("failed analysis attempts are inconsistent with the successful target");
        }
        if self
            .failed_attempts
            .iter()
            .any(|attempt| attempt.target > self.requested_target)
        {
            return Err("failed analysis attempts are outside the requested fallback range");
        }
        for measurement in self
            .failed_attempts
            .iter()
            .filter_map(|attempt| attempt.last_measurement.as_ref())
        {
            measurement.validate(metric)?;
        }
        self.measurement.validate(metric)
    }

    pub fn validate_for(&self, execution: &ExecutionSettings) -> Result<(), &'static str> {
        if self.requested_target != execution.requested_target
            || self.fallback_floor != execution.fallback_floor
            || self.fallback_step != execution.fallback_step
            || !crate::permitted_profiles(execution).contains(&self.profile)
        {
            return Err("analysis provenance does not match the claimed job");
        }
        self.validate_consistent()
    }

    pub fn validate_reusable_for(&self, execution: &ExecutionSettings) -> Result<(), &'static str> {
        if self.profile != execution.profile {
            return Err("analysis profile does not match the claimed job");
        }
        let satisfies_requested_target = self.successful_target >= execution.requested_target;
        let repeats_same_fallback_request = self.requested_target == execution.requested_target
            && self.fallback_floor == execution.fallback_floor
            && self.fallback_step == execution.fallback_step;
        if !satisfies_requested_target && !repeats_same_fallback_request {
            return Err("analysis target and fallback provenance do not satisfy the claimed job");
        }
        self.validate_consistent()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobAction {
    Analyze {
        selected_analysis: Option<Box<AnalysisResult>>,
    },
    Encode {
        selected_analysis: Option<Box<AnalysisResult>>,
    },
    Remux,
    Skip {
        reason: crate::PolicySkipReason,
    },
}

impl JobAction {
    pub(crate) fn is_fresh_analysis(&self) -> bool {
        matches!(
            self,
            Self::Analyze {
                selected_analysis: None
            }
        )
    }

    #[must_use]
    pub fn selected_analysis(&self) -> Option<&AnalysisResult> {
        match self {
            Self::Analyze { selected_analysis } | Self::Encode { selected_analysis } => {
                selected_analysis.as_deref()
            }
            Self::Remux | Self::Skip { .. } => None,
        }
    }

    #[must_use]
    pub const fn produces_output(&self) -> bool {
        matches!(self, Self::Encode { .. } | Self::Remux)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedSource {
    pub facts: crate::SourceFacts,
    pub path_hash: crate::PathHash,
    pub changed_ns: Option<crate::FileTimeNs>,
    pub identity: crate::DestructiveIdentity,
}

impl From<&crate::MediaObservation> for PreparedSource {
    fn from(observation: &crate::MediaObservation) -> Self {
        Self {
            facts: crate::SourceFacts::from_media(
                observation.binding.content_key.clone(),
                &observation.metadata,
            ),
            path_hash: observation.path_hash.clone(),
            changed_ns: observation.changed_ns,
            identity: observation.binding.identity.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerOs {
    Linux,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorkerArchitecture {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPlatform {
    pub os: WorkerOs,
    pub architecture: WorkerArchitecture,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub slot: crate::ExecutionSlotId,
    pub remote_platform: Option<WorkerPlatform>,
    /// Frozen for every retry of this search. Scheduling does not change analysis identity.
    pub background_cores: Option<std::num::NonZeroU16>,
    pub item_id: QueueItemId,
    pub claim_id: ClaimId,
    pub run_id: RunId,
    pub input: PathBuf,
    /// Preparation binds media facts to their key so later scans cannot
    /// replace the source evidence of this run.
    pub source: Option<PreparedSource>,
    #[serde(flatten)]
    pub parameters: JobParameters,
    pub execution: ExecutionSettings,
    pub action: JobAction,
}

impl JobSpec {
    /// A refresh can bypass cached evidence, but cannot authorize concurrent
    /// work on a source already assigned to another slot.
    pub(crate) fn validate_distinct_assignment(&self, other: &Self) -> Result<(), &'static str> {
        if self.slot == other.slot {
            return Err("execution slot is already occupied");
        }
        if self.source_conflicts_with(other) {
            return Err("concurrent assignment requires distinct observed sources");
        }
        Ok(())
    }

    pub(crate) fn source_conflicts_with(&self, other: &Self) -> bool {
        let (Some(source), Some(active)) = (&self.source, &other.source) else {
            return true;
        };
        self.input == other.input
            || source.path_hash == active.path_hash
            || source.identity.file_id == active.identity.file_id
            || source.facts.content_key == active.facts.content_key
    }

    pub(crate) fn matches_queue_item(&self, item: &crate::QueueItem) -> bool {
        self.item_id == item.id && self.input == item.input && self.parameters == item.parameters
    }

    pub(crate) fn remote_eligible(&self) -> bool {
        self.source.is_some()
            && matches!(self.action, JobAction::Encode { .. })
            && matches!(
                self.parameters.output_target,
                OutputTarget::SeparateFolder { .. }
            )
    }

    pub(crate) fn validate_prepared(&self, run_id: crate::RunId) -> Result<(), &'static str> {
        if self.run_id != run_id || !crate::state::runtime_pair_matches(self.claim_id, run_id) {
            return Err("prepared run has inconsistent identities");
        }
        if self.slot.is_remote() != self.remote_platform.is_some() {
            return Err("prepared slot and worker platform disagree");
        }
        if self.slot.is_remote() && !self.remote_eligible() {
            return Err("remote assignment requires an observed separate-folder encode");
        }
        if self.background_cores.is_some()
            && (self.parameters.operation != Operation::Analyze || !self.action.is_fresh_analysis())
        {
            return Err("only fresh Analyze jobs can run in the background");
        }
        let overwrite_existing = self.execution.overwrite_existing;
        if self.parameters.overwrite.resolve(overwrite_existing) != overwrite_existing {
            return Err("prepared overwrite behavior disagrees with job parameters");
        }
        self.parameters.validate()?;
        self.execution.validate()?;
        if let Some(source) = &self.source {
            crate::media::validate_media_identity(
                &source.path_hash,
                &source.facts.content_key,
                &source.identity,
            )?;
            crate::media::validate_media_dimensions(
                source.facts.width,
                source.facts.height,
                source.facts.duration_ms,
            )?;
            crate::media::validate_media_size(source.identity.size, source.facts.size_bytes)?;
        }
        if let Some(selected) = self.action.selected_analysis() {
            selected.validate_reusable_for(&self.execution)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn content_key(&self) -> Option<&crate::ContentKey> {
        self.source.as_ref().map(|source| &source.facts.content_key)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservedJob {
    pub item_id: QueueItemId,
    pub claim_id: ClaimId,
    pub run_id: RunId,
    pub input: PathBuf,
    #[serde(flatten)]
    pub parameters: JobParameters,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimedJob {
    pub spec: JobSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobPhase {
    Preparing,
    Analyzing,
    Encoding,
    Receiving,
    Remuxing,
    Verifying,
    Finalizing,
}

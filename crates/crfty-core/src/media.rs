use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisProfile, AnalysisResult, ContentKey, Crf, DEFAULT_VMAF_TARGET, DestructiveIdentity,
    DurationMs, MIN_VMAF_FALLBACK_TARGET, QualityMetric, QualityScore, QualityTarget, RunId,
    UnixMillis,
};

const HALF_ROTATION_DEGREES: i16 = 180;
const QUARTER_ROTATION_DEGREES: i16 = 90;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PathHash(pub String);

/// The normalized source-path key an imported history record is parked
/// under. Normalization is v3's own documented rule (verbatim prefixes
/// stripped, backslashes to slashes, lowercased) applied by the engine at
/// import and at prepare time, so both sides of the match meet on the same
/// spelling. Cleartext PII — a phase-5 scrub target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ImportPath(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStamp {
    pub size: u64,
    pub modified_ns: Option<crate::FileTimeNs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathBinding {
    /// Full identity captured by the stable media observation. Queue and Basic
    /// Scan freshness compare it exactly and never degrade to size/mtime alone.
    pub identity: DestructiveIdentity,
    pub content_key: ContentKey,
}

impl PathBinding {
    pub(crate) fn validate(&self, path_hash: &PathHash) -> Result<(), &'static str> {
        validate_media_identity(path_hash, &self.content_key, &self.identity)
    }

    #[must_use]
    pub fn stamp(&self) -> FileStamp {
        FileStamp {
            size: self.identity.size,
            modified_ns: self.identity.modified_ns,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    Av1,
    H264,
    Hevc,
    Vp9,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaContainer {
    Matroska,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    Aac,
    Ac3,
    Eac3,
    Dts,
    Opus,
    Flac,
    Mp3,
    Other(String),
}

/// One audio stream of the inspected file. Its only consumer today is the
/// History projection; policy and remux read no audio facts, so this stays a
/// summary rather than a full stream description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioStreamMeta {
    pub codec: AudioCodec,
    pub channels: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoMeta {
    pub codec: VideoCodec,
    pub container: MediaContainer,
    pub width: u32,
    pub height: u32,
    pub rotation_degrees: i16,
    pub duration_ms: u64,
    /// Byte size of the inspected file — a content fact and the authority for
    /// input size in views. `PathBinding.identity` is the freshness authority;
    /// bitrate is derived in views, never stored.
    pub size_bytes: u64,
    pub audio: Vec<AudioStreamMeta>,
    pub subtitle_count: u32,
}

impl VideoMeta {
    pub(crate) fn validate_complete(&self) -> Result<(), &'static str> {
        validate_media_dimensions(self.width, self.height, self.duration_ms)
    }

    #[must_use]
    pub fn post_rotation_dimensions(&self) -> (u32, u32) {
        if self.rotation_degrees.rem_euclid(HALF_ROTATION_DEGREES) == QUARTER_ROTATION_DEGREES {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    #[must_use]
    pub fn post_rotation_pixels(&self) -> u64 {
        let (width, height) = self.post_rotation_dimensions();
        u64::from(width).saturating_mul(u64::from(height))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaObservation {
    pub path_hash: PathHash,
    pub binding: PathBinding,
    pub changed_ns: Option<crate::FileTimeNs>,
    pub metadata: VideoMeta,
}

impl MediaObservation {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        self.binding.validate(&self.path_hash)?;
        self.metadata.validate_complete()?;
        validate_media_size(self.binding.identity.size, self.metadata.size_bytes)
    }
}

pub(crate) fn validate_media_identity(
    path_hash: &PathHash,
    content_key: &ContentKey,
    identity: &DestructiveIdentity,
) -> Result<(), &'static str> {
    if path_hash.0.is_empty() || content_key.0.is_empty() || identity.size == 0 {
        return Err("media identity is incomplete");
    }
    Ok(())
}

pub(crate) fn validate_media_size(expected: u64, observed: u64) -> Result<(), &'static str> {
    if expected != observed {
        return Err("media size disagrees with its identity");
    }
    Ok(())
}

pub(crate) fn validate_media_dimensions(
    width: u32,
    height: u32,
    duration_ms: u64,
) -> Result<(), &'static str> {
    if width == 0 || height == 0 || duration_ms == 0 {
        return Err("media dimensions or duration are incomplete");
    }
    Ok(())
}

/// The record's standing judgment about this content: what the latest
/// decisive run concluded. Distinct from `ItemOutcome` (a run-level fact) —
/// only Converted, Remuxed, and NotWorthwhile outcomes decide anything about
/// the content itself. Analyzed results live in `analyses` (facts, not
/// verdicts); Stopped, Skipped, and Failed decide nothing.
///
/// Lineage is derived, never stored: the runs that concern this content are
/// `conversion_runs` filtered by the prepared source key, ordered by the monotonic
/// `RunId`. `source_run` links the verdict into that chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub kind: VerdictKind,
    /// `None`: decided before this app existed — the verdict was adopted
    /// from a history import and no conversion run backs it.
    pub source_run: Option<RunId>,
    pub decided_at: UnixMillis,
}

/// Summary fields only: the full attempt list stays on the run outcome, and
/// the produced artifact's full identity stays on the settled output
/// transaction (`outputs[source_run]`). The measured summary (sizes, encode
/// duration, achieved quality) is absorbed here at fold time so consumers
/// never branch on provenance; every summary field is nullable because a
/// history import — and a crash-recovered native success — cannot honestly
/// supply it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerdictKind {
    Converted {
        /// `None`: adopted from a history import — the produced output was
        /// never content-hashed.
        output_content_key: Option<ContentKey>,
        input_size: Option<u64>,
        output_size: Option<u64>,
        encoding_time: Option<DurationMs>,
        crf: Option<Crf>,
        /// The metric of `score` and `target`: the deciding search's, or
        /// VMAF for an adopted V2 record.
        metric: QualityMetric,
        score: Option<QualityScore>,
        target: Option<QualityTarget>,
    },
    Remuxed {
        /// Required: imports never carry remuxes, so every remux verdict
        /// names a settled, content-hashed output.
        output_content_key: ContentKey,
        input_size: Option<u64>,
        output_size: Option<u64>,
    },
    NotWorthwhile {
        metric: QualityMetric,
        requested: QualityTarget,
        floor: QualityTarget,
    },
}

/// The profile-keyed index crosses serde as an entry list: JSON map keys must
/// be strings, and `AnalysisProfile` is a multi-field struct. The profile
/// names the metric of every target beneath it.
pub(crate) type AnalysisIndexEntries =
    Vec<(AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>)>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub metadata: VideoMeta,
    #[serde(with = "analysis_index")]
    pub analyses: BTreeMap<AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>>,
    pub verdict: Option<Verdict>,
    /// The deterministic imported summary retained for History/Statistics
    /// continuity. The complete re-import guard lives in
    /// `DurableState::adopted_imports` because several paths may collapse
    /// onto one content record.
    pub imported: Option<ImportedProvenance>,
}

mod analysis_index {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Deserializer, Serializer};

    use super::{AnalysisIndexEntries, AnalysisProfile, AnalysisResult, QualityTarget};

    pub(super) fn serialize<S: Serializer>(
        map: &BTreeMap<AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(map.iter())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>>, D::Error> {
        Ok(AnalysisIndexEntries::deserialize(deserializer)?
            .into_iter()
            .collect())
    }
}

impl FileRecord {
    #[must_use]
    pub fn new(metadata: VideoMeta) -> Self {
        Self {
            metadata,
            analyses: BTreeMap::new(),
            verdict: None,
            imported: None,
        }
    }

    pub(crate) fn record_analysis(&mut self, result: AnalysisResult) {
        self.analyses
            .entry(result.profile.clone())
            .or_default()
            .insert(result.successful_target, result);
    }
}

/// The decisive standing of an imported history record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ParkedStatus {
    Scanned,
    Analyzed,
    NotWorthwhile,
    Converted,
}

/// Historical facts imported from V2. The same value starts in the parked
/// inbox and, after adoption, may survive as display-only provenance on a
/// content record.
/// Every field the import schema marks optional is nullable — the import
/// carries what the source record actually said, nothing synthesized.
/// Fixed-point integers only: durable state derives `Eq`, so any float
/// representation is the converter script's problem, never this crate's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedHistoryRecord {
    pub status: ParkedStatus,
    /// Byte size of the source file when the record was decided: both the
    /// freshness-stamp probe and the input size for a converted record's
    /// summary.
    pub size: Option<u64>,
    pub modified_ns: Option<crate::FileTimeNs>,
    pub video_codec: Option<VideoCodec>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration_ms: Option<u64>,
    pub output_size: Option<u64>,
    pub encoding_time: Option<DurationMs>,
    pub crf: Option<Crf>,
    /// VMAF, as are the targets below: V2 measured no other metric
    /// (`Self::METRIC`).
    pub vmaf: Option<QualityScore>,
    pub target: Option<QualityTarget>,
    pub requested_target: Option<QualityTarget>,
    pub floor_target: Option<QualityTarget>,
    /// When the source record was decided, falling back to the import
    /// instant when the source carried no timestamp.
    pub decided_at: UnixMillis,
}

impl ImportedHistoryRecord {
    pub const METRIC: QualityMetric = crate::ImportOrigin::V2History.quality_metric();

    pub fn validate(&self) -> Result<(), &'static str> {
        self.vmaf
            .map_or(Ok(()), |score| Self::METRIC.validate_score(score))?;
        for target in [self.target, self.requested_target, self.floor_target]
            .into_iter()
            .flatten()
        {
            Self::METRIC.validate_target(target)?;
        }
        if let (Some(requested), Some(floor)) = (self.requested_target, self.floor_target) {
            Self::METRIC.validate_range(requested, floor)?;
        }
        Ok(())
    }

    /// The requested target and floor a not-worthwhile record stands for.
    /// V2 may omit either end; a missing end takes the production default,
    /// clamped so the range stays ordered against the end that is present.
    #[must_use]
    pub fn not_worthwhile_range(&self) -> (QualityTarget, QualityTarget) {
        match (self.requested_target, self.floor_target) {
            (Some(requested), Some(floor)) => (requested, floor),
            (Some(requested), None) => (requested, MIN_VMAF_FALLBACK_TARGET.min(requested)),
            (None, Some(floor)) => (DEFAULT_VMAF_TARGET.max(floor), floor),
            (None, None) => (DEFAULT_VMAF_TARGET, MIN_VMAF_FALLBACK_TARGET),
        }
    }
}

/// The one deterministic imported summary retained on a content record.
/// Every adopted path is guarded separately by `DurableState::adopted_imports`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedProvenance {
    pub import_path: ImportPath,
    pub record: ImportedHistoryRecord,
}

impl ImportedProvenance {
    /// Whether this imported summary outranks the summary currently retained
    /// on a content record: newer decision, then stronger status, then the
    /// lexicographically smaller normalized path.
    #[must_use]
    pub fn outranks(&self, current: &Self) -> bool {
        self.record.decided_at > current.record.decided_at
            || (self.record.decided_at == current.record.decided_at
                && (self.record.status > current.record.status
                    || (self.record.status == current.record.status
                        && self.import_path < current.import_path)))
    }
}

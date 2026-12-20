use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisProfile, AnalysisResult, ContentKey, Crf, DestructiveIdentity, DurationMs,
    QualityMetric, QualityScore, QualityTarget, RunId, UnixMillis,
};

const HALF_ROTATION_DEGREES: i16 = 180;
const QUARTER_ROTATION_DEGREES: i16 = 90;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PathHash(pub String);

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

/// Only technical identifiers can cross the pathless History boundary.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AudioStreamMeta {
    pub codec: Option<AudioCodec>,
    pub channels: Option<u16>,
    pub sample_rate_hz: Option<u32>,
    pub bitrate_bps: Option<u64>,
    pub language: Option<String>,
}

impl AudioStreamMeta {
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(AudioCodec::Other(name)) = &self.codec
            && !valid_codec_name(name)
        {
            return Err("invalid audio codec identifier");
        }
        if self
            .language
            .as_ref()
            .is_some_and(|code| !Self::valid_language(code))
        {
            return Err("invalid audio language code");
        }
        if self.channels == Some(0) || self.sample_rate_hz == Some(0) || self.bitrate_bps == Some(0)
        {
            return Err("audio measurements must be positive");
        }
        Ok(())
    }

    #[must_use]
    pub fn valid_language(code: &str) -> bool {
        matches!(code.len(), 2 | 3)
            && code.bytes().all(|byte| byte.is_ascii_lowercase())
            && code != "und"
    }
}

pub(crate) fn valid_codec_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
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
        self.audio.iter().try_for_each(AudioStreamMeta::validate)?;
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
    pub observed_at: UnixMillis,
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
    pub source_run: RunId,
    pub decided_at: UnixMillis,
}

/// Summary fields only: the full attempt list stays on the run outcome, and
/// the produced artifact's full identity stays on the settled output
/// transaction (`outputs[source_run]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerdictKind {
    Converted {
        output_content_key: ContentKey,
        input_size: Option<u64>,
        output_size: Option<u64>,
        encoding_time: Option<DurationMs>,
        crf: Option<Crf>,
        metric: QualityMetric,
        score: Option<QualityScore>,
        target: Option<QualityTarget>,
    },
    Remuxed {
        output_content_key: ContentKey,
        input_size: Option<u64>,
        output_size: Option<u64>,
    },
    NotWorthwhile {
        best_prediction: Option<crate::SearchMeasurement>,
        metric: QualityMetric,
        fallback: crate::FallbackRange,
    },
}

/// The profile-keyed index crosses serde as an entry list: JSON map keys must
/// be strings, and `AnalysisProfile` is a multi-field struct. The profile
/// names the metric of every target beneath it.
pub(crate) type AnalysisIndexEntries =
    Vec<(AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>)>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    pub first_observed: UnixMillis,
    pub last_updated: UnixMillis,
    pub metadata: VideoMeta,
    #[serde(with = "analysis_index")]
    pub analyses: BTreeMap<AnalysisProfile, BTreeMap<QualityTarget, AnalysisResult>>,
    pub verdict: Option<Verdict>,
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
    pub fn new(metadata: VideoMeta, at: UnixMillis) -> Self {
        Self {
            first_observed: at,
            last_updated: at,
            metadata,
            analyses: BTreeMap::new(),
            verdict: None,
        }
    }

    /// A new search replaces expired probes for this content only. Keep all
    /// targets and decoder variants of every probe that can still use them.
    pub(crate) fn record_analysis(
        &mut self,
        result: AnalysisResult,
        other_probes: &BTreeSet<String>,
    ) {
        let current = result.profile.revisions.probe_token();
        self.analyses.retain(|profile, _| {
            profile
                .revisions
                .probe_token()
                .is_none_or(|token| Some(token) == current || other_probes.contains(token))
        });
        self.analyses
            .entry(result.profile.clone())
            .or_default()
            .insert(result.successful_target, result);
    }
}

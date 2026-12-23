//! The immutable observation, the unit of History fixed by ADR-024. An
//! observation is native, one terminal run identified by its run
//! identifier, or translated, one imported record identified by its origin
//! and record key (ADR-025). Both share one identity space and one
//! accessor surface on [`Observation`], but not one evidence type: a
//! translated record is too sparse to satisfy native invariants.
//!
//! A native observation names at most one source by content key and never
//! changes once the run is terminal: a retry, a changed source, or a later
//! success is a new observation, and a file's standing is derived from its
//! observations on request. Predictions (`SearchEvidence`) and measurements
//! (`EncodeEvidence`, `RemuxEvidence`) are distinct types so no consumer can
//! present one as the other, and an absent fact stays absent. Readable
//! paths are never part of an observation; they live in the separate
//! [`ObservationPaths`] relation, which a scrub deletes wholesale so no
//! observation's facts change.
//!
//! History owns eligibility: the typed accessors on [`Observation`] yield a
//! fact only when the outcome and evidence qualify for that consumer. Search,
//! encode, and remux evidence exists only for a phase whose source matched
//! its prepared baseline, so it carries no assessment of its own; a phase
//! that failed assessment ends the run as a source-conflict failure.
//! Translated evidence decides no standing and enters no native aggregate;
//! its one accessor is the imported fact. Estimation
//! owns weighting and never re-decides eligibility. The full contract,
//! including the facts required per outcome and the eligibility table, is
//! `docs/HISTORY.md`.
//!
//! Native observations are captured from the run and output ledgers of
//! [`DurableState`] at each reportable terminal transition.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisAttempt, AnalysisResult, ContentKey, ConversionRun, Crf, DecodeMode, DurableState,
    DurationMs, EncodeCompletion, FailureKind, FinishedRun, ItemOutcome, JobPhase, MetricScore,
    Operation, PhaseSpan, QualityMetric, QualityTarget, RemuxCompletion, RunId, SearchMeasurement,
    ToolRevisions, TranslatedId, TranslatedObservation, TranslatedOutcome, TranslatedQuality,
    TranslatedSource, UnixMillis, UnqualifiedSearch, VideoCodec, VideoMeta,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Observation {
    Native(Box<NativeObservation>),
    Translated(Box<TranslatedObservation>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ObservationId {
    Native(RunId),
    Translated(TranslatedId),
}

/// The readable paths of one observation: zero or one row per observation,
/// held apart from it so a scrub deletes rows and never rewrites an
/// observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservationPaths {
    pub source: PathBuf,
    pub output: Option<PathBuf>,
}

/// A slot is scoped to a worker registration. Its number does not identify
/// the same machine across restarts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteExecution {
    pub slot: crate::ExecutionSlotId,
    pub platform: crate::WorkerPlatform,
}

/// One terminal run. Skipped work and reservation-only failures decide
/// nothing and produce no observation; their reasons stay on the queue item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeObservation {
    pub run_id: RunId,
    pub remote: Option<RemoteExecution>,
    pub operation: Operation,
    /// Whether the application deliberately throttled this run.
    pub throttled: bool,
    /// `None`: the run ended before its source was identified by content.
    pub source: Option<SourceFacts>,
    /// The toolchain the claimed execution profile named. Every run carries
    /// it, including runs that never searched, so estimation can weight by
    /// toolchain without reaching into the analysis.
    pub revisions: ToolRevisions,
    pub outcome: ObservedOutcome,
    pub started_at: Option<UnixMillis>,
    /// When the terminal outcome was decided. An unknown instant stays
    /// unknown; it is never filled in from another clock.
    pub finished_at: Option<UnixMillis>,
}

/// The source as identified by content, with the media facts cohorts are
/// built from. Width and height are post-rotation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFacts {
    pub audio: Vec<crate::AudioStreamMeta>,
    pub content_key: ContentKey,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
    pub size_bytes: u64,
}

impl SourceFacts {
    #[must_use]
    pub fn from_media(content_key: ContentKey, metadata: &VideoMeta) -> Self {
        let (width, height) = metadata.post_rotation_dimensions();
        Self {
            content_key,
            audio: metadata.audio.clone(),
            codec: metadata.codec.clone(),
            width,
            height,
            duration_ms: metadata.duration_ms,
            size_bytes: metadata.size_bytes,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRecording {
    pub observation: NativeObservation,
    pub paths: Option<ObservationPaths>,
}

/// What the run concluded, carrying only the evidence that outcome can
/// honestly hold. Failed, stopped, and incomplete runs are browsable
/// evidence and feed no aggregate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ObservedOutcome {
    Analyzed {
        search: SearchEvidence,
    },
    Converted {
        search: SearchEvidence,
        encode: EncodeEvidence,
    },
    Remuxed {
        remux: RemuxEvidence,
    },
    /// Quality-target fallback attempts are one of three things called an
    /// attempt (ADR-024): they belong to this run's search. The
    /// hardware-to-software decode retry is visible in
    /// [`EncodeMeasurement::Live`]'s decode mode; a queue retry is a new run
    /// and therefore a new observation.
    NotWorthwhile {
        duration: Option<DurationMs>,
        metric: QualityMetric,
        fallback: crate::FallbackRange,
        attempts: Vec<AnalysisAttempt>,
    },
    Failed {
        /// Detailed operational errors may contain commands, paths, or other
        /// identifying prose. Immutable History retains only the closed kind.
        kind: FailureKind,
        unqualified_search: Option<Box<UnqualifiedSearch>>,
    },
    Stopped,
    Incomplete,
}

/// What a quality search claimed. Everything inside `analysis.measurement`
/// beyond the CRF and score is a prediction; nothing here was measured on a
/// finished encode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchEvidence {
    pub analysis: AnalysisResult,
    /// Wall time of the search phase in this run; absent when the analysis
    /// was reused rather than searched here.
    pub duration: Option<DurationMs>,
}

/// What a finished encode measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncodeEvidence {
    pub measurement: EncodeMeasurement,
    /// Wall time of the encode phase; absent when the run recorded no span.
    pub duration: Option<DurationMs>,
    /// The settled output's content key; absent only when the transaction
    /// could not be settled to an artifact.
    pub output_content_key: Option<ContentKey>,
}

/// Sizes are verified by the settled output transaction or absent, never
/// estimated. A live encode always carries both; a crash-recovered success
/// carries them only when the promoted artifact identity is durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum EncodeMeasurement {
    Live {
        sizes: MeasuredSizes,
        /// The decode mode the encode actually ran with, which diverges
        /// from the search profile after a hardware-to-software retry.
        decode: DecodeMode,
    },
    Recovered {
        sizes: Option<MeasuredSizes>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemuxEvidence {
    pub measurement: RemuxMeasurement,
    pub output_content_key: Option<ContentKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum RemuxMeasurement {
    Live { sizes: MeasuredSizes },
    Recovered { sizes: Option<MeasuredSizes> },
}

/// Both byte sizes of one produced output; representable only as a pair so
/// a half-known reduction cannot exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredSizes {
    pub input: u64,
    pub output: u64,
}

impl MeasuredSizes {
    /// Signed reduction: source minus produced-file logical size, negative
    /// when the output grew.
    #[must_use]
    pub fn reduction_bytes(self) -> i128 {
        i128::from(self.input) - i128::from(self.output)
    }
}

/// Share of the input removed, negative when the output grew. A zero-size
/// input has no percentage. Takes plain sizes because views also apply it to
/// totals and predictions, which are not measurements of one output.
#[must_use]
pub fn reduction_percent(input: u64, output: u64) -> Option<f64> {
    let reduction = MeasuredSizes { input, output }.reduction_bytes();
    (input > 0).then(|| 100.0 * reduction as f64 / input as f64)
}

/// How the source compared with the prepared baseline across a phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceAssessment {
    Matched,
    IdentityDiffers,
    PropertiesChanged,
    Absent,
    Unassessable,
}

/// What a decisive observation concluded about its content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisiveKind {
    Converted,
    Remuxed,
    NotWorthwhile {
        metric: QualityMetric,
        fallback: crate::FallbackRange,
    },
}

/// An observation that decides the standing of its content. Aggregates that
/// count files dedupe these by content key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisiveFact<'a> {
    pub content_key: &'a ContentKey,
    pub kind: DecisiveKind,
    pub finished_at: Option<UnixMillis>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputKind {
    Converted,
    Remuxed,
}

/// A produced output with both sizes measured on a matched source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReductionFact<'a> {
    pub source: &'a SourceFacts,
    pub kind: OutputKind,
    pub sizes: MeasuredSizes,
    pub finished_at: Option<UnixMillis>,
    /// The search behind a conversion; a remux has none.
    pub search: Option<&'a AnalysisResult>,
}

/// Measured wall time of one phase over one source, from which estimation
/// derives a rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateSample<'a> {
    pub source: &'a SourceFacts,
    pub elapsed: DurationMs,
    pub throttled: bool,
}

impl RateSample<'_> {
    /// A phase contributes time only when both durations are positive.
    #[must_use]
    pub fn qualified_elapsed(source_ms: u64, elapsed: DurationMs) -> Option<DurationMs> {
        (source_ms > 0 && elapsed.0 > 0).then_some(elapsed)
    }
}

/// The evidence a decisive observation contributes after selection by content key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatisticsFact<'a> {
    Converted {
        codec: &'a VideoCodec,
        finished_at: Option<UnixMillis>,
        sizes: Option<MeasuredSizes>,
        analyzing: Option<DurationMs>,
        encoding: Option<DurationMs>,
        quality: MetricScore,
        crf: Crf,
    },
    Remuxed {
        sizes: Option<MeasuredSizes>,
    },
    NotWorthwhile,
}

/// A prediction and the measurement that tests it, from the same run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PredictionPair<'a> {
    pub source: &'a SourceFacts,
    pub metric: QualityMetric,
    pub predicted: &'a SearchMeasurement,
    pub measured: MeasuredSizes,
    pub encoding: DurationMs,
}

/// Translated evidence, a labelled cohort of its own: it is never
/// deduplicated against native observations, since the two share no
/// identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedFact<'a> {
    pub search_duration: Option<DurationMs>,
    pub source: &'a TranslatedSource,
    pub metric: QualityMetric,
    pub kind: ImportedKind,
    pub updated_at: Option<UnixMillis>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedKind {
    /// Quality-prior evidence only: the origin kept no profile, so this is
    /// never a reusable analysis.
    Analyzed { quality: TranslatedQuality },
    Converted {
        quality: TranslatedQuality,
        /// Present only when the record held both the source and output size.
        sizes: Option<MeasuredSizes>,
        encode_duration: Option<DurationMs>,
    },
    NotWorthwhile {
        requested: Option<QualityTarget>,
        floor: Option<QualityTarget>,
    },
}

impl Observation {
    #[must_use]
    pub fn id(&self) -> ObservationId {
        match self {
            Self::Native(native) => ObservationId::Native(native.run_id),
            Self::Translated(translated) => ObservationId::Translated(translated.id()),
        }
    }

    /// The instant History browses by `Date`: a native finish instant or a
    /// translated record's last update, which are different claims.
    #[must_use]
    pub fn dated_at(&self) -> Option<UnixMillis> {
        match self {
            Self::Native(native) => native.finished_at,
            Self::Translated(translated) => translated.updated_at,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Native(native) => native.validate(),
            Self::Translated(translated) => translated.validate(),
        }
    }

    /// Whether this observation decides its content's standing. Translated
    /// evidence names no content and never does.
    #[must_use]
    pub fn decisive_fact(&self) -> Option<DecisiveFact<'_>> {
        self.native()?.decisive_fact()
    }

    #[must_use]
    pub fn reduction_fact(&self) -> Option<ReductionFact<'_>> {
        self.native()?.reduction_fact()
    }

    #[must_use]
    pub fn rate_sample(&self, operation: Operation) -> Option<RateSample<'_>> {
        self.native()?.rate_sample(operation)
    }

    #[must_use]
    pub fn statistics_fact(&self) -> Option<StatisticsFact<'_>> {
        self.native()?.statistics_fact()
    }

    #[must_use]
    pub fn prediction_pair(&self) -> Option<PredictionPair<'_>> {
        self.native()?.prediction_pair()
    }

    /// Eligible for the imported cohort: every translated observation.
    /// Native observations are never imported evidence.
    #[must_use]
    pub fn imported_fact(&self) -> Option<ImportedFact<'_>> {
        let Self::Translated(translated) = self else {
            return None;
        };
        Some(imported_fact(
            &translated.source,
            translated.origin.quality_metric(),
            translated.outcome.clone(),
            translated.updated_at,
            translated.search_duration,
        ))
    }

    fn native(&self) -> Option<&NativeObservation> {
        match self {
            Self::Native(native) => Some(native),
            Self::Translated(_) => None,
        }
    }
}

fn imported_fact(
    source: &TranslatedSource,
    metric: QualityMetric,
    outcome: TranslatedOutcome,
    updated_at: Option<UnixMillis>,
    search_duration: Option<DurationMs>,
) -> ImportedFact<'_> {
    let kind = match outcome {
        TranslatedOutcome::Converted {
            quality,
            output_size,
            encode_duration,
        } => ImportedKind::Converted {
            quality,
            sizes: source
                .size_bytes
                .zip(output_size)
                .map(|(input, output)| MeasuredSizes { input, output }),
            encode_duration,
        },
        TranslatedOutcome::NotWorthwhile { requested, floor } => {
            ImportedKind::NotWorthwhile { requested, floor }
        }
        TranslatedOutcome::Analyzed { quality } => ImportedKind::Analyzed { quality },
    };
    ImportedFact {
        search_duration,
        source,
        metric,
        kind,
        updated_at,
    }
}

impl NativeObservation {
    /// Consistency the type shape cannot express. Every observation derived
    /// from folded state satisfies this; deserialized fixtures prove which
    /// shapes the contract rejects.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.revisions.validate()?;
        if let Some(source) = &self.source {
            source
                .audio
                .iter()
                .try_for_each(crate::AudioStreamMeta::validate)?;
        }
        if let Some(remote) = self.remote
            && (!remote.slot.is_remote()
                || self.source.is_none()
                || self.operation != Operation::Convert
                || matches!(
                    self.outcome,
                    ObservedOutcome::Analyzed { .. } | ObservedOutcome::Remuxed { .. }
                ))
        {
            return Err("remote evidence requires an observed encode on a worker slot");
        }
        match &self.outcome {
            ObservedOutcome::Analyzed { search } => search.analysis.validate_consistent(),
            ObservedOutcome::Converted { search, encode } => {
                search.analysis.validate_consistent()?;
                if matches!(encode.measurement, EncodeMeasurement::Live { .. })
                    && encode.duration.is_none()
                {
                    return Err("live encode measurement requires an encode duration");
                }
                Ok(())
            }
            ObservedOutcome::Failed { kind, .. } if kind.is_reservation_only() => {
                Err("a reservation failure cannot produce a run observation")
            }
            ObservedOutcome::Failed {
                kind,
                unqualified_search,
            } => kind.validate_search(unqualified_search.as_deref()),
            ObservedOutcome::Remuxed { .. }
            | ObservedOutcome::Stopped
            | ObservedOutcome::Incomplete => Ok(()),
            ObservedOutcome::NotWorthwhile {
                metric,
                fallback,
                attempts,
                ..
            } => {
                metric.validate_target(fallback.requested())?;
                if attempts.is_empty() {
                    return Err("not-worthwhile observation carries no attempts");
                }
                if attempts
                    .iter()
                    .any(|attempt| !fallback.contains(attempt.target))
                {
                    return Err("not-worthwhile attempt targets outside the fallback range");
                }
                attempts
                    .iter()
                    .filter_map(|attempt| attempt.last_measurement.as_ref())
                    .try_for_each(|measurement| measurement.validate(*metric))
            }
        }
    }

    /// The content this observation is about, when identified.
    #[must_use]
    pub(crate) fn content_key(&self) -> Option<&ContentKey> {
        self.source.as_ref().map(|source| &source.content_key)
    }

    /// Whether this observation decides its content's standing, whatever
    /// its evidence is worth to an aggregate.
    #[must_use]
    pub(crate) fn decisive_fact(&self) -> Option<DecisiveFact<'_>> {
        let kind = match &self.outcome {
            ObservedOutcome::Converted { .. } => DecisiveKind::Converted,
            ObservedOutcome::Remuxed { .. } => DecisiveKind::Remuxed,
            ObservedOutcome::NotWorthwhile {
                metric, fallback, ..
            } => DecisiveKind::NotWorthwhile {
                metric: *metric,
                fallback: *fallback,
            },
            ObservedOutcome::Analyzed { .. }
            | ObservedOutcome::Failed { .. }
            | ObservedOutcome::Stopped
            | ObservedOutcome::Incomplete => return None,
        };
        Some(DecisiveFact {
            content_key: self.content_key()?,
            kind,
            finished_at: self.finished_at,
        })
    }

    /// Eligible for output-size reduction aggregates: a produced output with
    /// both sizes measured.
    #[must_use]
    pub(crate) fn reduction_fact(&self) -> Option<ReductionFact<'_>> {
        let source = self.source.as_ref()?;
        let (kind, sizes, search) = match &self.outcome {
            ObservedOutcome::Converted { search, encode } => (
                OutputKind::Converted,
                encode.measurement.sizes()?,
                Some(&search.analysis),
            ),
            ObservedOutcome::Remuxed { remux } => {
                (OutputKind::Remuxed, remux.measurement.sizes()?, None)
            }
            ObservedOutcome::Analyzed { .. }
            | ObservedOutcome::NotWorthwhile { .. }
            | ObservedOutcome::Failed { .. }
            | ObservedOutcome::Stopped
            | ObservedOutcome::Incomplete => return None,
        };
        Some(ReductionFact {
            source,
            kind,
            sizes,
            finished_at: self.finished_at,
            search,
        })
    }

    #[must_use]
    pub(crate) fn statistics_fact(&self) -> Option<StatisticsFact<'_>> {
        let source = self.source.as_ref()?;
        match &self.outcome {
            ObservedOutcome::Converted { search, encode } => Some(StatisticsFact::Converted {
                codec: &source.codec,
                finished_at: self.finished_at,
                sizes: encode.measurement.sizes(),
                analyzing: self
                    .rate_sample(Operation::Analyze)
                    .map(|sample| sample.elapsed),
                encoding: self
                    .rate_sample(Operation::Convert)
                    .map(|sample| sample.elapsed),
                quality: MetricScore {
                    metric: search.analysis.profile.metric,
                    score: search.analysis.measurement.score,
                },
                crf: search.analysis.measurement.crf,
            }),
            ObservedOutcome::Remuxed { remux } => Some(StatisticsFact::Remuxed {
                sizes: remux.measurement.sizes(),
            }),
            ObservedOutcome::NotWorthwhile { .. } => Some(StatisticsFact::NotWorthwhile),
            ObservedOutcome::Analyzed { .. }
            | ObservedOutcome::Failed { .. }
            | ObservedOutcome::Stopped
            | ObservedOutcome::Incomplete => None,
        }
    }

    /// Eligible for the time cohort of `operation`: the phase ran in this
    /// run against a source of known positive duration. Analyze samples come
    /// from analyzed and converted outcomes. Encode samples come from
    /// conversions.
    #[must_use]
    pub(crate) fn rate_sample(&self, operation: Operation) -> Option<RateSample<'_>> {
        let source = self.source.as_ref()?;
        let elapsed = match (operation, &self.outcome) {
            (
                Operation::Analyze,
                ObservedOutcome::Analyzed { search } | ObservedOutcome::Converted { search, .. },
            ) => search.duration?,
            (Operation::Convert, ObservedOutcome::Converted { encode, .. }) => encode.duration?,
            (
                Operation::Analyze,
                ObservedOutcome::Remuxed { .. }
                | ObservedOutcome::NotWorthwhile { .. }
                | ObservedOutcome::Failed { .. }
                | ObservedOutcome::Stopped
                | ObservedOutcome::Incomplete,
            )
            | (
                Operation::Convert,
                ObservedOutcome::Analyzed { .. }
                | ObservedOutcome::Remuxed { .. }
                | ObservedOutcome::NotWorthwhile { .. }
                | ObservedOutcome::Failed { .. }
                | ObservedOutcome::Stopped
                | ObservedOutcome::Incomplete,
            ) => return None,
        };
        Some(RateSample {
            source,
            elapsed: RateSample::qualified_elapsed(source.duration_ms, elapsed)?,
            throttled: self.throttled,
        })
    }

    /// Eligible for prediction backtests: a conversion whose search
    /// predicted and whose encode measured sizes and time.
    #[must_use]
    pub(crate) fn prediction_pair(&self) -> Option<PredictionPair<'_>> {
        let source = self.source.as_ref()?;
        let ObservedOutcome::Converted { search, encode } = &self.outcome else {
            return None;
        };
        Some(PredictionPair {
            source,
            metric: search.analysis.profile.metric,
            predicted: &search.analysis.measurement,
            measured: encode.measurement.sizes()?,
            encoding: encode.duration?,
        })
    }
}

impl EncodeMeasurement {
    #[must_use]
    pub fn sizes(&self) -> Option<MeasuredSizes> {
        match self {
            Self::Live { sizes, .. } => Some(*sizes),
            Self::Recovered { sizes } => *sizes,
        }
    }
}

impl RemuxMeasurement {
    #[must_use]
    pub fn sizes(&self) -> Option<MeasuredSizes> {
        match self {
            Self::Live { sizes } => Some(*sizes),
            Self::Recovered { sizes } => *sizes,
        }
    }
}

/// Terminal run outcomes counted across every conversion run, independent of
/// the per-content current verdicts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct RunTotals {
    pub analyzed: u32,
    pub converted: u32,
    pub remuxed: u32,
    pub not_worthwhile: u32,
    pub stopped: u32,
    pub incomplete: u32,
    pub skipped: u32,
    pub failed: u32,
}

impl RunTotals {
    pub(crate) fn count(&mut self, outcome: &ItemOutcome) {
        use crate::HistoryOutcome;
        self.count_recorded(match outcome {
            ItemOutcome::Analyzed => HistoryOutcome::Analyzed,
            ItemOutcome::Converted(_) => HistoryOutcome::Converted,
            ItemOutcome::Remuxed(_) => HistoryOutcome::Remuxed,
            ItemOutcome::NotWorthwhile { .. } => HistoryOutcome::NotWorthwhile,
            ItemOutcome::Stopped => HistoryOutcome::Stopped,
            ItemOutcome::Incomplete => HistoryOutcome::Incomplete,
            ItemOutcome::Skipped { .. } => {
                self.skipped = self.skipped.saturating_add(1);
                return;
            }
            ItemOutcome::Failed(_) => HistoryOutcome::Failed,
        });
    }

    /// A prepared skip has no observation and is counted separately.
    pub fn count_recorded(&mut self, outcome: crate::HistoryOutcome) {
        use crate::HistoryOutcome;
        let counter = match outcome {
            HistoryOutcome::Analyzed => &mut self.analyzed,
            HistoryOutcome::Converted => &mut self.converted,
            HistoryOutcome::Remuxed => &mut self.remuxed,
            HistoryOutcome::NotWorthwhile => &mut self.not_worthwhile,
            HistoryOutcome::Stopped => &mut self.stopped,
            HistoryOutcome::Incomplete => &mut self.incomplete,
            HistoryOutcome::Failed => &mut self.failed,
        };
        *counter = counter.saturating_add(1);
    }
}

#[cfg(test)]
pub(crate) fn run_totals(state: &DurableState) -> RunTotals {
    let mut runs = RunTotals::default();
    for run in state.conversion_runs.values() {
        if let Some(outcome) = run.outcome() {
            runs.count(outcome);
        }
    }

    runs
}

/// Every terminal, non-skipped run as a native observation, in run order.
#[must_use]
pub fn observations(state: &DurableState) -> Vec<NativeObservation> {
    state
        .conversion_runs
        .values()
        .filter_map(|run| observe(state, run))
        .collect()
}

impl DurableState {
    /// The observation for a prepared, reportable terminal run.
    #[must_use]
    pub fn observe_run(&self, run_id: RunId) -> Option<NativeObservation> {
        observe(self, self.conversion_runs.get(&run_id)?)
    }
}

impl NativeRecording {
    pub(crate) fn from_terminal(
        state: &DurableState,
        run: &ConversionRun,
        observation: NativeObservation,
        capture_paths: bool,
    ) -> Self {
        Self {
            observation,
            paths: capture_paths.then(|| ObservationPaths {
                source: run.spec.input.clone(),
                output: state
                    .outputs
                    .get(&run.spec.run_id)
                    .filter(|output| output.settled_identity().is_some())
                    .map(|output| output.final_path.clone()),
            }),
        }
    }
}

pub(crate) fn checked_terminal_observation(
    state: &DurableState,
    run: &ConversionRun,
) -> Result<Option<NativeObservation>, &'static str> {
    if matches!(run.outcome(), None | Some(ItemOutcome::Skipped { .. })) {
        return Ok(None);
    }
    let observation = observe(state, run).ok_or("reportable terminal has no observation")?;
    observation.validate()?;
    Ok(Some(observation))
}

/// The latest decisive observation about `content_key` among
/// `observations` in recording order, or `None` when nothing has decided
/// its standing. Display standing only: queue eligibility keeps reading the
/// record's verdict.
#[must_use]
pub fn standing<'a>(
    observations: &'a [Observation],
    content_key: &ContentKey,
) -> Option<&'a Observation> {
    observations.iter().rev().find(|observation| {
        observation
            .decisive_fact()
            .is_some_and(|fact| fact.content_key == content_key)
    })
}

fn observe(state: &DurableState, run: &ConversionRun) -> Option<NativeObservation> {
    let finished = run.finished()?;
    let output_content_key = run
        .output_content_key(state.outputs.get(&run.spec.run_id))
        .cloned();
    let outcome = match &finished.outcome {
        ItemOutcome::Skipped { .. } => return None,
        ItemOutcome::Analyzed => ObservedOutcome::Analyzed {
            search: search_evidence(run, finished)?,
        },
        ItemOutcome::Converted(evidence) => ObservedOutcome::Converted {
            search: search_evidence(run, finished)?,
            encode: EncodeEvidence {
                measurement: match evidence {
                    EncodeCompletion::LiveEncode {
                        input_size,
                        output_size,
                        encode_decode,
                    } => EncodeMeasurement::Live {
                        sizes: MeasuredSizes {
                            input: *input_size,
                            output: *output_size,
                        },
                        decode: *encode_decode,
                    },
                    EncodeCompletion::RecoveredAtStartup => EncodeMeasurement::Recovered {
                        sizes: recovered_sizes(state, run.spec.run_id),
                    },
                },
                duration: phase_duration(&finished.phase_spans, JobPhase::Encoding),
                output_content_key,
            },
        },
        ItemOutcome::Remuxed(evidence) => ObservedOutcome::Remuxed {
            remux: RemuxEvidence {
                measurement: match evidence {
                    RemuxCompletion::LiveRemux {
                        input_size,
                        output_size,
                    } => RemuxMeasurement::Live {
                        sizes: MeasuredSizes {
                            input: *input_size,
                            output: *output_size,
                        },
                    },
                    RemuxCompletion::RecoveredAtStartup => RemuxMeasurement::Recovered {
                        sizes: recovered_sizes(state, run.spec.run_id),
                    },
                },
                output_content_key,
            },
        },
        ItemOutcome::NotWorthwhile { attempts } => ObservedOutcome::NotWorthwhile {
            duration: phase_duration(&finished.phase_spans, JobPhase::Analyzing),
            metric: run.spec.execution.profile.metric,
            fallback: run.spec.execution.fallback,
            attempts: attempts.clone(),
        },
        ItemOutcome::Failed(facts) => ObservedOutcome::Failed {
            kind: facts.kind,
            unqualified_search: facts.unqualified_search.clone(),
        },
        ItemOutcome::Stopped => ObservedOutcome::Stopped,
        ItemOutcome::Incomplete => ObservedOutcome::Incomplete,
    };
    let profile = &run.spec.execution.profile;
    Some(NativeObservation {
        run_id: run.spec.run_id,
        remote: run.spec.remote_platform.map(|platform| RemoteExecution {
            slot: run.spec.slot,
            platform,
        }),
        operation: run.spec.parameters.operation,
        throttled: run.spec.background_cores.is_some(),
        source: run.spec.source.as_ref().map(|source| source.facts.clone()),
        revisions: profile.revisions.clone(),
        outcome,
        started_at: finished.started_at,
        finished_at: Some(finished.finished_at),
    })
}

fn search_evidence(run: &ConversionRun, finished: &FinishedRun) -> Option<SearchEvidence> {
    Some(SearchEvidence {
        analysis: run.analysis.clone()?,
        duration: phase_duration(&finished.phase_spans, JobPhase::Analyzing),
    })
}

/// A crash-recovered success measured nothing itself; the promoted artifact
/// identity in the output transaction is the only verified size source.
pub(crate) fn recovered_sizes(state: &DurableState, run_id: RunId) -> Option<MeasuredSizes> {
    let transaction = state.outputs.get(&run_id)?;
    let artifact = transaction.promoted_identity()?;
    Some(MeasuredSizes {
        input: transaction.input_identity.size,
        output: artifact.destructive.size,
    })
}

/// Total wall time of one phase; `None` when the run recorded no span of
/// that phase, which is distinct from a zero-length phase.
pub(crate) fn phase_duration(spans: &[PhaseSpan], phase: JobPhase) -> Option<DurationMs> {
    let mut measured = false;
    let mut total: u64 = 0;
    for span in spans.iter().filter(|span| span.phase == phase) {
        measured = true;
        total = total.saturating_add(span.duration.0);
    }
    measured.then_some(DurationMs(total))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use proptest::prelude::*;

    use super::*;
    use crate::test_support::{analysis, finished_run, identity, key, live, meta};
    use crate::{
        ArtifactIdentity, ConversionRun, Crf, DurableState, FailureFacts, FileRecord, ImportOrigin,
        JobAction, MediaSkipReason, OutputState, OutputTransaction, PolicySkipReason, QualityScore,
        RecordKey, Replacement, RunStage, TerminalSkipReason, VideoCodec,
    };

    const FINISHED: UnixMillis = UnixMillis(1_700_000_000_000);

    fn state_with(runs: Vec<ConversionRun>) -> DurableState {
        let mut state = DurableState::default();
        for run in runs {
            if let Some(content_key) = run.spec.content_key()
                && !state.records.contains_key(content_key)
            {
                state.records.insert(
                    content_key.clone(),
                    FileRecord::new(meta(VideoCodec::Hevc, 8_000), crate::UnixMillis(10)),
                );
            }
            state.conversion_runs.insert(run.spec.run_id, run);
        }
        state
    }

    fn run(id: u64, content: &str, outcome: ItemOutcome) -> ConversionRun {
        let mut run = finished_run(id, &key(content), outcome, UnixMillis(FINISHED.0 + id));
        let RunStage::Finished(finished) = &mut run.stage else {
            panic!("finished_run builds a finished run");
        };
        match &finished.outcome {
            ItemOutcome::Remuxed(_) => {
                run.analysis = None;
                run.spec.action = JobAction::Remux;
                finished.phase_spans.clear();
            }
            ItemOutcome::NotWorthwhile { .. } => {
                run.analysis = None;
                finished.phase_spans.truncate(1);
            }
            ItemOutcome::Analyzed => {
                run.spec.parameters.operation = Operation::Analyze;
                run.spec.action = JobAction::Analyze {
                    selected_analysis: None,
                };
                finished.phase_spans.truncate(1);
            }
            ItemOutcome::Converted(_)
            | ItemOutcome::Stopped
            | ItemOutcome::Incomplete
            | ItemOutcome::Skipped { .. }
            | ItemOutcome::Failed(_) => {}
        }
        run
    }

    fn not_worthwhile() -> ItemOutcome {
        ItemOutcome::NotWorthwhile {
            attempts: vec![AnalysisAttempt {
                target: QualityTarget(95),
                last_measurement: None,
            }],
        }
    }

    fn committed_output(run_id: u64, input: u64, output: u64) -> OutputTransaction {
        OutputTransaction {
            run_id: RunId(run_id),
            input: PathBuf::from(format!("input-{run_id}.mkv")),
            input_identity: identity(input),
            staging: PathBuf::from("staging"),
            final_path: PathBuf::from("final.mkv"),
            final_preimage: None,
            replacement: Replacement::KeepOriginal,
            state: OutputState::Committed {
                final_identity: ArtifactIdentity {
                    content_key: key("output"),
                    destructive: identity(output),
                },
            },
        }
    }

    #[expect(clippy::expect_used, reason = "test assertion")]
    fn only(state: &DurableState) -> NativeObservation {
        let mut found = observations(state);
        assert_eq!(found.len(), 1, "exactly one observation");
        found.pop().expect("length checked")
    }

    #[test]
    fn reduction_percent_is_signed_and_absent_without_input() {
        for (input, output, expected) in [
            (400, 100, Some(75.0)),
            (400, 400, Some(0.0)),
            (400, 0, Some(100.0)),
            (200, 300, Some(-50.0)),
            (u64::MAX, 0, Some(100.0)),
            (0, 20, None),
            (0, 0, None),
        ] {
            assert_eq!(crate::reduction_percent(input, output), expected);
        }
    }

    #[test]
    fn every_terminal_outcome_except_skipped_becomes_one_observation() {
        let state = state_with(vec![
            run(1, "a", ItemOutcome::Analyzed),
            run(2, "a", ItemOutcome::Converted(live(8_000, 3_000))),
            run(
                3,
                "b",
                ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                    input_size: 8_000,
                    output_size: 7_900,
                }),
            ),
            run(4, "c", not_worthwhile()),
            run(
                5,
                "d",
                ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeRun, "boom")),
            ),
            run(6, "d", ItemOutcome::Stopped),
            run(7, "d", ItemOutcome::Incomplete),
            run(
                8,
                "e",
                ItemOutcome::Skipped {
                    reason: TerminalSkipReason::Policy(PolicySkipReason::Media(
                        MediaSkipReason::AlreadyAv1Matroska,
                    )),
                },
            ),
            ConversionRun {
                stage: RunStage::Running {
                    started_at: FINISHED,
                },
                ..run(9, "f", ItemOutcome::Stopped)
            },
        ]);
        let found = observations(&state);
        let ids: Vec<u64> = found
            .iter()
            .map(|observation| observation.run_id.0)
            .collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7]);
        for observation in &found {
            assert_eq!(observation.validate(), Ok(()));
            assert_eq!(
                observation.finished_at,
                Some(UnixMillis(FINISHED.0 + observation.run_id.0))
            );
        }
        let outcomes: Vec<&ObservedOutcome> = found.iter().map(|found| &found.outcome).collect();
        let [
            analyzed,
            converted,
            remuxed,
            not_worthwhile,
            failed,
            stopped,
            incomplete,
        ] = outcomes.as_slice()
        else {
            panic!("seven observations");
        };
        assert!(matches!(analyzed, ObservedOutcome::Analyzed { .. }));
        assert!(matches!(converted, ObservedOutcome::Converted { .. }));
        assert!(matches!(remuxed, ObservedOutcome::Remuxed { .. }));
        assert!(matches!(
            not_worthwhile,
            ObservedOutcome::NotWorthwhile { fallback, .. } if *fallback == crate::FallbackRange::default()
        ));
        assert_eq!(
            *failed,
            &ObservedOutcome::Failed {
                kind: FailureKind::EncodeRun,
                unqualified_search: None,
            }
        );
        assert_eq!(*stopped, &ObservedOutcome::Stopped);
        assert_eq!(*incomplete, &ObservedOutcome::Incomplete);
    }

    #[test]
    fn failed_history_retains_typed_kind_without_operational_prose()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = "/synthetic/private-video.mkv";
        for kind in [
            FailureKind::EncodeRun,
            FailureKind::AdapterPanicked {
                cleanup_failed: false,
            },
            FailureKind::AdapterPanicked {
                cleanup_failed: true,
            },
        ] {
            let facts =
                FailureFacts::new(kind, format!("ffmpeg -i {path}; cleanup failed: {path}"))
                    .with_diagnostic(crate::DiagnosticTail::truncated(&format!(
                        "Error opening {path}"
                    )));
            let outcome = ItemOutcome::Failed(facts);
            let state = state_with(vec![run(1, "a", outcome.clone())]);
            let observation = only(&state);
            assert_eq!(
                observation.outcome,
                ObservedOutcome::Failed {
                    kind,
                    unqualified_search: None
                }
            );
            let encoded = serde_json::to_string(&observation)?;
            assert!(!encoded.contains(path));
            assert!(!encoded.contains("message"));
            assert!(!encoded.contains("diagnostic"));
            assert_eq!(
                state
                    .conversion_runs
                    .get(&RunId(1))
                    .and_then(ConversionRun::outcome),
                Some(&outcome)
            );
        }
        Ok(())
    }

    #[test]
    fn failed_history_rejects_free_form_prose_fields() {
        for field in ["message", "diagnostic", "facts"] {
            let mut failure = serde_json::json!({ "kind": "EncodeRun" });
            let Some(fields) = failure.as_object_mut() else {
                panic!("failure fixture is an object");
            };
            fields.insert(
                field.to_owned(),
                serde_json::json!("ffmpeg -i /synthetic/private-video.mkv"),
            );
            assert!(
                serde_json::from_value::<ObservedOutcome>(serde_json::json!({
                    "Failed": failure
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn live_conversion_carries_predictions_and_measurements_apart() {
        let state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(live(8_000, 3_000)),
        )]);
        let observation = only(&state);
        let ObservedOutcome::Converted { search, encode } = &observation.outcome else {
            panic!("converted observation");
        };
        assert_eq!(search.analysis, analysis(24_000, 9_512));
        assert_eq!(search.duration, Some(DurationMs(60_000)));
        assert_eq!(
            encode.measurement,
            EncodeMeasurement::Live {
                sizes: MeasuredSizes {
                    input: 8_000,
                    output: 3_000
                },
                decode: DecodeMode::Software,
            }
        );
        assert_eq!(encode.duration, Some(DurationMs(240_000)));
        let Some(source) = &observation.source else {
            panic!("identified source");
        };
        assert_eq!(source.content_key, key("a"));
        assert_eq!((source.width, source.height), (1920, 1080));
        assert_eq!(source.duration_ms, 600_000);
    }

    #[test]
    fn recovered_success_takes_sizes_only_from_the_promoted_artifact() {
        let mut state = state_with(vec![
            run(
                1,
                "a",
                ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            ),
            run(
                2,
                "b",
                ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            ),
        ]);
        state
            .outputs
            .insert(RunId(1), committed_output(1, 8_000, 3_000));
        let found = observations(&state);
        let measurements: Vec<&EncodeMeasurement> = found
            .iter()
            .filter_map(|observation| match &observation.outcome {
                ObservedOutcome::Converted { encode, .. } => Some(&encode.measurement),
                _ => None,
            })
            .collect();
        assert_eq!(
            measurements,
            vec![
                &EncodeMeasurement::Recovered {
                    sizes: Some(MeasuredSizes {
                        input: 8_000,
                        output: 3_000
                    })
                },
                &EncodeMeasurement::Recovered { sizes: None },
            ]
        );
    }

    #[test]
    fn analysis_and_history_share_recovered_output_sizes() -> Result<(), &'static str> {
        use crate::{
            AppState, ApplicableLevel, ClaimId, ConversionSummary, DurableDelta,
            HistoryBrowseFacts, QueueItemId, ScanFacts, fold, project_row_status,
        };

        let source = key("source");
        let recovered = ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup);
        let mut durable = state_with(vec![run(1, "source", recovered.clone())]);
        durable
            .outputs
            .insert(RunId(1), committed_output(1, 8_000, 3_000));
        fold(
            &mut durable,
            &DurableDelta::ItemFinished {
                stage: crate::TerminalStage::Prepared,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(1),
                outcome: recovered,
                at: FINISHED,
                phase_spans: Vec::new(),
            },
        );
        let state = AppState {
            durable,
            ..AppState::default()
        };
        let status = project_row_status(
            &state,
            ScanFacts::Scanned {
                content_key: &source,
                metadata: &meta(VideoCodec::Hevc, 8_000),
            },
        );
        let ApplicableLevel::Converted {
            summary:
                ConversionSummary::Encoded {
                    input_size,
                    output_size,
                    encoding_time,
                    ..
                },
        } = status.applicable
        else {
            return Err("recovered run must have a conversion summary");
        };
        let observation = state
            .durable
            .observe_run(RunId(1))
            .ok_or("recovered run must have a History observation")?;
        let facts = HistoryBrowseFacts::of(&Observation::Native(Box::new(observation)));
        assert_eq!((input_size, output_size), (Some(8_000), Some(3_000)));
        assert_eq!((input_size, output_size), (facts.before, facts.after));
        assert_eq!(encoding_time, None);
        assert_eq!(facts.took, None);
        Ok(())
    }

    const LEDGER_SHAPES: u64 = 9;
    const LEDGER_RUNS: u64 = 5_000 * LEDGER_SHAPES;

    fn ledger_sizes(run: u64) -> (u64, u64) {
        let input = 4_000 + run * 7;
        let output = match run % 3 {
            0 => input / 3,
            1 => input - 1,
            _ => input + run,
        };
        (input, output)
    }

    fn ledger_outcome(run: u64) -> ItemOutcome {
        let (input_size, output_size) = ledger_sizes(run);
        match run % LEDGER_SHAPES {
            0 => ItemOutcome::Converted(live(input_size, output_size)),
            1 | 2 => ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            3 => ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size,
                output_size,
            }),
            4 => ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup),
            5 => ItemOutcome::Analyzed,
            6 => not_worthwhile(),
            7 => ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeRun, "boom")),
            _ => ItemOutcome::Stopped,
        }
    }

    fn ledger_spans(run: u64) -> Vec<PhaseSpan> {
        let analyzing = PhaseSpan {
            phase: JobPhase::Analyzing,
            duration: DurationMs(60_000),
        };
        match run % LEDGER_SHAPES {
            0 => vec![
                analyzing,
                PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(1_000 + run),
                },
            ],
            5 | 6 => vec![analyzing],
            _ => Vec::new(),
        }
    }

    fn finish_ledger_run(state: &mut DurableState, id: u64, content: u64, outcome: ItemOutcome) {
        use crate::{ClaimId, DurableDelta, QueueItemId, SourceFacts, fold, test_support};

        let (input, _) = ledger_sizes(content);
        let source = key(&format!("work-{content}"));
        let media = meta(VideoCodec::Hevc, input);
        let mut finished = run(id, &source.0, outcome.clone());
        finished.spec.source = Some(test_support::prepared_source(SourceFacts::from_media(
            source.clone(),
            &media,
        )));
        state
            .records
            .entry(source)
            .or_insert_with(|| FileRecord::new(media, UnixMillis(10)));
        state.conversion_runs.insert(RunId(id), finished);
        fold(
            state,
            &DurableDelta::ItemFinished {
                stage: crate::TerminalStage::Prepared,
                item_id: QueueItemId(id),
                claim_id: ClaimId(id),
                run_id: RunId(id),
                outcome,
                at: UnixMillis(FINISHED.0 + id),
                phase_spans: if id == content {
                    ledger_spans(id)
                } else {
                    Vec::new()
                },
            },
        );
    }

    fn mixed_ledger() -> DurableState {
        let mut state = DurableState::default();
        for id in 1..=LEDGER_RUNS {
            let (input, output) = ledger_sizes(id);
            if id % LEDGER_SHAPES <= 4 {
                let mut transaction = committed_output(id, input, output);
                let final_identity = ArtifactIdentity {
                    content_key: key(&format!("output-{id}")),
                    destructive: identity(output),
                };
                if id % LEDGER_SHAPES == 2 {
                    transaction.replacement = Replacement::RetireOriginal;
                    transaction.state = OutputState::Retired { final_identity };
                } else {
                    transaction.state = OutputState::Committed { final_identity };
                }
                state.outputs.insert(RunId(id), transaction);
            }
            finish_ledger_run(&mut state, id, id, ledger_outcome(id));
        }
        for content in (1..=LEDGER_RUNS).step_by(4) {
            let outcome = if content % 8 == 1 {
                ItemOutcome::Stopped
            } else {
                ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeRun, "boom"))
            };
            finish_ledger_run(&mut state, LEDGER_RUNS + content, content, outcome);
        }
        state
    }

    /// Analysis rows and History pages are separate projections of one
    /// ledger. Each must report the same measured bytes, CRF and encode time
    /// for a run, and a later unsuccessful run of the same content must not
    /// move the row to evidence History does not show for the measured run.
    #[test]
    fn analysis_and_history_agree_on_every_run_of_a_mixed_ledger() -> Result<(), String> {
        use crate::{
            AppState, ApplicableLevel, ConversionSummary, HistoryBrowseFacts, ScanFacts,
            project_row_status,
        };

        let state = AppState {
            durable: mixed_ledger(),
            ..AppState::default()
        };
        let mut measured = 0_u64;
        for id in 1..=LEDGER_RUNS {
            let (input, output) = ledger_sizes(id);
            let source = key(&format!("work-{id}"));
            let observation = state
                .durable
                .observe_run(RunId(id))
                .ok_or_else(|| format!("run {id} has no History observation"))?;
            observation
                .validate()
                .map_err(|error| format!("run {id}: {error}"))?;
            let facts = HistoryBrowseFacts::of(&Observation::Native(Box::new(observation)));
            let status = project_row_status(
                &state,
                ScanFacts::Scanned {
                    content_key: &source,
                    metadata: &meta(VideoCodec::Hevc, input),
                },
            );
            let shape = id % LEDGER_SHAPES;
            let row = match status.applicable {
                ApplicableLevel::Converted {
                    summary:
                        ConversionSummary::Encoded {
                            input_size,
                            output_size,
                            encoding_time,
                            crf,
                            source_run,
                            ..
                        },
                } if shape <= 2 => Some((input_size, output_size, encoding_time, crf, source_run)),
                ApplicableLevel::Converted {
                    summary:
                        ConversionSummary::Remuxed {
                            input_size,
                            output_size,
                            source_run,
                            ..
                        },
                } if shape == 3 || shape == 4 => {
                    Some((input_size, output_size, None, None, source_run))
                }
                ApplicableLevel::Converted { .. } => {
                    return Err(format!("run {id} has the wrong conversion summary"));
                }
                _ => None,
            };
            let Some((input_size, output_size, encoding_time, crf, source_run)) = row else {
                if shape <= 4 {
                    return Err(format!("run {id} lost its conversion summary"));
                }
                assert_eq!((facts.before, facts.after), (Some(input), None), "run {id}");
                assert_eq!((facts.change, facts.took), (None, None), "run {id}");
                continue;
            };
            measured += 1;
            assert_eq!(source_run, RunId(id), "run {id}");
            assert_eq!(
                (input_size, output_size),
                (Some(input), Some(output)),
                "run {id}"
            );
            assert_eq!(
                (input_size, output_size),
                (facts.before, facts.after),
                "run {id}"
            );
            assert_eq!(
                encoding_time.map(|duration| duration.0),
                facts.took,
                "run {id}"
            );
            assert_eq!(facts.took, (shape == 0).then_some(1_000 + id), "run {id}");
            if shape <= 2 {
                assert_eq!(crf, facts.crf, "run {id}");
                assert!(crf.is_some(), "run {id}");
            } else {
                assert_eq!(facts.crf, None, "run {id}");
            }
        }
        assert_eq!(measured, LEDGER_RUNS / LEDGER_SHAPES * 5);
        Ok(())
    }

    #[test]
    fn phase_durations_are_absent_without_a_span_and_sum_repeated_spans() {
        let spans = vec![
            PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(10),
            },
            PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(5),
            },
        ];
        assert_eq!(
            phase_duration(&spans, JobPhase::Encoding),
            Some(DurationMs(15))
        );
        assert_eq!(phase_duration(&spans, JobPhase::Analyzing), None);
        assert_eq!(phase_duration(&[], JobPhase::Encoding), None);
    }

    #[test]
    fn a_run_without_prepared_source_has_no_eligible_facts() {
        let mut state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(live(8_000, 3_000)),
        )]);
        state.records.clear();
        for run in state.conversion_runs.values_mut() {
            run.spec.source = None;
        }
        let observation = only(&state);
        assert_eq!(observation.source, None);
        assert!(observation.decisive_fact().is_none());
        assert!(observation.reduction_fact().is_none());
        assert!(observation.rate_sample(Operation::Convert).is_none());
        assert!(observation.prediction_pair().is_none());
    }

    #[test]
    fn prepared_source_facts_survive_record_changes_and_removal() {
        let mut state = state_with(vec![run(1, "a", ItemOutcome::Stopped)]);
        let before = only(&state);
        for record in state.records.values_mut() {
            record.metadata.rotation_degrees = 90;
            record.metadata.size_bytes = 1;
        }
        assert_eq!(only(&state), before);
        state.records.clear();
        assert_eq!(only(&state), before);
    }

    #[test]
    fn standing_is_the_latest_decisive_observation_per_content() {
        let state = state_with(vec![
            run(1, "a", ItemOutcome::Converted(live(8_000, 3_000))),
            run(
                2,
                "a",
                ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeRun, "x")),
            ),
            run(3, "a", ItemOutcome::Analyzed),
            run(4, "b", not_worthwhile()),
            run(5, "b", ItemOutcome::Converted(live(8_000, 3_000))),
            run(6, "c", ItemOutcome::Stopped),
        ]);
        let mut found: Vec<Observation> = observations(&state)
            .into_iter()
            .map(|native| Observation::Native(Box::new(native)))
            .collect();
        found.push(Observation::Translated(Box::new(translated(
            "00000000000000a1",
            converted_quality(),
        ))));
        let standing_run = |name: &str| {
            standing(&found, &key(name)).map(|found| match found.id() {
                ObservationId::Native(run_id) => run_id,
                ObservationId::Translated(id) => panic!("translated standing {id:?}"),
            })
        };
        assert_eq!(standing_run("a"), Some(RunId(1)));
        assert_eq!(standing_run("b"), Some(RunId(5)));
        assert_eq!(standing_run("c"), None);
        assert_eq!(standing_run("missing"), None);
    }

    fn converted_quality() -> TranslatedOutcome {
        TranslatedOutcome::Converted {
            quality: TranslatedQuality {
                crf: Some(Crf(30_000)),
                score: Some(QualityScore(9_512)),
                target: Some(QualityTarget(95)),
            },
            output_size: Some(3_000),
            encode_duration: Some(DurationMs(240_000)),
        }
    }

    fn translated(record_key: &str, outcome: TranslatedOutcome) -> TranslatedObservation {
        TranslatedObservation {
            first_seen: None,
            search_duration: None,
            origin: ImportOrigin::V2History,
            record_key: RecordKey::new(record_key.to_owned())
                .unwrap_or_else(|error| panic!("{record_key}: {error}")),
            source: TranslatedSource {
                audio: None,
                bitrate_bps: None,
                codec: Some(VideoCodec::H264),
                width: Some(1920),
                height: Some(1080),
                duration_ms: Some(600_000),
                size_bytes: Some(8_000),
            },
            outcome,
            updated_at: None,
        }
    }

    #[test]
    fn the_enum_delegates_native_accessors_and_identifies_both_kinds() {
        let state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(live(8_000, 3_000)),
        )]);
        let native = only(&state);
        let wrapped = Observation::Native(Box::new(native.clone()));
        assert_eq!(wrapped.id(), ObservationId::Native(RunId(1)));
        assert_eq!(wrapped.dated_at(), native.finished_at);
        assert_eq!(wrapped.validate(), Ok(()));
        assert_eq!(wrapped.decisive_fact(), native.decisive_fact());
        assert_eq!(wrapped.reduction_fact(), native.reduction_fact());
        assert_eq!(wrapped.statistics_fact(), native.statistics_fact());
        assert!(wrapped.reduction_fact().is_some());
        for operation in [Operation::Analyze, Operation::Convert] {
            assert_eq!(
                wrapped.rate_sample(operation),
                native.rate_sample(operation)
            );
            assert!(wrapped.rate_sample(operation).is_some());
        }
        assert_eq!(wrapped.prediction_pair(), native.prediction_pair());
        assert!(wrapped.prediction_pair().is_some());
        assert_eq!(wrapped.imported_fact(), None);

        let mut imported = translated("00000000000000a1", converted_quality());
        imported.updated_at = Some(FINISHED);
        let wrapped = Observation::Translated(Box::new(imported.clone()));
        assert_eq!(wrapped.id(), ObservationId::Translated(imported.id()));
        assert_eq!(wrapped.dated_at(), Some(FINISHED));
        assert_eq!(wrapped.decisive_fact(), None);
        assert_eq!(wrapped.statistics_fact(), None);
        assert_eq!(wrapped.reduction_fact(), None);
        assert_eq!(wrapped.rate_sample(Operation::Analyze), None);
        assert_eq!(wrapped.rate_sample(Operation::Convert), None);
        assert_eq!(wrapped.prediction_pair(), None);
        assert!(wrapped.imported_fact().is_some());
    }

    #[test]
    fn imported_facts_come_from_translated_observations_only() {
        let converted = Observation::Translated(Box::new(translated(
            "00000000000000a1",
            converted_quality(),
        )));
        let Some(fact) = converted.imported_fact() else {
            panic!("translated conversion is an imported fact");
        };
        assert_eq!(fact.source.size_bytes, Some(8_000));
        assert_eq!(fact.metric, QualityMetric::Vmaf);
        assert_eq!(fact.updated_at, None);
        let ImportedKind::Converted {
            quality,
            sizes,
            encode_duration,
        } = fact.kind
        else {
            panic!("converted kind");
        };
        assert_eq!(quality.crf, Some(Crf(30_000)));
        assert_eq!(
            sizes,
            Some(MeasuredSizes {
                input: 8_000,
                output: 3_000
            })
        );
        assert_eq!(encode_duration, Some(DurationMs(240_000)));

        let mut unsized_source = translated("00000000000000a2", converted_quality());
        unsized_source.source.size_bytes = None;
        let mut unsized_output = translated(
            "00000000000000a3",
            TranslatedOutcome::Converted {
                quality: TranslatedQuality {
                    crf: None,
                    score: None,
                    target: None,
                },
                output_size: None,
                encode_duration: None,
            },
        );
        unsized_output.source.size_bytes = Some(8_000);
        for half_known in [unsized_source, unsized_output] {
            let observation = Observation::Translated(Box::new(half_known));
            assert!(matches!(
                observation.imported_fact().map(|fact| fact.kind),
                Some(ImportedKind::Converted { sizes: None, .. })
            ));
        }

        let declined = Observation::Translated(Box::new(translated(
            "00000000000000a4",
            TranslatedOutcome::NotWorthwhile {
                requested: Some(QualityTarget(95)),
                floor: None,
            },
        )));
        assert_eq!(
            declined.imported_fact().map(|fact| fact.kind),
            Some(ImportedKind::NotWorthwhile {
                requested: Some(QualityTarget(95)),
                floor: None,
            })
        );

        let analyzed = Observation::Translated(Box::new(translated(
            "00000000000000a5",
            TranslatedOutcome::Analyzed {
                quality: TranslatedQuality {
                    crf: Some(Crf(30_000)),
                    score: None,
                    target: None,
                },
            },
        )));
        assert_eq!(
            analyzed.imported_fact().map(|fact| fact.kind),
            Some(ImportedKind::Analyzed {
                quality: TranslatedQuality {
                    crf: Some(Crf(30_000)),
                    score: None,
                    target: None,
                },
            })
        );
    }

    #[test]
    fn a_measured_conversion_feeds_every_aggregate() {
        let state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(live(8_000, 3_000)),
        )]);
        let converted = only(&state);
        assert!(converted.decisive_fact().is_some());
        let Some(reduction) = converted.reduction_fact() else {
            panic!("measured conversion is a reduction fact");
        };
        assert_eq!(reduction.kind, OutputKind::Converted);
        assert_eq!(reduction.sizes.reduction_bytes(), 5_000);
        assert_eq!(
            reduction.search.map(|found| found.measurement.score),
            Some(QualityScore(9_512))
        );
        assert_eq!(
            converted
                .rate_sample(Operation::Analyze)
                .map(|sample| sample.elapsed),
            Some(DurationMs(60_000))
        );
        assert_eq!(
            converted
                .rate_sample(Operation::Convert)
                .map(|sample| sample.elapsed),
            Some(DurationMs(240_000))
        );
        let Some(pair) = converted.prediction_pair() else {
            panic!("measured conversion is a prediction pair");
        };
        assert_eq!(pair.metric, QualityMetric::Vmaf);
        assert_eq!(pair.predicted.predicted_size, 1_000);
        assert_eq!(pair.measured.output, 3_000);
        assert_eq!(pair.encoding, DurationMs(240_000));
        let Some(StatisticsFact::Converted {
            sizes,
            analyzing,
            encoding,
            quality,
            crf,
            ..
        }) = converted.statistics_fact()
        else {
            panic!("conversion counts");
        };
        assert_eq!(
            sizes,
            Some(MeasuredSizes {
                input: 8_000,
                output: 3_000
            })
        );
        assert_eq!(analyzing, Some(DurationMs(60_000)));
        assert_eq!(encoding, Some(DurationMs(240_000)));
        assert_eq!(quality.metric, QualityMetric::Vmaf);
        assert_eq!(crf, Crf(24_000));
    }

    #[test]
    fn recovered_conversion_without_sizes_is_decisive_but_not_a_reduction_or_pair() {
        let state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        )]);
        let observation = only(&state);
        assert!(observation.decisive_fact().is_some());
        assert!(observation.reduction_fact().is_none());
        assert!(observation.prediction_pair().is_none());
        assert!(observation.rate_sample(Operation::Convert).is_some());
        let Some(StatisticsFact::Converted { sizes, crf, .. }) = observation.statistics_fact()
        else {
            panic!("recovered conversion still counts");
        };
        assert_eq!(sizes, None);
        assert_eq!(crf, Crf(24_000));
    }

    #[test]
    fn remux_and_not_worthwhile_feed_only_the_facts_they_can_support() {
        let state = state_with(vec![
            run(
                1,
                "a",
                ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                    input_size: 8_000,
                    output_size: 7_900,
                }),
            ),
            run(2, "b", not_worthwhile()),
            run(3, "c", ItemOutcome::Analyzed),
        ]);
        let found = observations(&state);
        let [remuxed, declined, analyzed] = found.as_slice() else {
            panic!("three observations");
        };

        let Some(remux) = remuxed.reduction_fact() else {
            panic!("live remux is a reduction fact");
        };
        assert_eq!(remux.kind, OutputKind::Remuxed);
        assert_eq!(remux.search, None);
        assert!(remuxed.rate_sample(Operation::Analyze).is_none());
        assert!(remuxed.rate_sample(Operation::Convert).is_none());
        assert!(remuxed.prediction_pair().is_none());

        assert!(matches!(
            declined.decisive_fact().map(|fact| fact.kind),
            Some(DecisiveKind::NotWorthwhile { .. })
        ));
        assert!(declined.reduction_fact().is_none());
        assert!(declined.rate_sample(Operation::Analyze).is_none());

        assert!(analyzed.decisive_fact().is_none());
        assert_eq!(
            analyzed
                .rate_sample(Operation::Analyze)
                .map(|sample| sample.elapsed),
            Some(DurationMs(60_000))
        );
        assert!(analyzed.rate_sample(Operation::Convert).is_none());
    }

    #[test]
    fn interrupted_and_failed_runs_are_browsable_only() {
        let state = state_with(vec![
            run(
                1,
                "a",
                ItemOutcome::Failed(FailureFacts::new(FailureKind::SearchRun, "x")),
            ),
            run(2, "a", ItemOutcome::Stopped),
            run(3, "a", ItemOutcome::Incomplete),
        ]);
        for observation in observations(&state) {
            assert!(observation.source.is_some());
            assert!(observation.decisive_fact().is_none());
            assert!(observation.statistics_fact().is_none());
            assert!(observation.reduction_fact().is_none());
            assert!(observation.rate_sample(Operation::Analyze).is_none());
            assert!(observation.rate_sample(Operation::Convert).is_none());
            assert!(observation.prediction_pair().is_none());
        }
    }

    #[test]
    fn rate_samples_need_positive_source_and_phase_durations() {
        let mut state = state_with(vec![run(
            1,
            "a",
            ItemOutcome::Converted(live(8_000, 3_000)),
        )]);
        let mut zero_length = only(&state);
        if let Some(source) = &mut zero_length.source {
            source.duration_ms = 0;
        }
        assert!(zero_length.rate_sample(Operation::Convert).is_none());

        if let Some(RunStage::Finished(finished)) = state
            .conversion_runs
            .get_mut(&RunId(1))
            .map(|run| &mut run.stage)
        {
            finished.phase_spans = vec![PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(0),
            }];
        }
        let unmeasured = only(&state);
        assert!(unmeasured.rate_sample(Operation::Analyze).is_none());
        assert!(unmeasured.rate_sample(Operation::Convert).is_none());
    }

    #[test]
    fn validation_rejects_shapes_the_types_cannot_exclude() {
        let state = state_with(vec![
            run(1, "a", ItemOutcome::Converted(live(8_000, 3_000))),
            run(2, "b", not_worthwhile()),
        ]);
        let found = observations(&state);
        let [converted, declined] = found.as_slice() else {
            panic!("two observations");
        };

        let mut reversed = converted.clone();
        reversed.started_at = Some(UnixMillis(FINISHED.0 + 10));
        assert_eq!(reversed.validate(), Ok(()));

        let mut unmeasured = converted.clone();
        if let ObservedOutcome::Converted { encode, .. } = &mut unmeasured.outcome {
            encode.duration = None;
        }
        assert_eq!(
            unmeasured.validate(),
            Err("live encode measurement requires an encode duration")
        );

        let mut inconsistent = converted.clone();
        if let ObservedOutcome::Converted { search, .. } = &mut inconsistent.outcome {
            search.analysis.successful_target = QualityTarget(99);
        }
        assert_eq!(
            inconsistent.validate(),
            Err("successful quality target is outside the requested fallback range")
        );

        let mut empty = declined.clone();
        if let ObservedOutcome::NotWorthwhile { attempts, .. } = &mut empty.outcome {
            attempts.clear();
        }
        assert_eq!(
            empty.validate(),
            Err("not-worthwhile observation carries no attempts")
        );

        let mut below_floor = declined.clone();
        if let ObservedOutcome::NotWorthwhile { attempts, .. } = &mut below_floor.outcome {
            for attempt in attempts.iter_mut() {
                attempt.target = QualityTarget(80);
            }
        }
        assert_eq!(
            below_floor.validate(),
            Err("not-worthwhile attempt targets outside the fallback range")
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn observations_round_trip_through_json() {
        let state = state_with(vec![
            run(1, "a", ItemOutcome::Converted(live(8_000, 3_000))),
            run(2, "b", not_worthwhile()),
            run(
                3,
                "c",
                ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "x")),
            ),
        ]);
        for observation in observations(&state) {
            let encoded = serde_json::to_string(&observation).expect("serialize observation");
            let decoded: NativeObservation =
                serde_json::from_str(&encoded).expect("deserialize observation");
            assert_eq!(decoded, observation);
        }
    }

    fn outcome_strategy() -> impl Strategy<Value = ItemOutcome> {
        prop_oneof![
            Just(ItemOutcome::Analyzed),
            (1u64..1_000_000, 1u64..1_000_000)
                .prop_map(|(input, output)| ItemOutcome::Converted(live(input, output))),
            Just(ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup)),
            (1u64..1_000_000, 1u64..1_000_000).prop_map(|(input_size, output_size)| {
                ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                    input_size,
                    output_size,
                })
            }),
            Just(not_worthwhile()),
            Just(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::EncodeRun,
                "x"
            ))),
            Just(ItemOutcome::Stopped),
            Just(ItemOutcome::Incomplete),
            Just(ItemOutcome::Skipped {
                reason: TerminalSkipReason::Policy(PolicySkipReason::Media(
                    MediaSkipReason::AlreadyAv1Matroska
                ))
            }),
        ]
    }

    proptest! {
        #[test]
        fn derived_observations_validate_and_count_terminal_unskipped_runs(
            outcomes in proptest::collection::vec(outcome_strategy(), 0..24)
        ) {
            let runs: Vec<ConversionRun> = outcomes
                .iter()
                .enumerate()
                .map(|(index, outcome)| {
                    let id = index as u64 + 1;
                    run(id, &format!("content-{}", id % 5), outcome.clone())
                })
                .collect();
            let state = state_with(runs);
            let found = observations(&state);
            let expected = outcomes
                .iter()
                .filter(|outcome| !matches!(outcome, ItemOutcome::Skipped { .. }))
                .count();
            prop_assert_eq!(found.len(), expected);
            prop_assert!(found.is_sorted_by(|earlier, later| earlier.run_id < later.run_id));
            for observation in &found {
                prop_assert_eq!(observation.validate(), Ok(()));
                prop_assert_eq!(
                    observation.decisive_fact().is_some(),
                    matches!(
                        observation.outcome,
                        ObservedOutcome::Converted { .. }
                            | ObservedOutcome::Remuxed { .. }
                            | ObservedOutcome::NotWorthwhile { .. }
                    )
                );
            }
        }
    }
}

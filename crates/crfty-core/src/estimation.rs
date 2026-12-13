//! Job-duration estimation from an analysis prediction or historical rates.
//!
//! Two sources, best first:
//!
//! - **Analysis prediction** — ab-av1's own encode-duration prediction from a
//!   completed CRF search (`SearchMeasurement::predicted_duration_ms`). The
//!   caller selects the qualifying analysis for the job's execution settings
//!   via [`crate::select_analysis`]; estimation trusts that selection and
//!   never re-derives freshness. Accurate and nearly free, so everything
//!   below is only what to show before an analysis exists.
//! - **Historical rates** — per-file rate = measured phase time / video
//!   duration, grouped along a specificity ladder: (codec, resolution bucket)
//!   → codec → global. The first group holding at least
//!   [`MIN_GROUP_SAMPLES`] samples answers with its median rate scaled by the
//!   video's duration.
//!
//! The fallback is deliberately a plain median, not the V2 Python estimator's
//! type-6 exclusive quartiles: that method and its `n >= 5` threshold existed
//! to stabilize an interpolated spread, and reproducing them digit for digit
//! was parity with accidental semantics for what is an ETA label. One number
//! is what the UI shows, so one number is what this computes.
//!
//! Convert estimates use encoding time, analyze estimates use CRF-search
//! time. History admits samples through the observation rate accessor;
//! estimation owns grouping and weighting. Translated import summaries have
//! no assessed native rates and never enter this historical ladder.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{
    AnalysisResult, DurableState, Observation, Operation, VideoCodec, VideoMeta, observations,
};

/// A group answers only once it holds this many rate samples; sparser groups
/// defer to the next ladder tier. A median needs far less support than an
/// interpolated spread did, so this sits below V2's five.
const MIN_GROUP_SAMPLES: usize = 3;

const UHD_4K_MIN_PIXELS: u64 = 8_294_400;
const QHD_1440_MIN_PIXELS: u64 = 3_686_400;
const FHD_1080_MIN_PIXELS: u64 = 2_073_600;
const HD_720_MIN_PIXELS: u64 = 921_600;

/// Resolution class by pixel count, so anamorphic and cropped variants group
/// with the class they cost like. The product is rotation-invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum ResolutionBucket {
    Sd,
    Hd720,
    Hd1080,
    Qhd1440,
    Uhd4k,
}

impl ResolutionBucket {
    /// `None` when either dimension is unknown (zero): such samples still
    /// feed the codec and global tiers, they just never form a resolution
    /// group.
    #[must_use]
    pub fn from_dimensions(width: u32, height: u32) -> Option<Self> {
        let pixels = u64::from(width).saturating_mul(u64::from(height));
        if pixels == 0 {
            return None;
        }
        Some(if pixels >= UHD_4K_MIN_PIXELS {
            Self::Uhd4k
        } else if pixels >= QHD_1440_MIN_PIXELS {
            Self::Qhd1440
        } else if pixels >= FHD_1080_MIN_PIXELS {
            Self::Hd1080
        } else if pixels >= HD_720_MIN_PIXELS {
            Self::Hd720
        } else {
            Self::Sd
        })
    }
}

/// Middle value of `values`, averaging the two middles at even counts.
/// `None` when `values` is empty. Input order does not matter.
fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    let upper = *sorted.get(middle)?;
    if sorted.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = *sorted.get(middle - 1)?;
    Some(f64::midpoint(lower, upper))
}

/// Which ladder tier answered a historical estimate, most specific first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum HistoricalTier {
    CodecResolution,
    Codec,
    Global,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum EstimateBasis {
    /// ab-av1's own prediction from a completed CRF search of this content.
    AnalysisPrediction,
    /// The median rate of the most specific group that could answer.
    Historical(HistoricalTier),
}

/// How an estimate is marked: `Precise` is analysis-backed and shown bare,
/// `Estimated` is historical and shown with the tilde prefix. There is no
/// third grade — the sample count behind a historical rate is a detail of
/// how it was computed, not a distinction a user acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum EstimateConfidence {
    Precise,
    Estimated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct TimeEstimate {
    pub duration_ms: u64,
    pub basis: EstimateBasis,
}

impl TimeEstimate {
    #[must_use]
    pub fn confidence(&self) -> EstimateConfidence {
        match self.basis {
            EstimateBasis::AnalysisPrediction => EstimateConfidence::Precise,
            EstimateBasis::Historical(_) => EstimateConfidence::Estimated,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct GroupedRates {
    by_codec_and_bucket: BTreeMap<VideoCodec, BTreeMap<ResolutionBucket, Vec<f64>>>,
    by_codec: BTreeMap<VideoCodec, Vec<f64>>,
    all: Vec<f64>,
}

impl GroupedRates {
    fn insert(&mut self, codec: &VideoCodec, bucket: Option<ResolutionBucket>, rate: f64) {
        if let Some(bucket) = bucket {
            self.by_codec_and_bucket
                .entry(codec.clone())
                .or_default()
                .entry(bucket)
                .or_default()
                .push(rate);
        }
        self.by_codec.entry(codec.clone()).or_default().push(rate);
        self.all.push(rate);
    }

    fn lookup(
        &self,
        codec: &VideoCodec,
        bucket: Option<ResolutionBucket>,
    ) -> Option<(HistoricalTier, &[f64])> {
        if let Some(bucket) = bucket
            && let Some(rates) = self
                .by_codec_and_bucket
                .get(codec)
                .and_then(|buckets| buckets.get(&bucket))
            && rates.len() >= MIN_GROUP_SAMPLES
        {
            return Some((HistoricalTier::CodecResolution, rates));
        }
        if let Some(rates) = self.by_codec.get(codec)
            && rates.len() >= MIN_GROUP_SAMPLES
        {
            return Some((HistoricalTier::Codec, rates));
        }
        if self.all.len() >= MIN_GROUP_SAMPLES {
            return Some((HistoricalTier::Global, &self.all));
        }
        None
    }
}

/// Historical rate groups for both operations, built once per estimation
/// round from durable state. Cheap to rebuild — no caching until profiling
/// says otherwise.
#[derive(Debug, Clone, Default)]
pub struct EstimationModel {
    convert: GroupedRates,
    analyze: GroupedRates,
}

impl EstimationModel {
    #[must_use]
    pub fn from_state(state: &DurableState) -> Self {
        let observations: Vec<_> = observations(state)
            .into_iter()
            .map(|observation| Observation::Native(Box::new(observation)))
            .collect();
        Self::from_observations(&observations)
    }

    #[must_use]
    pub fn from_observations(observations: &[Observation]) -> Self {
        let mut model = Self::default();
        for observation in observations {
            for (operation, rates) in [
                (Operation::Analyze, &mut model.analyze),
                (Operation::Convert, &mut model.convert),
            ] {
                if let Some(sample) = observation.rate_sample(operation)
                    && !sample.throttled
                {
                    let source = sample.source;
                    let bucket = ResolutionBucket::from_dimensions(source.width, source.height);
                    rates.insert(
                        &source.codec,
                        bucket,
                        sample.elapsed.0 as f64 / source.duration_ms as f64,
                    );
                }
            }
        }
        model
    }

    /// Estimate how long `operation` will take on a video, best source first:
    /// a caller-selected fresh analysis (Convert only — the prediction covers
    /// encoding), then the historical ladder, then `None`.
    #[must_use]
    pub fn estimate(
        &self,
        operation: Operation,
        metadata: &VideoMeta,
        fresh_analysis: Option<&AnalysisResult>,
    ) -> Option<TimeEstimate> {
        if operation == Operation::Convert
            && let Some(analysis) = fresh_analysis
            && let Some(duration_ms) = analysis.measurement.foreground_duration_ms()
        {
            return Some(TimeEstimate {
                duration_ms,
                basis: EstimateBasis::AnalysisPrediction,
            });
        }
        if metadata.duration_ms == 0 {
            return None;
        }
        let rates = match operation {
            Operation::Convert => &self.convert,
            Operation::Analyze => &self.analyze,
        };
        let bucket = ResolutionBucket::from_dimensions(metadata.width, metadata.height);
        let (tier, samples) = rates.lookup(&metadata.codec, bucket)?;
        Some(TimeEstimate {
            duration_ms: scale(metadata.duration_ms as f64, median(samples)?),
            basis: EstimateBasis::Historical(tier),
        })
    }
}

fn scale(duration_ms: f64, rate: f64) -> u64 {
    (duration_ms * rate).round() as u64
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use proptest::prelude::*;

    use super::*;
    use crate::{
        AnalysisProfile, ClaimId, ContentKey, ConversionRun, Crf, DecodeMode, DurationMs,
        EncodeCompletion, ExecutionSettings, FileRecord, ItemOutcome, JobAction, JobPhase, JobSpec,
        MediaContainer, OutputTarget, PhaseSpan, QualityScore, QualityTarget, QueueItemId, RunId,
        SearchMeasurement, UnixMillis, Verdict, VerdictKind, VideoMeta,
    };

    fn meta(codec: VideoCodec, width: u32, height: u32, duration_ms: u64) -> VideoMeta {
        VideoMeta {
            codec,
            container: MediaContainer::Matroska,
            width,
            height,
            rotation_degrees: 0,
            duration_ms,
            size_bytes: 1_000_000,
            audio: Vec::new(),
            subtitle_count: 0,
        }
    }

    fn spec(run: u64, content_key: &ContentKey, operation: Operation) -> JobSpec {
        JobSpec {
            slot: crate::ExecutionSlotId::LOCAL,
            remote_platform: None,
            background_cores: None,
            item_id: QueueItemId(run),
            claim_id: ClaimId(run),
            run_id: RunId(run),
            input: PathBuf::from(format!("input-{run}.mkv")),
            source: Some(crate::test_support::prepared_source(
                crate::SourceFacts::from_media(
                    content_key.clone(),
                    &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                ),
            )),
            operation,
            intent: crate::AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Suffix {
                suffix: "-av1".to_owned(),
            },
            execution: ExecutionSettings::production(AnalysisProfile::production(), false),
            action: JobAction::Encode {
                selected_analysis: None,
            },
        }
    }

    fn spans(analyzing_ms: u64, encoding_ms: u64) -> Vec<PhaseSpan> {
        let mut spans = Vec::new();
        if analyzing_ms > 0 {
            spans.push(PhaseSpan {
                phase: JobPhase::Analyzing,
                duration: DurationMs(analyzing_ms),
            });
        }
        if encoding_ms > 0 {
            spans.push(PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(encoding_ms),
            });
        }
        spans
    }

    fn run_shell(run: u64, content_key: &ContentKey, operation: Operation) -> ConversionRun {
        ConversionRun {
            search_assessment: None,
            spec: spec(run, content_key, operation),
            analysis: None,
            output_content_key: None,
            outcome: None,
            started_at: Some(UnixMillis(0)),
            finished_at: Some(UnixMillis(1_000_000)),
            phase_spans: Vec::new(),
        }
    }

    fn add_converted(
        state: &mut DurableState,
        run: u64,
        source: VideoMeta,
        analyzing_ms: u64,
        encoding_ms: u64,
    ) {
        let content_key = ContentKey(format!("content-{run:04}"));
        let frozen_source = crate::SourceFacts::from_media(content_key.clone(), &source);
        let mut record = FileRecord::new(source);
        record.verdict = Some(Verdict {
            kind: VerdictKind::Converted {
                output_content_key: ContentKey(format!("out-{run:04}")),
                input_size: None,
                output_size: None,
                encoding_time: None,
                crf: None,
                metric: crate::QualityMetric::Vmaf,
                score: None,
                target: None,
            },
            source_run: RunId(run),
            decided_at: UnixMillis(1_000_000),
        });
        state.records.insert(content_key.clone(), record);
        let mut conversion = run_shell(run, &content_key, Operation::Convert);
        conversion.spec.source = Some(crate::test_support::prepared_source(frozen_source));
        conversion.analysis = Some(analysis_with_prediction(60_000));
        conversion.outcome = Some(ItemOutcome::Converted(EncodeCompletion::LiveEncode {
            input_size: 1_000_000,
            output_size: 400_000,
            encode_decode: DecodeMode::Software,
        }));
        conversion.phase_spans = spans(analyzing_ms, encoding_ms);
        state.conversion_runs.insert(RunId(run), conversion);
    }

    fn add_analyzed(state: &mut DurableState, run: u64, source: VideoMeta, analyzing_ms: u64) {
        let content_key = ContentKey(format!("content-{run:04}"));
        let frozen_source = crate::SourceFacts::from_media(content_key.clone(), &source);
        state
            .records
            .insert(content_key.clone(), FileRecord::new(source));
        let mut analyzed = run_shell(run, &content_key, Operation::Analyze);
        analyzed.spec.source = Some(crate::test_support::prepared_source(frozen_source));
        analyzed.analysis = Some(analysis_with_prediction(60_000));
        analyzed.outcome = Some(ItemOutcome::Analyzed);
        analyzed.phase_spans = spans(analyzing_ms, 0);
        state.conversion_runs.insert(RunId(run), analyzed);
    }

    fn add_not_worthwhile(
        state: &mut DurableState,
        run: u64,
        source: VideoMeta,
        analyzing_ms: u64,
    ) {
        let content_key = ContentKey(format!("content-{run:04}"));
        let frozen_source = crate::SourceFacts::from_media(content_key.clone(), &source);
        let mut record = FileRecord::new(source);
        record.verdict = Some(Verdict {
            kind: VerdictKind::NotWorthwhile {
                metric: crate::QualityMetric::Vmaf,
                requested: QualityTarget(95),
                floor: QualityTarget(90),
            },
            source_run: RunId(run),
            decided_at: UnixMillis(1_000_000),
        });
        state.records.insert(content_key.clone(), record);
        let mut declined = run_shell(run, &content_key, Operation::Convert);
        declined.spec.source = Some(crate::test_support::prepared_source(frozen_source));
        declined.outcome = Some(ItemOutcome::NotWorthwhile {
            assessment: crate::SourceAssessment::Matched,
            attempts: Vec::new(),
        });
        declined.phase_spans = spans(analyzing_ms, 0);
        state.conversion_runs.insert(RunId(run), declined);
    }

    fn analysis_with_prediction(predicted_duration_ms: u64) -> crate::AnalysisResult {
        crate::AnalysisResult {
            requested_target: QualityTarget(95),
            successful_target: QualityTarget(95),
            fallback_floor: QualityTarget(90),
            fallback_step: 1,
            failed_attempts: Vec::new(),
            measurement: SearchMeasurement {
                crf: Crf(24_000),
                score: QualityScore(9_512),
                predicted_size: 400_000,
                predicted_percent_basis_points: 4_000,
                predicted_duration_ms,
                background_cores: None,
                from_cache: false,
            },
            profile: AnalysisProfile::production(),
        }
    }

    fn assessed_model(state: &DurableState) -> EstimationModel {
        let observations: Vec<_> = crate::test_support::assessed_observations(state)
            .into_iter()
            .map(|observation| Observation::Native(Box::new(observation)))
            .collect();
        EstimationModel::from_observations(&observations)
    }

    /// Five HEVC 1080p conversions of a 600s video at rates 1..=5.
    fn hevc_ladder_state() -> DurableState {
        let mut state = DurableState::default();
        for step in 1..=5u64 {
            add_converted(
                &mut state,
                step,
                meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                0,
                step * 600_000,
            );
        }
        state
    }

    #[test]
    fn resolution_buckets_match_the_pixel_cutoffs() {
        let bucket = |width, height| ResolutionBucket::from_dimensions(width, height);
        assert_eq!(bucket(3840, 2160), Some(ResolutionBucket::Uhd4k));
        assert_eq!(bucket(2560, 1440), Some(ResolutionBucket::Qhd1440));
        assert_eq!(bucket(1920, 1080), Some(ResolutionBucket::Hd1080));
        assert_eq!(bucket(1280, 720), Some(ResolutionBucket::Hd720));
        assert_eq!(bucket(720, 480), Some(ResolutionBucket::Sd));
        // Rotation-invariant: the product decides, not the orientation.
        assert_eq!(bucket(1080, 1920), Some(ResolutionBucket::Hd1080));
        assert_eq!(bucket(0, 1080), None);
    }

    #[test]
    fn median_takes_the_middle_and_averages_an_even_pair() {
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0, 5.0]), Some(3.0));
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[10.0, 20.0]), Some(15.0));
        assert_eq!(median(&[7.0]), Some(7.0));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn median_ignores_input_order_and_outliers() {
        assert_eq!(
            median(&[5.0, 1.0, 4.0, 2.0, 3.0]),
            median(&[1.0, 2.0, 3.0, 4.0, 5.0])
        );
        // The point of a median over a mean: one wild sample moves nothing.
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0, 10_000.0]), Some(3.0));
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn fresh_analysis_prediction_wins_for_convert() {
        let model = assessed_model(&hevc_ladder_state());
        let analysis = analysis_with_prediction(123_456);
        let estimate = model
            .estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                Some(&analysis),
            )
            .expect("fresh analysis produces an estimate");
        assert_eq!(estimate.basis, EstimateBasis::AnalysisPrediction);
        assert_eq!(estimate.duration_ms, 123_456);
        assert_eq!(estimate.confidence(), EstimateConfidence::Precise);
    }

    #[test]
    fn a_background_search_keeps_size_without_predicting_foreground_time() {
        let mut result = analysis_with_prediction(123_456);
        result.measurement.background_cores = std::num::NonZeroU16::new(2);
        let prediction = crate::SearchPrediction::from_result(&result);
        assert_eq!(prediction.predicted_size, result.measurement.predicted_size);
        assert_eq!(prediction.predicted_duration_ms, None);
        assert_eq!(
            EstimationModel::default().estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                Some(&result)
            ),
            None
        );
    }

    #[test]
    fn analysis_prediction_never_answers_analyze_estimates() {
        // The prediction covers encoding; analyze estimates fall through to
        // the ladder, which has no analyze samples here.
        let model = assessed_model(&hevc_ladder_state());
        let analysis = analysis_with_prediction(123_456);
        assert_eq!(
            model.estimate(
                Operation::Analyze,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                Some(&analysis),
            ),
            None
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn historical_estimate_scales_the_median_rate_by_duration() {
        let model = assessed_model(&hevc_ladder_state());
        let estimate = model
            .estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                None,
            )
            .expect("compatible history produces an estimate");
        // Rates 1..=5 → median 3.0, scaled by 600s.
        assert_eq!(estimate.duration_ms, 1_800_000);
        assert_eq!(
            estimate.basis,
            EstimateBasis::Historical(HistoricalTier::CodecResolution)
        );
        assert_eq!(estimate.confidence(), EstimateConfidence::Estimated);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn ladder_falls_back_by_bucket_then_codec() {
        let model = assessed_model(&hevc_ladder_state());
        // Same codec, different bucket: the resolution group is empty, the
        // codec group answers.
        let by_codec = model
            .estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 3840, 2160, 600_000),
                None,
            )
            .expect("codec fallback produces an estimate");
        assert_eq!(
            by_codec.basis,
            EstimateBasis::Historical(HistoricalTier::Codec)
        );
        // Different codec: only the global pool remains.
        let global = model
            .estimate(
                Operation::Convert,
                &meta(VideoCodec::H264, 1920, 1080, 600_000),
                None,
            )
            .expect("global fallback produces an estimate");
        assert_eq!(
            global.basis,
            EstimateBasis::Historical(HistoricalTier::Global)
        );
    }

    #[test]
    fn sparse_history_estimates_nothing() {
        let mut state = DurableState::default();
        for step in 1..=2u64 {
            add_converted(
                &mut state,
                step,
                meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                0,
                step * 600_000,
            );
        }
        let model = assessed_model(&state);
        assert_eq!(
            model.estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                None,
            ),
            None
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn every_historical_tier_is_estimated_however_many_samples_back_it() {
        let mut state = DurableState::default();
        for step in 1..=10u64 {
            add_converted(
                &mut state,
                step,
                meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                0,
                step * 100_000,
            );
        }
        let model = assessed_model(&state);
        // Ten samples in the most specific group, and the same ten reached
        // through the codec tier: neither earns a grade above estimated.
        for (width, height, tier) in [
            (1920, 1080, HistoricalTier::CodecResolution),
            (3840, 2160, HistoricalTier::Codec),
        ] {
            let estimate = model
                .estimate(
                    Operation::Convert,
                    &meta(VideoCodec::Hevc, width, height, 600_000),
                    None,
                )
                .expect("historical tier produces an estimate");
            assert_eq!(estimate.basis, EstimateBasis::Historical(tier));
            assert_eq!(estimate.confidence(), EstimateConfidence::Estimated);
        }
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn analyze_rates_come_from_analyzed_and_converted_observations() {
        let mut state = DurableState::default();
        // Not-worthwhile attempts yield no rate sample; the converted and
        // two analyzed outcomes supply the three qualifying search samples.
        add_not_worthwhile(
            &mut state,
            1,
            meta(VideoCodec::Hevc, 1920, 1080, 600_000),
            600_000,
        );
        add_not_worthwhile(
            &mut state,
            2,
            meta(VideoCodec::Hevc, 1920, 1080, 600_000),
            1_200_000,
        );
        add_converted(
            &mut state,
            3,
            meta(VideoCodec::Hevc, 1920, 1080, 600_000),
            1_800_000,
            2_400_000,
        );
        add_analyzed(
            &mut state,
            4,
            meta(VideoCodec::Hevc, 1920, 1080, 600_000),
            2_400_000,
        );
        add_analyzed(
            &mut state,
            5,
            meta(VideoCodec::Hevc, 1920, 1080, 600_000),
            3_000_000,
        );
        let model = assessed_model(&state);
        let estimate = model
            .estimate(
                Operation::Analyze,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                None,
            )
            .expect("analysis history produces an estimate");
        assert_eq!(estimate.duration_ms, 2_400_000);
        assert_eq!(
            estimate.basis,
            EstimateBasis::Historical(HistoricalTier::CodecResolution)
        );
        // One convert sample is not a group.
        assert_eq!(
            model.estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                None,
            ),
            None
        );
    }

    #[test]
    fn zero_durations_produce_no_samples_and_no_estimates() {
        let mut state = DurableState::default();
        for step in 1..=5u64 {
            add_converted(
                &mut state,
                step,
                meta(VideoCodec::Hevc, 1920, 1080, 0),
                0,
                600_000,
            );
        }
        let model = assessed_model(&state);
        assert_eq!(
            model.estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                None,
            ),
            None
        );
        // A zero-duration request cannot be scaled either.
        let populated = assessed_model(&hevc_ladder_state());
        assert_eq!(
            populated.estimate(
                Operation::Convert,
                &meta(VideoCodec::Hevc, 1920, 1080, 0),
                None,
            ),
            None
        );
    }

    #[test]
    fn production_unassessed_history_never_supplies_a_rate() {
        let state = hevc_ladder_state();
        let model = EstimationModel::from_state(&state);
        assert!(model.convert.all.is_empty());
        assert!(model.analyze.all.is_empty());
    }

    #[test]
    fn samples_keep_frozen_sources_and_all_qualified_runs_without_verdicts() {
        let mut state = hevc_ladder_state();
        for record in state.records.values_mut() {
            record.verdict = None;
            record.metadata = meta(VideoCodec::Av1, 0, 0, 0);
        }
        let mut observations = crate::test_support::assessed_observations(&state);
        for observation in &mut observations {
            if let Some(source) = &mut observation.source {
                source.content_key = ContentKey("one-content-with-several-runs".to_owned());
            }
        }
        let observations: Vec<_> = observations
            .into_iter()
            .map(|observation| Observation::Native(Box::new(observation)))
            .collect();
        let model = EstimationModel::from_observations(&observations);
        assert_eq!(model.convert.all.len(), 5);
        assert_eq!(
            model.convert.by_codec.get(&VideoCodec::Hevc).map(Vec::len),
            Some(5)
        );
        assert_eq!(model.convert.by_codec.get(&VideoCodec::Av1), None);
        assert_eq!(
            model
                .estimate(
                    Operation::Convert,
                    &meta(VideoCodec::Hevc, 1920, 1080, 600_000),
                    None
                )
                .map(|estimate| estimate.duration_ms),
            Some(1_800_000)
        );
    }

    #[test]
    fn rejected_and_imported_observations_never_fill_a_historical_tier()
    -> Result<(), Box<dyn std::error::Error>> {
        let imported = Observation::Translated(serde_json::from_str(include_str!(
            "../tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
        ))?);
        let state = hevc_ladder_state();
        let matched = crate::test_support::assessed_observations(&state);
        let Some(base) = matched.first() else {
            panic!("ladder has observations");
        };
        let mut rejected = vec![imported];
        for outcome in [
            crate::ObservedOutcome::Failed {
                kind: crate::FailureKind::EncodeRun,
                unqualified_search: None,
            },
            crate::ObservedOutcome::Stopped,
            crate::ObservedOutcome::Incomplete,
        ] {
            let mut observation = base.clone();
            observation.outcome = outcome;
            rejected.push(Observation::Native(Box::new(observation)));
        }
        for assessment in [
            None,
            Some(crate::SourceAssessment::IdentityDiffers),
            Some(crate::SourceAssessment::PropertiesChanged),
            Some(crate::SourceAssessment::Absent),
            Some(crate::SourceAssessment::Unassessable),
        ] {
            let mut observation = base.clone();
            if let crate::ObservedOutcome::Converted { search, encode } = &mut observation.outcome {
                search.assessment = assessment;
                encode.assessment = assessment;
            }
            rejected.push(Observation::Native(Box::new(observation)));
        }
        let model = EstimationModel::from_observations(&rejected);
        assert!(model.analyze.all.is_empty());
        assert!(model.convert.all.is_empty());
        Ok(())
    }

    proptest! {
        #[test]
        #[expect(clippy::expect_used, reason = "test assertion")]
        fn median_lies_within_the_samples(
            values in proptest::collection::vec(0.001f64..1_000.0, 1..50)
        ) {
            let middle = median(&values).expect("generated samples are non-empty");
            let smallest = values.iter().copied().fold(f64::INFINITY, f64::min);
            let largest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            prop_assert!(middle >= smallest);
            prop_assert!(middle <= largest);
        }

        #[test]
        #[expect(clippy::expect_used, reason = "test assertion")]
        fn estimates_scale_linearly_with_duration(duration_ms in 1_000u64..10_000_000) {
            let model = assessed_model(&hevc_ladder_state());
            let estimate = model
                .estimate(
                    Operation::Convert,
                    &meta(VideoCodec::Hevc, 1920, 1080, duration_ms),
                    None,
                )
                .expect("compatible history produces an estimate");
            // Rates 1..=5: median 3.0, so the estimate is duration × 3 exactly.
            prop_assert_eq!(estimate.duration_ms, duration_ms * 3);
        }
    }
}

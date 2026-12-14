//! Evaluation comparator for the historical time model. The three-sample
//! ladder answers from the first supported group in codec and resolution,
//! codec alone, then all sources. Scaling a median rate by duration avoids
//! carrying over V2's interpolated quartiles for a point comparison.
//! Search predictions are a separate post-search reference. Pre-search
//! scoring must pass no analysis to avoid leaking the outcome.

mod ladder;

use self::ladder::{GroupedRates, ResolutionBucket, Tier};

use crate::{
    AnalysisResult, DurableState, Observation, Operation, VideoCodec, VideoMeta, observations,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EstimateBasis {
    /// ab-av1's own prediction from a completed CRF search of this content.
    AnalysisPrediction,
    /// The median rate of the most specific group that could answer.
    Historical(Tier),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimeEstimate {
    pub(crate) duration_ms: u64,
    basis: EstimateBasis,
}

/// Historical rate groups for both operations, built once per estimation
/// round from durable state. Cheap to rebuild — no caching until profiling
/// says otherwise.
#[derive(Debug, Clone, Default)]
pub(crate) struct EstimationModel {
    convert: GroupedRates,
    analyze: GroupedRates,
}

impl EstimationModel {
    #[must_use]
    fn from_state(state: &DurableState) -> Self {
        let observations: Vec<_> = observations(state)
            .into_iter()
            .map(|observation| Observation::Native(Box::new(observation)))
            .collect();
        Self::from_observations(&observations)
    }

    #[must_use]
    pub(crate) fn from_observations(observations: &[Observation]) -> Self {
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
    pub(crate) fn estimate(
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
        let (tier, rate) = rates.estimate(&metadata.codec, bucket)?;
        Some(TimeEstimate {
            duration_ms: scale(metadata.duration_ms as f64, rate),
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

    use super::ladder::median;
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
        let mut record = FileRecord::new(source, crate::UnixMillis(10));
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
        state.records.insert(
            content_key.clone(),
            FileRecord::new(source, crate::UnixMillis(10)),
        );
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
        let mut record = FileRecord::new(source, crate::UnixMillis(10));
        record.verdict = Some(Verdict {
            kind: VerdictKind::NotWorthwhile {
                best_prediction: None,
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
            EstimateBasis::Historical(Tier::CodecResolution)
        );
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
        assert_eq!(by_codec.basis, EstimateBasis::Historical(Tier::Codec));
        // Different codec: only the global pool remains.
        let global = model
            .estimate(
                Operation::Convert,
                &meta(VideoCodec::H264, 1920, 1080, 600_000),
                None,
            )
            .expect("global fallback produces an estimate");
        assert_eq!(global.basis, EstimateBasis::Historical(Tier::Global));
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
    fn ten_samples_still_select_the_most_specific_supported_tier() {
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
        for (width, height, tier) in [
            (1920, 1080, Tier::CodecResolution),
            (3840, 2160, Tier::Codec),
        ] {
            let estimate = model
                .estimate(
                    Operation::Convert,
                    &meta(VideoCodec::Hevc, width, height, 600_000),
                    None,
                )
                .expect("historical tier produces an estimate");
            assert_eq!(estimate.basis, EstimateBasis::Historical(tier));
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
            EstimateBasis::Historical(Tier::CodecResolution)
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

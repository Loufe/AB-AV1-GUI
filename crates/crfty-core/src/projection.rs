//! Statistics aggregates over History's qualified observation facts.
//! The reducer returns [`StatisticsPayload`] directly to the requesting view.
//!
//! Semantics deliberately diverge from the Python application where V2
//! behavior was an accident of loose `None` handling; the projection ADR
//! enumerates each divergence. The load-bearing ones: output-size reduction
//! totals and the cumulative series share one both-sizes-known rule, negative
//! reductions are represented (never clamped into a bin), dates come from run
//! completion, and remux outcomes stay out of conversion reduction/VMAF
//! aggregates.

use std::collections::BTreeMap;

use crate::{Crf, DurableState, MeasuredSizes, MetricScore, QualityMetric, UnixMillis, VideoCodec};

const MILLIS_PER_DAY: i128 = 86_400_000;
const MILLIS_PER_MINUTE: i128 = 60_000;
const REDUCTION_BIN_COUNT: usize = 10;
const REDUCTION_BIN_WIDTH_PERCENT: f64 = 10.0;
const BYTES_PER_GB: f64 = 1_000_000_000.0;
const MILLIS_PER_HOUR: f64 = 3_600_000.0;

/// The latest decisive observation per content, with aggregate eligibility
/// already decided by History. Later failures never erase a decisive fact.
fn collect_stat_facts(observations: &[crate::NativeObservation]) -> Vec<crate::StatisticsFact<'_>> {
    let mut facts = BTreeMap::new();
    for observation in observations {
        if let Some(fact) = observation.statistics_fact() {
            facts.insert(&fact.source.content_key, fact);
        }
    }
    facts.into_values().collect()
}

/// Average and range of one aggregated value; absent when no samples exist.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ValueSpread {
    pub average: f64,
    pub minimum: f64,
    pub maximum: f64,
    pub count: u32,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QualitySpread {
    pub metric: QualityMetric,
    pub spread: ValueSpread,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CodecCount {
    pub codec: VideoCodec,
    pub count: u32,
}

/// One point of the cumulative output-size reduction series: a local
/// calendar day (days since the Unix epoch in the requester's timezone) and
/// the running total through that day. The series can dip when an output grew.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CumulativeReductionPoint {
    pub epoch_day: i64,
    pub cumulative_reduction_bytes: i64,
}

/// The exhaustive Statistics answer. Conversion output-size reduction, VMAF,
/// CRF, and time aggregates cover qualified converted facts only; remux facts are
/// counted and summed separately and never blend into conversion aggregates.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StatisticsPayload {
    /// The requester-supplied offset the calendar bucketing used.
    pub utc_offset_minutes: i32,
    pub imported_analyzed: u32,
    pub converted_files: u32,
    /// Converted facts that carried both sizes and therefore contribute to
    /// output-size reduction totals, bins, and the cumulative series.
    pub sized_converted_files: u32,
    pub remuxed_files: u32,
    pub not_worthwhile_files: u32,
    pub total_input_bytes: u64,
    pub total_output_bytes: u64,
    /// Negative when outputs grew past their inputs overall.
    pub total_reduction_bytes: i64,
    /// Source minus produced-file logical sizes for remuxes with both sizes
    /// known. Positive means smaller outputs; negative means larger outputs.
    pub remux_reduction_bytes: i64,
    /// Analyzing plus encoding time across converted facts.
    pub total_time_ms: u64,
    /// Input gigabytes per processing hour, from conversions with qualified
    /// sizes and a positive encode duration on the same fact.
    pub gigabytes_per_hour: Option<f64>,
    pub reduction_percent: Option<ValueSpread>,
    pub quality: Vec<QualitySpread>,
    pub crf: Option<ValueSpread>,
    /// Ten 10%-wide bins over `[0, 100)`; a reduction of exactly 100% (an
    /// empty output) lands in the last bin.
    pub reduction_bins: Vec<u32>,
    /// Converted facts whose output grew — represented here, never clamped
    /// into the first bin.
    pub grew_count: u32,
    /// Source codecs of converted facts, most frequent first; ties use the
    /// codec enum's ascending canonical order.
    pub codecs: Vec<CodecCount>,
    pub cumulative_reduction: Vec<CumulativeReductionPoint>,
    pub first_epoch_day: Option<i64>,
    pub last_epoch_day: Option<i64>,
    pub runs: crate::RunTotals,
}

/// Compute the full Statistics answer for the requester's timezone offset.
#[must_use]
pub(crate) fn statistics(state: &DurableState, utc_offset_minutes: i32) -> StatisticsPayload {
    let observations = crate::observations(state);
    statistics_from_observations(
        &observations,
        crate::observation::run_totals(state),
        utc_offset_minutes,
    )
}

fn statistics_from_observations(
    observations: &[crate::NativeObservation],
    runs: crate::RunTotals,
    utc_offset_minutes: i32,
) -> StatisticsPayload {
    let mut accumulator = StatisticsAccumulator::new(utc_offset_minutes);
    for fact in collect_stat_facts(observations) {
        accumulator.add_native(&fact);
    }
    accumulator.finish(runs)
}

/// Aggregate translated facts independently of native runs.
pub struct ImportedStatistics(StatisticsAccumulator);

impl ImportedStatistics {
    pub fn new(offset: i32) -> Self {
        Self(StatisticsAccumulator::new(offset))
    }
    pub fn add(&mut self, fact: &crate::ImportedFact<'_>) {
        self.0.add_imported(fact);
    }
    pub fn finish(self) -> Option<StatisticsPayload> {
        (self.0.converted_files > 0
            || self.0.not_worthwhile_files > 0
            || self.0.imported_analyzed > 0)
            .then(|| self.0.finish(crate::RunTotals::default()))
    }
}

struct StatisticsAccumulator {
    utc_offset_minutes: i32,
    imported_analyzed: u32,
    converted_files: u32,
    sized_converted_files: u32,
    remuxed_files: u32,
    not_worthwhile_files: u32,
    total_input: u128,
    total_output: u128,
    remux_reduction: i128,
    total_time_ms: u64,
    throughput_input: u128,
    throughput_time_ms: u64,
    reductions: Vec<f64>,
    quality_values: BTreeMap<QualityMetric, Vec<f64>>,
    crf_values: Vec<f64>,
    reduction_bins: Vec<u32>,
    grew_count: u32,
    codecs: BTreeMap<VideoCodec, u32>,
    daily_reduction: BTreeMap<i64, i128>,
    first_epoch_day: Option<i64>,
    last_epoch_day: Option<i64>,
}

struct ConvertedStatisticsInput<'a> {
    finished_at: Option<UnixMillis>,
    codec: Option<&'a VideoCodec>,
    sizes: Option<MeasuredSizes>,
    analyzing_ms: u64,
    encoding_ms: Option<u64>,
    quality: Option<MetricScore>,
    crf: Option<Crf>,
}

impl StatisticsAccumulator {
    fn new(utc_offset_minutes: i32) -> Self {
        Self {
            utc_offset_minutes,
            imported_analyzed: 0,
            converted_files: 0,
            sized_converted_files: 0,
            remuxed_files: 0,
            not_worthwhile_files: 0,
            total_input: 0,
            total_output: 0,
            remux_reduction: 0,
            total_time_ms: 0,
            throughput_input: 0,
            throughput_time_ms: 0,
            reductions: Vec::new(),
            quality_values: BTreeMap::new(),
            crf_values: Vec::new(),
            reduction_bins: vec![0; REDUCTION_BIN_COUNT],
            grew_count: 0,
            codecs: BTreeMap::new(),
            daily_reduction: BTreeMap::new(),
            first_epoch_day: None,
            last_epoch_day: None,
        }
    }

    fn add_native(&mut self, fact: &crate::StatisticsFact<'_>) {
        match fact.kind {
            crate::DecisiveKind::Converted => self.add_converted(ConvertedStatisticsInput {
                finished_at: fact.finished_at,
                codec: Some(&fact.source.codec),
                sizes: fact.sizes,
                analyzing_ms: fact.analyzing.map_or(0, |duration| duration.0),
                encoding_ms: fact.encoding.map(|duration| duration.0),
                quality: fact.quality,
                crf: fact.crf,
            }),
            crate::DecisiveKind::Remuxed => {
                self.remuxed_files = self.remuxed_files.saturating_add(1);
                if let Some(sizes) = fact.sizes {
                    self.remux_reduction =
                        self.remux_reduction.saturating_add(sizes.reduction_bytes());
                }
            }
            crate::DecisiveKind::NotWorthwhile { .. } => {
                self.not_worthwhile_files = self.not_worthwhile_files.saturating_add(1);
            }
        }
    }

    fn add_imported(&mut self, imported: &crate::ImportedFact<'_>) {
        match &imported.kind {
            crate::ImportedKind::Converted {
                quality,
                sizes,
                encode_duration,
            } => self.add_converted(ConvertedStatisticsInput {
                finished_at: imported.updated_at,
                codec: imported.source.codec.as_ref(),
                sizes: *sizes,
                analyzing_ms: imported.search_duration.map_or(0, |duration| duration.0),
                encoding_ms: encode_duration.map(|duration| duration.0),
                quality: quality.score.map(|score| MetricScore {
                    metric: imported.metric,
                    score,
                }),
                crf: quality.crf,
            }),
            crate::ImportedKind::NotWorthwhile { .. } => {
                self.not_worthwhile_files = self.not_worthwhile_files.saturating_add(1);
            }
            crate::ImportedKind::Analyzed { .. } => {
                self.imported_analyzed = self.imported_analyzed.saturating_add(1)
            }
        }
    }

    fn add_converted(&mut self, converted: ConvertedStatisticsInput<'_>) {
        let ConvertedStatisticsInput {
            finished_at,
            codec,
            sizes,
            analyzing_ms,
            encoding_ms,
            quality,
            crf,
        } = converted;
        self.converted_files = self.converted_files.saturating_add(1);
        let time_ms = analyzing_ms.saturating_add(encoding_ms.unwrap_or(0));
        self.total_time_ms = self.total_time_ms.saturating_add(time_ms);
        if let Some(codec) = codec {
            let count = self.codecs.entry(codec.clone()).or_default();
            *count = count.saturating_add(1);
        }
        if let Some(MetricScore { metric, score }) = quality {
            self.quality_values
                .entry(metric)
                .or_default()
                .push(metric.normalize(score));
        }
        if let Some(crf) = crf {
            self.crf_values
                .push(f64::from(crf.0) / f64::from(crate::CRF_FIXED_SCALE));
        }

        let day = finished_at.map(|at| local_epoch_day(at, self.utc_offset_minutes));
        if let Some(day) = day {
            self.first_epoch_day = Some(self.first_epoch_day.map_or(day, |first| first.min(day)));
            self.last_epoch_day = Some(self.last_epoch_day.map_or(day, |last| last.max(day)));
        }

        let Some(sizes @ MeasuredSizes { input, output }) = sizes else {
            return;
        };
        self.sized_converted_files = self.sized_converted_files.saturating_add(1);
        self.total_input = self.total_input.saturating_add(u128::from(input));
        self.total_output = self.total_output.saturating_add(u128::from(output));
        // A throughput ratio requires bytes and a qualified encode time
        // from the same conversion, rather than unrelated aggregate totals.
        if encoding_ms.is_some_and(|duration| duration > 0) {
            self.throughput_input = self.throughput_input.saturating_add(u128::from(input));
            self.throughput_time_ms = self.throughput_time_ms.saturating_add(time_ms);
        }
        let reduction = sizes.reduction_bytes();
        if let Some(day) = day {
            let entry = self.daily_reduction.entry(day).or_default();
            *entry = entry.saturating_add(reduction);
        }

        if input == 0 {
            return;
        }
        let percent = 100.0 * reduction as f64 / input as f64;
        self.reductions.push(percent);
        if percent < 0.0 {
            self.grew_count = self.grew_count.saturating_add(1);
        } else {
            let bin =
                ((percent / REDUCTION_BIN_WIDTH_PERCENT) as usize).min(REDUCTION_BIN_COUNT - 1);
            if let Some(slot) = self.reduction_bins.get_mut(bin) {
                *slot = slot.saturating_add(1);
            }
        }
    }

    fn finish(self, runs: crate::RunTotals) -> StatisticsPayload {
        let total_reduction = i128::try_from(self.total_input).unwrap_or(i128::MAX)
            - i128::try_from(self.total_output).unwrap_or(i128::MAX);
        let mut running = 0i128;
        let cumulative_reduction = self
            .daily_reduction
            .iter()
            .map(|(day, reduction)| {
                running = running.saturating_add(*reduction);
                CumulativeReductionPoint {
                    epoch_day: *day,
                    cumulative_reduction_bytes: clamp_to_i64(running),
                }
            })
            .collect();
        let gigabytes_per_hour = if self.throughput_time_ms > 0 && self.throughput_input > 0 {
            let gb = u64::try_from(self.throughput_input).unwrap_or(u64::MAX) as f64 / BYTES_PER_GB;
            let hours = self.throughput_time_ms as f64 / MILLIS_PER_HOUR;
            Some(gb / hours)
        } else {
            None
        };
        let mut codecs: Vec<CodecCount> = self
            .codecs
            .into_iter()
            .map(|(codec, count)| CodecCount { codec, count })
            .collect();
        codecs.sort_by(|left, right| {
            right
                .count
                .cmp(&left.count)
                .then_with(|| left.codec.cmp(&right.codec))
        });

        StatisticsPayload {
            utc_offset_minutes: self.utc_offset_minutes,
            imported_analyzed: self.imported_analyzed,
            converted_files: self.converted_files,
            sized_converted_files: self.sized_converted_files,
            remuxed_files: self.remuxed_files,
            not_worthwhile_files: self.not_worthwhile_files,
            total_input_bytes: u64::try_from(self.total_input).unwrap_or(u64::MAX),
            total_output_bytes: u64::try_from(self.total_output).unwrap_or(u64::MAX),
            total_reduction_bytes: clamp_to_i64(total_reduction),
            remux_reduction_bytes: clamp_to_i64(self.remux_reduction),
            total_time_ms: self.total_time_ms,
            gigabytes_per_hour,
            reduction_percent: spread(&self.reductions),
            quality: self
                .quality_values
                .iter()
                .filter_map(|(metric, values)| {
                    spread(values).map(|spread| QualitySpread {
                        metric: *metric,
                        spread,
                    })
                })
                .collect(),
            crf: spread(&self.crf_values),
            reduction_bins: self.reduction_bins,
            grew_count: self.grew_count,
            codecs,
            cumulative_reduction,
            first_epoch_day: self.first_epoch_day,
            last_epoch_day: self.last_epoch_day,
            runs,
        }
    }
}

fn spread(values: &[f64]) -> Option<ValueSpread> {
    let first = *values.first()?;
    let mut minimum = first;
    let mut maximum = first;
    let mut sum = 0.0;
    for &value in values {
        minimum = minimum.min(value);
        maximum = maximum.max(value);
        sum += value;
    }
    Some(ValueSpread {
        average: sum / values.len() as f64,
        minimum,
        maximum,
        count: u32::try_from(values.len()).unwrap_or(u32::MAX),
    })
}

fn clamp_to_i64(value: i128) -> i64 {
    i64::try_from(value).unwrap_or(if value.is_negative() {
        i64::MIN
    } else {
        i64::MAX
    })
}

/// Calendar day (days since the Unix epoch) of an instant in the timezone
/// described by `utc_offset_minutes`.
#[must_use]
pub(crate) fn local_epoch_day(at: UnixMillis, utc_offset_minutes: i32) -> i64 {
    let local_ms = i128::from(at.0) + i128::from(utc_offset_minutes) * MILLIS_PER_MINUTE;
    let day = local_ms.div_euclid(MILLIS_PER_DAY);
    i64::try_from(day).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::estimation::EstimationModel;
    use crate::test_support::{assessed_observations, finished_run, key, live, meta};
    use crate::{
        DurationMs, FailureFacts, FailureKind, FileRecord, ImportOrigin, ItemOutcome, Observation,
        ObservedOutcome, Operation, QualityScore, RecordKey, RemuxCompletion, RunId, RunTotals,
        TranslatedObservation, TranslatedOutcome, TranslatedQuality, TranslatedSource, Verdict,
        VerdictKind,
    };

    const DAY_MS: u64 = 86_400_000;

    fn assessed_statistics(state: &DurableState, utc_offset_minutes: i32) -> StatisticsPayload {
        let observations = assessed_observations(state);
        statistics_from_observations(
            &observations,
            crate::observation::run_totals(state),
            utc_offset_minutes,
        )
    }

    /// A state with one converted content per (input, output) pair, finished
    /// one day apart starting at `first_day_ms`.
    fn converted_state(sizes: &[(u64, u64)], first_day_ms: u64) -> DurableState {
        let mut state = DurableState::default();
        for (index, (input, output)) in sizes.iter().enumerate() {
            let run = index as u64 + 1;
            let content_key = key(&format!("content-{run:04}"));
            let finished = UnixMillis(first_day_ms + index as u64 * DAY_MS);
            state.conversion_runs.insert(
                RunId(run),
                finished_run(
                    run,
                    &content_key,
                    ItemOutcome::Converted(live(*input, *output)),
                    finished,
                ),
            );
        }
        state
    }

    #[test]
    fn empty_state_projects_to_zeroes() {
        let state = DurableState::default();
        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.converted_files, 0);
        assert_eq!(payload.total_reduction_bytes, 0);
        assert_eq!(payload.reduction_percent, None);
        assert!(payload.quality.is_empty());
        assert_eq!(payload.gigabytes_per_hour, None);
        assert_eq!(payload.reduction_bins, vec![0; 10]);
        assert!(payload.cumulative_reduction.is_empty());
        assert_eq!(payload.first_epoch_day, None);
    }

    #[test]
    fn production_unassessed_observations_count_without_training_aggregates() {
        let state = converted_state(&[(10_000, 4_000)], DAY_MS * 20_000);
        let payload = statistics(&state, 0);
        assert_eq!(payload.converted_files, 1);
        assert_eq!(payload.runs.converted, 1);
        assert_eq!(payload.sized_converted_files, 0);
        assert_eq!(payload.total_input_bytes, 0);
        assert_eq!(payload.total_output_bytes, 0);
        assert_eq!(payload.total_time_ms, 0);
        assert!(payload.quality.is_empty());
        assert_eq!(payload.crf, None);
        assert!(payload.cumulative_reduction.is_empty());
    }

    #[test]
    fn file_counts_use_the_latest_decisive_observation() {
        let mut state = converted_state(&[(10_000, 4_000)], DAY_MS * 20_000);
        let content_key = key("content-0001");
        for (run_id, outcome) in [
            (2, ItemOutcome::Converted(live(10_000, 3_000))),
            (
                3,
                ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeRun, "failed")),
            ),
            (4, ItemOutcome::Stopped),
            (5, ItemOutcome::Incomplete),
            (6, ItemOutcome::Analyzed),
        ] {
            state.conversion_runs.insert(
                RunId(run_id),
                finished_run(run_id, &content_key, outcome, UnixMillis(DAY_MS * 19_000)),
            );
        }
        state.records.insert(
            content_key,
            FileRecord::new(meta(VideoCodec::Av1, 1), crate::UnixMillis(10)),
        );
        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.converted_files, 1);
        assert_eq!(payload.total_reduction_bytes, 7_000);
        assert_eq!(
            payload.codecs,
            vec![CodecCount {
                codec: VideoCodec::Hevc,
                count: 1
            }]
        );
        assert_eq!(payload.runs.converted, 2);
        assert_eq!(payload.runs.failed, 1);
        assert_eq!(payload.runs.stopped, 1);
        assert_eq!(payload.runs.incomplete, 1);
        assert_eq!(payload.runs.analyzed, 1);

        let Some(previous) = state.conversion_runs.get(&RunId(2)) else {
            panic!("missing repeated conversion");
        };
        let mut changed = finished_run(
            7,
            &key("changed-source"),
            ItemOutcome::Converted(live(10_000, 6_000)),
            UnixMillis(DAY_MS * 20_001),
        );
        changed.spec.input.clone_from(&previous.spec.input);
        state.conversion_runs.insert(RunId(7), changed);

        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.converted_files, 2);
        assert_eq!(payload.total_reduction_bytes, 11_000);
    }

    #[test]
    fn newer_sparse_conversion_replaces_previously_counted_measurements() {
        let state = converted_state(&[(10_000, 4_000)], DAY_MS * 20_000);
        let mut observations = assessed_observations(&state);
        let Some(previous) = observations.first() else {
            panic!("missing first conversion");
        };
        let mut recovered = previous.clone();
        recovered.run_id = RunId(2);
        let ObservedOutcome::Converted { search, encode } = &mut recovered.outcome else {
            panic!("expected a conversion");
        };
        search.duration = None;
        encode.duration = None;
        encode.measurement = crate::EncodeMeasurement::Recovered { sizes: None };
        observations.push(recovered);

        let payload = statistics_from_observations(&observations, RunTotals::default(), 0);
        assert_eq!(payload.converted_files, 1);
        assert_eq!(payload.sized_converted_files, 0);
        assert_eq!(payload.total_reduction_bytes, 0);
        assert_eq!(payload.total_time_ms, 0);
        assert_eq!(payload.gigabytes_per_hour, None);
        assert!(payload.cumulative_reduction.is_empty());
        assert_eq!(payload.crf.map(|crf| crf.count), Some(1));
    }

    #[test]
    fn throttled_work_keeps_measured_totals_without_filling_unthrottled_cohorts() {
        let state = converted_state(&[(10_000, 4_000); 3], DAY_MS * 20_000);
        let mut observations = assessed_observations(&state);
        let expected = statistics_from_observations(&observations, RunTotals::default(), 0);
        let Some(last) = observations.last_mut() else {
            panic!("missing third conversion");
        };
        last.throttled = true;
        assert_eq!(
            statistics_from_observations(&observations, RunTotals::default(), 0),
            expected
        );
        let mut observations: Vec<_> = observations
            .into_iter()
            .map(|native| Observation::Native(Box::new(native)))
            .collect();
        let Some(last) = observations.last() else {
            panic!("missing throttled conversion");
        };
        let model = EstimationModel::from_observations(&observations);
        let target = meta(VideoCodec::Hevc, 10_000);
        let Some(fact) = last.statistics_fact() else {
            panic!("a throttled conversion remains a Statistics fact");
        };
        for (operation, measured) in [
            (Operation::Analyze, fact.analyzing),
            (Operation::Convert, fact.encoding),
        ] {
            let Some(sample) = last.rate_sample(operation) else {
                panic!("a matched phase has a rate sample");
            };
            assert!(sample.throttled);
            assert_eq!(measured, Some(sample.elapsed));
            assert_eq!(model.estimate(operation, &target, None), None);
        }

        let Some(Observation::Native(last)) = observations.last_mut() else {
            panic!("missing native conversion");
        };
        last.throttled = false;
        let model = EstimationModel::from_observations(&observations);
        for (operation, expected_ms) in
            [(Operation::Analyze, 60_000), (Operation::Convert, 240_000)]
        {
            assert_eq!(
                model
                    .estimate(operation, &target, None)
                    .map(|estimate| estimate.duration_ms),
                Some(expected_ms)
            );
        }
    }

    #[test]
    fn missing_finish_instant_keeps_measured_totals_without_inventing_a_day() {
        let state = converted_state(&[(10_000, 4_000)], DAY_MS * 20_000);
        let mut observations = assessed_observations(&state);
        for observation in &mut observations {
            observation.finished_at = None;
        }
        let payload = statistics_from_observations(&observations, RunTotals::default(), 0);
        assert_eq!(payload.total_reduction_bytes, 6_000);
        assert_eq!(payload.total_time_ms, 300_000);
        assert_eq!(payload.first_epoch_day, None);
        assert_eq!(payload.last_epoch_day, None);
        assert!(payload.cumulative_reduction.is_empty());
    }

    #[test]
    fn throughput_pairs_sizes_and_time_from_the_same_qualified_conversion() {
        const GIB: u64 = 1_073_741_824;
        const HOUR_MS: u64 = 3_600_000;
        let state = converted_state(
            &[(GIB, GIB / 2), (GIB, GIB / 2), (GIB, GIB / 2)],
            DAY_MS * 20_000,
        );
        let mut observations = assessed_observations(&state);
        for observation in &mut observations {
            if let crate::ObservedOutcome::Converted { search, encode } = &mut observation.outcome {
                search.duration = Some(DurationMs(HOUR_MS));
                encode.duration = Some(DurationMs(HOUR_MS));
                if observation.run_id == RunId(2) {
                    encode.assessment = Some(crate::SourceAssessment::PropertiesChanged);
                }
                if observation.run_id == RunId(3) {
                    search.duration = None;
                    encode.duration = None;
                    encode.measurement = crate::EncodeMeasurement::Recovered {
                        sizes: Some(crate::MeasuredSizes {
                            input: GIB,
                            output: GIB / 2,
                        }),
                    };
                }
            }
        }
        let payload = statistics_from_observations(&observations, RunTotals::default(), 0);
        assert_eq!(payload.converted_files, 3);
        assert_eq!(payload.sized_converted_files, 2);
        assert_eq!(payload.total_input_bytes, 2 * GIB);
        assert_eq!(payload.total_time_ms, 3 * HOUR_MS);
        assert_eq!(payload.gigabytes_per_hour, Some(0.536870912));
    }

    fn imported(
        id: usize,
        codec: Option<VideoCodec>,
        sizes: bool,
        time: bool,
    ) -> Result<Observation, &'static str> {
        Ok(Observation::Translated(Box::new(TranslatedObservation {
            first_seen: None,
            search_duration: None,
            origin: ImportOrigin::V2History,
            record_key: RecordKey::new(format!("{id:016x}"))?,
            source: TranslatedSource {
                audio: None,
                bitrate_bps: None,
                codec,
                width: None,
                height: None,
                duration_ms: None,
                size_bytes: Some(1_073_741_824),
            },
            updated_at: None,
            outcome: TranslatedOutcome::Converted {
                quality: TranslatedQuality {
                    crf: None,
                    score: Some(QualityScore(9512)),
                    target: None,
                },
                output_size: sizes.then_some(500_000_000),
                encode_duration: time.then_some(DurationMs(3_600_000)),
            },
        })))
    }

    #[test]
    fn throughput_excludes_sparse_imports_without_discarding_their_known_totals()
    -> Result<(), &'static str> {
        let mut totals = ImportedStatistics::new(0);
        for (id, (sizes, time)) in [(true, true), (true, false), (false, true)]
            .into_iter()
            .enumerate()
        {
            let mut observation = imported(id, None, sizes, time)?;
            if let Observation::Translated(source) = &mut observation {
                source.search_duration = Some(DurationMs(3_600_000));
            }
            assert!(observation.statistics_fact().is_none());
            assert!(observation.rate_sample(Operation::Convert).is_none());
            totals.add(&observation.imported_fact().ok_or("missing imported fact")?);
        }
        let payload = totals.finish().ok_or("missing imported statistics")?;
        assert_eq!(payload.runs, RunTotals::default());
        assert_eq!(payload.first_epoch_day, None);
        assert_eq!(payload.converted_files, 3);
        assert_eq!(payload.total_input_bytes, 2 * 1_073_741_824);
        assert_eq!(payload.total_time_ms, 18_000_000);
        assert_eq!(payload.gigabytes_per_hour, Some(0.536870912));
        assert_eq!(
            payload.quality,
            vec![QualitySpread {
                metric: QualityMetric::Vmaf,
                spread: ValueSpread {
                    average: 95.12,
                    minimum: 95.12,
                    maximum: 95.12,
                    count: 3
                },
            }]
        );
        Ok(())
    }

    #[test]
    fn codec_count_ties_use_canonical_ascending_order() -> Result<(), &'static str> {
        let mut totals = ImportedStatistics::new(0);
        for (id, codec) in [VideoCodec::Vp9, VideoCodec::H264, VideoCodec::Av1]
            .into_iter()
            .enumerate()
        {
            totals.add(
                &imported(id, Some(codec), true, true)?
                    .imported_fact()
                    .ok_or("missing imported fact")?,
            );
        }
        let payload = totals.finish().ok_or("missing imported statistics")?;
        assert_eq!(
            payload
                .codecs
                .into_iter()
                .map(|entry| entry.codec)
                .collect::<Vec<_>>(),
            vec![VideoCodec::Av1, VideoCodec::H264, VideoCodec::Vp9]
        );
        Ok(())
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn single_conversion_aggregates_from_live_evidence() {
        let state = converted_state(&[(10_000_000_000, 4_000_000_000)], DAY_MS * 20_000);
        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.converted_files, 1);
        assert_eq!(payload.sized_converted_files, 1);
        assert_eq!(payload.total_input_bytes, 10_000_000_000);
        assert_eq!(payload.total_output_bytes, 4_000_000_000);
        assert_eq!(payload.total_reduction_bytes, 6_000_000_000);
        assert_eq!(payload.total_time_ms, 300_000);
        // 60% reduction lands in the 60-70% bin.
        assert_eq!(payload.reduction_bins.get(6), Some(&1));
        assert_eq!(payload.reduction_bins.iter().sum::<u32>(), 1);
        assert_eq!(payload.grew_count, 0);
        let quality = payload
            .quality
            .first()
            .expect("converted statistics include quality");
        assert_eq!(quality.metric, QualityMetric::Vmaf);
        let vmaf = &quality.spread;
        assert_eq!(vmaf.average, 95.12);
        let crf = payload.crf.expect("converted statistics include CRF");
        assert_eq!(crf.average, 24.0);
        let throughput = payload
            .gigabytes_per_hour
            .expect("converted statistics include throughput");
        assert!((throughput - 120.0).abs() < 0.01);
        assert_eq!(payload.cumulative_reduction.len(), 1);
        assert_eq!(payload.first_epoch_day, Some(20_000));
        assert_eq!(payload.runs.converted, 1);
    }

    #[test]
    fn verdict_without_a_reportable_observation_cannot_supply_statistics() {
        let mut state = DurableState::default();
        let content_key = key("native");
        let mut record = FileRecord::new(meta(VideoCodec::H264, 5_000), crate::UnixMillis(10));
        record.verdict = Some(Verdict {
            kind: VerdictKind::Converted {
                output_content_key: key("native-out"),
                input_size: None,
                output_size: None,
                encoding_time: None,
                crf: None,
                metric: crate::QualityMetric::Vmaf,
                score: None,
                target: None,
            },
            source_run: RunId(77),
            decided_at: UnixMillis(DAY_MS * 19_000),
        });
        state.records.insert(content_key.clone(), record);

        let payload = statistics(&state, 0);
        assert_eq!(payload.converted_files, 0);
        assert_eq!(payload.sized_converted_files, 0);
        assert_eq!(payload.total_reduction_bytes, 0);
        assert_eq!(payload.reduction_bins.iter().sum::<u32>(), 0);
        assert!(crate::observations(&state).is_empty());
    }

    #[test]
    fn remux_stays_out_of_conversion_aggregates() {
        let mut state = converted_state(&[(10_000, 5_000)], DAY_MS * 20_000);
        let content_key = key("remuxed");
        let mut run = finished_run(
            50,
            &content_key,
            ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size: 9_000,
                output_size: 8_900,
            }),
            UnixMillis(DAY_MS * 20_000),
        );
        run.analysis = None;
        state.conversion_runs.insert(RunId(50), run);

        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.converted_files, 1);
        assert_eq!(payload.remuxed_files, 1);
        assert_eq!(payload.total_reduction_bytes, 5_000);
        assert_eq!(payload.remux_reduction_bytes, 100);
        assert_eq!(
            payload.quality.first().map(|quality| quality.spread.count),
            Some(1)
        );
        assert_eq!(payload.codecs.len(), 1);
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn grown_outputs_count_separately_and_dip_the_cumulative_series() {
        let state = converted_state(
            &[(10_000, 4_000), (5_000, 8_000)], // second one grew by 3000
            DAY_MS * 20_000,
        );
        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.grew_count, 1);
        assert_eq!(payload.reduction_bins.iter().sum::<u32>(), 1);
        assert_eq!(payload.total_reduction_bytes, 3_000);
        assert_eq!(payload.cumulative_reduction.len(), 2);
        assert_eq!(
            payload
                .cumulative_reduction
                .first()
                .expect("first reduction point")
                .cumulative_reduction_bytes,
            6_000
        );
        assert_eq!(
            payload
                .cumulative_reduction
                .get(1)
                .expect("second reduction point")
                .cumulative_reduction_bytes,
            3_000
        );
        let reduction = payload
            .reduction_percent
            .expect("sized conversions include reduction statistics");
        assert_eq!(reduction.minimum, -60.0);
        assert_eq!(reduction.maximum, 60.0);
    }

    #[test]
    fn reduction_bin_boundaries_belong_to_the_upper_bin() {
        // Exactly 30% reduction: bin index 3, matching Python's floor rule.
        let state = converted_state(&[(10_000, 7_000)], DAY_MS * 20_000);
        let payload = assessed_statistics(&state, 0);
        assert_eq!(payload.reduction_bins.get(3), Some(&1));
        // A 100% reduction clamps into the last bin instead of overflowing.
        let full = converted_state(&[(10_000, 0)], DAY_MS * 20_000);
        assert_eq!(
            assessed_statistics(&full, 0).reduction_bins.get(9),
            Some(&1)
        );
    }

    #[test]
    fn timezone_offset_shifts_the_day_bucket() {
        // 23:30 UTC on epoch day 20000.
        let at = UnixMillis(DAY_MS * 20_000 + 23 * 3_600_000 + 30 * 60_000);
        assert_eq!(local_epoch_day(at, 0), 20_000);
        assert_eq!(local_epoch_day(at, 60), 20_001); // UTC+1 is past midnight
        assert_eq!(local_epoch_day(UnixMillis(DAY_MS * 20_000), -60), 19_999);
    }

    #[test]
    fn not_worthwhile_counts_separately_from_conversions() {
        let state = DurableState {
            conversion_runs: [(
                RunId(9),
                finished_run(
                    9,
                    &key("declined"),
                    ItemOutcome::NotWorthwhile {
                        assessment: crate::SourceAssessment::Matched,
                        attempts: vec![crate::AnalysisAttempt {
                            target: crate::QualityTarget(95),
                            last_measurement: None,
                        }],
                    },
                    UnixMillis(DAY_MS * 20_000),
                ),
            )]
            .into(),
            ..DurableState::default()
        };

        let payload = statistics(&state, 0);
        assert_eq!(payload.not_worthwhile_files, 1);
        assert_eq!(payload.converted_files, 0);
        assert_eq!(payload.runs.not_worthwhile, 1);
    }

    proptest! {
        #[test]
        #[expect(clippy::expect_used, reason = "test assertion")]
        fn reduction_identities_hold(
            sizes in proptest::collection::vec(
                (0u64..1_000_000_000_000, 0u64..1_000_000_000_000),
                0..40,
            )
        ) {
            let state = converted_state(&sizes, DAY_MS * 20_000);
            let payload = assessed_statistics(&state, 0);

            let expected_input: u128 = sizes.iter().map(|(input, _)| u128::from(*input)).sum();
            let expected_output: u128 = sizes.iter().map(|(_, output)| u128::from(*output)).sum();
            let expected_reduction = i128::try_from(expected_input)
                .expect("generated input total fits i128")
                - i128::try_from(expected_output).expect("generated output total fits i128");
            prop_assert_eq!(u128::from(payload.total_input_bytes), expected_input);
            prop_assert_eq!(u128::from(payload.total_output_bytes), expected_output);
            prop_assert_eq!(i128::from(payload.total_reduction_bytes), expected_reduction);

            // Every sized fact lands in exactly one bin or the grew counter.
            let binned: u32 = payload.reduction_bins.iter().sum();
            let with_reduction = sizes.iter().filter(|(input, _)| *input > 0).count() as u32;
            prop_assert_eq!(binned + payload.grew_count, with_reduction);

            // The cumulative series ends at the total (all facts carry sizes).
            if let Some(last) = payload.cumulative_reduction.last() {
                prop_assert_eq!(last.cumulative_reduction_bytes, payload.total_reduction_bytes);
            } else {
                prop_assert_eq!(payload.total_reduction_bytes, 0);
            }
        }

        #[test]
        fn statistics_are_deterministic(count in 0usize..20) {
            let sizes: Vec<(u64, u64)> = (0..count)
                .map(|index| ((index as u64 + 1) * 1_000, (index as u64 + 1) * 400))
                .collect();
            let state = converted_state(&sizes, DAY_MS * 20_000);
            prop_assert_eq!(assessed_statistics(&state, 0), assessed_statistics(&state, 0));
        }
    }
}

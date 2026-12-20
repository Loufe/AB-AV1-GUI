//! Experimental native Statistics read at a fixed revision. Skips have no
//! observation, so their count still comes from the idle operational snapshot.

use super::*;
use crfty_core::{
    MeasuredSizes, MetricScore, QualityMetric, RateSample, RunTotals, StatisticsAccumulator,
    StatisticsFact, StatisticsPayload,
};
use rusqlite::Row;
use serde::de::{DeserializeOwned, value::StrDeserializer};

// Run IDs are unsigned big-endian blobs. The newest decisive run for a
// content key wins even when an earlier run was recorded later.
const NATIVE_RUNS: &str = "
    SELECT outcome, fact_native_source_content_key AS content,
           dated, before_size, after_size, quality AS crf, took AS encoding,
           fact_native_source_codec_tag AS codec,
           fact_native_source_codec_other AS other_codec,
           fact_native_source_duration_ms AS duration,
           fact_native_outcome_converted_search_duration AS analyzing,
           fact_native_outcome_converted_search_analysis_profile_metric_tag AS metric,
           fact_native_outcome_converted_search_analysis_measurement_score AS score
    FROM observations WHERE fact_tag='Native'
    ORDER BY content, fact_native_run_id DESC";

pub(super) fn candidate(directory: &Path, skipped: u32) -> Result<StatisticsPayload> {
    let database = Database::open_reader(&directory.join(DATABASE_FILE))?;
    let mut statement = database.read(NATIVE_RUNS)?;

    // rusqlite scans column names linearly on every named access.
    let outcome = statement.column_index("outcome")?;
    let content = statement.column_index("content")?;
    let before = statement.column_index("before_size")?;
    let after = statement.column_index("after_size")?;
    let dated = statement.column_index("dated")?;
    let crf = statement.column_index("crf")?;
    let encoding = statement.column_index("encoding")?;
    let analyzing = statement.column_index("analyzing")?;
    let duration = statement.column_index("duration")?;
    let codec = statement.column_index("codec")?;
    let other_codec = statement.column_index("other_codec")?;
    let metric = statement.column_index("metric")?;
    let score = statement.column_index("score")?;

    let mut totals = StatisticsAccumulator::new(-300);
    let mut runs = RunTotals {
        skipped,
        ..RunTotals::default()
    };
    let mut winner = None;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let outcome = tag(row.get_ref(outcome)?.as_str()?)?;
        let count = match outcome {
            OutcomeClass::Analyzed => &mut runs.analyzed,
            OutcomeClass::Converted => &mut runs.converted,
            OutcomeClass::Remuxed => &mut runs.remuxed,
            OutcomeClass::NotWorthwhile => &mut runs.not_worthwhile,
            OutcomeClass::Failed => &mut runs.failed,
            OutcomeClass::Stopped => &mut runs.stopped,
            OutcomeClass::Incomplete => &mut runs.incomplete,
        };
        *count = count.saturating_add(1);
        let Some(key) = row.get_ref(content)?.as_str_or_null()? else {
            continue;
        };
        if winner.as_deref() == Some(key) {
            continue;
        }
        let codec_value;
        let fact = match outcome {
            OutcomeClass::Converted => {
                codec_value = match row.get_ref(codec)?.as_str()? {
                    "Other" => VideoCodec::Other(row.get(other_codec)?),
                    name => tag(name)?,
                };
                let metric: QualityMetric = tag(row.get_ref(metric)?.as_str()?)?;
                let score = QualityScore(number(row, score)?.try_into()?);
                metric.validate_score(score)?;
                let source_ms = number(row, duration)?;
                let elapsed = |ms| RateSample::qualified_elapsed(source_ms, DurationMs(ms));
                StatisticsFact::Converted {
                    codec: &codec_value,
                    finished_at: optional(row, dated)?.map(UnixMillis),
                    sizes: sizes(row, before, after)?,
                    analyzing: optional(row, analyzing)?.and_then(elapsed),
                    encoding: optional(row, encoding)?.and_then(elapsed),
                    quality: MetricScore { metric, score },
                    crf: Crf(number(row, crf)?.try_into()?),
                }
            }
            OutcomeClass::Remuxed => StatisticsFact::Remuxed {
                sizes: sizes(row, before, after)?,
            },
            OutcomeClass::NotWorthwhile => StatisticsFact::NotWorthwhile,
            OutcomeClass::Analyzed
            | OutcomeClass::Failed
            | OutcomeClass::Stopped
            | OutcomeClass::Incomplete => continue,
        };
        totals.add_native(fact);
        winner = Some(key.to_owned());
    }
    Ok(totals.finish(runs))
}

fn tag<T: DeserializeOwned>(name: &str) -> Result<T> {
    Ok(T::deserialize(
        StrDeserializer::<serde::de::value::Error>::new(name),
    )?)
}

fn number(row: &Row<'_>, column: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(row.get(column)?))
}

fn optional(row: &Row<'_>, column: usize) -> Result<Option<u64>> {
    Ok(row
        .get::<_, Option<[u8; 8]>>(column)?
        .map(u64::from_be_bytes))
}

fn sizes(row: &Row<'_>, before: usize, after: usize) -> Result<Option<MeasuredSizes>> {
    // Before alone can be the inspected input size of a recovered output.
    let Some(output) = optional(row, after)? else {
        return Ok(None);
    };
    Ok(Some(MeasuredSizes {
        input: number(row, before)?,
        output,
    }))
}

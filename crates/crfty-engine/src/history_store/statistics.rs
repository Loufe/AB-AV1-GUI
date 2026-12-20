//! Statistics reads both cohorts and prepared skips from one SQLite snapshot.
//! It has no dependency on operational replay or on the optional path table.

use std::path::Path;

use crfty_core::{
    Crf, DurationMs, ImportedStatistics, MeasuredSizes, MetricScore, QualityMetric, QualityScore,
    RateSample, RunTotals, StatisticsAccumulator, StatisticsFact, StatisticsPayload, UnixMillis,
    VideoCodec,
};
use rusqlite::{Row, types::Value};
use serde::de::{DeserializeOwned, value::StrDeserializer};

use super::{
    HistoryReadError, OutcomeClass, Result, StoreError,
    database::{Database, Transaction},
    number,
    query::MAX_PAGE_SIZE,
    records,
    store::metadata,
};

const MAX_UTC_OFFSET_MINUTES: i32 = 1_440;

#[derive(Debug, PartialEq)]
pub struct Statistics {
    pub native: Box<StatisticsPayload>,
    pub imported: Option<Box<StatisticsPayload>>,
}

pub(super) fn read(path: &Path, offset: i32) -> std::result::Result<Statistics, HistoryReadError> {
    if !(-MAX_UTC_OFFSET_MINUTES..=MAX_UTC_OFFSET_MINUTES).contains(&offset) {
        return Err(HistoryReadError::InvalidUtcOffset);
    }
    let mut database = Database::open_reader(path)?;
    let tx = database.transaction(false)?;
    let result = aggregate(&tx, offset)?;
    tx.commit()?;
    Ok(result)
}

pub(super) fn aggregate(tx: &Transaction<'_>, offset: i32) -> Result<Statistics> {
    let database = tx.database;
    let skipped = metadata(database, "skipped_runs")?;
    let native = native(database, offset, skipped)?;
    let imported = imported(database, offset)?;
    Ok(Statistics {
        native: Box::new(native),
        imported: imported.map(Box::new),
    })
}

// Read the measured pairs directly. The schema permits only the active
// measurement to have values. Browse keys can include inspected sizes.
// Descending big-endian run IDs put the latest decision first within a key,
// even when an earlier run finished later.
const NATIVE_RUNS: &str = "
    SELECT fact_native_outcome_tag AS outcome,
           fact_native_source_content_key AS content,
           fact_native_finished_at AS finished,
           coalesce(fact_native_outcome_converted_encode_measurement_live_sizes_input,
                    fact_native_outcome_converted_encode_measurement_recovered_sizes_input,
                    fact_native_outcome_remuxed_remux_measurement_live_sizes_input,
                    fact_native_outcome_remuxed_remux_measurement_recovered_sizes_input) AS input,
           coalesce(fact_native_outcome_converted_encode_measurement_live_sizes_output,
                    fact_native_outcome_converted_encode_measurement_recovered_sizes_output,
                    fact_native_outcome_remuxed_remux_measurement_live_sizes_output,
                    fact_native_outcome_remuxed_remux_measurement_recovered_sizes_output) AS output,
           fact_native_outcome_converted_search_analysis_measurement_crf AS crf,
           fact_native_outcome_converted_encode_duration AS encoding,
           fact_native_source_codec_tag AS codec,
           fact_native_source_codec_other AS other_codec,
           fact_native_source_duration_ms AS duration,
           fact_native_outcome_converted_search_duration AS analyzing,
           fact_native_outcome_converted_search_analysis_profile_metric_tag AS metric,
           fact_native_outcome_converted_search_analysis_measurement_score AS score
    FROM observations WHERE fact_tag='Native'
    ORDER BY content, fact_native_run_id DESC";

fn native(database: &Database, offset: i32, skipped: u64) -> Result<StatisticsPayload> {
    let mut statement = database.read(NATIVE_RUNS)?;
    // rusqlite scans column names linearly on every named access.
    let outcome = statement.column_index("outcome")?;
    let content = statement.column_index("content")?;
    let input = statement.column_index("input")?;
    let output = statement.column_index("output")?;
    let finished = statement.column_index("finished")?;
    let crf = statement.column_index("crf")?;
    let encoding = statement.column_index("encoding")?;
    let analyzing = statement.column_index("analyzing")?;
    let duration = statement.column_index("duration")?;
    let codec_tag = statement.column_index("codec")?;
    let other_codec = statement.column_index("other_codec")?;
    let metric = statement.column_index("metric")?;
    let score = statement.column_index("score")?;

    let mut totals = StatisticsAccumulator::new(offset);
    let mut runs = RunTotals {
        skipped: u32::try_from(skipped).unwrap_or(u32::MAX),
        ..RunTotals::default()
    };
    let mut winner = None;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let outcome = tag(text(row, outcome)?)?;
        runs.count_recorded(outcome);
        let Some(key) = row
            .get_ref(content)?
            .as_str_or_null()
            .map_err(|error| StoreError::context("read Statistics content key", error))?
        else {
            continue;
        };
        if winner.as_deref() == Some(key) {
            continue;
        }
        match outcome {
            OutcomeClass::Converted => {
                let codec = match text(row, codec_tag)? {
                    "Other" => VideoCodec::Other(row.get(other_codec)?),
                    name => tag(name)?,
                };
                let source_ms = unsigned(row, duration)?;
                let elapsed = |ms| RateSample::qualified_elapsed(source_ms, DurationMs(ms));
                totals.add_native(StatisticsFact::Converted {
                    codec: &codec,
                    finished_at: optional(row, finished)?.map(UnixMillis),
                    sizes: sizes(row, input, output)?,
                    analyzing: optional(row, analyzing)?.and_then(elapsed),
                    encoding: optional(row, encoding)?.and_then(elapsed),
                    quality: quality(row, metric, score)?,
                    crf: Crf(unsigned(row, crf)?
                        .try_into()
                        .map_err(|error| StoreError::context("read Statistics CRF", error))?),
                });
            }
            OutcomeClass::Remuxed => totals.add_native(StatisticsFact::Remuxed {
                sizes: sizes(row, input, output)?,
            }),
            OutcomeClass::NotWorthwhile => totals.add_native(StatisticsFact::NotWorthwhile),
            OutcomeClass::Analyzed
            | OutcomeClass::Failed
            | OutcomeClass::Stopped
            | OutcomeClass::Incomplete => continue,
        }
        key.clone_into(winner.get_or_insert_with(String::new));
    }
    Ok(totals.finish(runs))
}

fn text<'a>(row: &'a Row<'_>, column: usize) -> Result<&'a str> {
    row.get_ref(column)?
        .as_str()
        .map_err(|error| StoreError::context("read Statistics tag", error))
}

fn tag<T: DeserializeOwned>(name: &str) -> Result<T> {
    T::deserialize(StrDeserializer::<serde::de::value::Error>::new(name))
        .map_err(|error| StoreError::context("decode Statistics tag", error))
}

fn unsigned(row: &Row<'_>, column: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(row.get(column)?))
}

fn optional(row: &Row<'_>, column: usize) -> Result<Option<u64>> {
    Ok(row
        .get::<_, Option<[u8; 8]>>(column)?
        .map(u64::from_be_bytes))
}

fn quality(row: &Row<'_>, metric: usize, score: usize) -> Result<MetricScore> {
    let metric: QualityMetric = tag(text(row, metric)?)?;
    let score = QualityScore(
        unsigned(row, score)?
            .try_into()
            .map_err(|error| StoreError::context("read Statistics score", error))?,
    );
    metric
        .validate_score(score)
        .map_err(|reason| StoreError(reason.to_owned()))?;
    Ok(MetricScore { metric, score })
}

fn sizes(row: &Row<'_>, input: usize, output: usize) -> Result<Option<MeasuredSizes>> {
    match (optional(row, input)?, optional(row, output)?) {
        (Some(input), Some(output)) => Ok(Some(MeasuredSizes { input, output })),
        (None, None) => Ok(None),
        _ => Err(StoreError("incomplete Statistics measurement".to_owned())),
    }
}

fn imported(database: &Database, offset: i32) -> Result<Option<StatisticsPayload>> {
    let mut totals = ImportedStatistics::new(offset);
    let mut after = 0;
    loop {
        let rows = records::read(
            database,
            "fact_tag='Translated' AND seq>? ORDER BY seq LIMIT ?",
            &[
                Value::Blob(number::unsigned(after)),
                Value::Integer(MAX_PAGE_SIZE as i64),
            ],
        )?;
        let last = rows.len() < MAX_PAGE_SIZE;
        for (seq, observation) in rows {
            after = seq;
            let fact = observation
                .imported_fact()
                .ok_or_else(|| StoreError("Expected a translated observation".to_owned()))?;
            totals.add(&fact);
        }
        if last {
            return Ok(totals.finish());
        }
    }
}

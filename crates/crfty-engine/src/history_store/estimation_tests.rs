use std::error::Error;

use crfty_core::{
    DurationMs, NativeObservation, Observation, ObservationPaths, ObservedOutcome, Operation,
    RunId, SourceAssessment,
};

use super::{
    Cursor, HORIZON, MAX_PAGE, children_sql, mapping, number, range_parameters, read_page,
    select_sql,
};
use crate::history_store::{HistoryReader, HistoryStore, database::Value};

#[test]
fn pages_keep_eligible_facts_and_continue_across_sparse_records_and_writes()
-> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let lock = std::sync::Arc::new(crate::lock::DataLock::acquire(directory.path())?);
    let mut store = HistoryStore::open_locked(directory.path(), lock.clone())?;
    let reader = HistoryReader::new(directory.path(), lock);
    let empty = read_page(&reader, None, MAX_PAGE)?;
    assert!(empty.observations.is_empty());
    assert!(empty.next.is_none());
    assert!(read_page(&reader, None, 0).is_err());
    assert!(read_page(&reader, None, MAX_PAGE + 1).is_err());

    let mut analyzed: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/analyzed_with_reused_analysis.json"
    ))?;
    let ObservedOutcome::Analyzed { search } = &mut analyzed.outcome else {
        return Err("expected analyzed fixture".into());
    };
    search.analysis.measurement.background_cores = None;
    search.assessment = Some(SourceAssessment::Matched);
    search.duration = Some(DurationMs(600_000));
    let analyzed = Observation::Native(Box::new(analyzed));
    let mut converted: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json"
    ))?;
    converted.throttled = true;
    let converted = Observation::Native(Box::new(converted));
    let translated = Observation::Translated(serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
    ))?);
    let stopped: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/stopped.json"
    ))?;

    store.record(analyzed.clone(), None, false)?;
    store.record(Observation::Native(Box::new(stopped.clone())), None, false)?;
    store.record(translated.clone(), None, false)?;
    store.record(
        converted.clone(),
        Some(ObservationPaths {
            source: "synthetic/source.mkv".into(),
            output: None,
        }),
        false,
    )?;
    store
        .database
        .batch("UPDATE observation_paths SET source=X'00'")?;

    let page = read_page(&reader, None, 1)?;
    let (sequence, observation) = page
        .observations
        .first()
        .ok_or("missing converted sample")?;
    assert_eq!(*sequence, 4);
    assert_eq!(observation, &converted);
    assert!(observation.prediction_pair().is_some());
    assert!(
        observation
            .rate_sample(Operation::Convert)
            .is_some_and(|sample| sample.throttled)
    );

    let Observation::Native(mut appended) = analyzed.clone() else {
        return Err("expected native fixture".into());
    };
    appended.run_id = RunId(42);
    store.record(Observation::Native(appended), None, false)?;
    assert_eq!(store.scrub()?.observations_scrubbed, 1);
    let refreshed = read_page(&reader, None, 1)?;
    let (sequence, _) = refreshed
        .observations
        .first()
        .ok_or("missing appended sample")?;
    assert_eq!(*sequence, 5);

    let page = read_page(&reader, Some(page.next.ok_or("missing cursor")?), 1)?;
    let (sequence, observation) = page
        .observations
        .first()
        .ok_or("missing translated sample")?;
    assert_eq!(*sequence, 3);
    assert_eq!(observation, &translated);
    assert!(observation.imported_fact().is_some());
    assert!(observation.prediction_pair().is_none());

    let page = read_page(&reader, Some(page.next.ok_or("missing cursor")?), 1)?;
    assert!(page.observations.is_empty());
    let page = read_page(
        &reader,
        Some(page.next.ok_or("missing sparse cursor")?),
        MAX_PAGE,
    )?;
    let (sequence, observation) = page.observations.first().ok_or("missing analyzed sample")?;
    assert_eq!(*sequence, 1);
    assert_eq!(observation, &analyzed);
    assert!(observation.rate_sample(Operation::Analyze).is_some());
    assert!(observation.rate_sample(Operation::Convert).is_none());
    assert!(page.next.is_none());
    Ok(())
}

#[test]
fn evidence_query_uses_the_sequence_range_index() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let store = HistoryStore::open(directory.path())?;
    let columns: Vec<_> = mapping::columns(false).into_keys().collect();
    let cursor = Cursor {
        preceding: u64::MAX - HORIZON,
        through: u64::MAX,
    };
    let parameters = cursor.parameters(MAX_PAGE)?;
    assert_eq!(
        parameters.get(1),
        Some(&Value::Blob(number::unsigned(u64::MAX)))
    );
    let child_columns: Vec<_> = mapping::columns(true).into_keys().collect();
    let child_parameters = range_parameters(cursor.preceding, cursor.through);
    for (sql, parameters, search, bounds) in [
        (
            select_sql(&columns),
            parameters.as_slice(),
            "SEARCH observations USING INDEX",
            "seq>? AND seq<?",
        ),
        (
            children_sql(&child_columns),
            child_parameters.as_slice(),
            "SEARCH history_children USING INDEX",
            "owner>? AND owner<?",
        ),
    ] {
        let rows = store
            .database
            .query(&format!("EXPLAIN QUERY PLAN {sql}"), parameters)?;
        let [row] = rows.as_slice() else {
            return Err(format!("expected one indexed range search, got {rows:?}").into());
        };
        let Some(Value::Text(plan)) = row.last() else {
            return Err("missing SQLite query plan".into());
        };
        assert!(plan.contains(search), "{plan}");
        assert!(plan.contains(bounds), "{plan}");
    }
    Ok(())
}

#[cfg(feature = "contract-test-fixture")]
#[test]
#[ignore = "seeds the full History storage workload and measures pathless reads"]
fn measure_estimation_horizon() -> Result<(), Box<dyn Error>> {
    use std::time::Instant;

    use crate::history_store::workload::{
        Corpus, NATIVE, READ_TRIALS, TRANSLATED, report, report_durability_settings,
    };

    let directory = tempfile::tempdir()?;
    let lock = std::sync::Arc::new(crate::lock::DataLock::acquire(directory.path())?);
    let mut store = HistoryStore::open_locked(directory.path(), lock.clone())?;
    let reader = HistoryReader::new(directory.path(), lock);
    report_durability_settings(&store)?;
    let corpus = Corpus::load()?;
    let total = NATIVE + TRANSLATED;
    let mut expected = Vec::new();
    let records: Vec<_> = (0..total)
        .map(|index| {
            let position = index % 10;
            let block = index / 10;
            let (observation, paths) = if position < 7 {
                corpus.native(block * 7 + position)
            } else {
                let record = corpus.translated(block * 3 + position - 7)?;
                let paths = record.path.map(|source| ObservationPaths {
                    source,
                    output: None,
                });
                (Observation::Translated(Box::new(record.observation)), paths)
            };
            let sequence = index + 1;
            if sequence > total - HORIZON && super::admits(&observation) {
                expected.push(sequence);
            }
            Ok((observation, paths))
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    expected.reverse();
    store.seed_workload(records)?;

    let mut first_pages = Vec::new();
    let mut horizons = Vec::new();
    for _ in 0..READ_TRIALS {
        let start = Instant::now();
        let mut page = read_page(&reader, None, MAX_PAGE)?;
        first_pages.push(start.elapsed());
        let mut observed = Vec::new();
        let mut pages = 0;
        loop {
            pages += 1;
            observed.extend(page.observations.into_iter().map(|(sequence, _)| sequence));
            let Some(next) = page.next else { break };
            page = read_page(&reader, Some(next), MAX_PAGE)?;
        }
        assert_eq!(observed, expected);
        assert_eq!(pages, 20);
        horizons.push(start.elapsed());
    }
    report("Pathless estimation page", first_pages);
    report("Pathless estimation horizon", horizons);
    Ok(())
}

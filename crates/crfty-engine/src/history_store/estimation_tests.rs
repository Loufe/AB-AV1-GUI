use std::{collections::BTreeSet, error::Error, path::Path};

use crfty_core::{
    DurationMs, NativeObservation, Observation, ObservationPaths, ObservedOutcome, Operation,
    RunId, SourceAssessment,
};

use super::{
    DATABASE_FILE, Database, HORIZON, MAX_PAGE, StoreError, Value, horizon, mapping, number,
    read_estimation_snapshot, select_sql, unpack_rows,
};
use crate::history_store::{HistoryStore, Result as StoreResult, store::decode_children};

const RECENT_SELECTION: &str = "seq>? AND seq<=? ORDER BY seq DESC LIMIT ?";

#[derive(Clone, Copy)]
struct Cursor {
    preceding: u64,
    through: u64,
}

impl Cursor {
    fn parameters(self, limit: usize) -> StoreResult<[Value; 3]> {
        let [preceding, through] = range_parameters(self.preceding, self.through);
        Ok([
            preceding,
            through,
            Value::Integer(
                i64::try_from(limit)
                    .map_err(|error| StoreError::context("estimation limit", error))?,
            ),
        ])
    }
}

struct Page {
    observations: Vec<(u64, Observation)>,
    next: Option<Cursor>,
}

fn read_page(path: &Path, after: Option<Cursor>, limit: usize) -> StoreResult<Page> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(StoreError(format!(
            "estimation page limit must be in 1..={MAX_PAGE}"
        )));
    }
    let mut database = Database::open_reader(path)?;
    let transaction = database.transaction(false)?;
    let database = transaction.database;
    let cursor = match after {
        Some(cursor) => cursor,
        None => {
            let (preceding, through) = horizon(database)?;
            Cursor { preceding, through }
        }
    };
    let columns: Vec<_> = mapping::columns(false).into_keys().collect();
    let rows = database.query(
        &select_sql(&columns, RECENT_SELECTION),
        &cursor.parameters(limit)?,
    )?;
    let mut page = Page {
        observations: Vec::new(),
        next: None,
    };
    if let Some(last) = rows.last() {
        let Some(Value::Blob(seq)) = last.first() else {
            return Err(StoreError("invalid History estimation sequence".to_owned()));
        };
        let through = number::read_unsigned(seq)?.saturating_sub(1);
        page.next = (through > cursor.preceding).then_some(Cursor { through, ..cursor });
        let child_columns: Vec<_> = mapping::columns(true).into_keys().collect();
        let child_rows = database.query(
            &children_sql(&child_columns),
            &range_parameters(through, cursor.through),
        )?;
        let children = decode_children(child_rows, &child_columns)?;
        page.observations = unpack_rows(rows, &columns, children)?;
    }
    transaction.commit()?;
    Ok(page)
}

fn children_sql(columns: &[String]) -> String {
    format!(
        "SELECT owner,list,ordinal,{} FROM history_children
         WHERE owner>? AND owner<=? ORDER BY owner,list,ordinal",
        columns.join(",")
    )
}

fn range_parameters(preceding: u64, through: u64) -> [Value; 2] {
    [
        Value::Blob(number::unsigned(preceding)),
        Value::Blob(number::unsigned(through)),
    ]
}

#[test]
fn pages_keep_raw_facts_and_continue_across_writes_and_scrubs() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let reader = directory.path().join(DATABASE_FILE);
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
    let stopped = Observation::Native(Box::new(stopped));
    store.record(stopped.clone(), None, false)?;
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
    assert_eq!(page.observations, [(2, stopped.clone())]);
    let page = read_page(&reader, Some(page.next.ok_or("missing cursor")?), MAX_PAGE)?;
    let (sequence, observation) = page.observations.first().ok_or("missing analyzed sample")?;
    assert_eq!(*sequence, 1);
    assert_eq!(observation, &analyzed);
    assert!(observation.rate_sample(Operation::Analyze).is_some());
    assert!(observation.rate_sample(Operation::Convert).is_none());
    assert!(page.next.is_none());

    // Neither unread paths nor damaged operational payloads affect evidence.
    store.database.batch(
        "INSERT INTO observation_paths(owner,source) VALUES(X'0000000000000004',X'00');
         INSERT INTO operational_log(seq,record) VALUES(X'0000000000000001',X'00');",
    )?;
    drop(store);
    assert_eq!(
        read_estimation_snapshot(directory.path(), &BTreeSet::from([1, 2, 3, 4]))?,
        [(4, converted), (3, translated), (2, stopped), (1, analyzed)]
    );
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
            select_sql(&columns, RECENT_SELECTION),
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

#[test]
fn snapshot_pages_ignore_unrequested_facts_and_children() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let stopped: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/stopped.json"
    ))?;
    let converted: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json"
    ))?;
    let end = u64::try_from(MAX_PAGE)? + 3;
    let excluded = [2, 4];
    let sequences: BTreeSet<_> = (1..=end)
        .filter(|sequence| !excluded.contains(sequence))
        .collect();
    for sequence in 1..=end {
        let mut observation = if excluded.contains(&sequence) {
            converted.clone()
        } else {
            stopped.clone()
        };
        observation.run_id = RunId(sequence);
        store.record(Observation::Native(Box::new(observation)), None, false)?;
    }
    store.database.batch(
        "UPDATE observations SET identity='invalid' WHERE seq=X'0000000000000002';
         UPDATE history_children SET ordinal=ordinal+100 WHERE owner=X'0000000000000004';",
    )?;
    drop(store);

    let observations = read_estimation_snapshot(directory.path(), &sequences)?;
    assert!(
        observations
            .iter()
            .map(|(sequence, _)| *sequence)
            .eq(sequences.into_iter().rev())
    );
    for sequence in excluded {
        assert!(read_estimation_snapshot(directory.path(), &BTreeSet::from([sequence])).is_err());
    }
    Ok(())
}

#[test]
fn snapshot_rejects_missing_and_out_of_horizon_sequences() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let mut stopped: NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/stopped.json"
    ))?;
    store.record(Observation::Native(Box::new(stopped.clone())), None, false)?;
    stopped.run_id = RunId(2);
    let newest = Observation::Native(Box::new(stopped));
    store.record(newest.clone(), None, false)?;
    store.database.execute(
        "UPDATE history_meta SET recording_high_water=?",
        &[Value::Blob(number::unsigned(HORIZON + 1))],
    )?;
    drop(store);

    assert_eq!(
        read_estimation_snapshot(directory.path(), &BTreeSet::from([2]))?,
        [(2, newest)]
    );
    for (sequence, expected) in [
        (1, "outside the newest"),
        (3, "is missing"),
        (HORIZON + 2, "outside the newest"),
    ] {
        assert!(
            matches!(read_estimation_snapshot(directory.path(), &BTreeSet::from([sequence])), Err(error) if error.0.contains(expected))
        );
    }
    Ok(())
}

#[test]
fn snapshot_requires_an_existing_current_schema() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let sequences = BTreeSet::new();
    assert!(read_estimation_snapshot(directory.path(), &sequences).is_err());
    assert_eq!(directory.path().read_dir()?.count(), 0);

    let path = directory.path().join(DATABASE_FILE);
    let database = Database::open(&path)?;
    database.batch("CREATE TABLE evidence(payload TEXT)")?;
    drop(database);
    let before = std::fs::read(&path)?;
    assert!(
        matches!(read_estimation_snapshot(directory.path(), &sequences), Err(error) if error.0 == "unsupported History schema")
    );
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(directory.path().read_dir()?.count(), 1);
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
    let mut store = HistoryStore::open(directory.path())?;
    let reader = directory.path().join(DATABASE_FILE);
    report_durability_settings(&store)?;
    let corpus = Corpus::load()?;
    let total = NATIVE + TRANSLATED;
    let expected: Vec<_> = (total - HORIZON + 1..=total).rev().collect();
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
            Ok((observation, paths))
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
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

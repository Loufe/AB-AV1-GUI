#![cfg(feature = "contract-test-fixture")]

use std::{
    error::Error,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use crfty_core::{ExecutionSettings, ImportCandidate, ObservationId, RunId, UnixMillis};
use crfty_engine::history_store::workload::{
    BROWSE_MATCHES, Corpus, NATIVE, READ_TRIALS, TRANSLATED, report,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    history_store::{Direction, HistoryStore, Order, PageRequest},
    tools::discovery::DiscoveryEnvironment,
};
use tempfile::TempDir;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const WRITE_TRIALS: usize = 3;

fn page_request() -> PageRequest<'static> {
    PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: None,
        search: None,
        after: None,
        limit: 100,
    }
}

fn measure<T>(samples: &mut Vec<Duration>, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let result = operation()?;
    samples.push(start.elapsed());
    Ok(result)
}

fn repeated(label: &str, count: usize, mut operation: impl FnMut() -> Result<()>) -> Result<()> {
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        measure(&mut samples, &mut operation)?;
    }
    report(label, samples);
    Ok(())
}

// Copy a closed fixture together with any remaining journal sidecars.
fn copy_corpus(directory: &Path) -> Result<TempDir> {
    let copy = tempfile::tempdir()?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        fs::copy(entry.path(), copy.path().join(entry.file_name()))?;
    }
    Ok(copy)
}

fn import(
    store: &mut HistoryStore,
    batch: Vec<ImportCandidate>,
) -> Result<crfty_core::ImportReport> {
    store
        .import(batch, true)
        .map_err(|error| format!("{error:?}").into())
}

fn workload() -> Result<()> {
    println!(
        "
at {NATIVE} native + {TRANSLATED} translated"
    );
    let corpus = Corpus::load()?;
    let native = tempfile::tempdir()?;
    let mut store = HistoryStore::open(native.path())?;
    let mut expected_pairs = 0;
    store.seed_workload((0..NATIVE).map(|index| {
        let (observation, paths) = corpus.native(index);
        expected_pairs += usize::from(observation.prediction_pair().is_some());
        (observation, paths)
    }))?;
    assert_eq!(expected_pairs, 11_550);
    drop(store);

    let batch: Vec<_> = (0..TRANSLATED)
        .map(|index| corpus.translated(index))
        .collect::<Result<_>>()?;
    let mut conflicting = batch.clone();
    for incoming in conflicting.iter_mut().step_by(100) {
        incoming.observation.updated_at = Some(UnixMillis(1));
    }
    let mut insert = Vec::new();
    let mut reimport = Vec::new();
    let mut conflicts = Vec::new();
    let mut populated = Vec::new();
    for _ in 0..WRITE_TRIALS {
        let directory = copy_corpus(native.path())?;
        let mut store = HistoryStore::open(directory.path())?;
        let entries = batch.clone();
        let result = measure(&mut insert, || import(&mut store, entries))?;
        assert_eq!(result.inserted as u64, TRANSLATED);
        let entries = batch.clone();
        let result = measure(&mut reimport, || import(&mut store, entries))?;
        assert_eq!((result.inserted, result.duplicates as u64), (0, TRANSLATED));
        let entries = conflicting.clone();
        let result = measure(&mut conflicts, || import(&mut store, entries))?;
        assert_eq!(
            (result.inserted, result.duplicates, result.conflicts.len()),
            (0, 14_850, 150)
        );
        drop(store);
        populated.push(directory);
    }
    report("Import", insert);
    report("Re-import", reimport);
    report("Import with 150 conflicts", conflicts);

    let directory = populated.first().ok_or("missing populated store")?;
    repeated("Reopen and first page", READ_TRIALS, || {
        let mut store = HistoryStore::open(directory.path())?;
        let page = store.page(page_request())?;
        assert_eq!(page.matched, BROWSE_MATCHES);
        assert_eq!(page.ids.len(), 100);
        Ok(())
    })?;
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: ExecutionSettings::default(),
    })?;
    let reader = engine.history_reader();
    repeated("Desktop first page with details", READ_TRIALS, || {
        let page = reader.browse(PageRequest {
            limit: 50,
            ..page_request()
        })?;
        assert_eq!(page.matched, BROWSE_MATCHES);
        assert_eq!(page.entries.len(), 50);
        Ok(())
    })?;
    drop((reader, engine));
    let size = fs::metadata(directory.path().join("history.db"))?.len();
    let wal_size = match fs::metadata(directory.path().join("history.db-wal")) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    println!("Closed store has {size} database bytes and {wal_size} WAL bytes");
    let mut store = HistoryStore::open(directory.path())?;
    for order in [
        Order::Date,
        Order::File,
        Order::Before,
        Order::After,
        Order::Change,
        Order::Quality,
        Order::Took,
        Order::Recorded,
    ] {
        for direction in [Direction::Ascending, Direction::Descending] {
            repeated(&format!("{order:?} {direction:?}"), READ_TRIALS, || {
                let page = store.page(PageRequest {
                    order,
                    direction,
                    ..page_request()
                })?;
                assert_eq!(page.ids.len(), 100);
                Ok(())
            })?;
        }
    }
    let mut cursor = None;
    for _ in 0..399 {
        let page = store.page(PageRequest {
            after: cursor.as_ref(),
            ..page_request()
        })?;
        assert_eq!(page.ids.len(), 100);
        cursor = Some(
            page.next
                .ok_or("expected continuation before the 400th page")?,
        );
    }
    repeated("400th page via cursors", READ_TRIALS, || {
        let page = store.page(PageRequest {
            after: cursor.as_ref(),
            ..page_request()
        })?;
        assert_eq!(page.ids.len(), 100);
        Ok(())
    })?;
    repeated("Search about 1% of rows", READ_TRIALS, || {
        let page = store.page(PageRequest {
            search: Some("batch-01".to_owned()),
            ..page_request()
        })?;
        assert!((350..=500).contains(&page.matched), "{}", page.matched);
        Ok(())
    })?;
    for (label, id) in [
        ("Native detail", ObservationId::Native(RunId(12_345))),
        (
            "Translated detail",
            ObservationId::Translated(corpus.translated(12_345)?.observation.id()),
        ),
    ] {
        repeated(label, READ_TRIALS, || {
            assert!(store.detail(&id)?.is_some());
            Ok(())
        })?;
    }
    repeated("Read all prediction pairs", READ_TRIALS, || {
        let mut after = None;
        let mut count = 0;
        loop {
            let page = store.pairs(after, 500)?;
            count += page.ids.len();
            let Some(next) = page.next else {
                break;
            };
            after = Some(next);
        }
        assert_eq!(count, expected_pairs);
        Ok(())
    })?;
    drop(store);

    let translated_id = ObservationId::Translated(corpus.translated(1)?.observation.id());
    let mut record = Vec::new();
    let mut scrub = Vec::new();
    for directory in populated {
        let mut store = HistoryStore::open(directory.path())?;
        let (observation, paths) = corpus.native(NATIVE);
        let id = observation.id();
        measure(&mut record, || {
            Ok(store.record(observation, paths, false)?)
        })?;
        assert!(store.detail(&id)?.is_some());
        assert!(
            store
                .detail(&translated_id)?
                .is_some_and(|entry| entry.paths.is_some())
        );
        measure(&mut scrub, || Ok(store.scrub()?))?;
        assert!(
            store
                .detail(&translated_id)?
                .is_some_and(|entry| entry.paths.is_none())
        );
    }
    report("Durable terminal record", record);
    report("Scrub all paths", scrub);
    Ok(())
}

#[test]
#[ignore = "representative History storage workload"]
fn rusqlite_workload() -> Result<()> {
    workload()
}

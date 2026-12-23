#![cfg(feature = "contract-test-fixture")]

use std::{
    error::Error,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisIntent, DurableDelta, ExecutionSettings, ImportCandidate, ObservationId, Operation,
    OutputTarget, OverwriteDecision, QueueItem, QueueItemId, QueueItemState, RunId, SessionState,
    UnixMillis,
};
use crfty_engine::history_store::workload::{
    BROWSE_MATCHES, Corpus, NATIVE, READ_TRIALS, TRANSLATED, report, report_durability_settings,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    history_store::{Direction, HistoryStore, OperationalState, Order, PageRequest},
    tools::discovery::DiscoveryEnvironment,
};
use tempfile::TempDir;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const WRITE_TRIALS: usize = 3;
const QUEUE_BATCHES: u64 = 100;
const QUEUE_BATCH_SIZE: u64 = 500;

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

fn report_sizes(directory: &Path, label: &str) -> Result<()> {
    print!("{label}");
    for name in ["history.db", "history.db-wal", "history.db-shm"] {
        let size = match fs::metadata(directory.join(name)) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && name != "history.db" => 0,
            Err(error) => return Err(error.into()),
        };
        print!("  {name}={size} bytes");
    }
    println!();
    Ok(())
}

fn replay_workload(directory: &Path) -> Result<()> {
    let copy = copy_corpus(directory)?;
    let directory = copy.path();
    let mut store = HistoryStore::open(directory)?;
    for batch in 0..QUEUE_BATCHES {
        let start = batch * QUEUE_BATCH_SIZE + 1;
        let items: Vec<_> = (start..start + QUEUE_BATCH_SIZE)
            .map(|id| QueueItem {
                id: QueueItemId(id),
                last_run: None,
                input: format!("synthetic/batch-{batch:03}/clip-{id:06}.mkv").into(),
                parameters: crfty_core::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
                state: QueueItemState::Queued,
            })
            .collect();
        let item_ids = items.iter().map(|item| item.id).collect();
        store.append_operations(&[DurableDelta::QueueAdded { items }], true)?;
        if batch + 1 != QUEUE_BATCHES {
            store.append_operations(&[DurableDelta::QueueItemsRemoved { item_ids }], true)?;
        }
    }
    let OperationalState::Ready(before) = store.operations()? else {
        return Err("operational fixture could not replay".into());
    };
    assert_eq!(before.state.queue.len() as u64, QUEUE_BATCH_SIZE);
    assert_eq!(
        before.state.queue_item_id_high_water,
        QUEUE_BATCHES * QUEUE_BATCH_SIZE
    );
    assert_eq!(before.next_sequence.0, QUEUE_BATCHES * 2 - 1);
    println!(
        "Operational log: {} records, {} payload bytes",
        before.next_sequence.0, before.delta_bytes
    );
    report_sizes(directory, "Open store before compaction")?;
    drop(store);
    report_sizes(directory, "Closed store before compaction")?;

    let replay = |compacted: bool| -> Result<()> {
        let mut store = HistoryStore::open(directory)?;
        let OperationalState::Ready(replay) = store.operations()? else {
            return Err("operational fixture could not replay".into());
        };
        assert_eq!(replay.state, before.state);
        assert_eq!(replay.next_sequence, before.next_sequence);
        assert_eq!(
            replay.delta_bytes,
            if compacted { 0 } else { before.delta_bytes }
        );
        Ok(())
    };
    repeated("Reopen and replay log", READ_TRIALS, || replay(false))?;
    let mut store = HistoryStore::open(directory)?;
    store.operations()?;
    let mut compaction = Vec::new();
    measure(&mut compaction, || {
        Ok(store.compact_operations(SessionState::Idle, UnixMillis(200))?)
    })?;
    report("Compact loaded log", compaction);
    let OperationalState::Ready(after) = store.operations()? else {
        return Err("operational snapshot could not replay".into());
    };
    println!(
        "Operational snapshot: {} payload bytes",
        after.valid_prefix_len
    );
    report_sizes(directory, "Open store after compaction")?;
    drop(store);
    report_sizes(directory, "Closed store after compaction")?;
    repeated("Reopen and replay snapshot", READ_TRIALS, || replay(true))
}

fn workload() -> Result<()> {
    println!(
        "
{} {} at {NATIVE} native + {TRANSLATED} translated",
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    let corpus = Corpus::load()?;
    let native = tempfile::tempdir()?;
    let mut store = HistoryStore::open(native.path())?;
    report_durability_settings(&store)?;
    let mut expected_pairs = 0;
    store.seed_workload((0..NATIVE).map(|index| {
        let recorded = corpus.native(index);
        expected_pairs += usize::from(recorded.0.prediction_pair().is_some());
        recorded
    }))?;
    assert_eq!(expected_pairs, 19_250);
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
    for limit in [1, 50, 200] {
        repeated(
            &format!("Desktop first page with details ({limit})"),
            READ_TRIALS,
            || {
                let page = reader.browse(PageRequest {
                    limit,
                    ..page_request()
                })?;
                assert_eq!(page.matched, BROWSE_MATCHES);
                assert_eq!(page.entries.len(), limit);
                Ok(())
            },
        )?;
    }
    drop((reader, engine));
    report_sizes(directory.path(), "Closed History store")?;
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
    replay_workload(directory.path())?;

    let translated_id = ObservationId::Translated(corpus.translated(1)?.observation.id());
    let mut record = Vec::new();
    let mut scrub = Vec::new();
    for directory in populated {
        let mut store = HistoryStore::open(directory.path())?;
        let (observation, paths, trials) = corpus.native(NATIVE);
        let id = observation.id();
        measure(&mut record, || {
            Ok(store.record_searched(observation, paths, trials, false)?)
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
    report("Durable History-only insert", record);
    report("Scrub all paths", scrub);
    Ok(())
}

#[test]
#[ignore = "representative History storage workload"]
fn rusqlite_workload() -> Result<()> {
    workload()
}

/// Two stores hold the same observations. Only one holds their trials, so the
/// difference in size and read time is what recording trials costs.
#[test]
#[ignore = "compares two populated 50,000-observation stores"]
fn search_trials_cost() -> Result<()> {
    let corpus = Corpus::load()?;
    let mut searches = 0_u64;
    let mut trials = 0_u64;
    let mut stores = Vec::new();
    for recorded in [false, true] {
        let directory = tempfile::tempdir()?;
        let mut store = HistoryStore::open(directory.path())?;
        store.seed_workload((0..NATIVE).map(|index| {
            let (observation, paths, searched) = corpus.native(index);
            let searched = searched.filter(|_| recorded);
            for attempt in searched.iter().flat_map(|searched| &searched.attempts) {
                searches += 1;
                trials += attempt.trials.len() as u64;
            }
            (observation, paths, searched)
        }))?;
        let batch = (0..TRANSLATED)
            .map(|index| corpus.translated(index))
            .collect::<Result<_>>()?;
        assert_eq!(import(&mut store, batch)?.inserted as u64, TRANSLATED);
        drop(store);
        report_sizes(
            directory.path(),
            if recorded {
                "With trials"
            } else {
                "Without trials"
            },
        )?;
        let engine = EngineRuntime::start(EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::default(),
        })?;
        stores.push((directory, engine));
    }
    let [(without, _), (with, _)] = stores.as_slice() else {
        return Err("expected both stores".into());
    };
    let size = |directory: &TempDir| fs::metadata(directory.path().join("history.db"));
    let added = size(with)?.len() - size(without)?.len();
    println!(
        "{trials} trials in {searches} searches add {added} bytes: {} per search, {} per trial",
        added / searches,
        added / trials
    );

    // Alternate the stores so that drift in the host affects both alike.
    for limit in [1, 50, 200] {
        let mut samples = [Vec::new(), Vec::new()];
        for _ in 0..READ_TRIALS {
            for ((_, engine), samples) in stores.iter().zip(&mut samples) {
                let page = measure(samples, || {
                    Ok(engine.history_reader().browse(PageRequest {
                        limit,
                        ..page_request()
                    })?)
                })?;
                assert_eq!(page.entries.len(), limit);
            }
        }
        for (label, samples) in ["without", "with"].into_iter().zip(samples) {
            report(&format!("Page of {limit} {label} trials"), samples);
        }
    }
    let mut samples = [Vec::new(), Vec::new()];
    for _ in 0..READ_TRIALS {
        for ((_, engine), samples) in stores.iter().zip(&mut samples) {
            measure(samples, || Ok(engine.commands.read_statistics(0)?))?;
        }
    }
    for (label, samples) in ["without", "with"].into_iter().zip(samples) {
        report(&format!("Statistics {label} trials"), samples);
    }
    let directories: Vec<_> = stores.into_iter().map(|(directory, _)| directory).collect();
    let mut store = HistoryStore::open(directories.last().ok_or("missing store")?.path())?;
    let (searched, expected) = (12_345..NATIVE)
        .map(|index| corpus.native(index))
        .find_map(|(observation, _, trials)| Some((observation.id(), trials?)))
        .ok_or("no run holds trials")?;
    repeated("One run's trials", READ_TRIALS, || {
        assert_eq!(store.trials(&searched)?.as_ref(), Some(&expected));
        Ok(())
    })
}

#[test]
#[ignore = "builds and compares two populated 50,000-observation stores"]
fn populated_upgrade_workload() -> Result<()> {
    use crfty_engine::history_store::workload::upgrade::{self, Change};

    let corpus = Corpus::load()?;
    let original = tempfile::tempdir()?;
    let mut store = HistoryStore::open(original.path())?;
    store.seed_workload((0..NATIVE).map(|index| corpus.native(index)))?;
    let batch = (0..TRANSLATED)
        .map(|index| corpus.translated(index))
        .collect::<Result<_>>()?;
    assert_eq!(import(&mut store, batch)?.inserted as u64, TRANSLATED);
    let first = store.page(page_request())?;
    let cursor = first.next.as_ref().ok_or("missing continuation")?;
    let continued = || PageRequest {
        after: Some(cursor),
        ..page_request()
    };
    let expected = store.page(continued())?;
    drop(store);

    for change in [Change::Throttling, Change::Metric] {
        let copy = copy_corpus(original.path())?;
        change.stage(HistoryStore::open(copy.path())?)?;
        upgrade::migrate(copy.path(), |_| {})?;
        let mut store = HistoryStore::open(copy.path())?;
        let page = store.page(continued())?;
        assert_eq!(page.ids, expected.ids);
        assert_eq!(page.revision, expected.revision);
        assert_eq!(page.matched, BROWSE_MATCHES);
        drop(store);

        let db = rusqlite::Connection::open(copy.path().join("history.db"))?;
        db.execute(
            "ATTACH DATABASE ? AS original",
            [original
                .path()
                .join("history.db")
                .to_str()
                .ok_or("fixture path must be UTF-8")?],
        )?;
        for table in [
            "observations",
            "history_children",
            "search_attempts",
            "search_trials",
            "observation_paths",
            "history_meta",
        ] {
            for (left, right) in [("main", "original"), ("original", "main")] {
                let equal: bool = db.query_row(
                    &format!("SELECT NOT EXISTS (SELECT * FROM {left}.{table} EXCEPT SELECT * FROM {right}.{table})"),
                    [], |row| row.get(0),
                )?;
                assert!(equal, "{change:?} changed {table} rows");
            }
        }
    }
    Ok(())
}

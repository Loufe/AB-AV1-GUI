#![cfg(feature = "contract-test-fixture")]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::Path,
};

use crfty_core::{
    ImportCandidate, ImportReport, NativeObservation, Observation, ObservationId, ObservationPaths,
};
use crfty_engine::history_store::{
    Cursor, Direction, HistoryStore, ImportError, Order, OutcomeClass, PageRequest,
    workload::upgrade::{self, Change},
};
use serde::Deserialize;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scenario {
    description: String,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Step {
    Record {
        observation: NativeObservation,
        paths: Option<ObservationPaths>,
    },
    AbortedRecord {
        observation: NativeObservation,
        paths: Option<ObservationPaths>,
    },
    Import {
        batch: Vec<ImportCandidate>,
        expect: ImportExpectation,
    },
    Scrub,
    Restart,
    SetPathRecording {
        enabled: bool,
    },
    Page {
        order: Order,
        direction: Direction,
        outcomes: Option<BTreeSet<OutcomeClass>>,
        search: Option<String>,
        #[serde(default)]
        continues: bool,
        limit: usize,
        expect: PageExpectation,
    },
    Pairs {
        after: Option<u64>,
        limit: usize,
        expect: PairsExpectation,
    },
    Detail {
        id: ObservationId,
        expect: DetailExpectation,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum ImportExpectation {
    Report(ImportReport),
    Rejection { index: usize, reason: String },
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct PageExpectation {
    ids: Vec<ObservationId>,
    matched: u64,
    more: bool,
    revision: u64,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct PairsExpectation {
    ids: Vec<ObservationId>,
    next: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
enum DetailExpectation {
    Found {
        seq: u64,
        paths: Option<ObservationPaths>,
    },
    NotFound,
}

fn run(path: &Path, change: Option<Change>) -> Result<()> {
    let scenario: Scenario = serde_json::from_slice(&fs::read(path)?)?;
    assert!(!scenario.description.trim().is_empty());
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let mut committed = BTreeMap::new();
    let mut record_paths = true;
    let mut cursor: Option<Cursor> = None;
    for (index, step) in scenario.steps.into_iter().enumerate() {
        let at = format!("{} {change:?} step {index}", path.display());
        let checkpoint = matches!(
            step,
            Step::Record { .. } | Step::Import { .. } | Step::Scrub | Step::Page { .. }
        );
        match step {
            Step::Record { observation, paths } => {
                let observation = Observation::Native(Box::new(observation));
                committed.insert(observation.id(), observation.clone());
                store.record(observation, paths.filter(|_| record_paths), false)?;
            }
            Step::AbortedRecord { observation, paths } => {
                store.record(
                    Observation::Native(Box::new(observation)),
                    paths.filter(|_| record_paths),
                    true,
                )?;
            }
            Step::Import { batch, expect } => {
                let planned = crfty_core::plan_import(batch.clone(), |id| {
                    match committed.get(&ObservationId::Translated(id.clone())) {
                        Some(Observation::Translated(observation)) => Some(observation.as_ref()),
                        _ => None,
                    }
                });
                match (store.import(batch, record_paths), expect) {
                    (Ok(report), ImportExpectation::Report(expected)) => {
                        assert_eq!(report, expected, "{at}");
                        let plan = planned.map_err(|_| "expected valid import plan")?;
                        for candidate in plan.inserts {
                            let observation =
                                Observation::Translated(Box::new(candidate.observation));
                            committed.insert(observation.id(), observation);
                        }
                    }
                    (
                        Err(ImportError::Rejected(rejection)),
                        ImportExpectation::Rejection { index, reason },
                    ) => {
                        assert_eq!(
                            (rejection.index, rejection.reason),
                            (index, reason.as_str()),
                            "{at}"
                        );
                    }
                    (Err(ImportError::Storage(error)), _) => return Err(Box::new(error)),
                    (actual, _) => panic!("{at}: unexpected import result {actual:?}"),
                }
            }
            Step::Scrub => {
                store.scrub()?;
            }
            Step::Restart => {
                drop(store);
                store = HistoryStore::open(directory.path())?;
            }
            Step::SetPathRecording { enabled } => record_paths = enabled,
            Step::Page {
                order,
                direction,
                outcomes,
                search,
                continues,
                limit,
                expect,
            } => {
                assert!(!continues || cursor.is_some(), "{at}: missing cursor");
                let page = store.page(PageRequest {
                    order,
                    direction,
                    outcomes,
                    search,
                    after: if continues { cursor.as_ref() } else { None },
                    limit,
                })?;
                assert_eq!(
                    PageExpectation {
                        ids: page.ids,
                        matched: page.matched,
                        more: page.more,
                        revision: page.revision
                    },
                    expect,
                    "{at}"
                );
                cursor = page.next;
            }
            Step::Pairs {
                after,
                limit,
                expect,
            } => {
                let page = store.pairs(after, limit)?;
                assert_eq!(
                    PairsExpectation {
                        ids: page.ids,
                        next: page.next
                    },
                    expect,
                    "{at}"
                );
            }
            Step::Detail { id, expect } => {
                let actual = match store.detail(&id)? {
                    None => DetailExpectation::NotFound,
                    Some(entry) => {
                        assert_eq!(
                            Some(&entry.observation),
                            committed.get(&id),
                            "{at}: facts changed"
                        );
                        DetailExpectation::Found {
                            seq: entry.seq,
                            paths: entry.paths,
                        }
                    }
                };
                assert_eq!(actual, expect, "{at}");
            }
        }
        if let Some(change) = change
            && checkpoint
        {
            change.stage(store)?;
            upgrade::migrate(directory.path(), |_| {})?;
            store = HistoryStore::open(directory.path())?;
        }
    }
    for (id, observation) in committed {
        let entry = store
            .detail(&id)?
            .ok_or("committed observation disappeared")?;
        assert_eq!(
            entry.observation,
            observation,
            "{} final detail",
            path.display()
        );
    }
    Ok(())
}

fn scenarios(change: Option<Change>) -> Result<()> {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../crfty-core/tests/fixtures/history/scenarios");
    let mut files = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    files.retain(|path| {
        path.extension()
            .is_some_and(|extension| extension == "json")
    });
    files.sort();
    assert!(!files.is_empty());
    for path in files {
        run(&path, change)?;
    }
    Ok(())
}

#[test]
fn rusqlite_reproduces_all_history_scenarios() -> Result<()> {
    scenarios(None)
}

#[test]
fn populated_upgrades_preserve_history_scenarios_and_live_cursors() -> Result<()> {
    scenarios(Some(Change::Throttling))?;
    scenarios(Some(Change::Metric))
}

#[test]
fn data_lock_precedes_database_access() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let held = HistoryStore::open(directory.path())?;
    assert!(HistoryStore::open(directory.path()).is_err());
    drop(held);
    HistoryStore::open(directory.path())?;

    Ok(())
}

#[test]
fn metric_upgrade_preserves_throttled_unqualified_search_attempts() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let mut failed: NativeObservation = serde_json::from_str(include_str!(
        "../../crfty-core/tests/fixtures/observations/native/valid/failed_source_changed_during_search.json"
    ))?;
    failed.throttled = true;
    let observation = Observation::Native(Box::new(failed));
    store.record(observation.clone(), None, false)?;
    Change::Metric.stage(store)?;
    upgrade::migrate(directory.path(), |_| {})?;
    let mut store = HistoryStore::open(directory.path())?;
    let entry = store
        .detail(&observation.id())?
        .ok_or("lost failed search")?;
    assert_eq!(entry.observation, observation);
    assert!(store.pairs(None, 1)?.ids.is_empty());
    Ok(())
}

#[test]
fn invalid_predecessor_rolls_back_before_publishing_a_new_version() -> Result<()> {
    use crfty_engine::history_store::workload::Corpus;
    use rusqlite::Connection;

    let corpus = Corpus::load()?;
    for damage in [
        "DELETE FROM observations WHERE fact_tag='Translated'",
        "UPDATE observations SET fact_native_run_id=X'0000000000000003' WHERE fact_tag='Native'",
        "UPDATE history_children SET ordinal=1 WHERE list='fact_native_source_audio'",
        "UPDATE history_meta SET recording_high_water=X'0000000000000000'",
    ] {
        let directory = tempfile::tempdir()?;
        let mut store = HistoryStore::open(directory.path())?;
        // A pathless import with no child rows can disappear without breaking
        // a foreign key. Its missing sequence must still prevent the upgrade.
        let first = corpus.translated(5)?;
        store.record(
            Observation::Translated(Box::new(first.observation)),
            None,
            false,
        )?;
        let (observation, paths) = corpus.native(1);
        store.record(observation, paths, false)?;
        Change::Metric.stage(store)?;

        let path = directory.path().join("history.db");
        let version =
            |db: &Connection| db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0));
        let db = Connection::open(&path)?;
        let predecessor = version(&db)?;
        assert_eq!(db.execute(damage, [])?, 1);
        drop(db);

        assert!(
            upgrade::migrate(directory.path(), |_| {}).is_err(),
            "{damage}"
        );
        let db = Connection::open(path)?;
        assert_eq!(version(&db)?, predecessor);
        let retained: i64 = db.query_row(
            "SELECT COUNT(*) FROM observations INDEXED BY predecessor_key JOIN observation_paths ON owner=seq",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(retained, 1);
    }
    Ok(())
}

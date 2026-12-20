#![cfg(feature = "contract-test-fixture")]

use std::{
    error::Error,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

use crfty_core::{ImportCandidate, ItemOutcome, ObservationId, RunId};
use crfty_engine::history_store::{Direction, HistoryStore, OperationalState, Order, PageRequest};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn crash(action: &str, cut: &str) -> Result<(tempfile::TempDir, HistoryStore)> {
    let directory = tempfile::tempdir()?;
    abort_fixture(directory.path(), action, cut)?;
    let store = HistoryStore::open(directory.path())?;
    Ok((directory, store))
}

fn abort_fixture(directory: &Path, action: &str, cut: &str) -> Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_crfty-history-fixture"))
        .arg(directory)
        .args([action, cut])
        .stderr(Stdio::piped())
        .output()?;
    assert!(
        !output.status.success(),
        "crash fixture unexpectedly returned success"
    );
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        cut,
        "{action} {cut}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn page_request() -> PageRequest<'static> {
    PageRequest {
        order: Order::Recorded,
        direction: Direction::Ascending,
        outcomes: Some(
            [
                crfty_engine::history_store::OutcomeClass::Stopped,
                crfty_engine::history_store::OutcomeClass::Converted,
            ]
            .into_iter()
            .collect(),
        ),
        search: None,
        after: None,
        limit: 100,
    }
}

fn page(store: &mut HistoryStore) -> Result<crfty_engine::history_store::Page> {
    Ok(store.page(page_request())?)
}

fn read_database(directory: &Path) -> rusqlite::Result<rusqlite::Connection> {
    rusqlite::Connection::open_with_flags(
        directory.join("history.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
}

fn skipped_runs(directory: &Path) -> Result<u64> {
    let db = read_database(directory)?;
    Ok(u64::from_be_bytes(db.query_row(
        "SELECT skipped_runs FROM history_meta WHERE singleton=1",
        [],
        |row| row.get(0),
    )?))
}

#[test]
fn process_abort_keeps_terminals_history_and_skip_count_all_or_none() -> Result<()> {
    for cut in ["before", "after"] {
        let (directory, mut store) = crash("terminal", cut)?;
        let OperationalState::Ready(replay) = store.operations()? else {
            return Err("operations unavailable after abort".into());
        };
        let terminal = replay
            .state
            .conversion_runs
            .get(&RunId(2))
            .and_then(crfty_core::ConversionRun::outcome);
        let observation = store.detail(&ObservationId::Native(RunId(2)))?;
        assert_eq!(
            terminal,
            if cut == "after" {
                Some(&ItemOutcome::Stopped)
            } else {
                None
            }
        );
        assert_eq!(observation.is_some(), cut == "after");
        let skips = replay
            .state
            .conversion_runs
            .values()
            .filter(|run| matches!(run.outcome(), Some(ItemOutcome::Skipped { .. })))
            .count();
        assert_eq!(skips, if cut == "after" { 2 } else { 0 });
        assert_eq!(skipped_runs(directory.path())?, u64::try_from(skips)?);
        assert_eq!(
            replay.state.runtime_id_high_water,
            if cut == "after" { 6 } else { 2 }
        );
        let page = page(&mut store)?;
        assert_eq!(page.revision, u64::from(cut == "after"));
        assert_eq!(page.matched, u64::from(cut == "after"));
        if let Some(entry) = observation {
            assert_eq!(entry.seq, 1);
            assert!(entry.paths.is_some());
        }
    }

    Ok(())
}

#[test]
fn upgrades_preserve_the_skip_count_without_creating_observations() -> Result<()> {
    use crfty_engine::history_store::workload::upgrade::{self, Change};

    for change in [Change::Throttling, Change::Metric] {
        let (directory, store) = crash("terminal", "after")?;
        change.stage(store)?;
        upgrade::migrate(directory.path(), |_| {})?;
        assert_eq!(skipped_runs(directory.path())?, 2);
        let mut store = HistoryStore::open(directory.path())?;
        assert_eq!(page(&mut store)?.ids, [ObservationId::Native(RunId(2))]);
    }
    Ok(())
}

#[test]
fn process_abort_allows_idempotent_retry_of_uncertain_import() -> Result<()> {
    for cut in ["before", "after"] {
        let (_directory, mut store) = crash("import", cut)?;
        assert_eq!(page(&mut store)?.matched, 2 * u64::from(cut == "after"));
        let observation: crfty_core::TranslatedObservation = serde_json::from_str(include_str!(
            "../../crfty-core/tests/fixtures/observations/translated/valid/converted_without_sizes.json"
        ))?;
        let mut second = observation.clone();
        second.record_key = crfty_core::RecordKey::new("000000000000abcd".to_owned())?;
        let report = store
            .import(
                vec![
                    ImportCandidate {
                        observation,
                        path: Some("synthetic-retry.mkv".into()),
                    },
                    ImportCandidate {
                        observation: second,
                        path: Some("synthetic-retry.mkv".into()),
                    },
                ],
                true,
            )
            .map_err(|error| format!("retry: {error:?}"))?;
        assert_eq!(report.inserted, 2 * usize::from(cut == "before"));
        assert_eq!(report.duplicates, 2 * usize::from(cut == "after"));
        let page = page(&mut store)?;
        assert_eq!(page.matched, 2);
        assert_eq!(page.revision, 1);
        for (index, id) in page.ids.iter().enumerate() {
            let entry = store.detail(id)?.ok_or("missing import detail")?;
            assert_eq!(entry.seq, u64::try_from(index)? + 1);
            assert_eq!(
                entry.paths.map(|paths| paths.source),
                Some(if cut == "before" {
                    "synthetic-retry.mkv".into()
                } else {
                    "synthetic-import.mkv".into()
                })
            );
        }
    }

    Ok(())
}

#[test]
fn process_abort_during_compaction_preserves_operations_and_history() -> Result<()> {
    let reopen = |cut| -> Result<_> {
        let (_directory, mut store) = crash("compact", cut)?;
        let OperationalState::Ready(replay) = store.operations()? else {
            return Err("operations unavailable after compaction abort".into());
        };
        assert_eq!(replay.state.runtime_id_high_water, 6);
        assert_eq!(replay.next_sequence.0, 11);
        assert_eq!(replay.delta_bytes == 0, cut == "after");
        assert!(store.detail(&ObservationId::Native(RunId(6)))?.is_none());
        let page = page(&mut store)?;
        assert_eq!((page.matched, page.revision), (2, 2));
        assert_eq!(page.ids, [RunId(2), RunId(4)].map(ObservationId::Native));
        let entries = page
            .ids
            .iter()
            .map(|id| {
                store
                    .detail(id)?
                    .ok_or_else(|| "missing terminal observation".into())
            })
            .collect::<Result<Vec<_>>>()?;
        assert!(entries.iter().map(|entry| entry.seq).eq([1, 2]));
        Ok((replay.state, entries))
    };
    assert_eq!(reopen("before")?, reopen("after")?);
    Ok(())
}

fn rows(
    db: &rusqlite::Connection,
    query: &str,
) -> rusqlite::Result<Vec<Vec<rusqlite::types::Value>>> {
    let mut statement = db.prepare(query)?;
    let columns = statement.column_count();
    statement
        .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())?
        .collect()
}

#[test]
fn process_abort_during_journal_reset_preserves_history_and_id_floors() -> Result<()> {
    use crfty_core::{DurableState, JOURNAL_SCHEMA_VERSION};
    use crfty_engine::history_store::workload::Corpus;

    let corpus = Corpus::load()?;
    for version in [
        JOURNAL_SCHEMA_VERSION - 1,
        JOURNAL_SCHEMA_VERSION,
        JOURNAL_SCHEMA_VERSION + 1,
    ] {
        let (directory, mut store) = crash("terminal", "after")?;
        let OperationalState::Ready(original) = store.operations()? else {
            return Err("missing seed journal".into());
        };
        assert_eq!(store.scrub()?.observations_scrubbed, 1);
        store
            .import(vec![corpus.translated(4)?], true)
            .map_err(|error| format!("seed named import: {error:?}"))?;
        drop(store);

        let path = directory.path();
        let db = rusqlite::Connection::open(path.join("history.db"))?;
        db.execute(
            "UPDATE history_meta SET journal_version=?, journal_settled=0",
            [version],
        )?;
        db.execute(
            "INSERT INTO operational_snapshot(singleton,record) VALUES(1,x'ff')",
            [],
        )?;
        drop(db);

        let inspect = || -> Result<_> {
            let db = read_database(path)?;
            let history = [
                rows(&db, "SELECT * FROM observations ORDER BY seq")?,
                rows(
                    &db,
                    "SELECT * FROM history_children ORDER BY owner,list,ordinal",
                )?,
                rows(&db, "SELECT * FROM observation_paths ORDER BY owner")?,
                rows(
                    &db,
                    "SELECT recording_high_water,revision,skipped_runs,
                            runtime_high_water,operation_next_sequence FROM history_meta",
                )?,
            ];
            let journal = [
                rows(
                    &db,
                    "SELECT journal_version,journal_settled FROM history_meta",
                )?,
                rows(&db, "SELECT * FROM operational_snapshot")?,
                rows(&db, "SELECT * FROM operational_log ORDER BY seq")?,
            ];
            Ok((history, journal))
        };
        let (history, journal) = inspect()?;
        abort_fixture(path, "reset", "before")?;
        assert!(matches!(
            HistoryStore::open(path)?.operations()?,
            OperationalState::Unavailable { .. }
        ));
        let (interrupted_history, interrupted_journal) = inspect()?;
        assert_eq!(interrupted_history, history);
        assert_eq!(interrupted_journal, journal);

        abort_fixture(path, "reset", "after")?;
        let OperationalState::Ready(reset) = HistoryStore::open(path)?.operations()? else {
            return Err("committed reset did not replay".into());
        };
        let (committed_history, _) = inspect()?;
        assert_eq!(committed_history, history);
        assert_eq!(reset.next_sequence, original.next_sequence);
        assert_eq!(reset.delta_bytes, 0);
        // The two skips consumed IDs through 6 but left no observations.
        assert_eq!(
            reset.state,
            DurableState {
                runtime_id_high_water: 6,
                ..Default::default()
            }
        );
    }
    Ok(())
}

#[test]
fn another_process_cannot_open_the_store_and_a_crash_releases_the_lock() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_crfty-history-fixture"))
        .arg(directory.path())
        .args(["lock", "held"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("missing lock fixture output")?;
    let mut output = BufReader::new(stdout);
    let mut marker = String::new();
    output.read_line(&mut marker)?;
    assert_eq!(marker.trim(), "locked");
    let refused = HistoryStore::open(directory.path()).is_err();
    child
        .stdin
        .take()
        .ok_or("missing lock fixture input")?
        .write_all(b"abort\n")?;
    assert!(!child.wait()?.success());
    assert!(refused, "second process acquired the data lock");
    HistoryStore::open(directory.path())?;

    Ok(())
}

#[test]
fn interrupted_upgrades_preserve_scrubbed_facts_import_keys_and_reservations() -> Result<()> {
    use crfty_engine::history_store::workload::{
        Corpus,
        upgrade::{self, Change},
    };

    let corpus = Corpus::load()?;
    for change in [Change::Throttling, Change::Metric] {
        for cut in ["before", "during", "prepared", "after"] {
            let (directory, mut store) = crash("compact", "after")?;
            let imported = corpus.translated(4)?;
            let id = ObservationId::Translated(imported.observation.id());
            store
                .import(vec![imported.clone()], true)
                .map_err(|error| format!("seed import: {error:?}"))?;
            assert_eq!(store.scrub()?.observations_scrubbed, 3);
            // The filename cursor must cross from a later named import into
            // the scrubbed group, including its descending sequence ties.
            let named = corpus.translated(6)?;
            let named_id = ObservationId::Translated(named.observation.id());
            store
                .import(vec![named.clone()], true)
                .map_err(|error| format!("named import: {error:?}"))?;
            let first = store.page(PageRequest {
                order: Order::File,
                limit: 1,
                ..page_request()
            })?;
            assert_eq!(first.ids, [named_id]);
            let cursor = first.next.ok_or("missing filename cursor")?;
            let expected = page(&mut store)?;
            assert_eq!(expected.ids.len(), 4);
            let details = expected
                .ids
                .iter()
                .map(|id| store.detail(id))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            assert!(
                details
                    .iter()
                    .flatten()
                    .map(|entry| entry.paths.is_some())
                    .eq([false, false, false, true])
            );
            change.stage(store)?;
            abort_fixture(directory.path(), "upgrade", cut)?;
            if cut != "after" {
                assert!(HistoryStore::open(directory.path()).is_err());
                upgrade::migrate(directory.path(), |_| {})?;
            }
            let mut store = HistoryStore::open(directory.path())?;
            let OperationalState::Ready(replay) = store.operations()? else {
                return Err("upgraded operations unavailable".into());
            };
            assert_eq!(replay.state.runtime_id_high_water, 6);
            assert_eq!(replay.next_sequence.0, 11);
            assert!(store.detail(&ObservationId::Native(RunId(6)))?.is_none());
            let report = store
                .import(vec![imported, named], true)
                .map_err(|error| format!("retry import: {error:?}"))?;
            assert_eq!((report.inserted, report.duplicates), (0, 2));
            let continued = store.page(PageRequest {
                order: Order::File,
                after: Some(&cursor),
                ..page_request()
            })?;
            assert_eq!(continued.revision, first.revision);
            assert_eq!(continued.matched, 4);
            assert!(!continued.more);
            assert_eq!(
                continued.ids,
                [
                    id.clone(),
                    ObservationId::Native(RunId(4)),
                    ObservationId::Native(RunId(2))
                ]
            );
            let actual = page(&mut store)?;
            assert_eq!(actual.ids, expected.ids);
            assert_eq!(actual.revision, expected.revision);
            for (key, entry) in actual.ids.iter().zip(details) {
                assert_eq!(store.detail(key)?, entry);
            }
            assert_eq!(store.detail(&id)?.ok_or("missing import")?.seq, 3);
            let next = corpus.translated(7)?;
            let next_id = ObservationId::Translated(next.observation.id());
            store
                .import(vec![next], false)
                .map_err(|error| format!("next import: {error:?}"))?;
            assert_eq!(store.detail(&next_id)?.ok_or("missing new import")?.seq, 5);
            verify_next_reservation(directory.path(), store, replay.state)?;
        }
    }
    Ok(())
}

fn verify_next_reservation(
    directory: &Path,
    mut store: HistoryStore,
    durable: crfty_core::DurableState,
) -> Result<()> {
    use crfty_core::{AppState, ClaimId, DurableDelta, ResourceFacts, SessionState};

    let mut state = AppState {
        durable,
        session: SessionState::Running,
        ..Default::default()
    };
    let applied = crfty_core::apply_with_resources(
        &mut state,
        crfty_core::Command::ReserveNext(Default::default()),
        &ResourceFacts::new(),
    )
    .map_err(|rejection| rejection.reason)?;
    let delta = applied.durable.ok_or("missing reservation delta")?;
    let DurableDelta::ItemReserved { job } = &delta else {
        return Err("expected a reservation after upgrade".into());
    };
    // The last released reservation has no History row but still consumed IDs 5 and 6.
    assert_eq!((job.claim_id, job.run_id), (ClaimId(7), RunId(8)));
    store.append_operations(&[delta], true)?;
    drop(store);

    let mut reopened = HistoryStore::open(directory)?;
    let OperationalState::Ready(replay) = reopened.operations()? else {
        return Err("new reservation did not replay".into());
    };
    assert_eq!(replay.state, state.durable);
    assert_eq!(replay.next_sequence.0, 12);
    assert!(reopened.detail(&ObservationId::Native(RunId(8)))?.is_none());
    Ok(())
}

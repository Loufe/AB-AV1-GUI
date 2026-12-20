use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use crfty_core::{
    ClaimId, DurableDelta, Observation, ObservationId, QueueItemId, RunId, SessionState, UnixMillis,
};
use rusqlite::types::Value;

mod facts;
use facts::{prepared, prepared_for, stopped, stopped_for};

use super::{
    Direction, HistoryReader, HistoryStore, JournalProblem, OperationalState, Order, OutcomeClass,
    PageRequest, Result, StoreError, mapping, number, store,
};

fn history() -> std::result::Result<(tempfile::TempDir, HistoryStore), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let store = HistoryStore::open(directory.path())?;
    Ok((directory, store))
}

fn ready(store: &mut HistoryStore) -> Result<crfty_core::JournalReplay> {
    match store.operations()? {
        OperationalState::Ready(replay) => Ok(*replay),
        OperationalState::Unavailable { reason, .. } => Err(StoreError(reason.to_string())),
    }
}

#[test]
fn browse_reads_committed_observations_and_keeps_their_keys_after_scrub_and_restart()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let lock = Arc::new(crate::lock::DataLock::acquire(directory.path())?);
    let mut writer = HistoryStore::open_locked(directory.path(), Arc::clone(&lock))?;
    let reader = HistoryReader::new(directory.path(), Arc::clone(&lock));
    let request = || PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: Some(BTreeSet::from([OutcomeClass::Stopped])),
        search: None,
        after: None,
        limit: 1,
    };
    let initial = reader.browse(request())?;
    assert!(initial.entries.is_empty());
    let mut deltas = prepared();
    deltas.push(stopped());
    writer.append_operations(&deltas, true)?;
    let recorded = reader.browse(request())?;
    let entry = recorded
        .entries
        .first()
        .ok_or("missing terminal observation")?;
    assert_eq!(entry.observation.id(), ObservationId::Native(RunId(2)));
    assert!(entry.paths.is_some());
    assert_eq!(recorded.matched, 1);
    assert_eq!(recorded.revision, initial.revision + 1);
    assert!(recorded.next.is_none());

    writer.database.batch(
        "CREATE TEMP TRIGGER reject_revision BEFORE UPDATE OF revision ON history_meta
         BEGIN SELECT RAISE(ABORT, 'synthetic scrub failure'); END",
    )?;
    assert!(writer.scrub().is_err());
    let rolled_back = reader.browse(request())?;
    assert_eq!(rolled_back.entries, recorded.entries);
    assert_eq!(rolled_back.revision, recorded.revision);
    writer.database.batch("DROP TRIGGER reject_revision")?;

    assert_eq!(writer.scrub()?.observations_scrubbed, 1);
    assert_eq!(writer.scrub()?.observations_scrubbed, 0);
    let scrubbed = reader.browse(request())?;
    let scrubbed_entry = scrubbed
        .entries
        .first()
        .ok_or("missing scrubbed observation")?;
    assert_eq!(scrubbed_entry.seq, entry.seq);
    assert_eq!(scrubbed_entry.observation, entry.observation);
    assert!(scrubbed_entry.paths.is_none());
    assert_eq!(scrubbed.revision, recorded.revision + 1);
    drop((reader, writer, lock));

    let lock = Arc::new(crate::lock::DataLock::acquire(directory.path())?);
    let restarted = HistoryReader::new(directory.path(), lock).browse(request())?;
    assert_eq!(restarted.entries, scrubbed.entries);
    assert_eq!(restarted.revision, scrubbed.revision);
    Ok(())
}

fn media(rotation: i16) -> crfty_core::MediaObservation {
    crfty_core::MediaObservation {
        observed_at: UnixMillis(if rotation == 0 { 10 } else { 30 }),
        changed_ns: None,
        path_hash: crfty_core::PathHash("synthetic-path-hash".to_owned()),
        binding: crfty_core::PathBinding {
            identity: crfty_core::DestructiveIdentity {
                file_id: crfty_core::FileSystemId::Unix {
                    device: 1,
                    inode: 1,
                },
                size: 1000,
                modified_ns: Some(crfty_core::FileTimeNs(1_000_000_000)),
            },
            content_key: crfty_core::ContentKey("synthetic-content-key".to_owned()),
        },
        metadata: crfty_core::VideoMeta {
            codec: crfty_core::VideoCodec::Hevc,
            container: crfty_core::MediaContainer::Matroska,
            width: 1920,
            height: 1080,
            rotation_degrees: rotation,
            duration_ms: 1000,
            size_bytes: 1000,
            audio: vec![
                crfty_core::AudioStreamMeta {
                    codec: Some(crfty_core::AudioCodec::Opus),
                    channels: Some(2),
                    sample_rate_hz: Some(48000),
                    bitrate_bps: Some(128000),
                    language: Some("eng".to_owned()),
                },
                Default::default(),
            ],
            subtitle_count: 0,
        },
    }
}

fn prepared_source() -> Vec<DurableDelta> {
    let mut deltas = prepared();
    let observation = media(0);
    if let Some(DurableDelta::ItemPrepared {
        spec,
        observation: stored,
    }) = deltas.last_mut()
    {
        spec.source = Some(crfty_core::PreparedSource::from(&observation));
        *stored = Some(Box::new(observation));
    }
    deltas
}

#[test]
fn failure_prose_stays_operational_through_history_path_recording_scrub_and_restart()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let path = "/synthetic/private-video.mkv";
    for record_paths in [false, true] {
        for kind in [
            crfty_core::FailureKind::EncodeRun,
            crfty_core::FailureKind::AdapterPanicked {
                cleanup_failed: true,
            },
        ] {
            let (directory, mut store) = history()?;
            let outcome = crfty_core::ItemOutcome::Failed(
                crfty_core::FailureFacts::new(
                    kind,
                    format!("ffmpeg -i {path}; cleanup failed: {path}"),
                )
                .with_diagnostic(crfty_core::DiagnosticTail::truncated(&format!(
                    "Error opening {path}"
                ))),
            );
            let mut terminal = stopped();
            if let DurableDelta::ItemFinished {
                outcome: terminal_outcome,
                ..
            } = &mut terminal
            {
                *terminal_outcome = outcome.clone();
            }
            let mut deltas = prepared();
            deltas.push(terminal);
            store.append_operations(&deltas, record_paths)?;
            let id = ObservationId::Native(RunId(2));
            let entry = store.detail(&id)?.ok_or("missing failed observation")?;
            assert_eq!(entry.paths.is_some(), record_paths);
            let Observation::Native(native) = &entry.observation else {
                return Err("expected native failure".into());
            };
            assert_eq!(
                native.outcome,
                crfty_core::ObservedOutcome::Failed {
                    kind,
                    unqualified_search: None
                }
            );
            let encoded = serde_json::to_string(&entry.observation)?;
            assert!(!encoded.contains(path));
            assert!(!encoded.contains("message"));
            assert!(!encoded.contains("diagnostic"));
            store.scrub()?;
            store.scrub()?;
            store.compact_operations(SessionState::Idle, UnixMillis(200))?;
            drop(store);
            let mut reopened = HistoryStore::open(directory.path())?;
            let scrubbed = reopened
                .detail(&id)?
                .ok_or("missing failed observation after restart")?;
            assert_eq!(scrubbed.observation, entry.observation);
            assert_eq!(scrubbed.paths, None);
            assert_eq!(
                ready(&mut reopened)?
                    .state
                    .conversion_runs
                    .get(&RunId(2))
                    .and_then(crfty_core::ConversionRun::outcome),
                Some(&outcome)
            );
            assert_eq!(
                store::metadata(&reopened.database, "revision")?,
                if record_paths { 2 } else { 1 }
            );
        }
    }

    Ok(())
}

#[test]
fn native_throttling_provenance_survives_reopening()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (directory, mut store) = history()?;
    let mut native: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json"
    ))?;
    native.throttled = true;
    let observation = Observation::Native(Box::new(native));
    let id = observation.id();
    store.record(observation.clone(), None, false)?;
    drop(store);

    let mut store = HistoryStore::open(directory.path())?;
    assert_eq!(
        store.detail(&id)?.map(|entry| entry.observation),
        Some(observation)
    );
    Ok(())
}

#[test]
fn backward_wall_clock_terminal_preserves_exact_stamps_and_monotonic_spans_after_restart()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (directory, mut store) = history()?;
    let mut deltas = prepared();
    deltas.push(DurableDelta::ItemRunning {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        at: UnixMillis(200),
    });
    store.append_operations(&deltas, true)?;
    let mut terminal = stopped();
    let spans = vec![crfty_core::PhaseSpan {
        phase: crfty_core::JobPhase::Encoding,
        duration: crfty_core::DurationMs(777),
    }];
    if let DurableDelta::ItemFinished { phase_spans, .. } = &mut terminal {
        *phase_spans = spans.clone();
    }
    store.append_operations(&[terminal], true)?;
    store.compact_operations(SessionState::Idle, UnixMillis(100))?;
    drop(store);
    let mut store = HistoryStore::open(directory.path())?;
    let entry = store
        .detail(&ObservationId::Native(RunId(2)))?
        .ok_or("missing clock-adjusted terminal")?;
    let Observation::Native(native) = entry.observation else {
        return Err("expected native".into());
    };
    assert_eq!(native.started_at, Some(UnixMillis(200)));
    assert_eq!(native.finished_at, Some(UnixMillis(123)));
    assert_eq!(native.validate(), Ok(()));
    assert_eq!(
        ready(&mut store)?
            .state
            .conversion_runs
            .get(&RunId(2))
            .and_then(crfty_core::ConversionRun::finished)
            .map(|finished| &finished.phase_spans),
        Some(&spans)
    );
    assert_eq!(store::metadata(&store.database, "revision")?, 1);

    Ok(())
}

#[test]
fn scans_on_both_sides_of_terminal_and_batch_partitioning_preserve_prepared_facts()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for scan_before in [false, true] {
        let (_first, mut separate) = history()?;
        let (second, mut together) = history()?;
        separate.append_operations(&prepared_source(), true)?;
        together.append_operations(&prepared_source(), true)?;
        let mut deltas = Vec::new();
        if scan_before {
            deltas.push(DurableDelta::MediaObserved {
                observation: Box::new(media(90)),
            });
        }
        deltas.extend([
            stopped(),
            DurableDelta::MediaObserved {
                observation: Box::new(media(180)),
            },
        ]);
        for delta in &deltas {
            separate.append_operations(std::slice::from_ref(delta), true)?;
        }
        together.append_operations(&deltas, true)?;
        let id = ObservationId::Native(RunId(2));
        let entry = together.detail(&id)?.ok_or("missing terminal")?;
        assert_eq!(separate.detail(&id)?, Some(entry.clone()));
        let Observation::Native(native) = &entry.observation else {
            return Err("expected native".into());
        };
        assert_eq!(
            native
                .source
                .as_ref()
                .map(|source| (source.width, source.height)),
            Some((1920, 1080))
        );
        together.compact_operations(SessionState::Idle, UnixMillis(200))?;
        drop(together);
        let mut reopened = HistoryStore::open(second.path())?;
        assert_eq!(reopened.detail(&id)?, Some(entry));
        let replay = ready(&mut reopened)?;
        let record = replay
            .state
            .records
            .values()
            .next()
            .ok_or("missing compacted record")?;
        assert_eq!(
            (record.first_observed, record.last_updated),
            (UnixMillis(10), UnixMillis(30))
        );
    }

    Ok(())
}

#[test]
fn multiple_terminals_share_one_revision_and_invalid_batches_commit_nothing()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    store.append_operations(&prepared(), false)?;
    let before = ready(&mut store)?;
    assert!(
        store
            .append_operations(&[stopped(), stopped()], false)
            .is_err()
    );
    assert_eq!(ready(&mut store)?, before);
    assert!(store.detail(&ObservationId::Native(RunId(2)))?.is_none());
    assert_eq!(store::metadata(&store.database, "recording_high_water")?, 0);
    assert_eq!(store::metadata(&store.database, "revision")?, 0);
    let (item_id, claim_id, run_id) = (QueueItemId(2), ClaimId(3), RunId(4));
    let mut deltas = vec![stopped()];
    deltas.extend(prepared_for(item_id, claim_id, run_id));
    deltas.push(stopped_for(item_id, claim_id, run_id));
    store.append_operations(&deltas, false)?;
    for (run, seq) in [(2, 1), (4, 2)] {
        let entry = store
            .detail(&ObservationId::Native(RunId(run)))?
            .ok_or("missing batch terminal")?;
        assert_eq!(entry.seq, seq);
        assert_eq!(entry.paths, None);
    }
    assert_eq!(store::metadata(&store.database, "revision")?, 1);
    assert_eq!(store::metadata(&store.database, "runtime_high_water")?, 4);

    Ok(())
}

#[test]
fn terminal_batch_and_history_are_atomic_and_survive_compaction()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (directory, mut store) = history()?;
    store.append_operations(&prepared(), true)?;
    assert!(
        store
            .compact_operations(SessionState::Idle, UnixMillis(100))
            .is_err()
    );
    let error = store
        .append_operations_at(&[stopped()], true, |database| {
            database.batch("PRAGMA defer_foreign_keys=ON")?;
            database.execute(
                "INSERT INTO observation_paths(owner,source) VALUES(?,?)",
                &[Value::Blob(number::unsigned(99)), Value::Blob(Vec::new())],
            )?;
            Ok(())
        })
        .err()
        .ok_or("COMMIT accepted a deferred foreign-key violation")?;
    assert!(error.0.contains("FOREIGN KEY constraint failed"), "{error}");
    drop(store);
    let mut store = HistoryStore::open(directory.path())?;
    assert!(store.detail(&ObservationId::Native(RunId(2)))?.is_none());
    assert_eq!(
        store::metadata(&store.database, "operation_next_sequence")?,
        u64::try_from(prepared().len())?
    );
    assert_eq!(store::metadata(&store.database, "recording_high_water")?, 0);
    assert_eq!(store::metadata(&store.database, "revision")?, 0);
    assert_eq!(
        ready(&mut store)?
            .state
            .conversion_runs
            .get(&RunId(2))
            .and_then(crfty_core::ConversionRun::outcome),
        None
    );
    store.append_operations(&[stopped()], true)?;
    let entry = store
        .detail(&ObservationId::Native(RunId(2)))?
        .ok_or("missing terminal observation")?;
    assert_eq!(entry.seq, 1);
    assert_eq!(
        entry.paths.as_ref().map(|paths| &paths.source),
        Some(&PathBuf::from("synthetic.mkv"))
    );
    let before = ready(&mut store)?;
    assert_eq!(before.state.runtime_id_high_water, 2);
    assert_eq!(
        crfty_core::observations(&before.state),
        vec![match &entry.observation {
            Observation::Native(native) => *native.clone(),
            _ => return Err("expected native".into()),
        }]
    );
    store.compact_operations(SessionState::Idle, UnixMillis(200))?;
    let compacted = ready(&mut store)?;
    assert_eq!(compacted.state, before.state);
    assert_eq!(compacted.next_sequence, before.next_sequence);
    drop(store);
    let mut store = HistoryStore::open(directory.path())?;
    let reopened = ready(&mut store)?;
    assert_eq!(reopened.state, before.state);
    assert_eq!(reopened.next_sequence, before.next_sequence);
    assert_eq!(store.detail(&entry.observation.id())?, Some(entry));

    Ok(())
}

#[test]
fn reservation_only_ids_are_independent_of_history_and_unknown_operations_remain_browsable()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (directory, mut store) = history()?;
    let mut deltas = prepared();
    deltas.pop();
    deltas.push(DurableDelta::ReservationReleased {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
    });
    store.append_operations(&deltas, true)?;
    assert!(store.detail(&ObservationId::Native(RunId(2)))?.is_none());
    assert_eq!(ready(&mut store)?.state.runtime_id_high_water, 2);
    let imported: crfty_core::TranslatedObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_without_sizes.json"
    ))?;
    store
        .import(
            vec![crfty_core::ImportCandidate {
                observation: imported.clone(),
                path: None,
            }],
            false,
        )
        .map_err(|error| format!("import: {error:?}"))?;
    store.compact_operations(SessionState::Idle, UnixMillis(10))?;
    store.database.execute(
        "UPDATE operational_snapshot SET record=?",
        &[Value::Blob(
            b"{\"schema_version\":999,\"record\":{}}\n".to_vec(),
        )],
    )?;
    drop(store);
    let mut store = HistoryStore::open(directory.path())?;
    assert!(matches!(
        store.operations()?,
        OperationalState::Unavailable {
            runtime_high_water: 2,
            ..
        }
    ));
    assert!(store.append_operations(&[], false).is_err());
    assert_eq!(
        store
            .detail(&ObservationId::Translated(imported.id()))?
            .map(|entry| entry.observation),
        Some(Observation::Translated(Box::new(imported)))
    );
    assert_eq!(
        store
            .page(PageRequest {
                order: Order::Date,
                direction: Direction::Descending,
                outcomes: None,
                search: None,
                after: None,
                limit: 100
            })?
            .matched,
        1
    );

    let prior = store::metadata(&store.database, "operation_next_sequence")?;
    store.reset_unavailable_journal(UnixMillis(12))?;
    assert_eq!(ready(&mut store)?.next_sequence.0, prior);
    assert!(store.append_operations(&prepared(), false).is_err());
    store.append_operations(&prepared_for(QueueItemId(1), ClaimId(3), RunId(4)), false)?;
    assert_eq!(ready(&mut store)?.state.runtime_id_high_water, 4);

    Ok(())
}

#[test]
fn malformed_operational_rows_stop_writes_without_hiding_history()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for corruption in 0..5 {
        let (_directory, mut store) = history()?;
        store.append_operations(&prepared(), true)?;
        store.append_operations(&[stopped()], true)?;
        let id = ObservationId::Native(RunId(2));
        let entry = store
            .detail(&id)?
            .ok_or("missing terminal before corruption")?;
        if corruption == 4 {
            store
                .database
                .batch("UPDATE operational_log SET seq='abcdefgh' WHERE seq=zeroblob(8)")?;
        } else if corruption == 3 {
            store.compact_operations(SessionState::Idle, UnixMillis(200))?;
            store.database.execute(
                "INSERT INTO operational_log(seq,record) SELECT ?,record FROM operational_snapshot",
                &[Value::Blob(number::unsigned(0))],
            )?;
            store
                .database
                .execute("DELETE FROM operational_snapshot", &[])?;
        } else if corruption == 0 {
            store.database.execute(
                "UPDATE operational_log SET seq=? WHERE seq=?",
                &[
                    Value::Blob(number::unsigned(99)),
                    Value::Blob(number::unsigned(0)),
                ],
            )?;
        } else {
            let rows = store.database.query(
                "SELECT record FROM operational_log ORDER BY seq",
                &[],
                |row| Ok(row.get::<_, Vec<u8>>("record")?),
            )?;
            let mut bytes = Vec::new();
            let mut split = 0;
            for record in rows {
                if bytes.is_empty() {
                    split = record.len() / 2;
                }
                bytes.extend_from_slice(&record);
            }
            store.database.execute("DELETE FROM operational_log", &[])?;
            if corruption == 1 {
                store.database.execute(
                    "INSERT INTO operational_log(seq,record) VALUES(?,?)",
                    &[Value::Blob(number::unsigned(0)), Value::Blob(bytes)],
                )?;
            } else {
                let (first, second) = bytes.split_at(split);
                for (sequence, record) in [(0, first), (1, second)] {
                    store.database.execute(
                        "INSERT INTO operational_log(seq,record) VALUES(?,?)",
                        &[
                            Value::Blob(number::unsigned(sequence)),
                            Value::Blob(record.to_vec()),
                        ],
                    )?;
                }
            }
        }
        assert!(
            matches!(
                store.operations()?,
                OperationalState::Unavailable {
                    runtime_high_water: 2,
                    ..
                }
            ),
            "SQLite: corruption {corruption} was accepted"
        );
        assert!(store.append_operations(&[], true).is_err());
        assert_eq!(store.detail(&id)?, Some(entry));
    }

    Ok(())
}

#[test]
fn future_operational_versions_are_classified_before_unknown_row_shapes()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for snapshot in [false, true] {
        let (_directory, mut store) = history()?;
        store.append_operations(&prepared(), true)?;
        store.append_operations(&[stopped()], true)?;
        let id = ObservationId::Native(RunId(2));
        let entry = store
            .detail(&id)?
            .ok_or("missing terminal before upgrade")?;
        let future = Value::Blob(vec![0xff, 0]);
        if snapshot {
            store.compact_operations(SessionState::Idle, UnixMillis(200))?;
            store
                .database
                .execute("UPDATE operational_snapshot SET record=?", &[future])?;
        } else {
            store.database.execute(
                "UPDATE operational_log SET record=? WHERE seq=?",
                &[future, Value::Blob(number::unsigned(1))],
            )?;
        }
        store
            .database
            .batch("UPDATE history_meta SET journal_version=999")?;
        let OperationalState::Unavailable {
            reason,
            runtime_high_water,
            ..
        } = store.operations()?
        else {
            return Err("future operational payload was accepted".into());
        };
        assert_eq!(
            reason,
            JournalProblem::Newer {
                version: 999,
                settled: true
            }
        );
        assert_eq!(runtime_high_water, 2);
        assert!(store.append_operations(&[], true).is_err());
        assert_eq!(store.detail(&id)?, Some(entry));
    }

    Ok(())
}

#[test]
fn missing_operations_and_mismatched_metadata_stop_writes_without_changing_evidence()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for (compacted, damage, reason, high_water) in [
        (
            false,
            "DELETE FROM operational_log WHERE seq=(SELECT MAX(seq) FROM operational_log)",
            "sequence metadata disagrees with operational state",
            2,
        ),
        (
            true,
            "DELETE FROM operational_snapshot",
            "runtime-ID metadata disagrees with operational state",
            2,
        ),
        (
            false,
            "UPDATE history_meta SET runtime_high_water=X'0000000000000000'",
            "runtime-ID metadata disagrees with operational state",
            2,
        ),
    ] {
        let (directory, mut store) = history()?;
        store.append_operations(&prepared(), true)?;
        store.append_operations(&[stopped()], true)?;
        let id = ObservationId::Native(RunId(2));
        let entry = store.detail(&id)?.ok_or("missing terminal observation")?;
        if compacted {
            store.compact_operations(SessionState::Idle, UnixMillis(200))?;
        }
        store.database.batch(damage)?;
        drop(store);

        let mut store = HistoryStore::open(directory.path())?;
        let evidence = |store: &HistoryStore| {
            [
                "SELECT * FROM history_meta",
                "SELECT * FROM operational_snapshot",
                "SELECT * FROM operational_log ORDER BY seq",
            ]
            .into_iter()
            .map(|sql| {
                store.database.query(sql, &[], |row| {
                    row.as_ref()
                        .column_names()
                        .map(|name| Ok((name.to_owned(), row.get::<_, Value>(name)?)))
                        .collect::<Result<std::collections::BTreeMap<_, _>>>()
                })
            })
            .collect::<Result<Vec<_>>>()
        };
        let before = evidence(&store)?;
        assert!(matches!(
            store.operations()?,
            OperationalState::Unavailable { reason: JournalProblem::Damaged(actual), runtime_high_water, .. }
                if actual == reason && runtime_high_water == high_water
        ));
        assert!(store.append_operations(&[stopped()], true).is_err());
        assert!(
            store
                .compact_operations(SessionState::Idle, UnixMillis(300))
                .is_err()
        );
        assert_eq!(evidence(&store)?, before);
        assert_eq!(store.detail(&id)?, Some(entry));
    }
    Ok(())
}

#[test]
fn unrecognized_database_versions_are_refused_without_reconfiguring_the_file()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    for version in [0, super::schema::HISTORY_SCHEMA_VERSION - 1, 999] {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("history.db");
        let database = rusqlite::Connection::open(&path)?;
        database.execute_batch(
            "PRAGMA journal_mode=DELETE;
             CREATE TABLE evidence(payload TEXT);
             INSERT INTO evidence VALUES('synthetic evidence');",
        )?;
        database.pragma_update(None, "user_version", version)?;
        drop(database);

        let before = std::fs::read(&path)?;
        assert!(
            matches!(HistoryStore::open(directory.path()), Err(error) if error.0 == "unsupported History schema")
        );
        assert_eq!(std::fs::read(&path)?, before);
    }
    Ok(())
}

#[test]
fn row_constraints_reject_missing_and_inactive_fields()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    let observation: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/stopped.json"
    ))?;
    store.record(Observation::Native(Box::new(observation)), None, false)?;
    for statement in [
        "UPDATE observations SET fact_tag=NULL",
        "UPDATE observations SET fact_native_source_present=NULL",
        "UPDATE observations SET fact_native_throttled=2",
        "UPDATE observations SET fact_native_outcome_tag='Converted'",
        "UPDATE observations SET fact_translated_record_key='0123456789abcdef'",
        "UPDATE observations SET fact_native_run_id=X'ff'",
    ] {
        assert!(
            store.database.execute(statement, &[]).is_err(),
            "SQLite: {statement}"
        );
    }
    assert!(
        store
            .database
            .execute(
                "INSERT INTO observation_paths(owner,source) VALUES(?,?)",
                &[
                    Value::Blob(number::unsigned(999)),
                    Value::Blob(b"synthetic-orphan.mkv".to_vec())
                ]
            )
            .is_err()
    );
    assert_eq!(store::metadata(&store.database, "revision")?, 1);

    Ok(())
}

#[test]
fn relational_mapping_round_trips_every_valid_observation_fixture()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let root =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../crfty-core/tests/fixtures/observations");
    for kind in ["native", "translated"] {
        for entry in std::fs::read_dir(root.join(kind).join("valid"))? {
            let bytes = std::fs::read(entry?.path())?;
            let observation = if kind == "native" {
                Observation::Native(Box::new(serde_json::from_slice(&bytes)?))
            } else {
                Observation::Translated(serde_json::from_slice(&bytes)?)
            };
            let packed = mapping::pack(&observation)?;
            assert_eq!(
                mapping::unpack(&packed.facts, packed.children)?,
                observation
            );
        }
    }
    Ok(())
}

#[test]
fn full_range_numbers_sort_and_continue_across_signed_integer_boundary()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    store.database.execute(
        "UPDATE history_meta SET recording_high_water=?",
        &[Value::Blob(number::unsigned((1_u64 << 63) - 2))],
    )?;
    let template: crfty_core::TranslatedObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
    ))?;
    let values = [
        0,
        1,
        (1_u64 << 53) + 1,
        (1_u64 << 63) - 1,
        1_u64 << 63,
        u64::MAX,
    ];
    let mut ids = Vec::new();
    for (index, value) in values.into_iter().enumerate() {
        let mut observation = template.clone();
        observation.record_key = crfty_core::RecordKey::new(format!("{index:016x}"))
            .map_err(|error| StoreError(error.to_owned()))?;
        observation.updated_at = Some(UnixMillis(value));
        observation.source.size_bytes = Some(1);
        observation.source.duration_ms = Some(u64::MAX);
        if let crfty_core::TranslatedOutcome::Converted {
            output_size,
            encode_duration,
            ..
        } = &mut observation.outcome
        {
            *output_size = Some(value);
            *encode_duration = Some(crfty_core::DurationMs(value));
        }
        ids.push(ObservationId::Translated(observation.id()));
        store.record(Observation::Translated(Box::new(observation)), None, false)?;
    }
    for order in [
        Order::Date,
        Order::After,
        Order::Took,
        Order::Recorded,
        Order::Change,
    ] {
        for direction in [Direction::Ascending, Direction::Descending] {
            let mut expected = ids.clone();
            if (direction == Direction::Descending) != (order == Order::Change) {
                expected.reverse();
            }
            let mut cursor = None;
            let mut actual = Vec::new();
            loop {
                let page = store.page(PageRequest {
                    order,
                    direction,
                    outcomes: None,
                    search: None,
                    after: cursor.as_ref(),
                    limit: 2,
                })?;
                actual.extend(page.ids);
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(actual, expected, "SQLite: {order:?} {direction:?}");
        }
    }
    for id in ids {
        assert_eq!(
            store
                .detail(&id)?
                .map(|entry| entry.observation)
                .and_then(|observation| match observation {
                    Observation::Translated(translated) => translated.source.duration_ms,
                    _ => None,
                }),
            Some(u64::MAX)
        );
    }

    Ok(())
}

#[test]
fn last_unsigned_sequence_can_commit_and_the_next_record_rolls_back()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    store.database.execute(
        "UPDATE history_meta SET recording_high_water=?",
        &[Value::Blob(number::unsigned(u64::MAX - 1))],
    )?;
    let mut observation: crfty_core::TranslatedObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_without_sizes.json"
    ))?;
    let id = ObservationId::Translated(observation.id());
    store.record(
        Observation::Translated(Box::new(observation.clone())),
        None,
        false,
    )?;
    assert_eq!(store.detail(&id)?.map(|entry| entry.seq), Some(u64::MAX));
    observation.record_key = crfty_core::RecordKey::new("000000000000abcd".to_owned())?;
    assert!(
        store
            .record(Observation::Translated(Box::new(observation)), None, false)
            .is_err()
    );
    assert_eq!(store::metadata(&store.database, "revision")?, 1);
    assert_eq!(
        store::metadata(&store.database, "recording_high_water")?,
        u64::MAX
    );

    Ok(())
}

#[test]
fn platform_native_path_units_round_trip_without_text_conversion()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    let path = {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        PathBuf::from(OsString::from_vec(vec![b's', 0xff, b'.', b'm', b'k', b'v']))
    };
    #[cfg(windows)]
    let path = {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};
        PathBuf::from(OsString::from_wide(&[0xD800, 0x73, 0x2e, 0x6d, 0x6b, 0x76]))
    };
    let (_directory, mut store) = history()?;
    let observation: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/native/valid/stopped.json"
    ))?;
    let id = ObservationId::Native(observation.run_id);
    let paths = crfty_core::ObservationPaths {
        source: path.clone(),
        output: Some(path.clone()),
    };
    store.record(
        Observation::Native(Box::new(observation)),
        Some(paths.clone()),
        false,
    )?;
    assert_eq!(
        store.detail(&id)?.and_then(|entry| entry.paths),
        Some(paths)
    );

    Ok(())
}

#[test]
fn windows_path_decoding_preserves_surrogates_and_rejects_incomplete_units() -> Result<()> {
    assert_eq!(
        store::decode_windows_units(&[2, 0, 0xD8, 0x73, 0])?,
        vec![0xD800, 0x73]
    );
    for malformed in [&[][..], &[1][..], &[2, 0][..]] {
        assert!(store::decode_windows_units(malformed).is_err());
    }
    Ok(())
}

#[path = "terminal_tests.rs"]
mod terminal_tests;

#[test]
fn browse_validates_the_query_before_opening_storage()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use super::{HistoryReadError, query::SqlQuery};

    let directory = tempfile::tempdir()?;
    let lock = Arc::new(crate::lock::DataLock::acquire(directory.path())?);
    let reader = HistoryReader::new(directory.path(), lock);
    let request = || PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: None,
        search: None,
        after: None,
        limit: 1,
    };
    let cursor = SqlQuery::build(request())?.cursor(Value::Null, 1);
    assert!(matches!(
        reader.browse(PageRequest {
            direction: Direction::Ascending,
            after: Some(&cursor),
            ..request()
        }),
        Err(HistoryReadError::ForeignCursor)
    ));
    assert!(matches!(
        reader.browse(PageRequest {
            limit: 0,
            ..request()
        }),
        Err(HistoryReadError::InvalidLimit)
    ));
    assert!(matches!(
        reader.browse(PageRequest {
            after: Some(&cursor),
            ..request()
        }),
        Err(HistoryReadError::Storage(_))
    ));
    Ok(())
}

#[test]
fn browse_batches_paths_and_children_in_keyset_order()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use super::{database::Database, query::SqlQuery};
    let (directory, mut writer) = history()?;
    let template: crfty_core::TranslatedObservation = serde_json::from_str(include_str!(
        "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
    ))?;
    let mut expected = Vec::new();
    for seq in 1..=201u64 {
        let mut item = template.clone();
        item.record_key = crfty_core::RecordKey::new(format!("{seq:016x}"))
            .map_err(|error| StoreError(error.to_owned()))?;
        item.source
            .audio
            .as_mut()
            .ok_or("missing synthetic audio")?
            .truncate(usize::try_from(seq % 3)?);
        let observation = Observation::Translated(Box::new(item));
        let paths = (seq % 4 != 0).then(|| crfty_core::ObservationPaths {
            source: format!("file-{}.mkv", seq % 5).into(),
            output: Some(format!("output-{seq}.mkv").into()),
        });
        writer.record(observation.clone(), paths.clone(), false)?;
        expected.push(super::Entry {
            seq,
            observation,
            paths,
        });
    }
    expected.sort_by_key(|entry| {
        (
            entry.paths.is_none(),
            entry.paths.as_ref().map(|paths| paths.source.clone()),
            std::cmp::Reverse(entry.seq),
        )
    });
    let mut reader = Database::open_reader(&directory.path().join(store::DATABASE_FILE))?;
    for limit in [1, 50, 200] {
        let mut cursor = None;
        let mut offset = 0;
        loop {
            let query = SqlQuery::build(PageRequest {
                order: Order::File,
                direction: Direction::Ascending,
                outcomes: None,
                search: None,
                after: cursor.as_ref(),
                limit,
            })?;
            let before = reader.query_count();
            let page = store::browse(&mut reader, query)?;
            assert_eq!(reader.query_count() - before, 6);
            assert_eq!(page.matched, 201);
            assert_eq!(page.revision, 201);
            assert!(
                page.entries
                    .iter()
                    .eq(expected.iter().skip(offset).take(limit))
            );
            offset += page.entries.len();
            assert_eq!(page.next.is_some(), offset < expected.len());
            cursor = page.next;
            if cursor.is_none() || limit == 1 {
                break;
            }
        }
        assert_eq!(offset, if limit == 1 { 1 } else { 201 });
    }
    Ok(())
}

#[test]
fn settlement_tracks_committed_transitions_and_disagreement_blocks_replay()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    let settled = |store: &HistoryStore| {
        store
            .database
            .one("SELECT journal_settled FROM history_meta", &[], |row| {
                Ok(row.get::<_, bool>(0)?)
            })
    };
    assert!(settled(&store)?);
    for (transition, expected) in prepared()
        .into_iter()
        .chain([stopped()])
        .zip([true, false, false, true])
    {
        let prior = settled(&store)?;
        let batch = std::slice::from_ref(&transition);
        assert!(
            store
                .append_operations_at(batch, true, |_| Err(StoreError("abort".to_owned())))
                .is_err()
        );
        assert_eq!(settled(&store)?, prior);
        store.append_operations(batch, true)?;
        assert_eq!(settled(&store)?, expected);
        assert_eq!(ready(&mut store)?.state.journal_settled(), expected);
    }
    assert!(store.reset_unavailable_journal(UnixMillis(5)).is_err());
    store
        .database
        .batch("UPDATE history_meta SET journal_settled=0")?;
    assert!(matches!(
        store.operations()?,
        OperationalState::Unavailable {
            reason: JournalProblem::Damaged(_),
            ..
        }
    ));
    Ok(())
}

#[test]
fn reset_keeps_statistics_and_recovers_a_regressed_id_floor_from_history()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (directory, mut store) = history()?;
    store.append_operations(&prepared(), true)?;
    store.append_operations(&[stopped()], true)?;
    let statistics = || super::statistics::read(&directory.path().join(store::DATABASE_FILE), 0);
    let before = statistics()?;
    store
        .database
        .batch("UPDATE history_meta SET runtime_high_water=zeroblob(8), journal_version=1")?;
    store.reset_unavailable_journal(UnixMillis(5))?;
    assert_eq!(ready(&mut store)?.state.runtime_id_high_water, 2);
    assert_eq!(statistics()?, before);
    Ok(())
}

#[test]
fn foreign_metadata_precedes_replay_and_sql_errors_never_authorize_reset()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    store.append_operations(&prepared(), true)?;
    store.database.batch(
        "UPDATE history_meta SET journal_version=1;
                          UPDATE operational_log SET record=x'FF'",
    )?;
    assert!(matches!(
        store.operations()?,
        OperationalState::Unavailable {
            reason: JournalProblem::Older {
                version: 1,
                settled: false
            },
            ..
        }
    ));
    store.database.execute(
        "UPDATE history_meta SET journal_version=?",
        &[Value::from(crfty_core::JOURNAL_SCHEMA_VERSION)],
    )?;
    store
        .database
        .batch("ALTER TABLE operational_log RENAME TO inaccessible")?;
    assert!(store.operations().is_err());
    assert!(store.reset_unavailable_journal(UnixMillis(5)).is_err());
    Ok(())
}

#[test]
fn complete_replay_keeps_released_allocations_even_when_both_counters_regress()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let (_directory, mut store) = history()?;
    let mut deltas = prepared();
    deltas.pop();
    deltas.push(DurableDelta::ReservationReleased {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
    });
    store.append_operations(&deltas, false)?;
    store.database.batch("UPDATE history_meta SET runtime_high_water=zeroblob(8), operation_next_sequence=zeroblob(8)")?;
    store.reset_unavailable_journal(UnixMillis(6))?;
    let reset = ready(&mut store)?;
    assert_eq!(reset.state.runtime_id_high_water, 2);
    assert_eq!(reset.next_sequence.0, 3);
    Ok(())
}

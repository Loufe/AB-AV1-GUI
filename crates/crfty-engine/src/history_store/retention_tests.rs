use super::*;
use crate::driver::{DriverEvent, DriverHandle};
use crate::history_store::{database::Database, records};
use crfty_core::{
    AnalysisIntent, ExecutionSlotId, RunTotals, StatisticsAccumulator, StatisticsPayload,
};
use rusqlite::types::Value;
use std::{
    path::Path,
    time::{Duration, Instant},
};

fn series(id: u64, key: u64, outcome: ItemOutcome, second_slot: bool) -> Result<Vec<DurableDelta>> {
    let mut events = if matches!(outcome, ItemOutcome::Skipped { .. }) {
        prepared_source()
    } else {
        setup(&outcome, false)?
    };
    events.push(terminal(outcome));
    let input = PathBuf::from(format!("synthetic-{key}.mkv"));
    let inode = FileSystemId::Unix {
        device: 1,
        inode: key + 100,
    };
    let output = FileSystemId::Unix {
        device: 2,
        inode: id,
    };
    let run = RunId(id * 2);
    let claim = ClaimId(run.0 - 1);
    let item = QueueItemId(id);
    for event in &mut events {
        match event {
            DurableDelta::QueueAdded { items } => {
                for row in items {
                    row.id = item;
                    row.input.clone_from(&input);
                    row.parameters.intent = AnalysisIntent::Refresh;
                }
            }
            DurableDelta::ItemReserved { job } => {
                job.item_id = item;
                job.claim_id = claim;
                job.run_id = run;
                job.input.clone_from(&input);
                job.parameters.intent = AnalysisIntent::Refresh;
            }
            DurableDelta::ItemPrepared {
                spec,
                observation: Some(source),
            } => {
                spec.item_id = item;
                spec.claim_id = claim;
                spec.run_id = run;
                spec.input.clone_from(&input);
                spec.parameters.intent = AnalysisIntent::Refresh;
                if second_slot {
                    spec.slot = ExecutionSlotId(1);
                }
                source.path_hash.0 = format!("path-{key}");
                source.binding.content_key.0 = format!("content-{key}");
                source.binding.identity.file_id.clone_from(&inode);
                spec.source = Some(PreparedSource::from(source.as_ref()));
            }
            DurableDelta::ItemRunning {
                item_id,
                claim_id,
                run_id,
                ..
            }
            | DurableDelta::AnalysisRecorded {
                item_id,
                claim_id,
                run_id,
                ..
            }
            | DurableDelta::ItemFinished {
                item_id,
                claim_id,
                run_id,
                ..
            } => {
                *item_id = item;
                *claim_id = claim;
                *run_id = run;
                if let DurableDelta::ItemFinished {
                    outcome,
                    phase_spans,
                    at,
                    ..
                } = event
                {
                    if !matches!(
                        outcome,
                        ItemOutcome::Converted(EncodeCompletion::LiveEncode { .. })
                    ) {
                        phase_spans.clear();
                    }
                    *at = UnixMillis(if second_slot { 49 } else { 50 });
                }
            }
            DurableDelta::Output(OutputDelta::OutputStarted { transaction }) => {
                transaction.run_id = run;
                transaction.input.clone_from(&input);
                transaction.input_identity.file_id.clone_from(&inode);
                transaction.final_path = format!("out-{id}.mkv").into();
                transaction.staging = format!("out-{id}.part").into();
            }
            DurableDelta::Output(OutputDelta::StagingCreated { run_id, initial }) => {
                *run_id = run;
                initial.file_id.clone_from(&output);
            }
            DurableDelta::Output(
                OutputDelta::OutputReady {
                    run_id,
                    staging_identity: artifact,
                }
                | OutputDelta::OutputCommitted {
                    run_id,
                    final_identity: artifact,
                },
            ) => {
                *run_id = run;
                artifact.destructive.file_id.clone_from(&output);
                artifact.content_key.0 = format!("output-{id}");
            }
            _ => return Err("unexpected fixture transition".into()),
        }
    }
    Ok(events)
}

fn populate(store: &mut HistoryStore, groups: u32) -> Result<()> {
    let live = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: INPUT_BYTES,
        output_size: OUTPUT_BYTES,
        encode_decode: DecodeMode::Software,
    });
    for group in 0..u64::from(groups) {
        let a = group * 5 + 1;
        let b = a + 1;
        let mut events = series(a, a, live.clone(), false)?;
        let finish = events.pop().ok_or("missing first completion")?;
        events.extend(series(b, b, live.clone(), true)?);
        events.push(finish);
        events.extend(series(
            a + 2,
            a,
            ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            false,
        )?);
        events.extend(series(
            a + 3,
            b,
            ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "synthetic failure",
            )),
            false,
        )?);
        events.extend(series(
            a + 4,
            a + 4,
            ItemOutcome::Skipped {
                reason: TerminalSkipReason::OutputExists,
            },
            false,
        )?);
        events.push(DurableDelta::QueueItemsRemoved {
            item_ids: (a..a + 5).map(QueueItemId).collect(),
        });
        store.append_operations(&events, true)?;
    }
    assert_eq!(store.scrub()?.observations_scrubbed, u64::from(groups) * 4);
    Ok(())
}

fn candidate(directory: &Path, skipped: u32) -> Result<StatisticsPayload> {
    let mut database = Database::open_reader(&directory.join("history.db"))?;
    let tx = database.transaction(false)?;
    let db = tx.database;
    assert!(db.one(
        "SELECT NOT EXISTS (SELECT 1 FROM observation_paths)",
        &[],
        |row| Ok(row.get::<_, bool>(0)?)
    )?);
    let mut runs = RunTotals {
        skipped,
        ..RunTotals::default()
    };
    for (outcome, count) in db.query(
        "SELECT outcome,count(*) FROM observations WHERE fact_tag='Native' GROUP BY outcome",
        &[],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?)),
    )? {
        match outcome.as_str() {
            "Converted" => runs.converted = count,
            "Failed" => runs.failed = count,
            _ => return Err("unexpected fixture outcome".into()),
        }
    }
    // Keep the sort and winner list in SQLite. Native run IDs are big-endian blobs.
    db.batch("CREATE TEMP TABLE winners AS
        SELECT seq FROM (
          SELECT seq, fact_native_source_content_key AS content,
            row_number() OVER (PARTITION BY fact_native_source_content_key ORDER BY fact_native_run_id DESC) AS rank
          FROM observations WHERE fact_tag='Native' AND outcome IN ('Converted','Remuxed','NotWorthwhile')
        ) WHERE rank=1 ORDER BY content")?;
    let mut totals = StatisticsAccumulator::new(-300);
    let mut after = 0_i64;
    loop {
        let rows = records::read(
            db,
            "seq IN (SELECT seq FROM winners WHERE rowid>? ORDER BY rowid LIMIT 200)
             ORDER BY fact_native_source_content_key",
            &[Value::Integer(after)],
        )?;
        if rows.is_empty() {
            break;
        }
        after += i64::try_from(rows.len())?;
        for (_, observation) in rows {
            totals.add_native(
                &observation
                    .statistics_fact()
                    .ok_or("missing decisive observation")?,
            );
        }
    }
    tx.commit()?;
    Ok(totals.finish(runs))
}

fn report_memory() -> Result<()> {
    #[cfg(target_os = "linux")]
    for line in std::fs::read_to_string("/proc/self/status")?.lines() {
        if line.starts_with("VmRSS:") {
            println!("{line}");
        }
    }
    Ok(())
}

fn timed<T>(driver: &DriverHandle, label: &str, read: impl FnOnce() -> Result<T>) -> Result<T> {
    let commands = driver.commands.clone();
    std::thread::scope(|scope| {
        let probe = scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            let start = Instant::now();
            commands.committed_settings().map(|_| start.elapsed())
        });
        let start = Instant::now();
        let output = read()?;
        let elapsed = start.elapsed();
        let wait = probe.join().map_err(|_| "settings probe panicked")??;
        println!("{label} {elapsed:?}, settings probe {wait:?}");
        Ok(output)
    })
}

fn verify(directory: &Path, groups: u32) -> Result<()> {
    report_memory()?;
    let started = Instant::now();
    let driver = DriverHandle::start(directory, directory.join("settings.json"))?;
    let DriverEvent::Snapshot(snapshot) = driver.events().ok_or("missing events")?.recv()? else {
        return Err("missing snapshot".into());
    };
    println!("startup {:?}", started.elapsed());
    report_memory()?;
    assert_eq!(
        snapshot.durable.conversion_runs.len() as u64,
        u64::from(groups) * 5
    );
    assert_eq!(
        snapshot.durable.runtime_id_high_water,
        u64::from(groups) * 10
    );
    assert_eq!(
        snapshot.durable.queue_item_id_high_water,
        u64::from(groups) * 5
    );
    assert!(snapshot.durable.queue.is_empty());
    if groups == GROUPS {
        // Let the driver's first idle tick check the uncompacted log against the live size.
        std::thread::sleep(Duration::from_millis(100));
        driver.commands.committed_settings()?;
    }
    let stats = || {
        timed(&driver, "statistics", || {
            Ok(driver.commands.request_statistics(-300)?)
        })
    };
    let expected = stats()?;
    if groups == GROUPS {
        for _ in 1..5 {
            assert_eq!(stats()?, expected);
        }
    }
    assert_eq!(expected.runs.converted, groups * 3);
    assert_eq!(expected.runs.failed, groups);
    assert_eq!(expected.runs.skipped, groups);
    assert_eq!(expected.sized_converted_files, groups * 2);
    assert_eq!(
        expected.total_time_ms,
        u64::from(groups) * ENCODE_DURATION.0
    );
    assert_eq!(
        expected.total_output_bytes,
        u64::from(groups) * 2 * OUTPUT_BYTES
    );
    let skips = snapshot
        .durable
        .conversion_runs
        .values()
        .filter(|run| matches!(run.outcome(), Some(ItemOutcome::Skipped { .. })))
        .count();
    let skipped = u32::try_from(skips)?;
    assert_eq!(skipped, groups);
    println!(
        "snapshot bytes {}, runs {}, outputs {}",
        serde_json::to_vec(&snapshot)?.len(),
        serde_json::to_vec(&snapshot.durable.conversion_runs)?.len(),
        serde_json::to_vec(&snapshot.durable.outputs)?.len()
    );
    let reader = || timed(&driver, "reader", || candidate(directory, skipped));
    assert_eq!(reader()?, *expected);
    if groups == GROUPS {
        for _ in 1..3 {
            assert_eq!(reader()?, *expected);
        }
    }
    let mut database = Database::open_reader(&directory.join("history.db"))?;
    let page = crate::history_store::store::browse(
        &mut database,
        crate::history_store::query::SqlQuery::build(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: None,
            search: None,
            after: None,
            limit: 2,
        })?,
    )?;
    assert!(page.entries.iter().all(|entry| entry.paths.is_none()));
    assert_eq!(
        page.entries
            .iter()
            .map(|entry| entry.observation.id())
            .collect::<Vec<_>>(),
        [
            ObservationId::Native(RunId(4)),
            ObservationId::Native(RunId(2))
        ]
    );
    driver.shutdown()?;
    Ok(())
}

const GROUPS: u32 = 10_000;

fn restart(directory: &Path, groups: u32) -> Result<()> {
    if groups != GROUPS {
        return verify(directory, groups);
    }
    fresh_process(directory, "terminal_retention")
}

// A fresh process excludes the allocator's high-water mark from fixture creation.
fn fresh_process(directory: &Path, workload: &str) -> Result<()> {
    let directory = directory.canonicalize()?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--ignored", workload, "--nocapture"])
        .current_dir(&directory)
        .env("CRFTY_RETENTION_CHILD", directory)
        .status()?;
    assert!(status.success());
    Ok(())
}

fn child_directory() -> Result<Option<PathBuf>> {
    let Some(directory) = std::env::var_os("CRFTY_RETENTION_CHILD") else {
        return Ok(None);
    };
    let directory = PathBuf::from(directory).canonicalize()?;
    assert_eq!(std::env::current_dir()?.canonicalize()?, directory);
    Ok(Some(directory))
}

fn compact(directory: &Path) -> Result<()> {
    let mut store = HistoryStore::open(directory)?;
    let before = ready(&mut store)?;
    println!("log {}", before.delta_bytes);
    drop(before);
    let start = Instant::now();
    store.compact_operations(SessionState::Idle, UnixMillis(100))?;
    println!("compaction {:?}", start.elapsed());
    println!(
        "compacted bytes {}",
        store.database.one(
            "SELECT length(record) FROM operational_snapshot",
            &[],
            |row| Ok(row.get::<_, i64>(0)?)
        )?
    );
    Ok(())
}

fn exercise(groups: u32) -> Result<()> {
    let (directory, mut store) = history()?;
    populate(&mut store, groups)?;
    drop(store);
    restart(directory.path(), groups)?;
    compact(directory.path())?;
    restart(directory.path(), groups)
}

#[test]
fn native_statistics_parity() -> Result<()> {
    // Cross a 200-row batch boundary and end on a partial page.
    exercise(101)
}

#[test]
#[ignore = "release workload with 50,000 terminal runs"]
fn terminal_retention() -> Result<()> {
    if let Some(directory) = child_directory()? {
        return verify(&directory, GROUPS);
    }
    exercise(GROUPS)
}

#[path = "retention_tests/probes.rs"]
mod probes;

use super::*;
use crfty_core::{OutputTarget, ToolRevisions, WorkerArchitecture, WorkerOs, WorkerPlatform};

fn search(id: u64, remote: bool, bundled: bool) -> Result<Vec<DurableDelta>> {
    let ffmpeg = format!("blake2b:{:0128x}", 2);
    let revisions = ToolRevisions {
        ab_av1: format!("blake2b:{:0128x}", 1),
        encoder: if bundled {
            format!("bundled:{ffmpeg}")
        } else {
            format!("probe:{id:032x}")
        },
        ffmpeg,
    };
    let mut events = series(id, 1, ItemOutcome::Analyzed, false)?;
    let mut finish = events.pop().ok_or("missing completion")?;
    if let DurableDelta::ItemFinished { outcome, .. } = &mut finish {
        *outcome = ItemOutcome::Stopped;
    }
    for event in &mut events {
        let params = match event {
            DurableDelta::QueueAdded { items } => {
                &mut items.first_mut().ok_or("no row")?.parameters
            }
            DurableDelta::ItemReserved { job } => &mut job.parameters,
            DurableDelta::ItemPrepared { spec, .. } => {
                spec.execution.profile.revisions.clone_from(&revisions);
                spec.action = JobAction::Encode {
                    selected_analysis: None,
                };
                if remote {
                    spec.slot = ExecutionSlotId(id + ExecutionSlotId::FIRST_REMOTE.0);
                    spec.remote_platform = Some(WorkerPlatform {
                        os: WorkerOs::Windows,
                        architecture: WorkerArchitecture::X86_64,
                    });
                }
                &mut spec.parameters
            }
            DurableDelta::AnalysisRecorded { result, .. } => {
                result.profile.revisions.clone_from(&revisions);
                continue;
            }
            _ => continue,
        };
        params.operation = Operation::Convert;
        params.output_target = OutputTarget::SeparateFolder {
            directory: std::env::temp_dir(),
            source_root: None,
        };
    }
    if remote {
        events.push(DurableDelta::RemoteSettled {
            run_id: RunId(id * 2),
        });
    }
    events.push(finish);
    events.push(DurableDelta::QueueItemsRemoved {
        item_ids: vec![QueueItemId(id)],
    });
    Ok(events)
}

#[test]
fn replacing_a_probe_preserves_scrubbed_history_and_interrupted_work() -> Result<()> {
    let (directory, mut store) = history()?;
    store.append_operations(&search(1, false, false)?, true)?;
    let id = ObservationId::Native(RunId(2));
    let original = store.detail(&id)?.ok_or("missing observation")?;
    assert!(original.paths.is_some());
    store.compact_operations(SessionState::Idle, UnixMillis(100))?;

    let second = search(2, true, false)?;
    let interrupt = second
        .iter()
        .position(|delta| matches!(delta, DurableDelta::RemoteSettled { .. }))
        .ok_or("missing settlement")?;
    let (active, tail) = second.split_at(interrupt);
    store.append_operations(active, true)?;
    drop(store);

    let mut store = HistoryStore::open(directory.path())?;
    let interrupted = ready(&mut store)?.state;
    assert!(interrupted.remote_holds.contains(&RunId(4)));
    assert!(interrupted.has_active_item());
    let record = interrupted
        .records
        .values()
        .next()
        .ok_or("missing record")?;
    assert_eq!(record.analyses.len(), 1);
    for (run_id, reusable) in [(RunId(2), false), (RunId(4), true)] {
        let run = interrupted.conversion_runs.get(&run_id).ok_or("lost run")?;
        let result = run.analysis.as_ref().ok_or("lost measurement")?;
        assert_eq!(record.analyses.contains_key(&result.profile), reusable);
    }

    store.append_operations(tail, true)?;
    assert_eq!(store.scrub()?.observations_scrubbed, 2);
    let completed = ready(&mut store)?.state;
    assert!(completed.remote_holds.is_empty());
    assert!(
        completed
            .conversion_runs
            .values()
            .all(|run| run.outcome() == Some(&ItemOutcome::Stopped))
    );
    store.compact_operations(SessionState::Idle, UnixMillis(200))?;
    drop(store);

    let mut store = HistoryStore::open(directory.path())?;
    assert_eq!(ready(&mut store)?.state, completed);
    let scrubbed = store.detail(&id)?.ok_or("lost observation")?;
    assert_eq!(scrubbed.observation, original.observation);
    assert_eq!(scrubbed.paths, None);
    Ok(())
}

const RUNS: u64 = 4096;

#[test]
#[ignore = "repeated search retention workload"]
fn probe_retention() -> Result<()> {
    if let Some(directory) = child_directory()? {
        report_memory()?;
        let start = Instant::now();
        let driver = DriverHandle::start(&directory, directory.join("settings.json"))?;
        let DriverEvent::Snapshot(snapshot) = driver.events().ok_or("missing events")?.recv()?
        else {
            return Err("missing snapshot".into());
        };
        println!("restart {:?}", start.elapsed());
        report_memory()?;
        assert_eq!(snapshot.durable.conversion_runs.len() as u64, RUNS);
        let record = snapshot
            .durable
            .records
            .values()
            .next()
            .ok_or("missing record")?;
        println!(
            "profiles {} record {} snapshot {}",
            record.analyses.len(),
            serde_json::to_vec(record)?.len(),
            serde_json::to_vec(&snapshot)?.len()
        );
        assert_eq!(record.analyses.len(), 1);
        driver.shutdown()?;
        return Ok(());
    }
    for (remote, bundled) in [(false, true), (false, false), (true, true), (true, false)] {
        let (directory, mut store) = history()?;
        for id in 1..=RUNS {
            store.append_operations(&search(id, remote, bundled)?, true)?;
        }
        assert_eq!(store.scrub()?.observations_scrubbed, RUNS);
        drop(store);
        println!("remote={remote} bundled={bundled}");
        fresh_process(directory.path(), "probe_retention")?;
        compact(directory.path())?;
        fresh_process(directory.path(), "probe_retention")?;
    }
    Ok(())
}

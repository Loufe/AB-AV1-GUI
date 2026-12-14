#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]
use support::scenario::{self, MediaScenario, Probe};

pub mod support;

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisActivity, AnalysisDelta, AnalysisFileScan, AnalysisRowEntry, AnalysisScanFailure,
    AnalysisSelection, AnalysisSnapshot, EphemeralDelta, fold_analysis,
};
use crfty_engine::{coordinator::EngineRuntime, driver::DriverEvent};

const FILE_COUNT: usize = 40;
const EVENT_TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn basic_scan_streams_results_with_a_bounded_parallel_probe_pool() -> support::TestResult {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let media_root = fixture.path().join("media");
    fs::create_dir(&media_root)?;
    for index in 0..FILE_COUNT {
        let input = media_root.join(format!("clip-{index:03}.mkv"));
        fs::write(&input, vec![index as u8; 8192])?;
        scenario::set(
            &input,
            &MediaScenario {
                probe: Probe::Concurrent,
                ..MediaScenario::default()
            },
        )?;
    }
    let ffprobe = support::install_contract_tool(fixture.path(), "ffprobe")?;
    let ffmpeg = support::install_contract_tool(fixture.path(), "ffmpeg")?;
    let engine = EngineRuntime::start(support::probe_config(
        fixture.path(),
        ffmpeg,
        ffprobe,
        "analysis-test",
    ))?;
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])?;
    let mut snapshot = AnalysisSnapshot::default();
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
        EVENT_TIMEOUT,
    )?;

    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)?;
    let mut scanned_batches = 0_usize;
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while Instant::now() < deadline {
        let event = match engine.events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("Basic Scan event stream disconnected")
            }
        };
        if let DriverEvent::Ephemeral(EphemeralDelta::Analysis(delta)) = event {
            if matches!(delta, AnalysisDelta::RowsUpserted { .. }) {
                scanned_batches += 1;
            }
            fold_analysis(&mut snapshot, &delta);
        }
        if snapshot.current.as_ref().is_some_and(|current| {
            current.id == generation && current.activity == AnalysisActivity::Ready
        }) {
            break;
        }
    }
    let current = snapshot.current.as_ref().ok_or("Analysis generation")?;
    assert_eq!(current.activity, AnalysisActivity::Ready);
    assert_eq!(
        current
            .rows
            .values()
            .filter(|row| matches!(
                row.entry,
                AnalysisRowEntry::File {
                    scan: AnalysisFileScan::Scanned { .. }
                }
            ))
            .count(),
        FILE_COUNT
    );
    assert!(
        scanned_batches > 1,
        "results must be published incrementally"
    );

    let observed: Vec<usize> = fs::read_to_string(media_root.join("scan-concurrency.log"))?
        .lines()
        .filter_map(|line| line.trim().parse::<usize>().ok())
        .collect();
    assert!(
        observed
            .iter()
            .copied()
            .max()
            .is_some_and(|value| value >= 2)
    );
    assert!(
        observed.iter().all(|value| *value <= 8),
        "observed concurrency: {observed:?}"
    );
    engine.shutdown()?;
    Ok(())
}

#[test]
fn selected_scan_rejects_invalid_ids_and_only_probes_the_requested_files() -> support::TestResult {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let media = fixture.path().join("media");
    fs::create_dir(&media)?;
    for name in ["one.mkv", "two.mkv"] {
        fs::write(media.join(name), vec![1_u8; 8192])?;
    }
    let ffprobe = support::install_contract_tool(fixture.path(), "ffprobe")?;
    let ffmpeg = support::install_contract_tool(fixture.path(), "ffmpeg")?;
    let engine = EngineRuntime::start(support::probe_config(
        fixture.path(),
        ffmpeg,
        ffprobe,
        "analysis-test",
    ))?;
    let generation = engine.commands.begin_analysis_discovery(vec![media])?;
    let mut snapshot = AnalysisSnapshot::default();
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
        EVENT_TIMEOUT,
    )?;
    let file_id = |name: &str| -> support::TestResult<_> {
        Ok(snapshot
            .current
            .as_ref()
            .ok_or("generation")?
            .rows
            .values()
            .find(|row| row.display_name.text == name)
            .ok_or("file row")?
            .id)
    };
    let selected = file_id("one.mkv")?;
    let untouched = file_id("two.mkv")?;
    let scan = |row_ids| {
        engine
            .commands
            .begin_analysis_basic_scan(generation, AnalysisSelection::Selected { row_ids })
    };
    for invalid in [vec![], vec![selected, crfty_core::AnalysisRowId(u64::MAX)]] {
        assert!(matches!(
            scan(invalid),
            Err(crfty_engine::analysis::AnalysisError::Rejected(_))
        ));
    }
    scan(vec![selected, selected])?;
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Ready,
        EVENT_TIMEOUT,
    )?;
    let rows = &snapshot.current.as_ref().ok_or("generation")?.rows;
    assert!(matches!(
        rows.get(&selected).ok_or("selected row")?.entry,
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned { .. }
        }
    ));
    assert!(matches!(
        rows.get(&untouched).ok_or("other row")?.entry,
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Discovered
        }
    ));
    engine.shutdown()?;
    Ok(())
}

#[test]
fn cancelling_basic_scan_drops_queued_work_and_joins_running_probes() -> support::TestResult {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let media_root = fixture.path().join("media");
    fs::create_dir(&media_root)?;
    for index in 0..FILE_COUNT {
        let input = media_root.join(format!("clip-{index:03}.mkv"));
        fs::write(&input, vec![index as u8; 8192])?;
        scenario::set(
            &input,
            &MediaScenario {
                probe: Probe::Concurrent,
                ..MediaScenario::default()
            },
        )?;
    }
    let ffprobe = support::install_contract_tool(fixture.path(), "ffprobe")?;
    let ffmpeg = support::install_contract_tool(fixture.path(), "ffmpeg")?;
    let engine = EngineRuntime::start(support::probe_config(
        fixture.path(),
        ffmpeg,
        ffprobe,
        "analysis-test",
    ))?;
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])?;
    let mut snapshot = AnalysisSnapshot::default();
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
        EVENT_TIMEOUT,
    )?;
    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)?;
    wait_for_probe_marker(&media_root);
    engine.commands.cancel_analysis(generation)?;
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Cancelled,
        EVENT_TIMEOUT,
    )?;
    engine.commands.cancel_analysis(generation)?;
    let replacement_root = fixture.path().join("replacement");
    fs::create_dir(&replacement_root)?;
    fs::write(replacement_root.join("current.mkv"), b"replacement")?;
    let replacement = engine
        .commands
        .begin_analysis_discovery(vec![replacement_root])?;
    assert!(matches!(
        engine.commands.cancel_analysis(generation),
        Err(crfty_engine::analysis::AnalysisError::Rejected(reason)) if reason.contains("stale")
    ));
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        replacement,
        AnalysisActivity::Discovered,
        EVENT_TIMEOUT,
    )?;
    engine.shutdown()?;
    let completed = fs::read_to_string(media_root.join("scan-concurrency.log"))?
        .lines()
        .count();
    assert!(completed < FILE_COUNT, "queued work must be discarded");
    Ok(())
}

#[test]
fn probe_failures_are_typed_scrubbed_and_do_not_abort_other_files() -> support::TestResult {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let media_root = fixture.path().join("private-media-sensitive-directory");
    fs::create_dir(&media_root)?;
    for (name, probe) in [
        ("good.mkv", Probe::Pass),
        ("reject-noisy.mkv", Probe::RejectNoisy),
        ("invalid-probe.mkv", Probe::Invalid),
        ("oversized-probe.mkv", Probe::Oversized),
        ("disappearing.mkv", Probe::Pass),
    ] {
        let input = media_root.join(name);
        fs::write(&input, vec![1_u8; 8192])?;
        scenario::set(
            &input,
            &MediaScenario {
                probe,
                ..MediaScenario::default()
            },
        )?;
    }
    let ffprobe = support::install_contract_tool(fixture.path(), "ffprobe")?;
    let ffmpeg = support::install_contract_tool(fixture.path(), "ffmpeg")?;
    let engine = EngineRuntime::start(support::probe_config(
        fixture.path(),
        ffmpeg,
        ffprobe,
        "analysis-test",
    ))?;
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])?;
    let mut snapshot = AnalysisSnapshot::default();
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
        EVENT_TIMEOUT,
    )?;
    fs::remove_file(media_root.join("disappearing.mkv"))?;
    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)?;
    support::wait_for_activity(
        &engine.events,
        &mut snapshot,
        generation,
        AnalysisActivity::Ready,
        EVENT_TIMEOUT,
    )?;
    let current = snapshot.current.as_ref().ok_or("Analysis generation")?;
    let scan = |name| -> support::TestResult<_> {
        let row = current
            .rows
            .values()
            .find(|row| row.display_name.text == name)
            .ok_or("media row")?;
        match &row.entry {
            AnalysisRowEntry::File { scan } => Ok(scan),
            other => panic!("unexpected media row state: {other:?}"),
        }
    };
    assert!(matches!(
        scan("good.mkv")?,
        AnalysisFileScan::Scanned { .. }
    ));
    assert!(matches!(
        scan("disappearing.mkv")?,
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::Missing
        }
    ));
    assert!(matches!(
        scan("reject-noisy.mkv")?,
        AnalysisFileScan::Failed { failure: AnalysisScanFailure::Rejected { diagnostic } }
            if diagnostic.truncated
                && diagnostic.text.contains("fixture rejected <media>")
                && !diagnostic.text.contains("sensitive-directory")
                && !diagnostic.text.contains("reject-noisy.mkv")
    ));
    assert!(matches!(
        scan("invalid-probe.mkv")?,
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::InvalidOutput { diagnostic, .. },
        } if !diagnostic.truncated && diagnostic.text.contains("broken metadata for <input>")
    ));
    assert!(matches!(
        scan("oversized-probe.mkv")?,
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::InvalidOutput { detail, diagnostic },
        } if detail.contains("capture limit") && diagnostic.text.contains("oversized metadata for <input>")
    ));
    engine.shutdown()?;
    Ok(())
}

fn wait_for_probe_marker(directory: &Path) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while Instant::now() < deadline {
        if fs::read_dir(directory).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".scan-active-")
            })
        }) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("ffprobe fixture never started");
}

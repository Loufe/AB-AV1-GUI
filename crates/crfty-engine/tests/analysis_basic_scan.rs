#![forbid(unsafe_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisActivity, AnalysisDelta, AnalysisFileScan, AnalysisProfile, AnalysisRowEntry,
    AnalysisScanFailure, AnalysisSelection, AnalysisSnapshot, EphemeralDelta, ExecutionSettings,
    LocatedTool, LocatedTools, ToolRevisions, ToolSource, fold_analysis,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, FixedTools, ToolsConfig},
    driver::DriverEvent,
};

const FILE_COUNT: usize = 40;
const EVENT_TIMEOUT: Duration = Duration::from_secs(15);
static ENGINE_TEST_GATE: Mutex<()> = Mutex::new(());

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn basic_scan_streams_results_with_a_bounded_parallel_probe_pool() {
    let _gate = ENGINE_TEST_GATE.lock().expect("engine test gate");
    let fixture = tempfile::tempdir().expect("fixture directory");
    let media_root = fixture.path().join("media");
    fs::create_dir(&media_root).expect("media directory");
    for index in 0..FILE_COUNT {
        fs::write(
            media_root.join(format!("slow-{index:03}.mkv")),
            vec![index as u8; 8192],
        )
        .expect("media fixture");
    }
    let ffprobe = copy_as_tool(fixture.path(), "ffprobe");
    let ffmpeg = copy_as_tool(fixture.path(), "ffmpeg");
    let engine = EngineRuntime::start(config(fixture.path(), ffmpeg, ffprobe)).expect("engine");
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])
        .expect("begin discovery");
    let mut snapshot = AnalysisSnapshot::default();
    wait_for_activity(
        &engine,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
    );

    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)
        .expect("begin Basic Scan");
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
    let current = snapshot.current.as_ref().expect("Analysis generation");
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

    let observed: Vec<usize> = fs::read_to_string(media_root.join("scan-concurrency.log"))
        .expect("concurrency log")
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
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn selected_scan_rejects_invalid_ids_and_only_probes_the_requested_files() {
    let _gate = ENGINE_TEST_GATE.lock().expect("engine test gate");
    let fixture = tempfile::tempdir().expect("fixture directory");
    let media = fixture.path().join("media");
    fs::create_dir(&media).expect("media directory");
    for name in ["one.mkv", "two.mkv"] {
        fs::write(media.join(name), vec![1_u8; 8192]).expect("media fixture");
    }
    let ffprobe = copy_as_tool(fixture.path(), "ffprobe");
    let ffmpeg = copy_as_tool(fixture.path(), "ffmpeg");
    let engine = EngineRuntime::start(config(fixture.path(), ffmpeg, ffprobe)).expect("engine");
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media])
        .expect("begin discovery");
    let mut snapshot = AnalysisSnapshot::default();
    wait_for_activity(
        &engine,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
    );
    let file_id = |name: &str| {
        snapshot
            .current
            .as_ref()
            .expect("generation")
            .rows
            .values()
            .find(|row| row.display_name.text == name)
            .expect("file row")
            .id
    };
    let selected = file_id("one.mkv");
    let untouched = file_id("two.mkv");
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
    scan(vec![selected, selected]).expect("begin selected scan");
    wait_for_activity(&engine, &mut snapshot, generation, AnalysisActivity::Ready);
    let rows = &snapshot.current.as_ref().expect("generation").rows;
    assert!(matches!(
        rows.get(&selected).expect("selected row").entry,
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned { .. }
        }
    ));
    assert!(matches!(
        rows.get(&untouched).expect("other row").entry,
        AnalysisRowEntry::File {
            scan: AnalysisFileScan::Discovered
        }
    ));
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn cancelling_basic_scan_drops_queued_work_and_joins_running_probes() {
    let _gate = ENGINE_TEST_GATE.lock().expect("engine test gate");
    let fixture = tempfile::tempdir().expect("fixture directory");
    let media_root = fixture.path().join("media");
    fs::create_dir(&media_root).expect("media directory");
    for index in 0..FILE_COUNT {
        fs::write(
            media_root.join(format!("slow-{index:03}.mkv")),
            vec![index as u8; 8192],
        )
        .expect("media fixture");
    }
    let ffprobe = copy_as_tool(fixture.path(), "ffprobe");
    let ffmpeg = copy_as_tool(fixture.path(), "ffmpeg");
    let engine = EngineRuntime::start(config(fixture.path(), ffmpeg, ffprobe)).expect("engine");
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])
        .expect("begin discovery");
    let mut snapshot = AnalysisSnapshot::default();
    wait_for_activity(
        &engine,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
    );
    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)
        .expect("begin Basic Scan");
    wait_for_probe_marker(&media_root);
    engine
        .commands
        .cancel_analysis(generation)
        .expect("cancel Basic Scan");
    wait_for_activity(
        &engine,
        &mut snapshot,
        generation,
        AnalysisActivity::Cancelled,
    );
    engine
        .commands
        .cancel_analysis(generation)
        .expect("repeat cancellation");
    let replacement_root = fixture.path().join("replacement");
    fs::create_dir(&replacement_root).expect("replacement root");
    fs::write(replacement_root.join("current.mkv"), b"replacement").expect("replacement media");
    let replacement = engine
        .commands
        .begin_analysis_discovery(vec![replacement_root])
        .expect("replace cancelled generation");
    assert!(matches!(
        engine.commands.cancel_analysis(generation),
        Err(crfty_engine::analysis::AnalysisError::Rejected(reason)) if reason.contains("stale")
    ));
    wait_for_activity(
        &engine,
        &mut snapshot,
        replacement,
        AnalysisActivity::Discovered,
    );
    engine.shutdown().expect("engine shutdown");
    let completed = fs::read_to_string(media_root.join("scan-concurrency.log"))
        .expect("concurrency log")
        .lines()
        .count();
    assert!(completed < FILE_COUNT, "queued work must be discarded");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn probe_failures_are_typed_scrubbed_and_do_not_abort_other_files() {
    let _gate = ENGINE_TEST_GATE.lock().expect("engine test gate");
    let fixture = tempfile::tempdir().expect("fixture directory");
    let media_root = fixture.path().join("private-media-sensitive-directory");
    fs::create_dir(&media_root).expect("media directory");
    for name in [
        "good.mkv",
        "reject-noisy.mkv",
        "invalid-probe.mkv",
        "oversized-probe.mkv",
        "disappearing.mkv",
    ] {
        fs::write(media_root.join(name), vec![1_u8; 8192]).expect("media fixture");
    }
    let ffprobe = copy_as_tool(fixture.path(), "ffprobe");
    let ffmpeg = copy_as_tool(fixture.path(), "ffmpeg");
    let engine = EngineRuntime::start(config(fixture.path(), ffmpeg, ffprobe)).expect("engine");
    let generation = engine
        .commands
        .begin_analysis_discovery(vec![media_root.clone()])
        .expect("begin discovery");
    let mut snapshot = AnalysisSnapshot::default();
    wait_for_activity(
        &engine,
        &mut snapshot,
        generation,
        AnalysisActivity::Discovered,
    );
    fs::remove_file(media_root.join("disappearing.mkv")).expect("remove discovered fixture");
    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)
        .expect("begin Basic Scan");
    wait_for_activity(&engine, &mut snapshot, generation, AnalysisActivity::Ready);
    let current = snapshot.current.as_ref().expect("Analysis generation");
    let scan = |name| {
        let row = current
            .rows
            .values()
            .find(|row| row.display_name.text == name)
            .expect("media row");
        match &row.entry {
            AnalysisRowEntry::File { scan } => scan,
            other => panic!("unexpected media row state: {other:?}"),
        }
    };
    assert!(matches!(scan("good.mkv"), AnalysisFileScan::Scanned { .. }));
    assert!(matches!(
        scan("disappearing.mkv"),
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::Missing
        }
    ));
    assert!(matches!(
        scan("reject-noisy.mkv"),
        AnalysisFileScan::Failed { failure: AnalysisScanFailure::Rejected { diagnostic } }
            if diagnostic.truncated
                && diagnostic.text.contains("fixture rejected <media>")
                && !diagnostic.text.contains("sensitive-directory")
                && !diagnostic.text.contains("reject-noisy.mkv")
    ));
    assert!(matches!(
        scan("invalid-probe.mkv"),
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::InvalidOutput { diagnostic, .. },
        } if !diagnostic.truncated && diagnostic.text.contains("broken metadata for <input>")
    ));
    assert!(matches!(
        scan("oversized-probe.mkv"),
        AnalysisFileScan::Failed {
            failure: AnalysisScanFailure::InvalidOutput { detail, diagnostic },
        } if detail.contains("capture limit") && diagnostic.text.contains("oversized metadata for <input>")
    ));
    engine.shutdown().expect("engine shutdown");
}

fn wait_for_activity(
    engine: &EngineRuntime,
    snapshot: &mut AnalysisSnapshot,
    generation: crfty_core::AnalysisGenerationId,
    activity: AnalysisActivity,
) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while Instant::now() < deadline {
        let event = match engine.events.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("Analysis event stream disconnected")
            }
        };
        if let DriverEvent::Ephemeral(EphemeralDelta::Analysis(delta)) = event {
            fold_analysis(snapshot, &delta);
        }
        if snapshot
            .current
            .as_ref()
            .is_some_and(|current| current.id == generation && current.activity == activity)
        {
            return;
        }
    }
    panic!("Analysis activity did not reach {activity:?}");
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

#[expect(clippy::expect_used, reason = "fixture setup")]
fn copy_as_tool(directory: &Path, name: &str) -> PathBuf {
    let extension = std::env::consts::EXE_EXTENSION;
    let file_name = if extension.is_empty() {
        name.to_owned()
    } else {
        format!("{name}.{extension}")
    };
    let destination = directory.join(file_name);
    fs::copy(
        PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
        &destination,
    )
    .expect("copy fake tool");
    destination
}

fn config(directory: &Path, ffmpeg: PathBuf, ffprobe: PathBuf) -> EngineConfig {
    let revisions = ToolRevisions {
        ab_av1: "analysis-test".to_owned(),
        ffmpeg: "analysis-test".to_owned(),
        encoder: "analysis-test".to_owned(),
    };
    let profile = AnalysisProfile::production();
    EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: ToolsConfig::Fixed(FixedTools {
            tools: LocatedTools {
                ab_av1: (LocatedTool {
                    source: ToolSource::Environment,
                    path: ffmpeg.clone(),
                })
                .clone(),
                ffmpeg: LocatedTool {
                    source: ToolSource::Environment,
                    path: ffmpeg.clone(),
                },
                ffprobe: LocatedTool {
                    source: ToolSource::Environment,
                    path: ffprobe,
                },
            },
            revisions,
            hardware_decoders: std::collections::BTreeSet::new(),
        }),
        execution: ExecutionSettings::production(profile, false),
    }
}

#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]

pub mod support;

use support::scenario::ENCODED_MEDIA;

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisIntent, AppState, ArtifactIdentity, AudioCodec, AudioStreamMeta, ClaimId, Command,
    ContentKey, DestructiveIdentity, DurableDelta, DurableState, EphemeralDelta, ExecutionSettings,
    FailureFacts, FailureKind, FileSystemId, FileTimeNs, ItemOutcome, JobPhase, JobProgress,
    MediaContainer, MediaObservation, Operation, OutputDelta, OutputTarget, OverwriteDecision,
    PathBinding, PathHash, Preparation, PrepareCommand, QueueAddRequest, QueueCommand, QueueItemId,
    Replacement, ResourceFacts, RunId, SessionCommand, SessionState, Settings, SettingsCommand,
    SuccessReply, SystemCommand, Telemetry, ToolSource, UnixMillis, VideoCodec, VideoMeta,
    WorkerCommand, apply_with_resources, fold, replay,
};
use crfty_engine::{
    coordinator::{
        EngineConfig, EngineOptions, EngineRuntime, EngineStartError,
        PUBLIC_EVENT_CHANNEL_CAPACITY, SleepPolicy, ToolsConfig,
    },
    driver::{CommandError, DriverEvent, DriverHandle},
    history_store::{Direction, HistoryStore, OperationalState, Order, OutcomeClass, PageRequest},
    job::CancellationSource,
    libraries::Libraries,
    media::{MediaError, MediaInspector},
    output::{ArtifactInspector, FixtureByteInspector, OutputError, OutputManager},
    process_supervisor::BoundedOutput,
    tools::MediaTools,
};

use support::journal::{self, Placement, RunJournal};
use support::{fixture_analysis, fixture_available};

#[path = "support/concurrent_runs.rs"]
mod concurrent_runs;

fn fixture_tools(media: MediaTools) -> ToolsConfig {
    support::fixtures::fixed_tools(media, ToolSource::SearchPath, "fixture", [])
}

fn add(name: &str) -> Command {
    add_input(PathBuf::from(name))
}

fn add_input(input: PathBuf) -> Command {
    Command::AddToQueue {
        requests: vec![support::fixtures::conversion(input, OutputTarget::Replace)],
    }
}

#[cfg(unix)]
#[test]
fn an_unpersistable_edit_leaves_the_driver_available() -> support::TestResult {
    use std::os::unix::ffi::OsStringExt;
    let directory = support::temp_dir("queue-path")?;
    let path = directory.path();
    let driver = DriverHandle::start(path, path.join("config.json"))?;
    driver.commands.submit(add("clip.mkv"))?;
    let reply = driver.commands.submit_queue(QueueCommand::Edit {
        item_id: QueueItemId(1),
        patch: crfty_core::QueueItemEdit {
            output_target: Some(OutputTarget::SeparateFolder {
                directory: std::ffi::OsString::from_vec(vec![0xff]).into(),
                source_root: None,
            }),
            ..Default::default()
        },
    });
    assert!(matches!(reply, Err(CommandError::Rejected { .. })));
    driver.commands.submit_queue(QueueCommand::Clear)?;
    driver.shutdown()?;
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn data_lock_makes_a_second_driver_start_fail_as_already_running() {
    let directory = support::temp_dir("data-lock").expect("temporary directory");
    let path = directory.path();
    let config_path = directory.path().join("config.json");
    let driver = DriverHandle::start(path, &config_path).expect("first driver");
    let second = DriverHandle::start(path, &config_path);
    assert!(matches!(
        second,
        Err(EngineStartError::AlreadyRunning { .. })
    ));
    driver.shutdown().expect("driver shutdown");
    // Releasing the lock is what admits the next instance.
    let restarted = DriverHandle::start(path, &config_path).expect("restart after shutdown");
    restarted.shutdown().expect("restart shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn damaged_operations_preserve_history_and_reject_mutation() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("degraded").expect("temporary directory");
    let config_path = directory.path().join("config.json");
    let driver = DriverHandle::start(directory.path(), &config_path).expect("driver");
    driver
        .commands
        .submit(add("synthetic.mkv"))
        .expect("queue item");
    driver.shutdown().expect("shutdown");

    let mut store = HistoryStore::open(directory.path()).expect("store");
    let observation: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../crfty-core/tests/fixtures/observations/native/valid/failed_before_source_identified.json"
    ))
    .expect("synthetic observation");
    let id = crfty_core::ObservationId::Native(observation.run_id);
    store
        .record(
            crfty_core::Observation::Native(Box::new(observation)),
            None,
            false,
        )
        .expect("seed History");
    drop(store);

    damage_operational_records(directory.path());
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path,
        tools: ToolsConfig::Discover(Default::default()),
        execution: ExecutionSettings::default(),
    })
    .expect("start degraded engine");

    assert!(matches!(
        engine.events.recv().expect("snapshot"),
        DriverEvent::Snapshot(_)
    ));
    assert!(matches!(
        engine.events.recv().expect("degraded status"),
        DriverEvent::Degraded(reason) if reason.contains("operational row")
    ));
    assert!(matches!(
        engine.commands.submit_queue(QueueCommand::Clear),
        Err(CommandError::Rejected { .. })
    ));
    let page = engine
        .history_reader()
        .browse(PageRequest {
            order: Order::Date,
            direction: Direction::Descending,
            outcomes: Some(BTreeSet::from([OutcomeClass::Failed])),
            search: None,
            after: None,
            limit: 1,
        })
        .expect("read-only History");
    assert_eq!(
        page.entries.first().map(|entry| entry.observation.id()),
        Some(id.clone()),
    );
    engine.shutdown().expect("shutdown");

    let mut store = HistoryStore::open(directory.path()).expect("reopen store");
    assert!(matches!(
        store.operations().expect("operational status"),
        OperationalState::Unavailable { .. }
    ));
    assert!(store.detail(&id).expect("History detail").is_some());
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn damage_operational_records(directory: &Path) {
    let database = rusqlite::Connection::open(directory.join("history.db")).expect("database");
    let changed = database
        .execute(
            "UPDATE operational_log SET record=? WHERE seq=(SELECT max(seq) FROM operational_log)",
            [b"malformed".as_slice()],
        )
        .expect("damage a synthetic operational row");
    assert_eq!(changed, 1);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn crash_sentinel_reports_an_abnormal_previous_run_and_only_that_run() {
    let directory = support::temp_dir("sentinel").expect("temporary directory");
    let path = directory.path();
    let config_path = directory.path().join("config.json");
    let sentinel_path = directory
        .path()
        .join(crfty_engine::sentinel::SENTINEL_FILE_NAME);

    // First boot on a clean directory: no report; the sentinel exists while
    // running and is gone after a clean shutdown.
    let driver = DriverHandle::start(path, &config_path).expect("driver");
    assert!(matches!(
        driver
            .events()
            .expect("event receiver")
            .recv()
            .expect("snapshot"),
        DriverEvent::Snapshot(_)
    ));
    assert!(sentinel_path.exists());
    // The report is emitted before any command processing, so a processed
    // command proves its absence: the next event is the command's, not a
    // stale AbnormalShutdown.
    let reply = driver
        .commands
        .submit(add("video-1.mkv"))
        .expect("driver reply");
    assert!(matches!(reply, SuccessReply::QueueAdded(summary) if summary.added == 1));
    assert!(matches!(
        driver
            .events()
            .expect("event receiver")
            .recv()
            .expect("first post-snapshot event"),
        DriverEvent::Durable(DurableDelta::QueueAdded { .. })
    ));
    driver.shutdown().expect("driver shutdown");
    assert!(!sentinel_path.exists());

    // A crash: the previous process died with its sentinel still armed.
    fs::write(&sentinel_path, b"crfty 0.0.0 pid 0\n").expect("leftover sentinel");
    let recovered = DriverHandle::start(path, &config_path).expect("driver after crash");
    assert!(matches!(
        recovered
            .events()
            .expect("event receiver")
            .recv()
            .expect("snapshot"),
        DriverEvent::Snapshot(_)
    ));
    assert!(matches!(
        recovered
            .events()
            .expect("event receiver")
            .recv()
            .expect("abnormal-shutdown report"),
        DriverEvent::AbnormalShutdown
    ));
    recovered
        .shutdown()
        .expect("clean shutdown after crash boot");
    // The report is boot-scoped: the clean shutdown disarmed the sentinel,
    // so the next start reports nothing.
    assert!(!sentinel_path.exists());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn driver_persists_before_emitting_and_replays_after_restart() {
    let directory = support::temp_dir("driver").expect("temporary directory");
    let path = directory.path();
    let config_path = directory.path().join("config.json");
    let driver = DriverHandle::start(path, &config_path).expect("driver");
    assert!(matches!(
        driver
            .events()
            .expect("event receiver")
            .recv()
            .expect("snapshot"),
        DriverEvent::Snapshot(_)
    ));
    let reply = driver
        .commands
        .submit(add("video-1.mkv"))
        .expect("driver reply");
    assert!(matches!(reply, SuccessReply::QueueAdded(summary) if summary.added == 1));
    assert!(matches!(
        driver
            .events()
            .expect("event receiver")
            .recv()
            .expect("durable event"),
        DriverEvent::Durable(DurableDelta::QueueAdded { .. })
    ));
    driver.shutdown().expect("driver shutdown");

    let restarted = DriverHandle::start(path, &config_path).expect("restarted driver");
    let DriverEvent::Snapshot(snapshot) = restarted
        .events()
        .expect("event receiver")
        .recv()
        .expect("replayed snapshot")
    else {
        panic!("expected replayed snapshot");
    };
    assert_eq!(snapshot.durable.queue.len(), 1);
    assert_eq!(
        snapshot
            .durable
            .queue
            .first()
            .expect("replayed queue item")
            .id,
        QueueItemId(1)
    );
    restarted.shutdown().expect("restarted shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn driver_persists_settings_and_restores_them_after_restart() {
    let directory = support::temp_dir("driver-settings").expect("temporary directory");
    let data_dir = directory.path();
    let config_path = directory.path().join("config.json");
    let driver = DriverHandle::start(data_dir, &config_path).expect("driver");
    let _snapshot = driver
        .events()
        .expect("event receiver")
        .recv()
        .expect("initial snapshot");
    let settings = Settings {
        hardware_decode: false,
        ..Settings::default()
    };
    assert_eq!(
        driver
            .commands
            .submit(Command::Settings(SettingsCommand::Set {
                settings: settings.clone(),
            }))
            .expect("settings reply"),
        SuccessReply::Accepted
    );
    assert!(matches!(
        driver
            .events()
            .expect("event receiver")
            .recv()
            .expect("config event"),
        DriverEvent::Config(crfty_core::ConfigDelta::SettingsChanged {
            settings: persisted,
        }) if persisted == settings
    ));
    driver.shutdown().expect("driver shutdown");

    let restarted = DriverHandle::start(data_dir, &config_path).expect("restarted driver");
    let DriverEvent::Snapshot(snapshot) = restarted
        .events()
        .expect("event receiver")
        .recv()
        .expect("restarted snapshot")
    else {
        panic!("expected restarted snapshot");
    };
    assert_eq!(snapshot.settings, settings);
    restarted.shutdown().expect("restarted shutdown");
}

fn synthetic_media_observation() -> MediaObservation {
    MediaObservation {
        observed_at: crfty_core::UnixMillis(10),
        changed_ns: None,
        path_hash: PathHash("path-imported-movie".to_owned()),
        binding: PathBinding {
            identity: DestructiveIdentity {
                file_id: FileSystemId::Unix {
                    device: 1,
                    inode: 10,
                },
                size: 10_000,
                modified_ns: Some(FileTimeNs(1)),
            },
            content_key: ContentKey("imported-movie".to_owned()),
        },
        metadata: VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 10_000,
            audio: vec![AudioStreamMeta {
                codec: Some(AudioCodec::Aac),
                channels: Some(2),
                ..Default::default()
            }],
            subtitle_count: 0,
        },
    }
}

const IMPORT_JSON: &str = r#"{"import_version":2,"records":[
    {"record_key":"0123456789abcdef","status":"converted","size":1000,"output_size":300,"path":"/synthetic/video.mkv"},
    {"record_key":"1123456789abcdef","status":"analyzed"},
    {"record_key":"0123456789abcdef","status":"converted","size":1000,"output_size":300},
    {"record_key":"0123456789abcdef","status":"converted","size":1000,"output_size":301}
]}"#;

fn import_config(path: &Path) -> EngineConfig {
    EngineConfig {
        data_dir: path.to_owned(),
        config_path: path.join("config.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: ExecutionSettings::default(),
    }
}

#[test]
fn imported_statistics_count_each_key_across_read_pages() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    let file = path.join("multi-page.json");
    let records: Vec<_> = (0..401)
        .map(|id| {
            serde_json::json!({
                "record_key": format!("{id:016x}"),
                "status": "analyzed"
            })
        })
        .collect();
    fs::write(
        &file,
        serde_json::to_vec(&serde_json::json!({"import_version":2,"records":records}))?,
    )?;
    let engine = EngineRuntime::start(import_config(path))?;
    for inserted in [401, 0] {
        let report = engine
            .commands
            .import_history(&file)
            .map_err(|error| format!("{error:?}"))?;
        assert_eq!(report.inserted, inserted);
        let imported = engine
            .commands
            .read_statistics(0)?
            .imported
            .ok_or("missing imported statistics")?;
        assert_eq!(imported.imported_analyzed, 401);
    }
    engine.shutdown()?;
    Ok(())
}

#[test]
fn keyed_import_commits_separately_and_never_restores_scrubbed_paths()
-> Result<(), Box<dyn std::error::Error>> {
    use crfty_engine::coordinator::ImportFailure;
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    let file = path.join("history-import.json");
    let start = || EngineRuntime::start(import_config(path));
    let engine = start()?;
    let mut settings = Settings::default();
    settings.privacy.anonymize_history = false;
    engine.commands.submit_settings(SettingsCommand::Set {
        settings: settings.clone(),
    })?;
    for invalid in [
        IMPORT_JSON.replace("1123456789abcdef", "invalid"),
        IMPORT_JSON.replace(
            r#""status":"analyzed""#,
            r#""status":"analyzed","video_codec":"/synthetic/leak.mkv""#,
        ),
    ] {
        fs::write(&file, invalid)?;
        assert!(matches!(
            engine.commands.import_history(&file),
            Err(ImportFailure::Invalid(_))
        ));
        assert!(engine.commands.read_statistics(0)?.imported.is_none());
    }
    fs::write(&file, IMPORT_JSON)?;
    let report = engine
        .commands
        .import_history(&file)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        (report.inserted, report.duplicates, report.conflicts.len()),
        (2, 1, 1)
    );
    while !matches!(
        engine.events.recv_timeout(Duration::from_secs(3))?,
        DriverEvent::HistoryChanged
    ) {}
    let page = |engine: &EngineRuntime| {
        engine.history_reader().browse(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: None,
            search: None,
            after: None,
            limit: 50,
        })
    };
    let mut recorded = page(&engine)?;
    assert_eq!(
        recorded
            .entries
            .iter()
            .filter(|row| row.paths.is_some())
            .count(),
        1
    );
    let statistics = engine.commands.read_statistics(0)?;
    assert_eq!(statistics.native.converted_files, 0);
    let imported = statistics.imported.ok_or("missing imported statistics")?;
    assert_eq!(
        (
            imported.converted_files,
            imported.imported_analyzed,
            imported.total_reduction_bytes
        ),
        (1, 1, 700)
    );
    assert_eq!(imported.first_epoch_day, None);
    assert_eq!(engine.commands.scrub_history()?.observations_scrubbed, 1);
    while !matches!(
        engine.events.recv_timeout(Duration::from_secs(3))?,
        DriverEvent::HistoryChanged
    ) {}
    let scrubbed = page(&engine)?;
    assert_eq!(scrubbed.revision, recorded.revision + 1);
    recorded.entries.iter_mut().for_each(|row| row.paths = None);
    assert_eq!(scrubbed.entries, recorded.entries);
    assert_eq!(engine.commands.scrub_history()?.observations_scrubbed, 0);
    assert_eq!(page(&engine)?.revision, scrubbed.revision);
    engine.shutdown()?;
    let engine = start()?;
    assert_eq!(page(&engine)?.entries, scrubbed.entries);
    assert_eq!(page(&engine)?.revision, scrubbed.revision);
    let report = engine
        .commands
        .import_history(&file)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(
        (report.inserted, report.duplicates, report.conflicts.len()),
        (0, 3, 1)
    );
    assert_eq!(page(&engine)?.entries, scrubbed.entries);
    assert_eq!(page(&engine)?.revision, scrubbed.revision);
    settings.privacy.anonymize_history = true;
    engine.commands.submit_settings(SettingsCommand::Set {
        settings: settings.clone(),
    })?;
    let config = path.join("config.json");
    let saved = path.join("saved-config.json");
    fs::rename(&config, &saved)?;
    fs::create_dir(&config)?;
    settings.privacy.anonymize_history = false;
    assert!(matches!(
        engine
            .commands
            .submit_settings(SettingsCommand::Set { settings }),
        Err(CommandError::Rejected { .. })
    ));
    fs::remove_dir(&config)?;
    fs::rename(saved, config)?;
    fs::write(
        &file,
        IMPORT_JSON.replace("0123456789abcdef", "2123456789abcdef"),
    )?;
    let report = engine
        .commands
        .import_history(&file)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(report.inserted, 1);
    let final_page = page(&engine)?;
    assert_eq!(final_page.matched, 3);
    assert!(final_page.entries.iter().all(|row| row.paths.is_none()));
    engine.shutdown()?;
    let engine = start()?;
    assert_eq!(page(&engine)?.entries, final_page.entries);
    assert_eq!(page(&engine)?.revision, final_page.revision);
    engine.shutdown()?;
    Ok(())
}

#[test]
fn damaged_journal_allows_privacy_edits_and_scrub_but_rejects_other_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    let file = path.join("import.json");
    fs::write(&file, IMPORT_JSON)?;
    let engine = EngineRuntime::start(import_config(path))?;
    engine
        .commands
        .import_history(&file)
        .map_err(|error| format!("{error:?}"))?;
    engine.shutdown()?;
    let driver = DriverHandle::start(path, path.join("config.json"))?;
    driver.commands.submit(add("synthetic.mkv"))?;
    driver.shutdown()?;
    damage_operational_records(path);

    let start = || EngineRuntime::start(import_config(path));
    let engine = start()?;
    let commands = &engine.commands;
    let mut settings = commands.read_settings()?;
    settings.privacy.anonymize_history = true;
    settings.privacy.anonymize_logs = true;
    let mut mixed = settings.clone();
    mixed.hardware_decode = !mixed.hardware_decode;
    mixed.log_folder = Some(path.join("other"));
    for change in [
        SettingsCommand::Set {
            settings: mixed.clone(),
        },
        SettingsCommand::SetPreferences { settings: mixed },
        SettingsCommand::SetToolPath {
            tool: crfty_core::MediaTool::Ffprobe,
            path: None,
        },
    ] {
        assert!(matches!(
            commands.submit_settings(change),
            Err(CommandError::Rejected { .. })
        ));
    }
    assert_eq!(commands.read_settings()?, Settings::default());
    commands.submit_settings(SettingsCommand::SetPrivacy {
        privacy: settings.privacy.clone(),
    })?;
    assert_eq!(commands.read_settings()?, settings);
    assert!(matches!(
        commands.import_history(&file),
        Err(crfty_engine::coordinator::ImportFailure::Unavailable)
    ));

    let before = commands.read_statistics(0)?;
    assert_eq!(commands.scrub_history()?.observations_scrubbed, 1);
    assert_eq!(commands.scrub_history()?.observations_scrubbed, 0);
    while !matches!(
        engine.events.recv_timeout(Duration::from_secs(3))?,
        DriverEvent::HistoryChanged
    ) {}
    assert_eq!(commands.read_statistics(0)?, before);
    engine.shutdown()?;

    let reopened = start()?;
    assert_eq!(reopened.commands.read_settings()?, settings);
    assert_eq!(reopened.commands.scrub_history()?.observations_scrubbed, 0);
    assert!(matches!(
        reopened.commands.submit_queue(QueueCommand::Clear),
        Err(CommandError::Rejected { .. })
    ));
    reopened.shutdown()?;
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn telemetry_pressure_coalesces_and_terminal_value_wins() {
    let directory = support::temp_dir("telemetry").expect("temporary directory");
    let path = directory.path();
    let driver = DriverHandle::start(path, directory.path().join("config.json")).expect("driver");
    let _snapshot = driver
        .events()
        .expect("event receiver")
        .recv()
        .expect("snapshot");
    assert_eq!(
        driver
            .commands
            .submit(add("video-1.mkv"))
            .expect("add reply"),
        SuccessReply::QueueAdded(crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        })
    );
    assert_eq!(
        driver
            .commands
            .submit(Command::System(SystemCommand::ToolsDiscovered {
                availability: fixture_available(),
            }))
            .expect("discovery reply"),
        SuccessReply::Accepted
    );
    assert_eq!(
        driver
            .commands
            .submit(Command::Session(SessionCommand::Start))
            .expect("start reply"),
        SuccessReply::Accepted
    );
    assert!(matches!(
        driver
            .commands
            .submit(Command::ReserveNext(Default::default()))
            .expect("reservation reply"),
        SuccessReply::Reserved(Some(_))
    ));
    assert!(matches!(
        driver
            .commands
            .submit(Command::Prepare(PrepareCommand::Local {
                slot: crfty_core::ExecutionSlotId::LOCAL,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                observation: None,
            }))
            .expect("preparation reply"),
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    for sequence in 0..100_000 {
        driver.commands.publish_telemetry(Telemetry {
            run_id: RunId(2),
            sequence,
            phase: JobPhase::Encoding,
            progress: JobProgress::OutputPositionMs(sequence),
            fps_centi: None,
            eta_ms: None,
        });
    }
    std::thread::sleep(Duration::from_millis(30));
    let terminal_sequence = 100_001;
    assert_eq!(
        driver
            .commands
            .submit(Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
                final_telemetry: Some(Telemetry {
                    run_id: RunId(2),
                    sequence: terminal_sequence,
                    phase: JobPhase::Finalizing,
                    progress: JobProgress::OutputPositionMs(100),
                    fps_centi: None,
                    eta_ms: None,
                }),
            }))
            .expect("terminal reply"),
        SuccessReply::Accepted
    );
    let mut maximum = 0;
    while let Ok(event) = driver.events().expect("event receiver").try_recv() {
        if let DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update)) = event {
            maximum = maximum.max(update.sequence);
        }
    }
    assert_eq!(maximum, terminal_sequence);
    driver.shutdown().expect("driver shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn terminal_publishes_final_telemetry_and_clear_before_item_finished() {
    let directory = support::temp_dir("terminal-order").expect("temporary directory");
    let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))
        .expect("driver");
    for command in [
        add("video-1.mkv"),
        Command::System(SystemCommand::ToolsDiscovered {
            availability: fixture_available(),
        }),
        Command::Session(SessionCommand::Start),
        Command::ReserveNext(Default::default()),
        Command::Prepare(PrepareCommand::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: None,
        }),
    ] {
        let reply = driver.commands.submit(command);
        assert!(
            !matches!(reply, Err(CommandError::Rejected { .. })),
            "{reply:?}"
        );
    }
    while driver.events().expect("event receiver").try_recv().is_ok() {}

    let final_sequence = 42;
    assert_eq!(
        driver
            .commands
            .submit(Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
                final_telemetry: Some(Telemetry {
                    run_id: RunId(2),
                    sequence: final_sequence,
                    phase: JobPhase::Finalizing,
                    progress: JobProgress::OutputPositionMs(100),
                    fps_centi: None,
                    eta_ms: None,
                }),
            }))
            .expect("terminal reply"),
        SuccessReply::Accepted
    );
    let events: Vec<DriverEvent> = driver
        .events()
        .expect("event receiver")
        .try_iter()
        .collect();
    let telemetry = events.iter().position(|event| {
        matches!(
            event,
            DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update))
                if update.sequence == final_sequence
        )
    });
    let cleared = events.iter().position(|event| {
        matches!(
            event,
            DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared { run_id: RunId(2) })
        )
    });
    let finished = events.iter().position(|event| {
        matches!(
            event,
            DriverEvent::Durable(DurableDelta::ItemFinished { .. })
        )
    });
    let telemetry = telemetry.expect("final telemetry event");
    let cleared = cleared.expect("telemetry cleared event");
    let finished = finished.expect("item finished event");
    assert!(
        telemetry < cleared && cleared < finished,
        "observed order telemetry={telemetry} cleared={cleared} finished={finished}"
    );
    driver.shutdown().expect("driver shutdown");
}

#[test]
fn restart_after_committed_terminal_folds_to_finished_snapshot() -> support::TestResult {
    let directory = support::temp_dir("fsynced-terminal")?;
    let data_dir = directory.path();
    let mut journal = RunJournal::default();
    journal::begin_session(
        |command| journal.submit(command),
        vec![support::fixtures::conversion(
            "video-1.mkv".into(),
            OutputTarget::Replace,
        )],
        fixture_available(),
    )?;
    let run = journal::start_run(
        |command| journal.submit(command),
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: None,
        },
    )?;
    journal.submit(journal::terminal(
        &run,
        ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
        Some(Telemetry {
            run_id: run.run_id,
            sequence: 9,
            phase: JobPhase::Finalizing,
            progress: JobProgress::OutputPositionMs(100),
            fps_centi: None,
            eta_ms: None,
        }),
    ))?;
    journal.write(data_dir)?;

    // A restart after commit must fold straight to the finished snapshot
    // without restoring the run's telemetry.
    let driver = DriverHandle::start(data_dir, directory.path().join("config.json"))?;
    let DriverEvent::Snapshot(snapshot) = driver.events().ok_or("event receiver")?.recv()? else {
        panic!("expected replayed snapshot");
    };
    assert!(matches!(
        snapshot.durable.queue.first().ok_or("queue item")?.state,
        crfty_core::QueueItemState::Finished(ItemOutcome::Failed { .. })
    ));
    let run = snapshot
        .durable
        .conversion_runs
        .get(&RunId(2))
        .ok_or("conversion run")?;
    assert!(run.finished().is_some());
    for event in driver.events().ok_or("event receiver")?.try_iter() {
        assert!(
            !matches!(event, DriverEvent::Ephemeral(EphemeralDelta::Telemetry(_))),
            "telemetry must not follow a recovered terminal: {event:?}"
        );
    }
    driver.shutdown()?;
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn output_recovery_promotes_and_retires_original() {
    let directory = support::temp_dir("replace").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"original-content").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let transaction = stage_output(
        &manager,
        &mut state,
        RunId(5),
        &input,
        &final_path,
        Replacement::RetireOriginal,
        false,
    );
    assert_eq!(transaction.staging.parent(), final_path.parent());
    assert_eq!(transaction.staging.extension(), final_path.extension());
    fs::write(&transaction.staging, b"encoded-content").expect("fake encode");
    let ready = ready_output(&manager, &transaction).expect("ready output");
    fold_output(&mut state, ready);

    let committed = manager
        .recover_once(&current(&state, RunId(5)))
        .expect("promote output")
        .expect("committed delta");
    assert!(matches!(committed, OutputDelta::OutputCommitted { .. }));
    fold_output(&mut state, committed);
    assert_eq!(
        fs::read(&final_path).expect("final bytes"),
        b"encoded-content"
    );
    assert!(input.exists());

    let intent = manager
        .recover_once(&current(&state, RunId(5)))
        .expect("retire intent")
        .expect("intent delta");
    assert_eq!(
        intent,
        OutputDelta::RetireOriginalIntent { run_id: RunId(5) }
    );
    fold_output(&mut state, intent);
    let retired = manager
        .recover_once(&current(&state, RunId(5)))
        .expect("retire original")
        .expect("retired delta");
    fold_output(&mut state, retired);
    assert!(!input.exists());
    assert!(current(&state, RunId(5)).is_settled());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn invalid_partial_staging_is_cleaned_without_media_validation() {
    let directory = support::temp_dir("invalid-partial").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"input bytes").expect("input fixture");
    let manager = OutputManager::new(RejectingMediaInspector);
    let mut state = DurableState::default();
    let transaction = stage_output(
        &manager,
        &mut state,
        RunId(77),
        &input,
        &final_path,
        Replacement::RetireOriginal,
        false,
    );
    fs::write(&transaction.staging, b"not a valid media container").expect("partial staging");
    let intent = manager
        .abandon_intent(&current(&state, RunId(77)))
        .expect("identity-only abandonment intent");
    fold(&mut state, &DurableDelta::Output(intent));
    let abandoning = state.outputs.get(&RunId(77)).expect("transaction");
    let abandoned = manager
        .recover_once(abandoning)
        .expect("identity-only cleanup")
        .expect("abandoned delta");
    assert!(matches!(abandoned, OutputDelta::Abandoned { .. }));
    assert!(!transaction.staging.exists());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn engine_startup_recovers_an_active_partial_staging_transaction() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("engine-startup-recovery").expect("temporary directory");
    let data_dir = directory.path();
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"input bytes").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager
        .plan(
            RunId(2),
            &input,
            &final_path,
            Replacement::RetireOriginal,
            false,
        )
        .expect("plan transaction");
    let initial = manager
        .create_staging(&transaction)
        .expect("create staging");
    fs::write(&transaction.staging, b"crash-left partial bytes").expect("partial staging");

    seed_active_output_run(data_dir, &input, &transaction, Some(initial)).expect("seed active run");

    let executable = std::env::current_exe().expect("test executable");
    let config = EngineConfig {
        data_dir: data_dir.to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    };
    let engine = EngineRuntime::start(config.clone()).expect("engine startup recovery");
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("recovered snapshot") else {
        panic!("expected recovered snapshot");
    };
    assert!(
        matches!(
            snapshot.durable.queue.first().expect("queue item").state,
            crfty_core::QueueItemState::Finished(ItemOutcome::Incomplete)
        ),
        "unexpected recovered snapshot: {snapshot:?}"
    );
    assert!(!transaction.staging.exists());
    // Recovery may forward an idempotent TelemetryCleared after the snapshot,
    // but live telemetry must never follow a recovered terminal.
    while let Ok(event) = engine.events.try_recv() {
        assert!(
            !matches!(event, DriverEvent::Ephemeral(EphemeralDelta::Telemetry(_))),
            "telemetry after recovered terminal: {event:?}"
        );
    }
    let request = || PageRequest {
        order: Order::Recorded,
        direction: Direction::Ascending,
        outcomes: Some(BTreeSet::from([OutcomeClass::Incomplete])),
        search: None,
        after: None,
        limit: 10,
    };
    let first = engine
        .history_reader()
        .browse(request())
        .expect("recovered History");
    assert_eq!((first.revision, first.matched), (1, 1));
    let entry = first.entries.first().expect("recovered History entry");
    let crfty_core::Observation::Native(observation) = &entry.observation else {
        panic!("expected native History entry");
    };
    assert_eq!(
        crfty_core::observations(&snapshot.durable).first(),
        Some(observation.as_ref())
    );
    assert_eq!(entry.seq, 1);
    engine.shutdown().expect("engine shutdown");

    let mut store = HistoryStore::open(data_dir).expect("recovered store");
    store
        .compact_operations(SessionState::Idle, UnixMillis(2_000))
        .expect("compact recovery");
    drop(store);
    let restarted = EngineRuntime::start(config).expect("restart compacted recovery");
    let DriverEvent::Snapshot(replayed) = restarted.events.recv().expect("restart snapshot") else {
        panic!("expected restart snapshot");
    };
    assert_eq!(replayed.durable, snapshot.durable);
    let second = restarted
        .history_reader()
        .browse(request())
        .expect("restarted History");
    assert_eq!((second.revision, second.matched), (1, 1));
    assert_eq!(second.entries, first.entries);
    restarted.shutdown().expect("restarted engine shutdown");
}

#[test]
fn startup_releases_reserved_ids_and_keeps_the_next_pair_after_compaction()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("reserved-recovery")?;
    let mut journal = RunJournal::default();
    journal::begin_session(
        |command| journal.submit(command),
        vec![support::fixtures::conversion(
            "synthetic-reservation.mkv".into(),
            OutputTarget::Replace,
        )],
        fixture_available(),
    )?;
    journal::reserve(|command| journal.submit(command))?;
    journal.write(directory.path())?;

    let executable = std::env::current_exe()?;
    let config = EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    };
    let engine = EngineRuntime::start(config.clone())?;
    let DriverEvent::Snapshot(snapshot) = engine.events.recv()? else {
        return Err("expected startup snapshot".into());
    };
    assert_eq!(snapshot.durable.runtime_id_high_water, 2);
    assert_eq!(
        snapshot.durable.queue.first().map(|item| &item.state),
        Some(&crfty_core::QueueItemState::Queued)
    );
    engine.shutdown()?;

    let mut store = HistoryStore::open(directory.path())?;
    assert!(
        store
            .detail(&crfty_core::ObservationId::Native(RunId(2)))?
            .is_none()
    );
    store.compact_operations(SessionState::Idle, UnixMillis(100))?;
    drop(store);
    let restarted = EngineRuntime::start(config)?;
    let DriverEvent::Snapshot(snapshot) = restarted.events.recv()? else {
        return Err("expected compacted startup snapshot".into());
    };
    let mut app = AppState {
        durable: snapshot.durable,
        tools: fixture_available(),
        session: SessionState::Running,
        ..AppState::default()
    };
    let reserved = apply_with_resources(
        &mut app,
        Command::ReserveNext(Default::default()),
        &ResourceFacts::new(),
    )
    .map_err(|rejection| rejection.reason)?;
    let [DurableDelta::ItemReserved { job }] = reserved.durable.as_slice() else {
        return Err("expected next reservation".into());
    };
    assert_eq!((job.claim_id, job.run_id), (ClaimId(3), RunId(4)));
    restarted.shutdown()?;
    let mut store = HistoryStore::open(directory.path())?;
    store.append_operations(reserved.durable.as_slice(), true)?;
    assert!(
        matches!(store.operations()?, OperationalState::Ready(replay) if replay.state.runtime_id_high_water == 4)
    );
    Ok(())
}

fn observe_transaction_input(transaction: &crfty_core::OutputTransaction) -> MediaObservation {
    let mut observation = synthetic_media_observation();
    observation.binding.identity = transaction.input_identity.clone();
    observation.metadata.size_bytes = transaction.input_identity.size;
    observation
}

/// Journals the durable trail of an active convert run whose output
/// transaction reached `OutputStarted`, optionally followed by
/// `StagingCreated`, mirroring the coordinator's journal order.
fn seed_active_output_run(
    data_dir: &Path,
    input: &Path,
    transaction: &crfty_core::OutputTransaction,
    staging_created: Option<DestructiveIdentity>,
) -> support::TestResult {
    let mut journal = RunJournal::default();
    journal::begin_session(
        |command| journal.submit(command),
        vec![support::fixtures::conversion(
            input.to_path_buf(),
            OutputTarget::Replace,
        )],
        fixture_available(),
    )?;
    let run = journal::start_run(
        |command| journal.submit(command),
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: Some(Box::new(observe_transaction_input(transaction))),
        },
    )?;
    assert_eq!(run.run_id, transaction.run_id);
    journal.submit(journal::record_analysis(
        &run,
        fixture_analysis(&run.execution),
    ))?;
    journal.submit(Command::Worker(WorkerCommand::Output(
        OutputDelta::OutputStarted {
            transaction: Box::new(transaction.clone()),
        },
    )))?;
    if let Some(initial) = staging_created {
        journal.submit(Command::Worker(WorkerCommand::Output(
            OutputDelta::StagingCreated {
                run_id: run.run_id,
                initial,
            },
        )))?;
    }
    journal.write(data_dir)
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn engine_startup_abandons_intent_when_staging_was_never_created() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("engine-startup-no-staging").expect("temporary directory");
    let data_dir = directory.path();
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"input bytes").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager
        .plan(
            RunId(2),
            &input,
            &final_path,
            Replacement::RetireOriginal,
            false,
        )
        .expect("plan transaction");
    // Crash window: `OutputStarted` is durable but the staging file was never
    // created.
    seed_active_output_run(data_dir, &input, &transaction, None).expect("seed active run");

    let executable = std::env::current_exe().expect("test executable");
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    })
    .expect("engine startup recovery");
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("recovered snapshot") else {
        panic!("expected recovered snapshot");
    };
    assert!(
        matches!(
            snapshot.durable.queue.first().expect("queue item").state,
            crfty_core::QueueItemState::Finished(ItemOutcome::Incomplete)
        ),
        "unexpected recovered snapshot: {snapshot:?}"
    );
    assert_no_staging_leftovers(directory.path());
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn engine_startup_preserves_staging_without_a_durable_identity() {
    let _serial = support::lock_engine();
    let directory =
        support::temp_dir("engine-startup-unjournaled-staging").expect("temporary directory");
    let data_dir = directory.path();
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"input bytes").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager
        .plan(
            RunId(2),
            &input,
            &final_path,
            Replacement::RetireOriginal,
            false,
        )
        .expect("plan transaction");
    // Crash window: the staging file exists on disk but `StagingCreated`
    // never reached durable storage, so no identity was recorded for it.
    let _initial = manager
        .create_staging(&transaction)
        .expect("create staging");
    fs::write(&transaction.staging, b"crash-left partial bytes").expect("partial staging");
    seed_active_output_run(data_dir, &input, &transaction, None).expect("seed active run");

    let executable = std::env::current_exe().expect("test executable");
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    })
    .expect("engine startup recovery");
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("recovered snapshot") else {
        panic!("expected recovered snapshot");
    };
    assert!(
        matches!(
            snapshot.durable.queue.first().expect("queue item").state,
            crfty_core::QueueItemState::Finished(ItemOutcome::Failed(_))
        ),
        "unexpected recovered snapshot: {snapshot:?}"
    );
    assert_eq!(
        fs::read(&transaction.staging).expect("preserved staging"),
        b"crash-left partial bytes"
    );
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn degraded_operations_preserve_unsettled_output() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("degraded-output-recovery").expect("temporary directory");
    let data_dir = directory.path();
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"source").expect("source fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let run_id = RunId(2);
    let transaction = manager
        .plan(
            run_id,
            &input,
            &final_path,
            Replacement::RetireOriginal,
            false,
        )
        .expect("plan transaction");
    let staging_identity = manager.create_staging(&transaction).expect("staging file");
    seed_active_output_run(
        data_dir,
        &input,
        &transaction,
        Some(staging_identity.clone()),
    )
    .expect("seed active run");
    let mut store = HistoryStore::open(data_dir).expect("operational store");
    store
        .append_operations(
            &[DurableDelta::Output(OutputDelta::AbandonStagingIntent {
                run_id,
                staging_identity,
            })],
            true,
        )
        .expect("record deletion intent");
    drop(store);
    damage_operational_records(data_dir);

    let executable = std::env::current_exe().expect("test executable");
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    })
    .expect("start degraded engine");
    loop {
        if matches!(
            engine
                .events
                .recv_timeout(Duration::from_secs(5))
                .expect("degraded event"),
            DriverEvent::Degraded(_)
        ) {
            break;
        }
    }
    assert!(transaction.staging.exists());
    assert!(input.exists());
    assert!(matches!(
        engine.commands.submit_queue(QueueCommand::Clear),
        Err(CommandError::Rejected { .. })
    ));
    let staged_bytes = fs::read(&transaction.staging).expect("staging bytes");
    engine
        .commands
        .reset_unavailable_journal()
        .expect("confirm reset");
    assert!(engine.commands.reset_unavailable_journal().is_err());
    assert!(matches!(
        engine.commands.submit_queue(QueueCommand::Clear),
        Err(CommandError::Rejected { .. })
    ));
    engine.shutdown().expect("engine shutdown");
    let mut store = HistoryStore::open(data_dir).expect("reopen after reset");
    assert!(
        matches!(store.operations().expect("replay reset"), OperationalState::Ready(replay)
        if replay.state.queue.is_empty() && replay.state.outputs.is_empty())
    );
    assert_eq!(
        fs::read(&transaction.staging).expect("preserved staging"),
        staged_bytes
    );
    assert_eq!(fs::read(input).expect("preserved source"), b"source");
    assert!(!final_path.exists());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn bulk_queue_add_reaches_a_paused_event_consumer_as_one_delta() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("event-overflow").expect("temporary directory");
    let executable = std::env::current_exe().expect("test executable");
    let config = EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    };
    let engine = EngineRuntime::start(config).expect("engine start");

    let flood = 2 * PUBLIC_EVENT_CHANNEL_CAPACITY as u64;
    let requests = (1..=flood).map(overflow_request).collect();
    let reply = engine
        .commands
        .queue_add_requests(requests)
        .expect("flood submit");
    assert!(
        matches!(&reply, summary if u64::from(summary.added) == flood && summary.skipped.is_empty()),
        "flood rejected: {reply:?}"
    );

    let reply = engine
        .commands
        .queue_add_requests(vec![overflow_request(flood + 1)])
        .expect("follow-up submit");
    assert!(
        matches!(&reply, summary if summary.added == 1 && summary.skipped.is_empty()),
        "follow-up add rejected: {reply:?}"
    );

    let DriverEvent::Snapshot(mut snapshot) = engine.events.recv().expect("startup snapshot")
    else {
        panic!("expected the startup snapshot first");
    };
    let mut batch_sizes = Vec::new();
    while batch_sizes.len() < 2 {
        if let DriverEvent::Durable(delta @ DurableDelta::QueueAdded { .. }) = engine
            .events
            .recv_timeout(Duration::from_secs(5))
            .expect("queue event")
        {
            if let DurableDelta::QueueAdded { items } = &delta {
                batch_sizes.push(items.len() as u64);
            }
            fold(&mut snapshot.durable, &delta);
        }
    }
    assert_eq!(batch_sizes, [flood, 1]);
    assert_eq!(snapshot.durable.queue.len() as u64, flood + 1);
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn a_stalled_desktop_resubscribes_after_its_wake_callback_panics() {
    use std::cell::Cell;

    let _serial = support::lock_engine();
    let directory = support::temp_dir("desktop-resubscribe").expect("temporary directory");
    let (wake, wakes) = std::sync::mpsc::channel();
    let first_wake = Cell::new(true);
    let (owner, mut engine) = EngineRuntime::start_with_options(
        EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(Default::default()),
            execution: ExecutionSettings::default(),
        },
        None,
        crfty_engine::coordinator::SleepPolicy::Allow,
        Default::default(),
        move || {
            let _ = wake.send(());
            assert!(!first_wake.replace(false), "synthetic first wake failure");
        },
    )
    .expect("engine startup")
    .into_parts();

    let flood = PUBLIC_EVENT_CHANNEL_CAPACITY as u64 + 2;
    for id in 1..=flood {
        assert!(
            engine
                .commands
                .queue_add_requests(vec![overflow_request(id)])
                .is_ok()
        );
    }
    // Startup buffered at least the snapshot and tool report before the bridge.
    for _ in 0..PUBLIC_EVENT_CHANNEL_CAPACITY - 1 {
        wakes
            .recv_timeout(Duration::from_secs(5))
            .expect("bridge consumed flood");
    }
    assert_eq!(
        engine
            .events
            .try_iter()
            .take(PUBLIC_EVENT_CHANNEL_CAPACITY)
            .count(),
        PUBLIC_EVENT_CHANNEL_CAPACITY
    );
    assert!(matches!(
        engine.events.recv_timeout(Duration::from_secs(5)),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(engine.reconnect_events().expect("reconnect"));
    let DriverEvent::ViewSnapshot(snapshot) = engine
        .events
        .recv_timeout(Duration::from_secs(5))
        .expect("current snapshot")
    else {
        panic!("expected a fresh snapshot");
    };
    assert_eq!(snapshot.app.durable.queue.len(), flood as usize);
    assert!(
        engine
            .commands
            .queue_add_requests(vec![overflow_request(flood + 1)])
            .is_ok()
    );
    assert!(matches!(
        engine.events.recv_timeout(Duration::from_secs(5)),
        Ok(DriverEvent::Durable(DurableDelta::QueueAdded { .. }))
    ));
    owner.shutdown().expect("shutdown");
}

fn overflow_request(id: u64) -> QueueAddRequest {
    QueueAddRequest {
        input: PathBuf::from(format!("video-{id}.mkv")),
        path_hash: None,
        identity: None,
        timestamp_reliability: crfty_core::TimestampReliability::Unknown,
        parameters: crfty_core::JobParameters {
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
        },
    }
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn assert_no_staging_leftovers(directory: &Path) {
    let leftovers = fs::read_dir(directory)
        .expect("read output directory")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().contains(".part."))
        .collect::<Vec<_>>();
    assert!(leftovers.is_empty(), "leaked staging files: {leftovers:?}");
}

struct OutputRecoveryFixture {
    data_dir: PathBuf,
    input: PathBuf,
    final_path: PathBuf,
    staging: PathBuf,
    ffprobe: PathBuf,
    libraries: Libraries,
    remote: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputCrashCut {
    Receiving,
    Ready,
    Renamed,
    BeforeRetirementIntent,
    RetirementIntent,
    OriginalRemoved,
    Settled,
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn seed_output_recovery(
    directory: &tempfile::TempDir,
    replacement: Replacement,
    cut: OutputCrashCut,
    remote: bool,
) -> OutputRecoveryFixture {
    let data_dir = directory.path();
    let separate = replacement == Replacement::KeepOriginal && cut != OutputCrashCut::Settled;
    let source = if separate {
        let source = data_dir.join("source");
        fs::create_dir(&source).expect("separate source folder");
        source
    } else {
        data_dir.to_path_buf()
    };
    let input = source.join(if replacement == Replacement::ReplaceInPlace {
        "input_coordinated.mkv"
    } else {
        "input_coordinated.mp4"
    });
    fs::write(&input, b"input bytes").expect("input fixture");
    let (final_path, output_target) = match replacement {
        Replacement::ReplaceInPlace => (input.clone(), OutputTarget::Replace),
        Replacement::RetireOriginal => (input.with_extension("mkv"), OutputTarget::Replace),
        Replacement::KeepOriginal if separate => {
            let directory = data_dir.join("output");
            fs::create_dir(&directory).expect("separate output folder");
            (
                directory.join("input_coordinated.mkv"),
                OutputTarget::SeparateFolder {
                    directory,
                    source_root: None,
                },
            )
        }
        Replacement::KeepOriginal => (
            directory.path().join("input_coordinated.av1.mkv"),
            OutputTarget::Suffix {
                suffix: ".av1".to_owned(),
            },
        ),
    };
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager
        .plan(RunId(2), &input, &final_path, replacement, false)
        .expect("plan transaction");
    let initial = manager
        .create_staging(&transaction)
        .expect("create staging");
    if cut == OutputCrashCut::Receiving {
        fs::write(&transaction.staging, b"partial candidate").expect("partial staging bytes");
    } else {
        fs::write(&transaction.staging, ENCODED_MEDIA).expect("staging bytes");
    }
    let (ffprobe, staging_identity) = if cut == OutputCrashCut::Settled {
        (
            std::env::current_exe().expect("test executable"),
            FixtureByteInspector
                .inspect_media(&transaction.staging)
                .expect("staging identity"),
        )
    } else {
        let ffprobe = data_dir.join(format!("ffprobe{}", std::env::consts::EXE_SUFFIX));
        fs::copy(env!("CARGO_BIN_EXE_crfty-contract-fixture"), &ffprobe)
            .expect("copy probe fixture");
        let identity = MediaInspector::new(ffprobe.clone())
            .inspect_artifact(&transaction.staging, &CancellationSource::new().token())
            .expect("staging identity");
        (ffprobe, identity)
    };

    let observation = Box::new(observe_transaction_input(&transaction));
    let placement = if remote {
        Placement::Remote {
            slot: crfty_core::ExecutionSlotId::FIRST_REMOTE,
            platform: crfty_core::WorkerPlatform {
                os: crfty_core::WorkerOs::Windows,
                architecture: crfty_core::WorkerArchitecture::X86_64,
            },
            observation,
            revisions: support::fixtures::revisions("fixture"),
            hardware_decoders: BTreeSet::new(),
        }
    } else {
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: Some(observation),
        }
    };
    let mut journal = RunJournal::default();
    journal::begin_session(
        |command| journal.submit(command),
        vec![support::fixtures::conversion(input.clone(), output_target)],
        fixture_available(),
    )
    .expect("queue fixture run");
    let run = journal::start_run(|command| journal.submit(command), placement)
        .expect("start fixture run");
    assert_eq!(run.run_id, transaction.run_id);
    journal
        .submit(journal::record_analysis(
            &run,
            fixture_analysis(&run.execution),
        ))
        .expect("record fixture analysis");
    for delta in [
        OutputDelta::OutputStarted {
            transaction: Box::new(transaction.clone()),
        },
        OutputDelta::StagingCreated {
            run_id: run.run_id,
            initial,
        },
    ] {
        journal
            .submit(Command::Worker(WorkerCommand::Output(delta)))
            .expect("stage output");
    }
    let mut commands = Vec::new();
    if cut != OutputCrashCut::Receiving {
        if remote {
            commands.push(Command::Worker(WorkerCommand::RemoteSettled {
                run_id: RunId(2),
                withdrawn: false,
            }));
        }
        commands.push(Command::Worker(WorkerCommand::Output(
            OutputDelta::OutputReady {
                run_id: RunId(2),
                staging_identity: staging_identity.clone(),
            },
        )));
    }
    if !matches!(cut, OutputCrashCut::Receiving | OutputCrashCut::Ready) {
        fs::rename(&transaction.staging, &final_path).expect("promote staging");
    }
    if !matches!(
        cut,
        OutputCrashCut::Receiving | OutputCrashCut::Ready | OutputCrashCut::Renamed
    ) {
        commands.push(Command::Worker(WorkerCommand::Output(
            OutputDelta::OutputCommitted {
                run_id: RunId(2),
                final_identity: staging_identity,
            },
        )));
        if replacement == Replacement::RetireOriginal
            && cut != OutputCrashCut::BeforeRetirementIntent
        {
            commands.push(Command::Worker(WorkerCommand::Output(
                OutputDelta::RetireOriginalIntent { run_id: RunId(2) },
            )));
            if cut != OutputCrashCut::RetirementIntent {
                fs::remove_file(&input).expect("retire original");
            }
            if cut == OutputCrashCut::Settled {
                commands.push(Command::Worker(WorkerCommand::Output(
                    OutputDelta::OriginalRetired { run_id: RunId(2) },
                )));
            }
        }
    }
    for command in commands {
        journal.submit(command).expect("apply output crash cut");
    }
    assert_eq!(
        journal
            .state
            .durable
            .outputs
            .get(&run.run_id)
            .expect("transaction at crash cut")
            .is_settled(),
        cut == OutputCrashCut::Settled
    );
    journal.write(data_dir).expect("persist output crash cut");
    OutputRecoveryFixture {
        data_dir: data_dir.to_path_buf(),
        input,
        final_path,
        staging: transaction.staging,
        ffprobe,
        libraries: Libraries::default(),
        remote,
    }
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn restart_output_fixture(
    directory: &tempfile::TempDir,
    fixture: &OutputRecoveryFixture,
) -> EngineRuntime {
    let executable = directory
        .path()
        .join(format!("ffmpeg{}", std::env::consts::EXE_SUFFIX));
    fs::copy(env!("CARGO_BIN_EXE_crfty-contract-fixture"), &executable)
        .expect("copy encoder fixture");
    let config = EngineConfig {
        data_dir: fixture.data_dir.clone(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable,
            ffprobe: fixture.ffprobe.clone(),
        }),
        execution: ExecutionSettings::default(),
    };
    EngineRuntime::start_with_options(
        config,
        None,
        SleepPolicy::Allow,
        EngineOptions {
            libraries: fixture.libraries.clone(),
            ..Default::default()
        },
        || {},
    )
    .expect("engine startup recovery")
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn recover_output_success(directory: &tempfile::TempDir, fixture: &OutputRecoveryFixture) {
    let engine = restart_output_fixture(directory, fixture);
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("recovered snapshot") else {
        panic!("expected recovered snapshot");
    };
    assert!(
        matches!(
            snapshot.durable.queue.first().expect("queue item").state,
            crfty_core::QueueItemState::Finished(ItemOutcome::Converted(
                crfty_core::EncodeCompletion::RecoveredAtStartup
            ))
        ),
        "settled success must recover as converted: {snapshot:?}"
    );
    let run = snapshot
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("conversion run");
    let Some(finished) = run.finished() else {
        panic!("recovered run must be finished: {run:?}");
    };
    assert!(matches!(
        finished.outcome,
        ItemOutcome::Converted(crfty_core::EncodeCompletion::RecoveredAtStartup)
    ));
    assert_eq!(finished.started_at, Some(UnixMillis(1_000)));
    assert_eq!(
        fs::read(&fixture.final_path).expect("published artifact"),
        ENCODED_MEDIA
    );
    assert!(!fixture.staging.exists());
    while let Ok(event) = engine.events.try_recv() {
        assert!(
            !matches!(event, DriverEvent::Ephemeral(EphemeralDelta::Telemetry(_))),
            "telemetry after recovered terminal: {event:?}"
        );
    }
    let page = engine
        .history_reader()
        .browse(PageRequest {
            order: Order::Date,
            direction: Direction::Descending,
            outcomes: None,
            search: None,
            after: None,
            limit: 1,
        })
        .expect("History page");
    assert_eq!((page.revision, page.matched), (1, 1));
    let entry = page
        .entries
        .into_iter()
        .next()
        .expect("recovered terminal observation");
    let crfty_core::Observation::Native(observation) = entry.observation else {
        panic!("expected a native observation");
    };
    assert!(matches!(
        observation.outcome,
        crfty_core::ObservedOutcome::Converted { .. }
    ));
    assert_eq!(observation.run_id, RunId(2));
    assert_eq!(observation.remote.is_some(), fixture.remote);
    assert_eq!(entry.seq, 1);
    engine.shutdown().expect("engine shutdown");
}

#[test]
fn startup_recovers_linked_separate_output_once_across_restarts()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = support::lock_engine();
    for remote in [false, true] {
        let directory = support::temp_dir("linked-separate-output")?;
        let fixture = seed_output_recovery(
            &directory,
            Replacement::KeepOriginal,
            OutputCrashCut::Ready,
            remote,
        );
        // The destination reached disk before staging unlink and OutputCommitted.
        fs::hard_link(&fixture.staging, &fixture.final_path)?;
        verify_repeated_recovery(&directory, &fixture)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn restricted_startup_recovers_atomic_separate_output_once_across_restarts()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = support::lock_engine();
    for remote in [false, true] {
        let directory = support::temp_dir("restricted-atomic-output")?;
        // The atomic rename leaves just the final name if it precedes OutputCommitted.
        let mut fixture = seed_output_recovery(
            &directory,
            Replacement::KeepOriginal,
            OutputCrashCut::Renamed,
            remote,
        );
        fixture.libraries = Libraries::restricted(
            [("source".into(), directory.path().join("source"))].into(),
            [("output".into(), directory.path().join("output"))].into(),
        )?;
        verify_repeated_recovery(&directory, &fixture)?;
    }
    Ok(())
}

fn verify_repeated_recovery(
    directory: &tempfile::TempDir,
    fixture: &OutputRecoveryFixture,
) -> Result<(), Box<dyn std::error::Error>> {
    let expected = FixtureByteInspector.inspect_file(&fixture.final_path)?;
    for _ in 0..2 {
        recover_output_success(directory, fixture);
        assert_eq!(
            FixtureByteInspector.inspect_file(&fixture.final_path)?,
            expected
        );
        assert_eq!(fs::read(&fixture.input)?, b"input bytes");
    }
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn startup_recovery_labels_settled_keep_original_success_converted() {
    let _serial = support::lock_engine();
    let directory =
        support::temp_dir("settled-keep-original-recovery").expect("temporary directory");
    let fixture = seed_output_recovery(
        &directory,
        Replacement::KeepOriginal,
        OutputCrashCut::Settled,
        false,
    );
    recover_output_success(&directory, &fixture);
    assert!(fixture.input.exists());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn startup_recovery_labels_settled_retired_original_success_converted() {
    let _serial = support::lock_engine();
    let directory =
        support::temp_dir("settled-retired-original-recovery").expect("temporary directory");
    let fixture = seed_output_recovery(
        &directory,
        Replacement::RetireOriginal,
        OutputCrashCut::Settled,
        false,
    );
    recover_output_success(&directory, &fixture);
    assert!(!fixture.input.exists());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn startup_recovery_completes_replacement_from_each_output_crash_cut() {
    let _serial = support::lock_engine();
    for cut in [
        OutputCrashCut::Ready,
        OutputCrashCut::Renamed,
        OutputCrashCut::BeforeRetirementIntent,
        OutputCrashCut::RetirementIntent,
        OutputCrashCut::OriginalRemoved,
    ] {
        let directory = support::temp_dir("retire-original-recovery").expect("temporary directory");
        let fixture = seed_output_recovery(&directory, Replacement::RetireOriginal, cut, false);
        recover_output_success(&directory, &fixture);
        assert!(
            !fixture.input.exists(),
            "original should be absent at {cut:?}"
        );
    }
    for cut in [
        OutputCrashCut::Ready,
        OutputCrashCut::Renamed,
        OutputCrashCut::Settled,
    ] {
        let directory =
            support::temp_dir("replace-in-place-recovery").expect("temporary directory");
        let fixture = seed_output_recovery(&directory, Replacement::ReplaceInPlace, cut, false);
        recover_output_success(&directory, &fixture);
        recover_output_success(&directory, &fixture);
    }
}

#[test]
fn startup_abandons_partial_remote_candidate_and_waits_for_explicit_retry()
-> Result<(), Box<dyn std::error::Error>> {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("partial-remote-output")?;
    let fixture = seed_output_recovery(
        &directory,
        Replacement::KeepOriginal,
        OutputCrashCut::Receiving,
        true,
    );
    let engine = restart_output_fixture(&directory, &fixture);
    let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(Duration::from_secs(10))?
    else {
        return Err("missing recovery snapshot".into());
    };
    let Some(item) = snapshot.durable.queue.first() else {
        return Err("missing interrupted item".into());
    };
    assert_eq!(
        item.state,
        crfty_core::QueueItemState::Finished(ItemOutcome::Incomplete)
    );
    assert_eq!(snapshot.durable.remote_holds, [RunId(2)].into());
    assert!(!fixture.staging.exists());
    // A retained stage from another transaction must stay invisible after restart.
    let output = fixture.staging.parent().ok_or("missing output directory")?;
    let retained = output.join(".other.crfty-17.part.mkv");
    fs::write(&retained, b"other run")?;
    let scan = engine.commands.queue_add_paths(
        vec![output.to_owned(), retained.clone()],
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
    )?;
    assert_eq!(scan.added, 0);
    assert_eq!(fs::read(retained)?, b"other run");
    assert!(!fixture.final_path.exists());
    assert_eq!(fs::read(&fixture.input)?, b"input bytes");
    engine
        .commands
        .submit_session(SessionCommand::ConfirmWorkerStopped { run_id: RunId(2) })?;
    engine.commands.submit_queue(QueueCommand::Retry {
        item_id: item.id,
        patch: None,
    })?;
    engine.commands.submit_session(SessionCommand::Start)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let event = engine
            .events
            .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?;
        match event {
            DriverEvent::Durable(DurableDelta::ItemPrepared { spec, .. }) => {
                assert_eq!(
                    (spec.item_id, spec.claim_id, spec.run_id),
                    (item.id, ClaimId(3), RunId(4))
                );
                break;
            }
            DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
    engine.shutdown()?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct RejectingMediaInspector;

impl ArtifactInspector for RejectingMediaInspector {
    fn inspect_file(&self, path: &Path) -> std::io::Result<DestructiveIdentity> {
        FixtureByteInspector.inspect_file(path)
    }

    fn inspect_media(&self, _path: &Path) -> Result<ArtifactIdentity, MediaError> {
        Err(MediaError::Rejected {
            diagnostic: BoundedOutput::default(),
        })
    }

    fn verify_output(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
        self.inspect_media(path)
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn abandonment_intent_authorizes_only_the_observed_partial_staging() {
    let directory = support::temp_dir("abandon").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    let final_path = directory.path().join("output.mkv");
    fs::write(&input, b"original").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let transaction = stage_output(
        &manager,
        &mut state,
        RunId(20),
        &input,
        &final_path,
        Replacement::KeepOriginal,
        false,
    );
    fs::write(&transaction.staging, b"partial-encode").expect("partial staging");
    let intent = manager
        .abandon_intent(&current(&state, RunId(20)))
        .expect("abandon intent");
    fold_output(&mut state, intent);
    let abandoned = manager
        .recover_once(&current(&state, RunId(20)))
        .expect("abandon recovery")
        .expect("abandoned delta");
    assert!(matches!(abandoned, OutputDelta::Abandoned { .. }));
    assert!(!current(&state, RunId(20)).staging.exists());
}

fn ready_output(
    manager: &OutputManager<FixtureByteInspector>,
    transaction: &crfty_core::OutputTransaction,
) -> Result<OutputDelta, OutputError> {
    let staging_identity = manager.verify_staging(transaction)?;
    Ok(OutputDelta::OutputReady {
        run_id: transaction.run_id,
        staging_identity,
    })
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn recovery_recognizes_crashes_after_rename_and_delete() {
    let directory = support::temp_dir("crash-boundaries").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staging = stage_output(
        &manager,
        &mut state,
        RunId(8),
        &input,
        &final_path,
        Replacement::RetireOriginal,
        false,
    )
    .staging;
    fs::write(&staging, b"encoded").expect("fake encode");
    let ready = ready_output(&manager, &current(&state, RunId(8))).expect("ready");
    fold_output(&mut state, ready);

    fs::rename(&staging, &final_path).expect("simulated promotion before acknowledgement");
    let committed = manager
        .recover_once(&current(&state, RunId(8)))
        .expect("recover promotion")
        .expect("commit acknowledgement");
    fold_output(&mut state, committed);
    let intent = manager
        .recover_once(&current(&state, RunId(8)))
        .expect("intent")
        .expect("intent delta");
    fold_output(&mut state, intent);

    fs::remove_file(&input).expect("simulated deletion before acknowledgement");
    let retired = manager
        .recover_once(&current(&state, RunId(8)))
        .expect("recover deletion")
        .expect("retirement acknowledgement");
    assert!(matches!(retired, OutputDelta::OriginalRetired { .. }));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertions")]
fn source_change_preserves_the_verified_artifact_at_each_settlement_boundary() {
    #[derive(Clone, Copy, Debug)]
    enum Boundary {
        Ready,
        Renamed,
        Committed,
    }

    for boundary in [Boundary::Ready, Boundary::Renamed, Boundary::Committed] {
        let directory =
            support::temp_dir("source-change-during-settlement").expect("temporary directory");
        let input = directory.path().join("input.mp4");
        let final_path = directory.path().join("input.mkv");
        fs::write(&input, b"original").expect("source fixture");
        let manager = OutputManager::new(FixtureByteInspector);
        let mut state = DurableState::default();
        let run = RunId(8);
        let staging = stage_output(
            &manager,
            &mut state,
            run,
            &input,
            &final_path,
            Replacement::RetireOriginal,
            false,
        )
        .staging;
        fs::write(&staging, b"encoded").expect("output fixture");
        let ready = ready_output(&manager, &current(&state, run)).expect("ready");
        fold_output(&mut state, ready);

        let retained_path = match boundary {
            Boundary::Ready => &staging,
            Boundary::Renamed => {
                fs::rename(&staging, &final_path).expect("promotion before acknowledgement");
                &final_path
            }
            Boundary::Committed => {
                let committed = manager
                    .recover_once(&current(&state, run))
                    .expect("promote")
                    .expect("commit record");
                assert!(matches!(committed, OutputDelta::OutputCommitted { .. }));
                fold_output(&mut state, committed);
                &final_path
            }
        };

        fs::remove_file(&input).expect("simulate external source removal");
        let conflict = manager
            .recover_once(&current(&state, run))
            .expect("assess settlement")
            .expect("conflict record");
        assert!(
            matches!(
                conflict,
                OutputDelta::Retained {
                    artifact: crfty_core::RetainedArtifact {
                        assessment: crfty_core::SourceAssessment::Absent,
                        ..
                    },
                    ..
                }
            ),
            "{boundary:?}: {conflict:?}"
        );
        assert_eq!(
            fs::read(retained_path).expect("preserved output"),
            b"encoded"
        );
        if matches!(boundary, Boundary::Ready) {
            assert!(!final_path.exists(), "changed source must block promotion");
        }
        fold_output(&mut state, conflict);
        let retained = current(&state, run);
        assert!(retained.is_settled());
        assert_eq!(retained.retained_path(), Some(retained_path.as_path()));
        assert!(retained.settled_identity().is_none());
        assert!(
            manager
                .recover_once(&retained)
                .expect("retained state")
                .is_none()
        );
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn in_place_replacement_retains_staging_when_the_original_changes() {
    let directory = support::temp_dir("changed-in-place-source").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("source fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let run = RunId(8);
    let staging = stage_output(
        &manager,
        &mut state,
        run,
        &input,
        &input,
        Replacement::ReplaceInPlace,
        false,
    )
    .staging;
    fs::write(&staging, b"encoded").expect("output fixture");
    let ready = ready_output(&manager, &current(&state, run)).expect("ready");
    fold_output(&mut state, ready);

    fs::write(&input, b"new source").expect("changed source");
    let retained = manager
        .recover_once(&current(&state, run))
        .expect("settle")
        .expect("retained delta");
    assert!(matches!(
        &retained,
        OutputDelta::Retained {
            artifact: crfty_core::RetainedArtifact {
                location: crfty_core::RetainedLocation::Staging,
                assessment: crfty_core::SourceAssessment::PropertiesChanged,
                ..
            },
            ..
        },
    ));
    fold_output(&mut state, retained);
    assert_eq!(
        current(&state, run).retained_path(),
        Some(staging.as_path())
    );
    assert_eq!(
        fs::read(staging).expect("retained output bytes"),
        b"encoded"
    );
    assert_eq!(
        fs::read(input).expect("changed source bytes"),
        b"new source"
    );
}

#[test]
fn in_place_replacement_retains_staging_when_the_original_cannot_be_inspected()
-> Result<(), Box<dyn std::error::Error>> {
    struct UninspectableOriginal(PathBuf);

    impl ArtifactInspector for UninspectableOriginal {
        fn inspect_file(&self, path: &Path) -> std::io::Result<DestructiveIdentity> {
            if path == self.0 {
                return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
            }
            FixtureByteInspector.inspect_file(path)
        }

        fn inspect_media(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
            FixtureByteInspector.inspect_media(path)
        }

        fn verify_output(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
            FixtureByteInspector.verify_output(path)
        }
    }

    let directory = support::temp_dir("uninspectable-in-place-source")?;
    let input = directory.path().join("input.mkv");
    fs::write(&input, b"original")?;
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let run = RunId(8);
    let staging = stage_output(
        &manager,
        &mut state,
        run,
        &input,
        &input,
        Replacement::ReplaceInPlace,
        false,
    )
    .staging;
    fs::write(&staging, b"encoded")?;
    let ready = ready_output(&manager, &current(&state, run))?;
    fold_output(&mut state, ready);

    let manager = OutputManager::new(UninspectableOriginal(input.clone()));
    let retained = manager
        .recover_once(&current(&state, run))?
        .ok_or("missing retained delta")?;
    assert!(matches!(
        &retained,
        OutputDelta::Retained {
            artifact: crfty_core::RetainedArtifact {
                location: crfty_core::RetainedLocation::Staging,
                assessment: crfty_core::SourceAssessment::Unassessable,
                ..
            },
            ..
        },
    ));
    fold_output(&mut state, retained);
    assert_eq!(
        current(&state, run).retained_path(),
        Some(staging.as_path())
    );
    assert_eq!(fs::read(staging)?, b"encoded");
    assert_eq!(fs::read(input)?, b"original");
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertions")]
fn same_path_promotion_is_recognized_after_rename() {
    let directory = support::temp_dir("same-path-promotion-recovery").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("source fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let run = RunId(8);
    let staging = stage_output(
        &manager,
        &mut state,
        run,
        &input,
        &input,
        Replacement::ReplaceInPlace,
        false,
    )
    .staging;
    fs::write(&staging, b"encoded").expect("output fixture");
    let ready = ready_output(&manager, &current(&state, run)).expect("ready");
    fold_output(&mut state, ready);
    fs::rename(&staging, &input).expect("promotion before acknowledgement");
    let recovered = manager
        .recover_once(&current(&state, run))
        .expect("recover");
    assert!(matches!(
        recovered,
        Some(OutputDelta::OutputCommitted { .. })
    ));
    assert_eq!(fs::read(&input).expect("promoted output"), b"encoded");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn same_path_replacement_preserves_hardlink_sibling() {
    let directory = support::temp_dir("hardlink").expect("temporary directory");
    let input = directory.path().join("video.mkv");
    let sibling = directory.path().join("sibling.mkv");
    fs::write(&input, b"original").expect("input fixture");
    fs::hard_link(&input, &sibling).expect("hardlink sibling");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staging = stage_output(
        &manager,
        &mut state,
        RunId(11),
        &input,
        &input,
        Replacement::ReplaceInPlace,
        false,
    )
    .staging;
    fs::write(&staging, b"encoded").expect("fake encode");
    let ready = ready_output(&manager, &current(&state, RunId(11))).expect("ready");
    fold_output(&mut state, ready);
    let committed = manager
        .recover_once(&current(&state, RunId(11)))
        .expect("promotion")
        .expect("commit delta");
    fold_output(&mut state, committed);
    assert_eq!(fs::read(&input).expect("new input bytes"), b"encoded");
    assert_eq!(fs::read(&sibling).expect("sibling bytes"), b"original");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn restage_recreates_missing_staging_and_the_ready_pin_follows() {
    let directory = support::temp_dir("restage").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staged = stage_output(
        &manager,
        &mut state,
        RunId(6),
        &input,
        &final_path,
        Replacement::KeepOriginal,
        false,
    );
    // The failed hardware attempt's adapter cleanup removed staging entirely.
    fs::remove_file(&staged.staging).expect("simulate adapter cleanup");
    let intent = manager.retry_intent(&staged).expect("retry intent");
    fold_output(&mut state, intent);
    let discarded = manager
        .recover_once(&current(&state, RunId(6)))
        .expect("staging discard")
        .expect("discard delta");
    fold_output(&mut state, discarded);
    let restarted = current(&state, RunId(6));
    assert_ne!(restarted.staging, staged.staging);
    let initial = manager
        .create_staging(&restarted)
        .expect("restaged identity");
    fold_output(
        &mut state,
        OutputDelta::StagingCreated {
            run_id: RunId(6),
            initial,
        },
    );
    let transaction = current(&state, RunId(6));
    assert!(transaction.staging.exists());
    fs::write(&transaction.staging, b"encoded-by-retry").expect("retry encode");
    let ready = ready_output(&manager, &transaction).expect("ready after restage");
    fold_output(&mut state, ready);
    let committed = manager
        .recover_once(&current(&state, RunId(6)))
        .expect("promotion")
        .expect("commit delta");
    assert!(matches!(committed, OutputDelta::OutputCommitted { .. }));
    fold_output(&mut state, committed);
    assert_eq!(
        fs::read(&final_path).expect("promoted retry output"),
        b"encoded-by-retry"
    );

    // A settled transaction refuses to restage — retry-after-abandonment is
    // unrepresentable, and this manager-side guard mirrors the ledger's.
    assert!(manager.retry_intent(&current(&state, RunId(6))).is_err());
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn retry_refuses_replaced_staging_before_and_after_the_intent() {
    let directory = support::temp_dir("retry-staging-identity").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staged = stage_output(
        &manager,
        &mut state,
        RunId(6),
        &input,
        &final_path,
        Replacement::KeepOriginal,
        false,
    );
    fs::write(&staged.staging, b"partial bytes").expect("partial staging");
    let intent = manager.retry_intent(&staged).expect("authorized discard");
    let original_stage = directory.path().join("old-stage");
    fs::rename(&staged.staging, &original_stage).expect("hold original inode");
    fs::write(&staged.staging, b"unrelated bytes").expect("replacement");
    assert!(manager.retry_intent(&staged).is_err());
    fold_output(&mut state, intent);
    assert!(matches!(
        manager
            .recover_once(&current(&state, RunId(6)))
            .expect("retry disposition"),
        Some(OutputDelta::Conflict { .. })
    ));
    assert_eq!(
        fs::read(&staged.staging).expect("preserved staging"),
        b"unrelated bytes"
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test fixture and assertions")]
fn startup_settles_a_no_clobber_publication_with_two_links() {
    let directory = support::temp_dir("published-link").expect("temporary directory");
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("input.mkv");
    fs::write(&input, b"original").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staged = stage_output(
        &manager,
        &mut state,
        RunId(6),
        &input,
        &final_path,
        Replacement::KeepOriginal,
        false,
    );
    fs::write(&staged.staging, b"completed bytes").expect("completed staging");
    fold_output(
        &mut state,
        ready_output(&manager, &staged).expect("ready output"),
    );
    fs::hard_link(&staged.staging, &final_path).expect("published without clobber");
    assert!(matches!(
        manager
            .recover_once(&current(&state, RunId(6)))
            .expect("recovered destination"),
        Some(OutputDelta::OutputCommitted { .. })
    ));
    assert!(!staged.staging.exists());
    assert_eq!(
        fs::read(final_path).expect("published bytes"),
        b"completed bytes"
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn output_preparation_enforces_overwrite_policy_before_staging() {
    let directory = support::temp_dir("overwrite-policy").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    let final_path = directory.path().join("output.mkv");
    fs::write(&input, b"input").expect("input fixture");
    fs::write(&final_path, b"existing").expect("existing output fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let error = manager
        .plan(
            RunId(30),
            &input,
            &final_path,
            Replacement::KeepOriginal,
            false,
        )
        .expect_err("overwrite-disabled planning must fail");
    assert!(matches!(error, OutputError::DestinationExists));
    assert_eq!(fs::read(&final_path).expect("existing output"), b"existing");
    assert_no_staging_leftovers(directory.path());
}

#[test]
fn a_staging_collision_is_a_failure_and_preserves_the_existing_file()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = support::temp_dir("staging-collision")?;
    let input = directory.path().join("input.mkv");
    let destination = directory.path().join("output.mkv");
    fs::write(&input, b"original")?;
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager.plan(
        RunId(30),
        &input,
        &destination,
        Replacement::KeepOriginal,
        false,
    )?;
    let other_transaction = manager.plan(
        RunId(30),
        &input,
        &destination,
        Replacement::KeepOriginal,
        false,
    )?;
    assert_ne!(transaction.staging, other_transaction.staging);
    fs::write(&transaction.staging, b"unrelated staging")?;

    let error = manager
        .create_staging(&transaction)
        .err()
        .ok_or("staging collision unexpectedly succeeded")?;
    assert!(
        matches!(error, OutputError::Failure { source: MediaError::Io(source), .. }
        if source.kind() == std::io::ErrorKind::AlreadyExists)
    );
    assert_eq!(fs::read(&transaction.staging)?, b"unrelated staging");
    assert_eq!(fs::read(&input)?, b"original");
    assert!(!destination.exists());
    Ok(())
}

#[test]
fn inspection_failure_takes_precedence_over_an_existing_destination()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = support::temp_dir("output-inspection-failure")?;
    let input = directory.path().join("missing.mkv");
    let destination = directory.path().join("output.mkv");
    fs::write(&destination, b"existing output")?;
    let manager = OutputManager::new(FixtureByteInspector);

    let error = manager
        .plan(
            RunId(30),
            &input,
            &destination,
            Replacement::KeepOriginal,
            false,
        )
        .err()
        .ok_or("missing input unexpectedly succeeded")?;
    assert!(
        matches!(error, OutputError::Failure { source: MediaError::Io(source), .. }
        if source.kind() == std::io::ErrorKind::NotFound)
    );
    assert_eq!(fs::read(&destination)?, b"existing output");
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn planning_creates_no_filesystem_entries() {
    let directory = support::temp_dir("plan-no-writes").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    let final_path = directory.path().join("output.mkv");
    fs::write(&input, b"input").expect("input fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let planned = manager
        .plan(
            RunId(31),
            &input,
            &final_path,
            Replacement::KeepOriginal,
            false,
        )
        .expect("plan output");
    assert!(!planned.staging.exists());
    let entries = fs::read_dir(directory.path())
        .expect("read directory")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect::<Vec<_>>();
    assert_eq!(entries, vec![std::ffi::OsString::from("input.mkv")]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn changed_destination_becomes_conflict_without_deletion() {
    let directory = support::temp_dir("destination-conflict").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    let final_path = directory.path().join("output.mkv");
    fs::write(&input, b"original").expect("input fixture");
    fs::write(&final_path, b"preimage").expect("destination fixture");
    let manager = OutputManager::new(FixtureByteInspector);
    let mut state = DurableState::default();
    let staging = stage_output(
        &manager,
        &mut state,
        RunId(12),
        &input,
        &final_path,
        Replacement::KeepOriginal,
        true,
    )
    .staging;
    fs::write(&staging, b"encoded").expect("fake encode");
    let ready = ready_output(&manager, &current(&state, RunId(12))).expect("ready");
    fold_output(&mut state, ready);
    fs::write(&final_path, b"changed-by-someone-else").expect("change destination");
    let conflict = manager
        .recover_once(&current(&state, RunId(12)))
        .expect("conflict decision")
        .expect("conflict delta");
    assert!(matches!(conflict, OutputDelta::Conflict { .. }));
    assert_eq!(
        fs::read(&final_path).expect("unchanged destination"),
        b"changed-by-someone-else"
    );
    assert!(staging.exists());
}

fn fold_output(state: &mut DurableState, delta: OutputDelta) {
    fold(state, &DurableDelta::Output(delta));
}

/// Plans a transaction, folds its `OutputStarted` intent, creates the staging
/// file, and folds `StagingCreated` — the same order the coordinator journals.
#[expect(clippy::expect_used, reason = "fixture setup")]
fn stage_output<I: ArtifactInspector>(
    manager: &OutputManager<I>,
    state: &mut DurableState,
    run_id: RunId,
    input: &Path,
    final_path: &Path,
    replacement: Replacement,
    overwrite_existing: bool,
) -> crfty_core::OutputTransaction {
    let planned = manager
        .plan(run_id, input, final_path, replacement, overwrite_existing)
        .expect("plan output");
    fold_output(
        state,
        OutputDelta::OutputStarted {
            transaction: Box::new(planned),
        },
    );
    let initial = manager
        .create_staging(&current(state, run_id))
        .expect("create staging");
    fold_output(state, OutputDelta::StagingCreated { run_id, initial });
    current(state, run_id)
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn current(state: &DurableState, run_id: RunId) -> crfty_core::OutputTransaction {
    state
        .outputs
        .get(&run_id)
        .expect("output transaction")
        .clone()
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn ready_abandonment_recovers_both_deletion_crash_windows() {
    for deleted in [false, true] {
        let directory = support::temp_dir("ready-abandon").expect("temporary directory");
        let input = directory.path().join("input.mkv");
        let destination = directory.path().join("output.mkv");
        fs::write(&input, b"original").expect("input");
        let manager = OutputManager::new(FixtureByteInspector);
        let transaction = manager
            .plan(
                RunId(2),
                &input,
                &destination,
                Replacement::KeepOriginal,
                false,
            )
            .expect("plan output");
        let initial = manager
            .create_staging(&transaction)
            .expect("create staging");
        let data_dir = directory.path();
        seed_active_output_run(data_dir, &input, &transaction, Some(initial))
            .expect("seed active run");
        let mut store = HistoryStore::open(data_dir).expect("operational store");
        let OperationalState::Ready(replayed) = store.operations().expect("fixture replay") else {
            panic!("fixture operations unavailable");
        };
        let mut state = replayed.state;
        fs::write(&transaction.staging, b"complete output").expect("staging");
        let ready = ready_output(&manager, &current(&state, RunId(2))).expect("ready");
        fold_output(&mut state, ready);
        let intent = manager
            .abandon_intent(&current(&state, RunId(2)))
            .expect("intent");
        fold_output(&mut state, intent);
        if deleted {
            fs::remove_file(&transaction.staging).expect("crash after deletion");
        }
        let bytes = crfty_core::encode_snapshot(
            "test",
            UnixMillis(0),
            crfty_core::JournalSequence(0),
            &state,
        )
        .expect("snapshot");
        let recovered = replay(&bytes);
        assert!(recovered.corruption.is_none());
        let delta = manager
            .recover_once(&current(&recovered.state, RunId(2)))
            .expect("recovery")
            .expect("settlement");
        assert!(matches!(delta, OutputDelta::Abandoned { .. }));
        assert!(!transaction.staging.exists());
        assert!(!destination.exists());
        assert_eq!(fs::read(&input).expect("input retained"), b"original");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn ready_abandonment_never_deletes_changed_staging() {
    for changed_after_intent in [false, true] {
        let directory = support::temp_dir("changed-ready-abandon").expect("temporary directory");
        let input = directory.path().join("input.mkv");
        let destination = directory.path().join("output.mkv");
        fs::write(&input, b"original").expect("input");
        let manager = OutputManager::new(FixtureByteInspector);
        let mut state = DurableState::default();
        let transaction = stage_output(
            &manager,
            &mut state,
            RunId(20),
            &input,
            &destination,
            Replacement::KeepOriginal,
            false,
        );
        fs::write(&transaction.staging, b"complete output").expect("staging");
        let ready = ready_output(&manager, &current(&state, RunId(20))).expect("ready");
        fold_output(&mut state, ready);
        if changed_after_intent {
            let intent = manager
                .abandon_intent(&current(&state, RunId(20)))
                .expect("intent");
            fold_output(&mut state, intent);
        }
        fs::write(&transaction.staging, b"unrelated replacement bytes").expect("changed staging");
        if changed_after_intent {
            assert!(matches!(
                manager
                    .recover_once(&current(&state, RunId(20)))
                    .expect("recovery"),
                Some(OutputDelta::Conflict { .. })
            ));
        } else {
            assert!(manager.abandon_intent(&current(&state, RunId(20))).is_err());
        }
        assert_eq!(
            fs::read(&transaction.staging).expect("staging retained"),
            b"unrelated replacement bytes"
        );
        assert_eq!(fs::read(&input).expect("input retained"), b"original");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn staging_deletion_failure_remains_an_error() {
    let directory = support::temp_dir("failed-staging-removal").expect("temporary directory");
    let input = directory.path().join("input.mkv");
    let destination = directory.path().join("output.mkv");
    fs::write(&input, b"original").expect("input");
    let inspector = FixtureByteInspector;
    let manager = OutputManager::new(FixtureByteInspector);
    let mut transaction = manager
        .plan(
            RunId(20),
            &input,
            &destination,
            Replacement::KeepOriginal,
            false,
        )
        .expect("plan");
    // A directory has a stable identity but remove_file cannot delete it on
    // either supported platform, independent of test-user permissions.
    fs::create_dir(&transaction.staging).expect("undeletable staging fixture");
    transaction.state = crfty_core::OutputState::AbandonIntent {
        staging_identity: inspector
            .inspect_file(&transaction.staging)
            .expect("identity"),
    };
    let error = manager
        .recover_once(&transaction)
        .expect_err("removal must fail");
    assert!(
        error
            .to_string()
            .contains("failed to remove abandoned staging file")
    );
    assert!(transaction.staging.exists());
    assert_eq!(fs::read(&input).expect("input retained"), b"original");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn missing_partial_staging_is_abandoned_but_missing_ready_staging_is_preserved() {
    for ready in [false, true] {
        let directory = support::temp_dir("missing-staging").expect("temporary directory");
        let input = directory.path().join("input.mkv");
        let destination = directory.path().join("output.mkv");
        fs::write(&input, b"original").expect("input");
        let manager = OutputManager::new(FixtureByteInspector);
        let mut state = DurableState::default();
        let transaction = stage_output(
            &manager,
            &mut state,
            RunId(20),
            &input,
            &destination,
            Replacement::KeepOriginal,
            false,
        );
        if ready {
            fs::write(&transaction.staging, b"complete").expect("staging");
            let delta = ready_output(&manager, &current(&state, RunId(20))).expect("ready");
            fold_output(&mut state, delta);
            fs::rename(&transaction.staging, &destination).expect("promotion");
        } else {
            fs::remove_file(&transaction.staging).expect("adapter cleanup");
        }
        let result = manager.abandon_intent(&current(&state, RunId(20)));
        if ready {
            assert!(result.is_err());
            assert_eq!(
                fs::read(&destination).expect("preserved output"),
                b"complete"
            );
        } else {
            assert!(matches!(result, Ok(OutputDelta::Abandoned { .. })));
        }
        assert_eq!(fs::read(&input).expect("original"), b"original");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and assertions")]
fn exhausted_runtime_ids_do_not_prevent_engine_startup_or_queue_edits() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("exhausted-runtime-ids").expect("temporary directory");
    let data_dir = directory.path();
    let durable = DurableState {
        runtime_id_high_water: (1_u64 << 53) - 2,
        ..DurableState::default()
    };
    drop(HistoryStore::open(data_dir).expect("initialize database"));
    let mut database = rusqlite::Connection::open(data_dir.join("history.db")).expect("database");
    let transaction = database.transaction().expect("snapshot transaction");
    let records = crfty_core::encode_snapshot(
        "test",
        UnixMillis(0),
        crfty_core::JournalSequence(0),
        &durable,
    )
    .expect("snapshot");
    transaction
        .execute(
            "INSERT INTO operational_snapshot(singleton,record) VALUES(1,?)",
            [records],
        )
        .expect("seed snapshot");
    transaction
        .execute(
            "UPDATE history_meta SET runtime_high_water=? WHERE singleton=1",
            [durable.runtime_id_high_water.to_be_bytes()],
        )
        .expect("seed runtime high-water mark");
    transaction.commit().expect("commit seed snapshot");
    drop(database);
    let executable = std::env::current_exe().expect("test executable");
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: data_dir.to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: fixture_tools(MediaTools {
            ab_av1: std::path::PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
            ffmpeg: executable.clone(),
            ffprobe: executable,
        }),
        execution: ExecutionSettings::default(),
    })
    .expect("startup remains available after identity exhaustion");
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("startup snapshot") else {
        panic!("expected snapshot");
    };
    assert_eq!(
        snapshot.durable.runtime_id_high_water,
        durable.runtime_id_high_water
    );
    let added = engine
        .commands
        .queue_add_requests(vec![overflow_request(1)])
        .expect("queue edit");
    assert_eq!(
        added,
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    engine.shutdown().expect("engine shutdown");
}

#[test]
fn resources_protect_late_adds_and_retries_until_settlement()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = support::temp_dir("resource-reservation")?;
    let root = directory.path();
    let input = root.join("film.mp4");
    let target = root.join("film.mkv");
    let alias = root.join("linked.mkv");
    fs::write(&input, b"input")?;
    fs::write(&target, b"preimage")?;
    fs::hard_link(&target, &alias)?;
    let run_id = RunId(4);
    let transaction = OutputManager::new(FixtureByteInspector).plan(
        run_id,
        &input,
        &target,
        Replacement::RetireOriginal,
        true,
    )?;
    let driver = DriverHandle::start(root, root.join("config.json"))?;
    let sender = &driver.commands;
    let submit = |command| Ok(sender.submit(command)?);
    journal::begin_session(
        submit,
        vec![
            support::fixtures::conversion(alias.clone(), OutputTarget::Replace),
            support::fixtures::conversion(input, OutputTarget::Replace),
        ],
        fixture_available(),
    )?;
    let first = journal::reserve(submit)?;
    let failed = journal::prepare(
        submit,
        &first,
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: None,
        },
    )?;
    assert_eq!(failed.item_id, QueueItemId(1));
    assert_eq!(
        sender.submit(journal::terminal(
            &failed,
            ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture failure")),
            None,
        ))?,
        SuccessReply::Accepted
    );
    let active = journal::start_run(
        submit,
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: Some(Box::new(observe_transaction_input(&transaction))),
        },
    )?;
    assert_eq!(active.run_id, run_id);
    assert_eq!(
        sender.submit(journal::record_analysis(
            &active,
            fixture_analysis(&active.execution),
        ))?,
        SuccessReply::Accepted
    );
    sender.submit_worker(WorkerCommand::Output(OutputDelta::OutputStarted {
        transaction: Box::new(transaction),
    }))?;
    let retry = Command::Queue(QueueCommand::Retry {
        item_id: QueueItemId(1),
        patch: None,
    });
    for command in [retry.clone(), add_input(alias)] {
        assert!(
            matches!(sender.submit(command), Err(CommandError::Rejected { reason }) if reason == "input is reserved by an active output")
        );
    }
    assert!(
        matches!(sender.submit(add_input(root.join("unrelated.mkv")))?, SuccessReply::QueueAdded(summary) if summary.added == 1)
    );
    sender.submit_worker(WorkerCommand::Output(OutputDelta::Abandoned { run_id }))?;
    assert_eq!(sender.submit(retry)?, SuccessReply::Accepted);
    driver.shutdown()?;
    Ok(())
}

//! Media tool contract (ADR-023): the durable engine starts, replays, and
//! serves non-media commands when no tools are located; startup recovery
//! defers unsettled output transactions instead of settling blind; discovery
//! honours its precedence and fails closed on explicit tiers; and the
//! session-start capability probe gates the first claim, records provenance,
//! and stays cancellable.
#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]
use support::scenario::{self, Capability, ENCODED_MEDIA};

pub mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    Command, DurableDelta, EphemeralDelta, ExecutionSettings, MediaTool, OutputDelta, OutputTarget,
    ProbeFailure, QueueItemId, QueueItemState, Replacement, RunId, SessionCommand, SessionState,
    Settings, SettingsCommand, SuccessReply, ToolAvailability, ToolCapability, ToolLocationFailure,
    ToolPathSettings, ToolSource, ToolVerification, ToolsCommand, WorkerCommand,
};

use support::journal::{self, Placement, RunJournal};
use support::{fixture_available, fixtures::located, tool_file_name};

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    driver::{CommandError, DriverEvent, DriverHandle},
    output::{FixtureByteInspector, OutputManager},
    tools::{
        MediaTools,
        discovery::{self, DiscoveryEnvironment},
    },
};

/// Real discovery over an empty environment: nothing is located.
fn missing_tools() -> ToolsConfig {
    ToolsConfig::Discover(DiscoveryEnvironment::default())
}

fn engine_config(directory: &tempfile::TempDir, tools: ToolsConfig) -> EngineConfig {
    support::fixtures::engine_config(directory.path(), tools, ExecutionSettings::default())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn startup_without_tools_replays_and_serves_non_media_commands() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("tool-free-startup").expect("temporary directory");
    let data_dir = directory.path();
    let config_path = directory.path().join("config.json");

    let settings = Settings {
        hardware_decode: false,
        ..Settings::default()
    };
    let seeder = DriverHandle::start(data_dir, &config_path).expect("seeding driver");
    let _snapshot = seeder
        .events()
        .expect("event receiver")
        .recv()
        .expect("seed snapshot");
    assert_eq!(
        seeder
            .commands
            .add_to_queue(vec![support::fixtures::conversion(
                PathBuf::from("video.mkv"),
                OutputTarget::Replace
            )])
            .expect("seed add reply"),
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    assert_eq!(
        seeder
            .commands
            .submit(Command::Settings(SettingsCommand::Set {
                settings: settings.clone(),
            }))
            .expect("seed settings reply"),
        SuccessReply::Accepted
    );
    seeder.shutdown().expect("seeding driver shutdown");

    let engine =
        EngineRuntime::start(engine_config(&directory, missing_tools())).expect("tool-free start");
    let DriverEvent::Snapshot(snapshot) = engine.events.recv().expect("startup snapshot") else {
        panic!("expected startup snapshot first");
    };
    assert_eq!(snapshot.durable.queue.len(), 1);
    assert_eq!(
        snapshot.durable.queue.first().expect("queued item").id,
        QueueItemId(1)
    );
    assert_eq!(snapshot.settings, settings);
    let availability = engine.events.recv().expect("availability event");
    let DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(ToolAvailability::Missing {
        failures,
    })) = availability
    else {
        panic!("expected missing-tools availability after the snapshot: {availability:?}");
    };
    assert_eq!(
        failures,
        vec![
            ToolLocationFailure::NotOnSearchPath {
                tool: MediaTool::AbAv1
            },
            ToolLocationFailure::NotOnSearchPath {
                tool: MediaTool::Ffmpeg
            },
            ToolLocationFailure::NotOnSearchPath {
                tool: MediaTool::Ffprobe
            },
        ]
    );

    assert_eq!(
        engine
            .commands
            .queue_add_requests(vec![support::fixtures::conversion(
                PathBuf::from("another.mkv"),
                OutputTarget::Replace
            )])
            .expect("tool-free add reply"),
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    let mut updated = settings.clone();
    updated.output.overwrite_existing = true;
    engine
        .commands
        .submit_settings(SettingsCommand::Set { settings: updated })
        .expect("tool-free settings reply");
    let start = engine.commands.submit_session(SessionCommand::Start);
    let Err(CommandError::Rejected { reason }) = start else {
        panic!("expected tool-free session start rejection: {start:?}");
    };
    assert!(
        reason.starts_with("media tools are unavailable"),
        "{reason}"
    );
    for event in engine.events.try_iter() {
        assert!(
            !matches!(
                event,
                DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(
                    crfty_core::SessionState::Running
                ))
            ),
            "session must not run without tools: {event:?}"
        );
    }
    engine.shutdown().expect("tool-free shutdown");
}

#[test]
fn restoring_ffprobe_settles_deferred_output_without_a_restart() -> support::TestResult {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("tool-free-recovery")?;
    let data_dir = directory.path();
    let input = directory.path().join("input.mp4");
    let final_path = directory.path().join("already-av1.mkv");
    fs::write(&input, b"input bytes")?;
    let manager = OutputManager::new(FixtureByteInspector);
    let transaction = manager.plan(
        RunId(2),
        &input,
        &final_path,
        Replacement::RetireOriginal,
        false,
    )?;
    let initial = manager.create_staging(&transaction)?;
    fs::write(&transaction.staging, ENCODED_MEDIA)?;

    let media_tools = fixture_media(&fixture_path_directory(&directory)?);
    let inspector = crfty_engine::media::MediaInspector::new(media_tools.ffprobe.clone());
    let cancellation = crfty_engine::job::CancellationSource::new();
    let observation = inspector.observe(&input, &cancellation.token())?;
    let staging_identity =
        inspector.inspect_artifact(&transaction.staging, &cancellation.token())?;
    let mut journal = RunJournal::default();
    journal::begin_session(
        |command| journal.submit(command),
        vec![support::fixtures::conversion(
            input.clone(),
            OutputTarget::Replace,
        )],
        fixture_available(),
    )?;
    let run = journal::start_run(
        |command| journal.submit(command),
        Placement::Local {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            observation: Some(Box::new(observation)),
        },
    )?;
    assert_eq!(run.run_id, transaction.run_id);
    journal.submit(journal::record_analysis(
        &run,
        support::fixture_analysis(&run.execution),
    ))?;
    for delta in [
        OutputDelta::OutputStarted {
            transaction: Box::new(transaction.clone()),
        },
        OutputDelta::StagingCreated {
            run_id: run.run_id,
            initial,
        },
        OutputDelta::OutputReady {
            run_id: run.run_id,
            staging_identity,
        },
    ] {
        journal.submit(Command::Worker(WorkerCommand::Output(delta)))?;
    }
    journal.write(data_dir)?;

    let deferred = EngineRuntime::start(engine_config(&directory, missing_tools()))?;
    let DriverEvent::Snapshot(snapshot) = deferred.events.recv()? else {
        panic!("expected deferred snapshot");
    };
    assert!(
        matches!(
            snapshot.durable.queue.first().ok_or("queued item")?.state,
            QueueItemState::Running { .. }
        ),
        "item must stay active while settlement is deferred: {snapshot:?}"
    );
    let deferred_transaction = snapshot
        .durable
        .outputs
        .get(&RunId(2))
        .ok_or("deferred transaction")?;
    assert!(!deferred_transaction.is_settled());
    assert!(transaction.staging.exists(), "staging must be untouched");
    assert!(matches!(
        deferred.commands.submit_session(SessionCommand::Start),
        Err(CommandError::Rejected { .. })
    ));
    let mut settings = Settings::default();
    settings.tools.ffprobe = Some(media_tools.ffprobe);
    deferred
        .commands
        .submit_settings(SettingsCommand::Set { settings })?;
    loop {
        match deferred
            .events
            .recv_timeout(std::time::Duration::from_secs(5))?
        {
            DriverEvent::Durable(DurableDelta::ItemFinished {
                run_id: RunId(2),
                outcome,
                ..
            }) => {
                assert!(matches!(
                    outcome,
                    crfty_core::ItemOutcome::Converted(
                        crfty_core::EncodeCompletion::RecoveredAtStartup
                    )
                ));
                break;
            }
            DriverEvent::Fatal { message } => panic!("recovery stopped the driver: {message}"),
            _ => {}
        }
    }
    assert!(!input.exists());
    assert_eq!(fs::read(final_path)?, ENCODED_MEDIA);
    deferred.shutdown()?;
    Ok(())
}

/// A PATH-style directory holding contract-fixture copies that answer the
/// ffprobe JSON version document and the synthetic capability probes.
fn fixture_path_directory(directory: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    let path_dir = directory.path().join("bin");
    fs::create_dir(&path_dir)?;
    for tool in ["ffmpeg", "ffprobe", "ab-av1"] {
        fs::copy(
            support::contract_fixture(),
            path_dir.join(tool_file_name(tool)),
        )?;
    }
    Ok(path_dir)
}

fn fixture_media(path_dir: &Path) -> MediaTools {
    MediaTools {
        ab_av1: path_dir.join(tool_file_name("ab-av1")),
        ffmpeg: path_dir.join(tool_file_name("ffmpeg")),
        ffprobe: path_dir.join(tool_file_name("ffprobe")),
    }
}

fn search_path_environment(path_dir: &Path) -> DiscoveryEnvironment {
    DiscoveryEnvironment {
        ab_av1_override: None,
        ffmpeg_override: None,
        ffprobe_override: None,
        search_path: Some(path_dir.as_os_str().to_owned()),
    }
}

/// Directs the fixture's capability probe: see `fake_capability_probe`.
#[expect(clippy::expect_used, reason = "fixture setup")]
fn write_probe_marker(path_dir: &Path, capability: Capability) {
    scenario::set_capability(path_dir, capability).expect("probe scenario");
}

#[test]
fn discovery_reports_every_tool_missing_when_no_tier_provides_one() {
    let availability = discovery::discover(
        &DiscoveryEnvironment::default(),
        &ToolPathSettings::default(),
    );
    assert_eq!(
        availability,
        ToolAvailability::Missing {
            failures: vec![
                ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::AbAv1
                },
                ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::Ffmpeg
                },
                ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::Ffprobe
                },
            ],
        }
    );
}

#[test]
fn discovery_locates_search_path_tools_without_verifying_them() -> support::TestResult {
    let directory = support::temp_dir("discovery-search-path")?;
    let path_dir = fixture_path_directory(&directory)?;
    let availability = discovery::discover(
        &search_path_environment(&path_dir),
        &ToolPathSettings::default(),
    );
    assert_eq!(
        availability,
        ToolAvailability::Located {
            tools: located(fixture_media(&path_dir), ToolSource::SearchPath),
            verification: ToolVerification::Pending,
        }
    );
    Ok(())
}

#[test]
fn relative_environment_overrides_locate_absolute_paths() -> support::TestResult {
    let relative = Path::new("Cargo.toml");
    let environment = DiscoveryEnvironment {
        ab_av1_override: Some(relative.as_os_str().to_owned()),
        ffmpeg_override: Some(relative.as_os_str().to_owned()),
        ffprobe_override: Some(relative.as_os_str().to_owned()),
        search_path: None,
    };
    let ToolAvailability::Located { tools, .. } =
        discovery::discover(&environment, &ToolPathSettings::default())
    else {
        panic!("relative overrides naming files must be located");
    };
    let expected = std::env::current_dir()?.join(relative);
    for tool in [tools.ab_av1, tools.ffmpeg, tools.ffprobe] {
        assert_eq!(tool.source, ToolSource::Environment);
        assert_eq!(tool.path, expected);
    }
    Ok(())
}

#[test]
fn settings_paths_win_over_the_search_path_and_fail_closed() -> support::TestResult {
    let directory = support::temp_dir("discovery-settings")?;
    let path_dir = fixture_path_directory(&directory)?;
    let media = fixture_media(&path_dir);

    let configured = ToolPathSettings {
        ab_av1: Some(media.ab_av1.clone()),
        ffmpeg: Some(media.ffmpeg.clone()),
        ffprobe: Some(media.ffprobe.clone()),
    };
    assert_eq!(
        discovery::discover(&DiscoveryEnvironment::default(), &configured),
        ToolAvailability::Located {
            tools: located(media, ToolSource::Settings),
            verification: ToolVerification::Pending,
        }
    );

    // A configured path that names nothing is a defect to report, not a
    // reason to fall through to whatever PATH holds.
    let dangling = directory.path().join("missing-ffmpeg");
    let half_configured = ToolPathSettings {
        ab_av1: None,
        ffmpeg: Some(dangling.clone()),
        ffprobe: None,
    };
    assert_eq!(
        discovery::discover(&search_path_environment(&path_dir), &half_configured),
        ToolAvailability::Missing {
            failures: vec![ToolLocationFailure::SettingsPathIsNotAFile {
                tool: MediaTool::Ffmpeg,
                path: dangling,
            }],
        }
    );
    Ok(())
}

#[test]
fn environment_overrides_win_over_settings_and_fail_closed() -> support::TestResult {
    let directory = support::temp_dir("discovery-environment")?;
    let path_dir = fixture_path_directory(&directory)?;
    let media = fixture_media(&path_dir);
    let dangling = directory.path().join("missing-ffprobe");

    // Settings name files that do not exist, yet the override wins outright.
    let stale_settings = ToolPathSettings {
        ab_av1: None,
        ffmpeg: Some(dangling.clone()),
        ffprobe: Some(dangling.clone()),
    };
    let overrides = DiscoveryEnvironment {
        ab_av1_override: Some(media.ab_av1.clone().into_os_string()),
        ffmpeg_override: Some(media.ffmpeg.clone().into_os_string()),
        ffprobe_override: Some(media.ffprobe.clone().into_os_string()),
        search_path: None,
    };
    assert_eq!(
        discovery::discover(&overrides, &stale_settings),
        ToolAvailability::Located {
            tools: located(media, ToolSource::Environment),
            verification: ToolVerification::Pending,
        }
    );

    let broken_override = DiscoveryEnvironment {
        ab_av1_override: None,
        ffmpeg_override: None,
        ffprobe_override: Some(dangling.clone().into_os_string()),
        search_path: Some(path_dir.as_os_str().to_owned()),
    };
    assert_eq!(
        discovery::discover(&broken_override, &ToolPathSettings::default()),
        ToolAvailability::Missing {
            failures: vec![ToolLocationFailure::EnvironmentPathIsNotAFile {
                tool: MediaTool::Ffprobe,
                path: dangling,
            }],
        }
    );
    Ok(())
}

fn wait_for_session(
    events: &std::sync::mpsc::Receiver<DriverEvent>,
    expected: SessionState,
) -> support::TestResult {
    let _seen = support::drain_until(
        events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(session)) if *session == expected
            )
        },
        "session state change",
    )?;
    Ok(())
}

fn is_verified(tools: &ToolAvailability) -> bool {
    matches!(
        tools,
        ToolAvailability::Located {
            verification: ToolVerification::Verified { .. },
            ..
        }
    )
}

fn is_pending(tools: &ToolAvailability) -> bool {
    matches!(
        tools,
        ToolAvailability::Located {
            verification: ToolVerification::Pending,
            ..
        }
    )
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn session_start_probes_located_tools_and_records_their_revisions() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("probe-verifies").expect("temporary directory");
    let path_dir = fixture_path_directory(&directory).expect("fixture PATH");
    let input = directory.path().join("video.mkv");
    fs::write(&input, vec![7_u8; 8192]).expect("input media");
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))
    .expect("engine start");
    let pending = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "pending tools after startup",
    )
    .expect("tools event");
    assert_eq!(
        pending,
        ToolAvailability::Located {
            tools: located(fixture_media(&path_dir), ToolSource::SearchPath),
            verification: ToolVerification::Pending,
        }
    );

    assert_eq!(
        engine
            .commands
            .queue_add_requests(vec![support::fixtures::conversion(
                input,
                OutputTarget::Replace
            )])
            .expect("add reply"),
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start reply");
    let verified =
        support::wait_for_tools(&engine.events, EVENT_TIMEOUT, is_verified, "verified tools")
            .expect("tools event");
    let ToolAvailability::Located {
        verification:
            ToolVerification::Verified {
                revisions,
                hardware_decoders,
            },
        ..
    } = verified
    else {
        unreachable!();
    };
    // The fixture FFmpeg offers exactly one hardware decoder.
    assert_eq!(
        hardware_decoders,
        std::collections::BTreeSet::from([crfty_core::HardwareDecoder::H264Cuvid])
    );
    assert_eq!(
        revisions.ab_av1,
        crfty_engine::tools::executable_revision(&PathBuf::from(env!(
            "CARGO_BIN_EXE_crfty-contract-fixture"
        )))
        .expect("fixture revision")
    );
    assert_eq!(revisions.ffmpeg, "fixture-8.1.2");
    assert_eq!(revisions.encoder, "fixture-8.1.2");

    // The probed revisions are the provenance frozen into the claim.
    let seen = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Durable(DurableDelta::ItemPrepared { .. })
            )
        },
        "prepared claim",
    )
    .expect("event stream");
    let Some(DriverEvent::Durable(DurableDelta::ItemPrepared { spec, .. })) = seen.last() else {
        unreachable!();
    };
    assert_eq!(
        spec.execution.profile.revisions.ab_av1,
        crfty_engine::tools::executable_revision(&PathBuf::from(env!(
            "CARGO_BIN_EXE_crfty-contract-fixture"
        )))
        .expect("fixture revision")
    );
    assert_eq!(spec.execution.profile.revisions.ffmpeg, "fixture-8.1.2");
    assert_eq!(spec.execution.profile.revisions.encoder, "fixture-8.1.2");
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn incapable_tools_fail_verification_and_never_reserve_an_item() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("probe-incapable").expect("temporary directory");
    let path_dir = fixture_path_directory(&directory).expect("fixture PATH");
    write_probe_marker(&path_dir, Capability::MissingEncoder);
    let input = directory.path().join("video.mkv");
    fs::write(&input, vec![7_u8; 8192]).expect("input media");
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))
    .expect("engine start");
    let _pending = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "pending tools after startup",
    )
    .expect("tools event");
    assert_eq!(
        engine
            .commands
            .queue_add_requests(vec![support::fixtures::conversion(
                input,
                OutputTarget::Replace
            )])
            .expect("add reply"),
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start reply");
    let failed = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| {
            matches!(
                tools,
                ToolAvailability::Located {
                    verification: ToolVerification::Failed(_),
                    ..
                }
            )
        },
        "failed verification",
    )
    .expect("tools event");
    let ToolAvailability::Located {
        verification:
            ToolVerification::Failed(ProbeFailure::Unsupported {
                capability,
                diagnostic,
            }),
        ..
    } = failed
    else {
        panic!("expected an unsupported-capability failure: {failed:?}");
    };
    assert_eq!(capability, ToolCapability::Svtav1Encoder);
    assert!(diagnostic.contains("libsvtav1"), "{diagnostic}");

    // The session ends without a claim: the item is still queued.
    let seen = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(SessionState::Idle))
            )
        },
        "idle after failed verification",
    )
    .expect("event stream");
    assert!(
        !seen.iter().any(|event| matches!(
            event,
            DriverEvent::Durable(DurableDelta::ItemReserved { .. })
        )),
        "an unverified session must not reserve: {seen:?}"
    );
    engine.shutdown().expect("engine shutdown");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn shutdown_terminates_a_hanging_probe_promptly() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("probe-hang").expect("temporary directory");
    let path_dir = fixture_path_directory(&directory).expect("fixture PATH");
    write_probe_marker(&path_dir, Capability::HangEncoder);
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))
    .expect("engine start");
    let _pending = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "pending tools after startup",
    )
    .expect("tools event");
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start reply");
    wait_for_session(&engine.events, SessionState::Running).expect("session event");
    // Let the worker reach the hanging encoder step before pulling the plug.
    std::thread::sleep(std::time::Duration::from_millis(500));
    let started = std::time::Instant::now();
    engine.shutdown().expect("engine shutdown");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "shutdown waited on the hanging probe for {:?}",
        started.elapsed()
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn rediscovery_and_changed_tool_paths_replace_the_located_tools() {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("rediscover").expect("temporary directory");
    let path_dir = fixture_path_directory(&directory).expect("fixture PATH");
    let media = fixture_media(&path_dir);
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))
    .expect("engine start");
    let _pending = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "pending tools after startup",
    )
    .expect("tools event");
    // An empty queue: the session only probes, then finishes.
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start reply");
    let _verified =
        support::wait_for_tools(&engine.events, EVENT_TIMEOUT, is_verified, "verified tools")
            .expect("tools event");
    wait_for_session(&engine.events, SessionState::Idle).expect("session event");

    // Rediscovery starts verification over on the same tools.
    engine
        .commands
        .submit_tools(ToolsCommand::Rediscover)
        .expect("rediscover reply");
    let republished = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "rediscovered tools",
    )
    .expect("tools event");
    assert_eq!(
        republished,
        ToolAvailability::Located {
            tools: located(media.clone(), ToolSource::SearchPath),
            verification: ToolVerification::Pending,
        }
    );

    // A changed Settings path rediscovers on its own, and a dangling one
    // fails closed even though PATH still holds working tools.
    let dangling = directory.path().join("missing-ffmpeg");
    let mut settings = Settings::default();
    settings.tools.ffmpeg = Some(dangling.clone());
    engine
        .commands
        .submit_settings(SettingsCommand::Set {
            settings: settings.clone(),
        })
        .expect("settings reply");
    let immediate_start = engine.commands.submit_session(SessionCommand::Start);
    assert!(matches!(
        immediate_start,
        Err(CommandError::Rejected { .. })
    ));
    let missing = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| matches!(tools, ToolAvailability::Missing { .. }),
        "missing after dangling settings path",
    )
    .expect("tools event");
    assert_eq!(
        missing,
        ToolAvailability::Missing {
            failures: vec![ToolLocationFailure::SettingsPathIsNotAFile {
                tool: MediaTool::Ffmpeg,
                path: dangling.clone(),
            }],
        }
    );
    let start = engine.commands.submit_session(SessionCommand::Start);
    let Err(CommandError::Rejected { reason }) = start else {
        panic!("expected a fail-closed session start: {start:?}");
    };
    assert!(reason.contains("configured ffmpeg path"), "{reason}");
    assert!(
        !reason.contains(&dangling.to_string_lossy().into_owned()),
        "rejection reasons never carry paths: {reason}"
    );

    settings.tools = ToolPathSettings {
        ab_av1: Some(media.ab_av1.clone()),
        ffmpeg: Some(media.ffmpeg.clone()),
        ffprobe: Some(media.ffprobe.clone()),
    };
    engine
        .commands
        .submit_settings(SettingsCommand::Set { settings })
        .expect("settings reply");
    let configured = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| matches!(tools, ToolAvailability::Located { .. }),
        "tools from settings paths",
    )
    .expect("tools event");
    assert_eq!(
        configured,
        ToolAvailability::Located {
            tools: located(media, ToolSource::Settings),
            verification: ToolVerification::Pending,
        }
    );
    engine.shutdown().expect("engine shutdown");
}

#[test]
fn rejected_recheck_and_settings_edits_leave_an_active_queue_running() -> support::TestResult {
    let _serial = support::lock_engine();
    let directory = support::temp_dir("active-tool-recheck")?;
    let path_dir = fixture_path_directory(&directory)?;
    let first = directory.path().join("first.mkv");
    let second = directory.path().join("second.mkv");
    support::fixtures::write_distinct_media(&first, 1)?;
    support::fixtures::write_distinct_media(&second, 2)?;
    scenario::set(
        &first,
        &scenario::MediaScenario {
            search: scenario::Search::WaitForRelease,
            ..Default::default()
        },
    )?;
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))?;
    assert_eq!(
        engine
            .commands
            .queue_add_requests(vec![
                support::fixtures::conversion(first.clone(), OutputTarget::Replace),
                support::fixtures::conversion(second.clone(), OutputTarget::Replace),
            ])?
            .added,
        2,
    );
    engine.commands.submit_session(SessionCommand::Start)?;
    let _prepared = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Durable(DurableDelta::ItemPrepared { .. })
            )
        },
        "first prepared claim",
    )?;

    let mut settings = engine.commands.read_settings()?;
    let mut invalid_during_run = settings.clone();
    invalid_during_run.hardware_decode = !settings.hardware_decode;
    invalid_during_run.privacy.anonymize_history = true;
    for reply in [
        engine.commands.submit_tools(ToolsCommand::Rediscover),
        engine
            .commands
            .submit_settings(SettingsCommand::SetToolPath {
                tool: MediaTool::Ffmpeg,
                path: Some(directory.path().join("missing-ffmpeg")),
            }),
        engine
            .commands
            .submit_settings(SettingsCommand::SetPreferences {
                settings: invalid_during_run,
            }),
    ] {
        assert!(
            matches!(reply, Err(CommandError::Rejected { .. })),
            "{reply:?}"
        );
    }
    assert_eq!(engine.commands.read_settings()?, settings);
    settings.privacy.anonymize_history = true;
    engine
        .commands
        .submit_settings(SettingsCommand::SetPreferences {
            settings: settings.clone(),
        })?;
    assert_eq!(engine.commands.read_settings()?, settings);

    fs::write(first.with_extension("search-release"), b"continue")?;
    let settled = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(SessionState::Idle))
            )
        },
        "both jobs finished",
    )?;
    assert_eq!(
        settled
            .iter()
            .filter(|event| matches!(
                event,
                DriverEvent::Durable(DurableDelta::ItemFinished {
                    outcome: crfty_core::ItemOutcome::Converted(_),
                    ..
                })
            ))
            .count(),
        2,
        "{settled:?}"
    );
    assert_eq!(fs::read(first)?, ENCODED_MEDIA);
    assert_eq!(fs::read(second)?, ENCODED_MEDIA);

    engine.commands.submit_tools(ToolsCommand::Rediscover)?;
    let _pending = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        is_pending,
        "rediscovered tools after active queue",
    )?;
    engine.shutdown()?;
    Ok(())
}

#[test]
fn force_stop_cancels_the_session_probe_before_a_run_exists_and_allows_restart() {
    let _serial = support::lock_engine();
    assert_session_probe_settles(Capability::HangEncoder, true);
}

#[test]
fn synthetic_search_deadline_settles_internal_probe_and_allows_restart() {
    let _serial = support::lock_engine();
    assert_session_probe_settles(Capability::HangSearch, false);
}

#[expect(clippy::expect_used, reason = "test assertion")]
fn assert_session_probe_settles(capability: Capability, cancel: bool) {
    let directory = support::temp_dir("probe-settle").expect("temporary directory");
    let path_dir = fixture_path_directory(&directory).expect("fixture PATH");
    write_probe_marker(&path_dir, capability);
    let engine = EngineRuntime::start(engine_config(
        &directory,
        ToolsConfig::Discover(search_path_environment(&path_dir)),
    ))
    .expect("engine");
    let _pending =
        support::wait_for_tools(&engine.events, EVENT_TIMEOUT, is_pending, "pending tools")
            .expect("tools event");
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start");
    let heartbeat = scenario::capability_path(&path_dir).with_extension("heartbeat");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !heartbeat.metadata().is_ok_and(|file| file.len() > 0) {
        assert!(std::time::Instant::now() < deadline, "probe did not start");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    if cancel {
        engine
            .commands
            .submit_session(SessionCommand::ForceStop)
            .expect("stop");
    } else {
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(45);
        loop {
            let event = engine
                .events
                .recv_timeout(limit.saturating_duration_since(std::time::Instant::now()))
                .expect("search deadline");
            if let DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(
                ToolAvailability::Located {
                    verification: ToolVerification::Failed(failure),
                    ..
                },
            )) = event
            {
                assert_eq!(
                    failure,
                    ProbeFailure::TimedOut {
                        capability: ToolCapability::AbAv1Json
                    }
                );
                break;
            }
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    wait_for_session(&engine.events, SessionState::Idle).expect("session event");
    loop {
        let before = fs::read(&heartbeat).expect("heartbeat");
        std::thread::sleep(std::time::Duration::from_millis(200));
        if !before.is_empty() && before == fs::read(&heartbeat).expect("heartbeat") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "probe descendants did not settle"
        );
    }
    write_probe_marker(&path_dir, Capability::Pass);
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("restart");
    let _verified = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| {
            matches!(
                tools,
                ToolAvailability::Located {
                    verification: ToolVerification::Verified { .. },
                    ..
                }
            )
        },
        "verified tools after restart",
    )
    .expect("tools event");
    wait_for_session(&engine.events, SessionState::Idle).expect("session event");
    engine.shutdown().expect("shutdown");
}

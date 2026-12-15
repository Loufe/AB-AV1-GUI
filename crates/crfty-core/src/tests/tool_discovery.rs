use std::path::PathBuf;

use crate::test_support::{
    add_command, apply_ok, apply_rejected, located_tools, start_session_with_tools, tool_revisions,
    verified_tools,
};
use crate::{
    AppState, Command, Effect, EphemeralDelta, LocatedTool, LocatedTools, MediaTool,
    PrepareCommand, ProbeFailure, SessionCommand, SessionState, Settings, SettingsCommand,
    SuccessReply, SystemCommand, ToolAvailability, ToolCapability, ToolLocationFailure,
    ToolPathSettings, ToolSource, ToolVerification, ToolsCommand,
};

#[test]
fn preparation_requires_verified_tools() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session_with_tools(
        &mut state,
        ToolAvailability::Located {
            tools: located_tools(),
            verification: ToolVerification::Pending,
        },
    );
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected a reservation");
    };
    let prepared = apply_rejected(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            observation: None,
        }),
    );
    assert!(prepared.reason.contains("not been verified"));
}

#[test]
fn session_start_requires_located_tools_and_discovery_is_idempotent() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let blocked = apply_rejected(&mut state, Command::Session(SessionCommand::Start));
    let reason = blocked.reason;
    assert!(
        reason.starts_with("media tools are unavailable"),
        "{reason}"
    );
    assert_eq!(state.session, SessionState::Idle);

    let discovered = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: verified_tools(),
        }),
    );
    assert_eq!(discovered.reply, SuccessReply::Accepted);
    assert_eq!(
        discovered.ephemeral,
        vec![EphemeralDelta::ToolsChanged(verified_tools())]
    );
    assert_eq!(state.tools, verified_tools());

    let unchanged = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: verified_tools(),
        }),
    );
    assert_eq!(unchanged.reply, SuccessReply::Accepted);
    assert!(unchanged.ephemeral.is_empty());

    let started = apply_ok(&mut state, Command::Session(SessionCommand::Start));
    assert_eq!(started.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Running);

    let refused = apply_rejected(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: vec![ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::Ffmpeg,
                }],
            },
        }),
    );
    assert!(refused.reason.contains("until the queue is idle"));
    assert_eq!(state.tools, verified_tools());
}

#[test]
fn a_tool_probe_result_applies_only_to_the_tools_it_was_taken_on() {
    let mut state = AppState::default();
    let _located = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Located {
                tools: located_tools(),
                verification: ToolVerification::Pending,
            },
        }),
    );

    let verified = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Verified {
                revisions: tool_revisions(),
                hardware_decoders: std::collections::BTreeSet::new(),
            },
        }),
    );
    assert_eq!(verified.reply, SuccessReply::Accepted);
    assert_eq!(
        verified.ephemeral,
        vec![EphemeralDelta::ToolsChanged(verified_tools())]
    );

    // Discovery replaced the tools; a late probe of the old pair is dropped.
    let replaced = LocatedTools {
        ffmpeg: LocatedTool {
            source: ToolSource::Settings,
            path: PathBuf::from("/opt/ffmpeg/bin/ffmpeg"),
        },
        ..located_tools()
    };
    let _rediscovered = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Located {
                tools: replaced.clone(),
                verification: ToolVerification::Pending,
            },
        }),
    );
    let stale = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Failed(ProbeFailure::TimedOut {
                capability: ToolCapability::VmafFilter,
            }),
        }),
    );
    assert_eq!(stale.reply, SuccessReply::Accepted);
    assert!(stale.ephemeral.is_empty());
    assert_eq!(
        state.tools,
        ToolAvailability::Located {
            tools: replaced,
            verification: ToolVerification::Pending,
        }
    );

    // Nothing located: a probe result has no tools to attach to.
    let _missing = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: vec![ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::Ffmpeg,
                }],
            },
        }),
    );
    let orphaned = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Pending,
        }),
    );
    assert!(orphaned.ephemeral.is_empty());
    assert!(matches!(state.tools, ToolAvailability::Missing { .. }));
}

#[test]
fn a_failed_verification_still_lets_a_session_start_so_the_worker_re_probes() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _located = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Located {
                tools: located_tools(),
                verification: ToolVerification::Failed(ProbeFailure::Unsupported {
                    capability: ToolCapability::Svtav1Encoder,
                    diagnostic: "Unknown encoder 'libsvtav1'".to_owned(),
                }),
            },
        }),
    );
    let started = apply_ok(&mut state, Command::Session(SessionCommand::Start));
    assert_eq!(started.reply, SuccessReply::Accepted);
    assert_eq!(started.effects, vec![Effect::StartWorker]);
}

#[test]
fn rejection_reasons_for_missing_tools_never_carry_paths() {
    let mut state = AppState::default();
    let secret = "/home/someone/private/ffmpeg";
    let _missing = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: vec![
                    ToolLocationFailure::SettingsPathIsNotAFile {
                        tool: MediaTool::Ffmpeg,
                        path: PathBuf::from(secret),
                    },
                    ToolLocationFailure::EnvironmentPathIsNotAFile {
                        tool: MediaTool::Ffprobe,
                        path: PathBuf::from(secret),
                    },
                ],
            },
        }),
    );
    let blocked = apply_rejected(&mut state, Command::Session(SessionCommand::Start));
    let reason = blocked.reason;
    assert!(!reason.contains(secret), "{reason}");
    assert!(reason.contains("configured ffmpeg path"), "{reason}");
    assert!(reason.contains("ffprobe environment override"), "{reason}");
    for failure in [
        ProbeFailure::CouldNotRun {
            capability: ToolCapability::FfprobeVersion,
            detail: "permission denied".to_owned(),
        },
        ProbeFailure::TimedOut {
            capability: ToolCapability::Svtav1Encoder,
        },
        ProbeFailure::Unsupported {
            capability: ToolCapability::VmafFilter,
            diagnostic: format!("No such filter at {secret}"),
        },
        ProbeFailure::InvalidVersionDocument {
            detail: "missing program_version".to_owned(),
        },
    ] {
        assert!(!failure.summary().contains(secret), "{}", failure.summary());
    }
}

#[test]
fn rediscover_and_changed_tool_paths_ask_the_engine_to_discover() {
    let mut state = AppState::default();
    let rediscover = apply_ok(&mut state, Command::Tools(ToolsCommand::Rediscover));
    assert_eq!(rediscover.reply, SuccessReply::Accepted);
    assert_eq!(
        rediscover.effects,
        vec![Effect::DiscoverTools {
            request: 1,
            configured: ToolPathSettings::default(),
        }]
    );
    assert_eq!(state.tools, ToolAvailability::Discovering { request: 1 });

    let mut settings = Settings::default();
    settings.tools.ffmpeg = Some(PathBuf::from(if cfg!(windows) {
        r"C:\tools\ffmpeg.exe"
    } else {
        "/opt/ffmpeg/bin/ffmpeg"
    }));
    let changed = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set {
            settings: settings.clone(),
        }),
    );
    assert_eq!(changed.reply, SuccessReply::Accepted);
    assert_eq!(
        changed.effects,
        vec![
            Effect::DiscoverTools {
                request: 2,
                configured: settings.tools.clone(),
            },
            Effect::WriteSettings {
                settings: settings.clone(),
            },
        ]
    );

    // Same tool paths again: settings are rewritten, discovery is not rerun.
    settings.hardware_decode = false;
    let unrelated = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set {
            settings: settings.clone(),
        }),
    );
    assert_eq!(unrelated.effects, vec![Effect::WriteSettings { settings }]);

    // A configured path that is not absolute is refused before any effect.
    let mut relative = Settings::default();
    relative.tools.ffprobe = Some(PathBuf::from("bin/ffprobe"));
    let refused = apply_rejected(
        &mut state,
        Command::Settings(SettingsCommand::Set { settings: relative }),
    );
    assert_eq!(
        refused.reason,
        "configured ffprobe path must be absolute".to_owned()
    );
}

#[test]
fn start_waits_for_the_latest_discovery_result() {
    let mut state = AppState::default();
    let located = verified_tools();
    let _initial = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: located.clone(),
        }),
    );
    let _first = apply_ok(&mut state, Command::Tools(ToolsCommand::Rediscover));
    let _second = apply_ok(&mut state, Command::Tools(ToolsCommand::Rediscover));
    let _stale = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsRediscovered {
            request: 1,
            availability: located.clone(),
        }),
    );
    assert_eq!(state.tools, ToolAvailability::Discovering { request: 2 });
    let rejected = apply_rejected(&mut state, Command::Session(SessionCommand::Start));
    assert_eq!(rejected.reason, "media tool discovery is still running");

    let _latest = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsRediscovered {
            request: 2,
            availability: located,
        }),
    );
    let started = apply_ok(&mut state, Command::Session(SessionCommand::Start));
    assert_eq!(started.effects, vec![Effect::StartWorker]);
}

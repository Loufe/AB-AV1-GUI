use std::path::PathBuf;

mod source_continuity;

use proptest::prelude::*;

use crate::journal::{
    COMPACTION_HARD_LIMIT_BYTES, COMPACTION_IDLE_MIN_RATIO, JOURNAL_SCHEMA_VERSION,
};
use crate::policy::{Eligibility, evaluate_eligibility};
use crate::reducer::validate_terminal_evidence;

use crate::{
    AnalysisActivity, AnalysisCommand, AnalysisDisplayText, AnalysisFileScan, AnalysisGenerationId,
    AnalysisIntent, AnalysisProfile, AnalysisResult, AnalysisRow, AnalysisRowEntry, AnalysisRowId,
    AnalysisScanFailure, AppState, ArtifactIdentity, BasicScanDisposition,
    COMPACTION_IDLE_MIN_JOURNAL_BYTES, ClaimId, Command, CompletionEvidence, ConflictKind,
    ContentKey, ConversionRun, Crf, CurrentFileIdentity, DecodeMode, DecodePreference,
    DefaultOutputMode, DestructiveIdentity, DestructiveObservation, DurableDelta, DurationMs,
    Effect, EphemeralDelta, ExecutionSettings, FailureFacts, FailureKind, FileRecord,
    FileSystemFacts, FileSystemId, FileTimeNs, HistoryCommand, ImportPath, ImportedHistoryRecord,
    ImportedProvenance, ItemOutcome, JobAction, JobPhase, JobProgress, JournalEnvelope,
    JournalSequence, LocatedTool, LocatedTools, MediaContainer, MediaObservation, MediaTool,
    Operation, OutputDelta, OutputRecoveryAction, OutputState, OutputTarget, OutputTransaction,
    OverwriteDecision, ParkedResolution, ParkedStatus, PathBinding, PathHash, PhaseSpan,
    ProbeFailure, ProjectionCommand, QualityMetric, QualityScore, QualityTarget, QueueAddRequest,
    QueueCommand, QueueItemEdit, QueueItemId, QueueItemState, Replacement, RunId,
    SearchMeasurement, SessionAggregates, SessionCommand, SessionState, Settings, SettingsCommand,
    SkipReason, SuccessReply, SystemCommand, Telemetry, ToolAvailability, ToolCapability,
    ToolLocationFailure, ToolPathSettings, ToolRevisions, ToolSource, ToolVerification,
    ToolsCommand, UnixMillis, VideoCodec, VideoMeta, WorkerCommand, compaction_due,
    compaction_quiescent, encode_record, encode_snapshot, observations, permitted_profiles,
    recover_output, replay, resolve_parked, select_job_action,
};

fn apply_ok(state: &mut AppState, command: Command) -> crate::Applied {
    match crate::apply(state, command) {
        Ok(applied) => applied,
        Err(rejection) => panic!("command unexpectedly rejected: {}", rejection.reason),
    }
}

fn apply_rejected(state: &mut AppState, command: Command) -> crate::Rejection {
    match crate::apply(state, command) {
        Err(rejection) => rejection,
        Ok(applied) => panic!("command unexpectedly accepted: {:?}", applied.reply),
    }
}

fn revisions() -> ToolRevisions {
    ToolRevisions {
        ab_av1: "test-ab-av1".to_owned(),
        ffmpeg: "test-ffmpeg".to_owned(),
        encoder: "test-svt".to_owned(),
    }
}

fn located_tools() -> LocatedTools {
    LocatedTools {
        ab_av1: (LocatedTool {
            source: ToolSource::SearchPath,
            path: PathBuf::from("/usr/bin/ffmpeg"),
        })
        .clone(),
        ffmpeg: LocatedTool {
            source: ToolSource::SearchPath,
            path: PathBuf::from("/usr/bin/ffmpeg"),
        },
        ffprobe: LocatedTool {
            source: ToolSource::SearchPath,
            path: PathBuf::from("/usr/bin/ffprobe"),
        },
    }
}

/// Verified tools with no hardware decoder, so a composed claim decodes in
/// software and matches [`execution`] exactly.
fn located() -> ToolAvailability {
    located_with_decoders(&[])
}

fn located_with_decoders(decoders: &[crate::HardwareDecoder]) -> ToolAvailability {
    ToolAvailability::Located {
        tools: located_tools(),
        verification: ToolVerification::Verified {
            revisions: revisions(),
            hardware_decoders: decoders.iter().copied().collect(),
        },
    }
}

fn execution() -> ExecutionSettings {
    let mut profile = AnalysisProfile::production();
    let revisions = revisions();
    profile.ab_av1_revision = revisions.ab_av1;
    profile.ffmpeg_revision = revisions.ffmpeg;
    profile.encoder_revision = revisions.encoder;
    ExecutionSettings::production(profile, false)
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn analysis_commands_allocate_generations_and_reject_late_same_generation_work() {
    let mut state = AppState::default();
    let root = |name: &str| AnalysisDisplayText {
        text: name.to_owned(),
        lossy: false,
    };
    let started = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::Begin {
            roots: vec![root("first")],
        }),
    );
    assert_eq!(
        started.reply,
        SuccessReply::AnalysisStarted {
            generation: AnalysisGenerationId(1),
        }
    );
    let row = AnalysisRow {
        id: AnalysisRowId(1),
        parent: None,
        entry: AnalysisRowEntry::File {
            scan: AnalysisFileScan::Discovered,
        },
        display_name: root("movie.mkv"),
        display_path: root("first/movie.mkv"),
    };
    let inserted = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::UpsertRows {
            generation: AnalysisGenerationId(1),
            rows: vec![row.clone()],
        }),
    );
    assert_eq!(inserted.reply, SuccessReply::Accepted);
    assert_eq!(
        state
            .analysis
            .current
            .as_ref()
            .expect("current generation")
            .rows
            .len(),
        1
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::SetActivity {
                generation: AnalysisGenerationId(1),
                activity: AnalysisActivity::Discovered,
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let _late = apply_rejected(
        &mut state,
        Command::Analysis(AnalysisCommand::UpsertRows {
            generation: AnalysisGenerationId(1),
            rows: vec![AnalysisRow {
                id: AnalysisRowId(2),
                ..row.clone()
            }],
        }),
    );

    let next = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::Begin {
            roots: vec![root("second")],
        }),
    );
    assert_eq!(
        next.reply,
        SuccessReply::AnalysisStarted {
            generation: AnalysisGenerationId(2),
        }
    );
    let _stale_completion = apply_rejected(
        &mut state,
        Command::Analysis(AnalysisCommand::SetActivity {
            generation: AnalysisGenerationId(1),
            activity: AnalysisActivity::Ready,
        }),
    );

    assert_eq!(
        state
            .analysis
            .current
            .as_ref()
            .map(|generation| generation.id),
        Some(AnalysisGenerationId(2))
    );
}

#[test]
fn base_profile_is_valid_only_until_revisions_are_required() {
    let base = ExecutionSettings::production(AnalysisProfile::production(), false);
    assert_eq!(base.validate_base(), Ok(()));
    assert_eq!(base.validate(), Err("tool revisions must not be empty"));
    assert_eq!(execution().validate(), Ok(()));
    assert_eq!(
        execution().validate_base(),
        Err("base profile must not carry tool revisions")
    );
}

fn analysis() -> AnalysisResult {
    let execution = execution();
    AnalysisResult {
        requested_target: execution.requested_target,
        successful_target: execution.requested_target,
        fallback_floor: execution.fallback_floor,
        fallback_step: execution.fallback_step,
        failed_attempts: Vec::new(),
        measurement: SearchMeasurement {
            crf: Crf(30_000),
            score: QualityScore(9_500),
            predicted_size: 1_000,
            predicted_percent_basis_points: 5_000,
            predicted_duration_ms: 60_000,
            from_cache: false,
        },
        profile: execution.profile,
    }
}

#[test]
fn settings_defaults_validate_and_inactive_values_remain_remembered() {
    let defaults = Settings::default();
    assert!(defaults.validate().is_ok());
    assert_eq!(defaults.scan_extensions.len(), 4);
    assert!(defaults.hardware_decode);
    assert!(!defaults.privacy.anonymize_logs);
    assert!(!defaults.privacy.anonymize_history);

    let mut remembered = defaults;
    remembered.output.default_mode = DefaultOutputMode::Replace;
    remembered.output.suffix.clear();
    remembered.output.separate_folder = None;
    assert!(remembered.validate().is_ok());

    remembered.output.default_mode = DefaultOutputMode::Suffix;
    assert_eq!(remembered.validate(), Err("output suffix cannot be empty"));
    remembered.output.default_mode = DefaultOutputMode::SeparateFolder;
    assert_eq!(
        remembered.validate(),
        Err("default separate output folder is required")
    );
}

#[test]
fn settings_change_is_typed_config_state_with_a_write_effect() {
    let mut state = AppState::default();
    let mut settings = state.settings.clone();
    settings.output.overwrite_existing = true;
    settings.hardware_decode = false;
    let applied = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set {
            settings: settings.clone(),
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(applied.config.len(), 1);
    assert_eq!(
        applied.effects,
        vec![Effect::WriteSettings {
            settings: settings.clone(),
        }]
    );
    assert_eq!(state.settings, settings);

    let current = state.settings.clone();
    let unchanged = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set { settings: current }),
    );
    assert!(unchanged.config.is_empty());
    assert_eq!(unchanged.effects.len(), 1);
}

#[test]
fn settings_control_job_overwrite_and_hardware_decode_policy() {
    // The probed decoder is only used when the setting allows hardware
    // decode; the same tools compose a software claim otherwise.
    let cases = [
        (false, DecodePreference::SoftwareOnly, DecodeMode::Software),
        (
            true,
            DecodePreference::HardwarePreferred,
            DecodeMode::Hardware(crate::HardwareDecoder::H264Qsv),
        ),
    ];
    for (hardware_decode, preference, decode_mode) in cases {
        let mut state = AppState::default();
        state.settings.output.overwrite_existing = true;
        state.settings.hardware_decode = hardware_decode;
        let _added = apply_ok(&mut state, add_command("video.mkv"));
        let _started = start_session_with_tools(
            &mut state,
            located_with_decoders(&[crate::HardwareDecoder::H264Qsv]),
        );
        let prepared =
            reserve_and_prepare_observed(&mut state, Some(media_observation("decode-content")));
        let SuccessReply::Claimed(Some(job)) = prepared.reply else {
            panic!("expected claimed job");
        };
        assert!(job.spec.execution.overwrite_existing);
        assert_eq!(job.spec.execution.decode_preference, preference);
        assert_eq!(job.spec.execution.profile.decode_mode, decode_mode);
        assert_eq!(job.spec.execution.profile.ab_av1_revision, "test-ab-av1");
    }
}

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
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected a reservation");
    };
    let prepared = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            observation: None,
            import_paths: Vec::new(),
        }),
    );
    assert!(prepared.reason.contains("not been verified"));
}

#[test]
fn base_execution_is_configured_before_claims_compose_from_it() {
    let mut state = AppState::default();
    let invalid = ExecutionSettings {
        fallback_step: 0,
        ..ExecutionSettings::default()
    };
    let _rejected = apply_rejected(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution { base: invalid }),
    );

    // A base already naming tool facts would let two sources disagree.
    let mut claim_time = ExecutionSettings::default();
    claim_time.profile.ffmpeg_revision = "stale".to_owned();
    let _rejected = apply_rejected(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution { base: claim_time }),
    );

    assert_eq!(state.execution, ExecutionSettings::default());

    let mut configured = ExecutionSettings {
        requested_target: QualityTarget(90),
        fallback_floor: QualityTarget(80),
        ..ExecutionSettings::default()
    };
    configured.profile.preset = 4;
    let accepted = apply_ok(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution {
            base: configured.clone(),
        }),
    );
    assert_eq!(accepted.reply, SuccessReply::Accepted);
    assert_eq!(state.execution, configured);

    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let prepared = reserve_and_prepare(&mut state);
    let SuccessReply::Claimed(Some(job)) = prepared.reply else {
        panic!("expected claimed job");
    };
    assert_eq!(job.spec.execution.requested_target, QualityTarget(90));
    assert_eq!(job.spec.execution.fallback_floor, QualityTarget(80));
    assert_eq!(job.spec.execution.profile.preset, 4);
    let mut expected = execution();
    expected.requested_target = QualityTarget(90);
    expected.fallback_floor = QualityTarget(80);
    expected.profile.preset = 4;
    assert_eq!(job.spec.execution, expected);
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
            availability: located(),
        }),
    );
    assert_eq!(discovered.reply, SuccessReply::Accepted);
    assert_eq!(
        discovered.ephemeral,
        vec![EphemeralDelta::ToolsChanged(located())]
    );
    assert_eq!(state.tools, located());

    let unchanged = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: located(),
        }),
    );
    assert_eq!(unchanged.reply, SuccessReply::Accepted);
    assert!(unchanged.ephemeral.is_empty());

    let started = apply_ok(&mut state, Command::Session(SessionCommand::Start));
    assert_eq!(started.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Running);

    let missing = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: vec![ToolLocationFailure::NotOnSearchPath {
                    tool: MediaTool::Ffmpeg,
                }],
            },
        }),
    );
    assert_eq!(missing.reply, SuccessReply::Accepted);
    assert!(matches!(state.tools, ToolAvailability::Missing { .. }));
}

/// Reports located tools, then starts the session. Nearly every session
/// test needs both because `AppState` defaults to tools-missing (fail-closed).
fn start_session(state: &mut AppState) -> crate::Applied {
    start_session_with_tools(state, located())
}

fn start_session_with_tools(
    state: &mut AppState,
    availability: ToolAvailability,
) -> crate::Applied {
    let discovered = apply_ok(
        state,
        Command::System(SystemCommand::ToolsDiscovered { availability }),
    );
    assert_eq!(discovered.reply, SuccessReply::Accepted);
    apply_ok(state, Command::Session(SessionCommand::Start))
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
                revisions: revisions(),
                hardware_decoders: std::collections::BTreeSet::new(),
            },
        }),
    );
    assert_eq!(verified.reply, SuccessReply::Accepted);
    assert_eq!(
        verified.ephemeral,
        vec![EphemeralDelta::ToolsChanged(located())]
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
            configured: ToolPathSettings::default(),
        }]
    );
    assert!(rediscover.ephemeral.is_empty());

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

fn add_command(input: impl Into<PathBuf>) -> Command {
    Command::Queue(QueueCommand::AddMany {
        requests: vec![add_request(input)],
    })
}

/// A convert add with no enqueue facts: absent facts fail open, so the item
/// always enqueues (unless its path is already queued).
fn added_without_skips(added: u32) -> SuccessReply {
    SuccessReply::QueueAdded(crate::QueueAddSummary {
        added,
        skipped: Vec::new(),
    })
}

fn add_request(input: impl Into<PathBuf>) -> QueueAddRequest {
    QueueAddRequest {
        input: input.into(),
        path_hash: None,
        identity: None,
        timestamp_reliability: crate::TimestampReliability::Unknown,
        operation: Operation::Convert,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: OutputTarget::Replace,
        overwrite: OverwriteDecision::FollowSettings,
    }
}

#[test]
fn rejection_after_a_valid_queue_request_preserves_all_application_state() {
    let mut state = basic_scan_state();
    let before = state.clone();
    let mut invalid = add_request("second.mkv");
    invalid.output_target = OutputTarget::Suffix {
        suffix: String::new(),
    };
    let rejection = apply_rejected(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![add_request("first.mkv"), invalid],
        }),
    );
    assert_eq!(rejection.reason, "output suffix cannot be empty");
    assert_eq!(state, before);
}

fn identity(name: &str, size: u64) -> ArtifactIdentity {
    ArtifactIdentity {
        content_key: ContentKey(name.to_owned()),
        destructive: destructive(name, size),
    }
}

fn destructive(name: &str, size: u64) -> DestructiveIdentity {
    DestructiveIdentity {
        file_id: FileSystemId::Unix {
            device: 1,
            inode: u64::from(name.as_bytes().first().copied().unwrap_or_default()),
        },
        size,
        modified_ns: Some(FileTimeNs(size)),
    }
}

fn transaction(state: OutputState, replacement: Replacement) -> OutputTransaction {
    OutputTransaction {
        run_id: RunId(9),
        input: PathBuf::from("video.mkv"),
        input_identity: destructive("input", 10),
        staging: PathBuf::from(".output.mkv.crfty-9.part"),
        final_path: PathBuf::from("output.mkv"),
        final_preimage: None,
        replacement,
        state,
    }
}

#[test]
fn settlement_depends_on_the_replacement_mode() {
    let artifact = identity("output", 20);
    let committed = OutputState::Committed {
        final_identity: artifact.clone(),
    };
    let retired = OutputState::Retired {
        final_identity: artifact.clone(),
    };

    let keep = transaction(committed.clone(), Replacement::KeepOriginal);
    assert_eq!(keep.settled_identity(), Some(&artifact));
    assert!(keep.is_settled());

    // Replace mode is not done until the original is retired, so the
    // committed artifact does not answer as a settled one.
    let replacing = transaction(committed, Replacement::RetireOriginal);
    assert_eq!(replacing.settled_identity(), None);
    assert!(!replacing.is_settled());

    let replaced = transaction(retired, Replacement::RetireOriginal);
    assert_eq!(replaced.settled_identity(), Some(&artifact));
    assert!(replaced.is_settled());
}

#[test]
fn retire_intent_is_promoted_but_not_settled() {
    let artifact = identity("output", 20);
    let intent = transaction(
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert_eq!(intent.promoted_identity(), Some(&artifact));
    assert_eq!(intent.settled_identity(), None);
    assert!(!intent.is_settled());
}

#[test]
fn promotion_covers_every_state_that_placed_the_artifact() {
    let artifact = identity("output", 20);
    for state in [
        OutputState::Committed {
            final_identity: artifact.clone(),
        },
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        OutputState::Retired {
            final_identity: artifact.clone(),
        },
    ] {
        for replacement in [Replacement::KeepOriginal, Replacement::RetireOriginal] {
            assert_eq!(
                transaction(state.clone(), replacement).promoted_identity(),
                Some(&artifact)
            );
        }
    }
    for state in [
        OutputState::Started,
        OutputState::Ready {
            staging_identity: artifact.clone(),
        },
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::IdentityMismatch,
            detail: String::new(),
        },
    ] {
        assert_eq!(
            transaction(state, Replacement::KeepOriginal).promoted_identity(),
            None
        );
    }
}

#[test]
fn abandoned_and_conflicted_transactions_settle_without_an_artifact() {
    for state in [
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::InspectionFailed,
            detail: "unreadable".to_owned(),
        },
    ] {
        for replacement in [Replacement::KeepOriginal, Replacement::RetireOriginal] {
            let settled = transaction(state.clone(), replacement);
            assert!(settled.is_settled());
            assert_eq!(settled.settled_identity(), None);
        }
    }
}

fn media_observation(content: &str) -> MediaObservation {
    MediaObservation {
        changed_ns: None,
        path_hash: PathHash(format!("path-{content}")),
        binding: PathBinding {
            identity: DestructiveIdentity {
                modified_ns: Some(FileTimeNs(1)),
                ..destructive(content, 10_000)
            },
            content_key: ContentKey(content.to_owned()),
        },
        metadata: VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 10_000,
            audio: vec![crate::AudioStreamMeta {
                codec: crate::AudioCodec::Aac,
                channels: 2,
            }],
            subtitle_count: 0,
        },
    }
}

fn basic_scan_state() -> AppState {
    let mut state = AppState {
        tools: located(),
        ..AppState::default()
    };
    let display = |text: &str| AnalysisDisplayText {
        text: text.to_owned(),
        lossy: false,
    };
    assert!(matches!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::Begin {
                roots: vec![display("root")],
            }),
        )
        .reply,
        SuccessReply::AnalysisStarted { .. }
    ));
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::UpsertRows {
                generation: AnalysisGenerationId(1),
                rows: vec![AnalysisRow {
                    id: AnalysisRowId(1),
                    parent: None,
                    entry: AnalysisRowEntry::File {
                        scan: AnalysisFileScan::Discovered,
                    },
                    display_name: display("movie.mkv"),
                    display_path: display("root/movie.mkv"),
                }],
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::SetActivity {
                generation: AnalysisGenerationId(1),
                activity: AnalysisActivity::Discovered,
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::BeginBasicScan {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    state
}

#[test]
fn basic_scan_cache_hit_has_no_durable_write_and_stale_work_is_rejected() {
    let mut state = basic_scan_state();
    let observation = media_observation("cached");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        },
    );
    let applied = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::InspectFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(1),
            path_hash: observation.path_hash.clone(),
            current: CurrentFileIdentity::Present(observation.binding.identity.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
            import_paths: Vec::new(),
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    assert!(applied.durable.is_empty());
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(1)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned { content_key, .. }
        }) if content_key == &ContentKey("cached".to_owned())
    ));

    let _stale = apply_rejected(
        &mut state,
        Command::Analysis(AnalysisCommand::InspectFile {
            generation: AnalysisGenerationId(2),
            row_id: AnalysisRowId(1),
            path_hash: observation.path_hash,
            current: CurrentFileIdentity::Present(observation.binding.identity),
            timestamp_reliability: crate::TimestampReliability::Reliable,
            import_paths: Vec::new(),
        }),
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn basic_scan_recognizes_reliable_settled_output_before_stale_source_binding() {
    let mut state = basic_scan_state();
    let source = media_observation("source-content");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(source.clone()),
        },
    );
    let output = identity("output-content", 4_000);
    let run_id = RunId(9);
    state
        .durable
        .records
        .get_mut(&source.binding.content_key)
        .expect("source record")
        .verdict = Some(crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: Some(output.content_key.clone()),
            input_size: Some(source.metadata.size_bytes),
            output_size: Some(output.destructive.size),
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: Some(run_id),
        decided_at: UnixMillis(1_000),
    });
    state.durable.conversion_runs.insert(
        run_id,
        ConversionRun {
            search_assessment: None,
            spec: crate::JobSpec {
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id,
                input: PathBuf::from("movie.mkv"),
                source: Some(crate::PreparedSource::from(&source)),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                execution: execution(),
                action: JobAction::Skip {
                    reason: SkipReason::AlreadyAv1Matroska,
                },
            },
            analysis: None,
            output_content_key: Some(output.content_key.clone()),
            outcome: None,
            started_at: None,
            finished_at: None,
            phase_spans: Vec::new(),
        },
    );
    let mut settled = transaction(OutputState::Started, Replacement::RetireOriginal);
    settled.run_id = run_id;
    settled.state = OutputState::Retired {
        final_identity: output.clone(),
    };
    state.durable.outputs.insert(run_id, settled);

    let applied = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::InspectFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(1),
            path_hash: source.path_hash,
            current: CurrentFileIdentity::Present(output.destructive.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
            import_paths: Vec::new(),
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    assert!(applied.durable.is_empty());
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(1)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::SettledOutput {
                source_content_key,
                output_content_key,
                metadata: None,
                ..
            }
        }) if source_content_key == &source.binding.content_key
            && output_content_key == &output.content_key
    ));

    let import_path = ImportPath("root/movie.mkv".to_owned());
    let mut imported = parked_record(ParkedStatus::Converted);
    imported.size = Some(output.destructive.size);
    imported.modified_ns = output.destructive.modified_ns;
    state.durable.parked.insert(import_path.clone(), imported);
    let mut output_metadata = source.metadata.clone();
    output_metadata.codec = VideoCodec::Av1;
    output_metadata.size_bytes = output.destructive.size;
    let observed_output = MediaObservation {
        changed_ns: None,
        path_hash: PathHash("replace-path".to_owned()),
        binding: PathBinding {
            identity: output.destructive,
            content_key: output.content_key.clone(),
        },
        metadata: output_metadata,
    };
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(1),
                observation: Box::new(observed_output),
                import_paths: vec![import_path],
            }),
        )
        .reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    let source_record = state
        .durable
        .records
        .get(&source.binding.content_key)
        .expect("source record after output observation");
    assert!(source_record.imported.is_some());
    assert_eq!(
        source_record
            .verdict
            .as_ref()
            .and_then(|verdict| verdict.source_run),
        Some(run_id)
    );
    assert!(
        state
            .durable
            .records
            .get(&output.content_key)
            .is_some_and(|record| record.imported.is_none())
    );
    assert_eq!(crate::statistics(&state.durable, 0).converted_files, 1);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn basic_scan_observation_adopts_import_after_media_write() {
    let mut state = basic_scan_state();
    let observation = media_observation("imported");
    let import_path = ImportPath("root/movie.mkv".to_owned());
    let mut parked = parked_record(ParkedStatus::Analyzed);
    parked.size = Some(observation.metadata.size_bytes);
    parked.modified_ns = observation.binding.identity.modified_ns;
    parked.video_codec = Some(observation.metadata.codec.clone());
    parked.width = Some(observation.metadata.width);
    parked.height = Some(observation.metadata.height);
    parked.duration_ms = Some(observation.metadata.duration_ms);
    state
        .durable
        .parked
        .insert(import_path.clone(), parked.clone());

    let applied = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(1),
            observation: Box::new(observation.clone()),
            import_paths: vec![import_path.clone()],
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    assert!(matches!(
        applied.durable.as_slice(),
        [
            DurableDelta::MediaObserved { .. },
            DurableDelta::ParkedAdopted { import_path: adopted, imported, .. }
        ] if adopted == &import_path && imported == &parked
    ));
    assert!(!state.durable.parked.contains_key(&import_path));
    let record = state
        .durable
        .records
        .get(&observation.binding.content_key)
        .expect("adopted record");
    assert_eq!(
        record
            .imported
            .as_ref()
            .map(|provenance| &provenance.record),
        Some(&parked)
    );
    assert!(record.analyses.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn basic_scan_adopts_sparse_conversion_without_manufacturing_summary_fields() {
    let mut state = basic_scan_state();
    let observation = media_observation("sparse-import");
    let import_path = ImportPath("root/movie.mkv".to_owned());
    let mut parked = parked_record(ParkedStatus::Converted);
    parked.output_size = None;
    parked.encoding_time = None;
    parked.crf = None;
    parked.vmaf = None;
    parked.target = None;
    parked.video_codec = None;
    parked.width = None;
    parked.height = None;
    parked.duration_ms = None;
    state.durable.parked.insert(import_path.clone(), parked);

    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(1),
                observation: Box::new(observation.clone()),
                import_paths: vec![import_path],
            }),
        )
        .reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    let verdict = state
        .durable
        .records
        .get(&observation.binding.content_key)
        .and_then(|record| record.verdict.as_ref())
        .expect("sparse adopted verdict");
    assert!(matches!(
        verdict.kind,
        crate::VerdictKind::Converted {
            output_size: None,
            encoding_time: None,
            crf: None,
            score: None,
            target: None,
            ..
        }
    ));
}

#[test]
fn basic_scan_refresh_failure_keeps_the_previous_success() {
    let mut state = basic_scan_state();
    let observation = media_observation("stable");
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(1),
                observation: Box::new(observation.clone()),
                import_paths: Vec::new(),
            }),
        )
        .reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    let failed = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::FailFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(1),
            failure: AnalysisScanFailure::ChangedDuringSampling,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(1)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned {
                content_key,
                refresh_failure: Some(failure),
                ..
            }
        }) if content_key == &observation.binding.content_key
            && failure.as_ref() == &AnalysisScanFailure::ChangedDuringSampling
    ));
}

fn analysis_rows_in(applied: &crate::Applied) -> Vec<&Vec<AnalysisRow>> {
    applied
        .ephemeral
        .iter()
        .filter_map(|delta| match delta {
            EphemeralDelta::Analysis(crate::AnalysisDelta::RowsUpserted { rows, .. }) => Some(rows),
            _ => None,
        })
        .collect()
}

fn row_status(state: &AppState, row_id: u64) -> Option<crate::AnalysisRowStatus> {
    let row = state
        .analysis
        .current
        .as_ref()
        .and_then(|current| current.rows.get(&AnalysisRowId(row_id)))?;
    match &row.entry {
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::Scanned { status, .. }
                | AnalysisFileScan::SettledOutput { status, .. },
        } => Some(status.as_ref().clone()),
        AnalysisRowEntry::File { .. } | AnalysisRowEntry::Folder { .. } => None,
    }
}

fn observe_row(
    state: &mut AppState,
    row_id: u64,
    observation: &MediaObservation,
) -> crate::Applied {
    let applied = apply_ok(
        state,
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(row_id),
            observation: Box::new(observation.clone()),
            import_paths: Vec::new(),
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    applied
}

#[test]
fn scanned_rows_refresh_when_the_toolchain_is_verified() {
    let mut state = basic_scan_state();
    state.tools = ToolAvailability::Located {
        tools: located_tools(),
        verification: ToolVerification::Pending,
    };
    let observation = media_observation("content");
    let scanned = observe_row(&mut state, 1, &observation);
    assert_eq!(analysis_rows_in(&scanned).len(), 1);
    assert_eq!(
        row_status(&state, 1).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::ToolchainUnverified {
                reason: crate::ExecutionUnavailable::ToolsPending,
            },
        })
    );
    assert_eq!(
        row_status(&state, 1).map(|status| status.convert),
        Some(crate::RowEligibility::Eligible)
    );

    let probed = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Verified {
                revisions: revisions(),
                hardware_decoders: std::collections::BTreeSet::new(),
            },
        }),
    );
    assert!(matches!(
        probed.ephemeral.as_slice(),
        [
            EphemeralDelta::ToolsChanged(_),
            EphemeralDelta::Analysis(crate::AnalysisDelta::RowsUpserted { rows, .. })
        ] if rows.len() == 1
    ));
    assert_eq!(
        row_status(&state, 1).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Unanalyzed,
        })
    );

    // Verification that changes nothing about the rows publishes no rows.
    let unchanged = state.tools.clone();
    let repeated = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: unchanged,
        }),
    );
    assert!(repeated.ephemeral.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn a_recorded_analysis_refreshes_its_row_after_the_scan_is_ready() {
    let mut state = basic_scan_state();
    let observation = media_observation("content");
    observe_row(&mut state, 1, &observation);
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::FinishBasicScan {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let _added = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![QueueAddRequest {
                operation: Operation::Analyze,
                ..add_request("movie.mkv")
            }],
        }),
    );
    let _started = start_session(&mut state);
    let prepared = reserve_and_prepare_observed(&mut state, Some(observation));
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    assert!(analysis_rows_in(&prepared).is_empty());
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Started {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                at: UnixMillis(500),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let recorded = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    assert!(matches!(
        recorded.ephemeral.as_slice(),
        [EphemeralDelta::Analysis(crate::AnalysisDelta::RowsUpserted { rows, .. })] if rows.len() == 1
    ));
    let status = row_status(&state, 1).expect("scanned row");
    assert_eq!(
        status.applicable,
        crate::ApplicableLevel::Analyzed {
            prediction: crate::SearchPrediction {
                metric: QualityMetric::Vmaf,
                crf: Crf(30_000),
                score: QualityScore(9_500),
                predicted_size: 1_000,
                predicted_percent_basis_points: 5_000,
                predicted_duration_ms: 60_000,
                requested_target: execution().requested_target,
                successful_target: execution().requested_target,
            },
        }
    );
    assert_eq!(status.historical, crate::HistoricalLevel::Analyzed);

    // The terminal outcome touches the same content but changes no status.
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Analyzed,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert!(analysis_rows_in(&finished).is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn an_adopted_verdict_is_published_in_the_row_it_arrives_with() {
    let mut state = basic_scan_state();
    let observation = media_observation("imported");
    let import_path = ImportPath("root/movie.mkv".to_owned());
    let mut parked = parked_record(ParkedStatus::NotWorthwhile);
    parked.size = Some(observation.metadata.size_bytes);
    parked.modified_ns = observation.binding.identity.modified_ns;
    parked.requested_target = Some(state.execution.requested_target);
    parked.floor_target = Some(state.execution.fallback_floor);
    state.durable.parked.insert(import_path.clone(), parked);

    let applied = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(1),
            observation: Box::new(observation),
            import_paths: vec![import_path],
        }),
    );
    assert!(matches!(
        applied.durable.as_slice(),
        [
            DurableDelta::MediaObserved { .. },
            DurableDelta::ParkedAdopted { .. }
        ]
    ));
    let rows = analysis_rows_in(&applied);
    assert_eq!(rows.len(), 1);
    let published = rows
        .first()
        .and_then(|rows| rows.first())
        .and_then(|row| match &row.entry {
            AnalysisRowEntry::File {
                scan: AnalysisFileScan::Scanned { status, .. },
            } => Some(status.as_ref().clone()),
            _ => None,
        })
        .expect("published scanned row");
    assert_eq!(
        published.convert,
        crate::RowEligibility::Skip {
            reason: SkipReason::NotWorthwhile { source_run: None },
        }
    );
    assert_eq!(published.historical, crate::HistoricalLevel::Analyzed);
    assert_eq!(row_status(&state, 1), Some(published));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn base_execution_and_hardware_decode_changes_refresh_every_row() {
    let mut state = basic_scan_state();
    state.tools = located_with_decoders(&[crate::HardwareDecoder::H264Cuvid]);
    let observation = media_observation("content");
    observe_row(&mut state, 1, &observation);
    let software = execution();
    let mut preset = software.clone();
    preset.profile.preset = 4;
    state
        .durable
        .records
        .get_mut(&observation.binding.content_key)
        .expect("record")
        .record_analysis(AnalysisResult {
            profile: preset.profile.clone(),
            ..analysis()
        });
    // The record changed behind the row; only a command refreshes it.
    assert_eq!(
        row_status(&state, 1).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Unanalyzed,
        })
    );

    // Hardware decode is on and probed, so the composed profile decodes in
    // hardware: preset alone does not make the software result reusable.
    let configured = apply_ok(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution {
            base: ExecutionSettings {
                profile: AnalysisProfile {
                    preset: 4,
                    ..AnalysisProfile::production()
                },
                ..ExecutionSettings::default()
            },
        }),
    );
    assert_eq!(configured.reply, SuccessReply::Accepted);
    assert!(matches!(
        analysis_rows_in(&configured).as_slice(),
        [rows] if rows.len() == 1
    ));
    assert_eq!(
        row_status(&state, 1).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Inapplicable,
        })
    );

    let mut settings = state.settings.clone();
    settings.hardware_decode = false;
    let changed = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set { settings }),
    );
    assert_eq!(changed.reply, SuccessReply::Accepted);
    assert!(matches!(
        analysis_rows_in(&changed).as_slice(),
        [rows] if rows.len() == 1
    ));
    assert!(matches!(
        row_status(&state, 1).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Analyzed { .. })
    ));
}

#[test]
fn whole_generation_refreshes_are_batched_and_skip_ended_generations() {
    let mut state = basic_scan_state();
    let display = |text: &str| AnalysisDisplayText {
        text: text.to_owned(),
        lossy: false,
    };
    let stale = crate::AnalysisRowStatus {
        applicable: crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Unanalyzed,
        },
        historical: crate::HistoricalLevel::Converted,
        analyze: crate::RowEligibility::Eligible,
        convert: crate::RowEligibility::Eligible,
    };
    let rows: Vec<AnalysisRow> = (1..=130)
        .map(|id| AnalysisRow {
            id: AnalysisRowId(id),
            parent: None,
            entry: AnalysisRowEntry::File {
                scan: AnalysisFileScan::Scanned {
                    content_key: ContentKey(format!("content-{id}")),
                    metadata: media_observation("content").metadata,
                    refresh_failure: None,
                    status: Box::new(stale.clone()),
                },
            },
            display_name: display("movie.mkv"),
            display_path: display("root/movie.mkv"),
        })
        .collect();
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::UpsertRows {
                generation: AnalysisGenerationId(1),
                rows,
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let missing = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: Vec::new(),
            },
        }),
    );
    let batches = analysis_rows_in(&missing);
    assert_eq!(
        batches.iter().map(|rows| rows.len()).collect::<Vec<_>>(),
        vec![crate::ANALYSIS_REFRESH_BATCH_ROWS, 2]
    );
    assert_eq!(
        row_status(&state, 130).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::ToolchainUnverified {
                reason: crate::ExecutionUnavailable::ToolsMissing,
            },
        })
    );

    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::SetActivity {
                generation: AnalysisGenerationId(1),
                activity: AnalysisActivity::Cancelled,
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    let relocated = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: located(),
        }),
    );
    assert!(analysis_rows_in(&relocated).is_empty());
}

#[test]
fn moved_or_duplicated_paths_join_the_probable_content_record_after_observation() {
    let first = media_observation("shared-content");
    let mut second = first.clone();
    second.path_hash = PathHash("path-shared-content-copy".to_owned());
    second.binding.identity = DestructiveIdentity {
        file_id: FileSystemId::Unix {
            device: 1,
            inode: 999,
        },
        ..second.binding.identity
    };
    let mut durable = crate::DurableState::default();
    for observation in [first, second] {
        crate::fold(
            &mut durable,
            &DurableDelta::MediaObserved {
                observation: Box::new(observation),
            },
        );
    }

    assert_eq!(durable.paths.len(), 2);
    assert_eq!(durable.records.len(), 1);
    assert!(
        durable
            .paths
            .values()
            .all(|binding| binding.content_key == ContentKey("shared-content".to_owned()))
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn reducer_enforces_session_claim_and_terminal_ordering() {
    let mut state = AppState::default();
    let add = apply_ok(&mut state, add_command("video.mkv"));
    assert_eq!(add.reply, added_without_skips(1));
    let start = start_session(&mut state);
    assert_eq!(start.effects, vec![Effect::StartWorker]);
    let claim = reserve_and_prepare(&mut state);
    assert!(matches!(claim.reply, SuccessReply::Claimed(Some(_))));
    let _stale = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(99),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );

    assert!(matches!(
        state.durable.queue.first().expect("queue item").state,
        QueueItemState::Claimed { .. }
    ));
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: Some(Telemetry {
                run_id: RunId(2),
                sequence: 20,
                phase: JobPhase::Encoding,
                progress: JobProgress::OutputPositionMs(100),
                fps_centi: None,
                eta_ms: None,
            }),
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Running);
    let finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Idle);
    assert!(!state.telemetry.contains_key(&RunId(2)));
}

#[test]
fn reservation_is_atomic_and_uses_current_queue_order() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("first.mkv"));
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let moved = apply_ok(&mut state, reorder_pending_command(&[2, 1]));
    assert_eq!(moved.reply, SuccessReply::Accepted);
    let _started = start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected an atomic reservation");
    };
    assert_eq!(job.item_id, QueueItemId(2));

    let _competing = apply_rejected(&mut state, Command::Worker(WorkerCommand::ReserveNext));
}

#[test]
fn durable_analysis_is_selected_for_the_same_content_and_profile() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("first.mkv"));
    let _started = start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let mut moved_observation = media_observation("same-content");
    moved_observation.path_hash = PathHash("moved-path".to_owned());
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(moved_observation)),
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let recorded = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    let failed = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture boundary",
            )),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    let _second = apply_ok(&mut state, add_command("moved.mkv"));
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(2),
            claim_id: ClaimId(3),
            run_id: RunId(4),
            observation: Some(Box::new(media_observation("same-content"))),
            import_paths: Vec::new(),
        }),
    );
    let SuccessReply::Claimed(Some(job)) = prepared.reply else {
        panic!("expected prepared reused job");
    };
    assert_eq!(job.spec.action.selected_analysis(), Some(&analysis()));
}

/// Builds `[1 Finished, 2 Claimed (active), 3 Queued, 4 Queued, 5 Queued]`.
fn reorder_fixture() -> AppState {
    let mut state = AppState::default();
    for id in 1..=5 {
        let added = apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let start = start_session(&mut state);
    assert_eq!(start.reply, SuccessReply::Accepted);
    let first = reserve_and_prepare(&mut state);
    assert!(matches!(first.reply, SuccessReply::Claimed(Some(_))));
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    let second = reserve_and_prepare(&mut state);
    assert!(matches!(second.reply, SuccessReply::Claimed(Some(_))));
    assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    state
}

fn queue_order(state: &AppState) -> Vec<u64> {
    state.durable.queue.iter().map(|item| item.id.0).collect()
}

/// Asserts the id order and the frozen-prefix invariant: every finished item
/// precedes the active item, which precedes every queued item.
fn assert_queue_shape(state: &AppState, expected: &[u64]) {
    assert_eq!(queue_order(state), expected);
    let mut frontier = 0;
    for item in &state.durable.queue {
        let class = match item.state {
            QueueItemState::Finished(_) => 0,
            QueueItemState::Reserved { .. }
            | QueueItemState::Claimed { .. }
            | QueueItemState::Running { .. } => 1,
            QueueItemState::Queued => 2,
        };
        assert!(class >= frontier, "queue prefix invariant violated");
        frontier = class;
    }
}

fn reorder_pending_command(pending_order: &[u64]) -> Command {
    Command::Queue(QueueCommand::ReorderPending {
        pending_order: pending_order.iter().copied().map(QueueItemId).collect(),
    })
}

#[test]
fn whole_pending_order_reorders_atomically_around_the_frozen_prefix() {
    let mut state = reorder_fixture();
    let applied = apply_ok(&mut state, reorder_pending_command(&[5, 3, 4]));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(
        applied.durable,
        vec![DurableDelta::QueueReordered {
            pending_order: vec![QueueItemId(5), QueueItemId(3), QueueItemId(4)],
        }],
    );
    assert_queue_shape(&state, &[1, 2, 5, 3, 4]);

    let identity = apply_ok(&mut state, reorder_pending_command(&[5, 3, 4]));
    assert_eq!(identity.reply, SuccessReply::Accepted);
    assert!(identity.durable.is_empty());
    assert_queue_shape(&state, &[1, 2, 5, 3, 4]);
}

#[test]
fn whole_pending_order_rejects_every_non_permutation_without_mutation() {
    let cases: [(&str, &[u64], &str); 5] = [
        (
            "duplicate",
            &[3, 3, 5],
            "pending order contains duplicate item ids",
        ),
        ("omitted", &[3, 4], "pending order omits a queued item"),
        (
            "unknown",
            &[3, 4, 99],
            "pending order contains an unknown item",
        ),
        (
            "active",
            &[2, 3, 4],
            "pending order contains a non-pending item",
        ),
        (
            "finished",
            &[1, 3, 4],
            "pending order contains a non-pending item",
        ),
    ];
    for (name, order, reason) in cases {
        let mut state = reorder_fixture();
        let applied = apply_rejected(&mut state, reorder_pending_command(order));
        assert_eq!(applied.reason, reason.to_owned(), "{name}");

        assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    }
}

#[test]
fn whole_pending_order_rejects_a_submission_made_stale_by_a_queue_edit() {
    let mut state = reorder_fixture();
    let stale_order = [5, 4, 3];
    let added = apply_ok(&mut state, add_command("video-6.mkv"));
    assert_eq!(added.reply, added_without_skips(1));

    let applied = apply_rejected(&mut state, reorder_pending_command(&stale_order));
    assert_eq!(
        applied.reason,
        "pending order omits a queued item".to_owned()
    );

    assert_queue_shape(&state, &[1, 2, 3, 4, 5, 6]);
}

#[test]
fn claim_during_reorder_rejects_the_stale_order_and_allows_a_fresh_move() {
    let mut state = AppState::default();
    for id in 1..=3 {
        apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
    }
    start_session(&mut state);
    let drag = reorder_pending_command(&[3, 1, 2]);
    let claim = reserve_and_prepare(&mut state);
    assert!(matches!(claim.reply, SuccessReply::Claimed(Some(_))));
    let claimed = state.durable.queue.clone();
    apply_rejected(&mut state, drag);
    assert_eq!(state.durable.queue, claimed);

    apply_ok(&mut state, reorder_pending_command(&[3, 2]));
    assert_queue_shape(&state, &[1, 3, 2]);
    assert_eq!(state.durable.queue.first(), claimed.first());
}

#[test]
fn reorder_of_the_only_pending_item_above_active_is_a_no_op() {
    let mut state = AppState::default();
    for id in 1..=3 {
        let added = apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let start = start_session(&mut state);
    assert_eq!(start.reply, SuccessReply::Accepted);
    let first = reserve_and_prepare(&mut state);
    assert!(matches!(first.reply, SuccessReply::Claimed(Some(_))));
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    let second = reserve_and_prepare(&mut state);
    assert!(matches!(second.reply, SuccessReply::Claimed(Some(_))));

    let applied = apply_ok(&mut state, reorder_pending_command(&[3]));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(applied.durable.is_empty());
    assert_queue_shape(&state, &[1, 2, 3]);
}

#[test]
fn policy_uses_post_rotation_pixel_floor_and_typed_av1_decisions() {
    let mut metadata = media_observation("policy").metadata;
    metadata.width = 640;
    metadata.height = 1_000;
    metadata.rotation_degrees = 90;
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Skip(SkipReason::LowResolution {
            pixels: 640_000,
            minimum: crate::policy::MIN_VIDEO_PIXELS,
        })
    );

    metadata.width = 1_280;
    metadata.height = 720;
    metadata.codec = VideoCodec::Av1;
    metadata.container = MediaContainer::Matroska;
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Skip(SkipReason::AlreadyAv1Matroska)
    );
    metadata.container = MediaContainer::Other("mov,mp4".to_owned());
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Remux
    );
    let record = FileRecord::new(metadata.clone());
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution()
        ),
        JobAction::Remux
    );
    assert!(matches!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            &execution()
        ),
        JobAction::Analyze { .. }
    ));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn analysis_selection_prefers_exact_then_lowest_qualifying_target() {
    let settings = execution();
    let mut record = FileRecord::new(media_observation("selection").metadata);
    let mut fallback = analysis();
    fallback.successful_target = QualityTarget(93);
    fallback.requested_target = QualityTarget(95);
    fallback.failed_attempts = vec![crate::AnalysisAttempt {
        target: QualityTarget(95),
        last_measurement: None,
    }];
    let mut exact = analysis();
    exact.successful_target = QualityTarget(95);
    let mut higher = analysis();
    higher.successful_target = QualityTarget(96);
    higher.requested_target = QualityTarget(96);
    record.record_analysis(fallback);
    record.record_analysis(higher);
    record.record_analysis(exact.clone());
    assert_eq!(
        crate::policy::select_analysis(&record, &settings),
        Some(exact)
    );

    let mut lower_request = settings;
    lower_request.requested_target = QualityTarget(94);
    let selected =
        crate::policy::select_analysis(&record, &lower_request).expect("qualifying analysis");
    assert_eq!(selected.successful_target, QualityTarget(95));
}

#[test]
fn analysis_metric_is_profile_identity_and_unknown_metrics_are_rejected()
-> Result<(), Box<dyn std::error::Error>> {
    let mut record = FileRecord::new(media_observation("metric-selection").metadata);
    record.record_analysis(analysis());
    let wire = serde_json::to_value(&record)?;
    assert_eq!(
        wire.pointer("/analyses/0/0/metric"),
        Some(&serde_json::json!("Vmaf"))
    );
    let restored: FileRecord = serde_json::from_value(wire)?;
    assert!(crate::policy::select_analysis(&restored, &execution()).is_some());
    let mut request = serde_json::to_value(execution())?;
    for metric in ["Xpsnr", "Ssim", ""] {
        let Some(slot) = request.pointer_mut("/profile/metric") else {
            panic!("serialized execution names its metric");
        };
        *slot = serde_json::json!(metric);
        assert!(serde_json::from_value::<ExecutionSettings>(request.clone()).is_err());
    }
    Ok(())
}

#[test]
fn quality_values_take_units_from_their_metric() -> Result<(), Box<dyn std::error::Error>> {
    let metric = QualityMetric::Vmaf;
    assert_eq!(
        serde_json::to_value(QualityTarget(95))?,
        serde_json::json!(95)
    );
    assert_eq!(
        serde_json::to_value(QualityScore(9_512))?,
        serde_json::json!(9512)
    );
    assert_eq!(metric.normalize(QualityScore(9_512)), 95.12);
    assert!(metric.validate_target(QualityTarget(100)).is_ok());
    assert!(metric.validate_target(QualityTarget(101)).is_err());
    assert!(metric.validate_score(QualityScore(10_000)).is_ok());
    assert!(metric.validate_score(QualityScore(10_001)).is_err());
    assert!(
        metric
            .validate_range(QualityTarget(95), QualityTarget(95))
            .is_ok()
    );
    assert!(
        metric
            .validate_range(QualityTarget(90), QualityTarget(95))
            .is_err()
    );
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn media_record_and_analysis_checkpoint_replay_as_one_state() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session(&mut state);
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let _prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("durable-content"))),
            import_paths: Vec::new(),
        }),
    );
    let _recorded = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    let _terminal = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture boundary",
            )),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );

    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
    assert_eq!(
        replayed
            .state
            .records
            .get(&ContentKey("durable-content".to_owned()))
            .expect("content record")
            .analyses
            .len(),
        1
    );
}

#[test]
fn stop_after_current_does_not_kill_but_force_stop_does() {
    let mut state = active_state();
    let graceful = apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    assert!(graceful.effects.is_empty());
    assert_eq!(state.session, SessionState::StopAfterCurrent);
    let forced = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    assert_eq!(
        forced.effects,
        vec![Effect::KillActiveRun {
            run_id: Some(RunId(2))
        }]
    );
}

#[test]
fn terminal_is_rejected_until_output_ledger_is_settled() {
    let mut state = active_state();
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let output = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    assert_eq!(output.reply, SuccessReply::Accepted);
    let _terminal = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Stopped,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
}

#[test]
fn converted_requires_a_successfully_committed_output() {
    let mut state = active_state();
    let _without_output = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );

    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
                transaction: Box::new(started),
            })),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Output(OutputDelta::Conflict {
                run_id: RunId(2),
                kind: ConflictKind::InspectionFailed,
                detail: "fixture conflict".to_owned(),
            })),
        )
        .reply,
        SuccessReply::Accepted
    );
    let _conflicted = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn remuxed_requires_a_remux_action_and_committed_output() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mp4"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let mut observation = media_observation("remux-content");
    observation.metadata.codec = VideoCodec::Av1;
    observation.metadata.container = MediaContainer::Other("mov,mp4".to_owned());
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation)),
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let running = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(running.reply, SuccessReply::Accepted);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared remux run");
    assert_eq!(run.spec.action, JobAction::Remux);
    assert_eq!(run.started_at, Some(UnixMillis(1_000)));
    let mut output = transaction(
        OutputState::Committed {
            final_identity: identity("remux-output", 20),
        },
        Replacement::KeepOriginal,
    );
    output.run_id = RunId(2);
    output.input_identity = destructive("input", 10_000);
    let live_remux = ItemOutcome::Remuxed(CompletionEvidence::LiveRemux {
        input_size: 10_000,
        output_size: 20,
    });
    assert!(validate_terminal_evidence(run, Some(&output), &live_remux).is_ok());
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Remuxed(CompletionEvidence::RecoveredAtStartup),
        )
        .is_ok()
    );
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        )
        .is_err()
    );
    // Evidence provenance must match the outcome kind: a remux cannot carry
    // adapter encode facts and vice versa.
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Remuxed(CompletionEvidence::LiveEncode {
                input_size: 10_000,
                output_size: 20,
                encode_decode: DecodeMode::Software,
            }),
        )
        .is_err()
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn successful_outcomes_require_a_started_run_and_matching_evidence() {
    // Claimed but never Started: a live success is impossible from this state,
    // and recovery derives Stopped for it — Converted must be rejected.
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let _analysis = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("claimed run");
    assert_eq!(run.started_at, None);
    let mut output = transaction(
        OutputState::Committed {
            final_identity: identity("encoded", 20),
        },
        Replacement::KeepOriginal,
    );
    output.run_id = RunId(2);
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        )
        .is_err()
    );
    // Converted with remux-shaped evidence is a provenance lie even when the
    // run is otherwise valid.
    let started_state = active_state();
    let started_run = started_state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("started run");
    assert!(started_run.started_at.is_some());
    assert!(
        validate_terminal_evidence(
            started_run,
            Some(&output),
            &ItemOutcome::Converted(CompletionEvidence::LiveRemux {
                input_size: 10,
                output_size: 20,
            }),
        )
        .is_err()
    );
    assert!(
        validate_terminal_evidence(
            started_run,
            Some(&output),
            &ItemOutcome::Converted(CompletionEvidence::LiveEncode {
                input_size: 10,
                output_size: 20,
                encode_decode: DecodeMode::Software,
            }),
        )
        .is_ok()
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn run_facts_fold_start_finish_instants_and_phase_spans() {
    let mut state = active_state();
    let spans = vec![
        PhaseSpan {
            phase: JobPhase::Preparing,
            duration: DurationMs(40),
        },
        PhaseSpan {
            phase: JobPhase::Analyzing,
            duration: DurationMs(65_000),
        },
    ];
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(2_000),
            phase_spans: spans.clone(),
            final_telemetry: None,
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("finished run");
    assert_eq!(run.started_at, Some(UnixMillis(1_000)));
    assert_eq!(run.finished_at, Some(UnixMillis(2_000)));
    assert_eq!(run.phase_spans, spans);
}

#[test]
fn checked_batch_preserves_prepared_facts_across_clock_changes_and_batch_partitions()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    let original = media_observation("synthetic-content");
    assert!(matches!(
        reserve_and_prepare_observed(&mut app, Some(original.clone())).reply,
        SuccessReply::Claimed(Some(_))
    ));
    let before = app.durable.clone();
    let mut rotated = original.clone();
    rotated.metadata.rotation_degrees = 90;
    let mut later = original.clone();
    later.metadata.rotation_degrees = 180;
    let spans = vec![PhaseSpan {
        phase: JobPhase::Encoding,
        duration: DurationMs(777),
    }];
    let deltas = vec![
        DurableDelta::ItemRunning {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(200),
        },
        DurableDelta::MediaObserved {
            observation: Box::new(rotated),
        },
        DurableDelta::ItemFinished {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(100),
            phase_spans: spans.clone(),
        },
        DurableDelta::MediaObserved {
            observation: Box::new(later),
        },
    ];
    let batch = crate::apply_durable_batch(&before, &deltas)?;
    let [recording] = batch.recordings.as_slice() else {
        return Err("expected one recording".into());
    };
    assert_eq!(
        recording.observation.source,
        Some(crate::SourceFacts::from_media(
            original.binding.content_key,
            &original.metadata
        ))
    );
    assert_eq!(recording.observation.started_at, Some(UnixMillis(200)));
    assert_eq!(recording.observation.finished_at, Some(UnixMillis(100)));
    assert_eq!(recording.paths.source, PathBuf::from("synthetic.mkv"));
    assert_eq!(recording.observation.validate(), Ok(()));
    assert_eq!(
        batch
            .state
            .conversion_runs
            .get(&RunId(2))
            .map(|run| &run.phase_spans),
        Some(&spans)
    );
    let mut partitioned = before.clone();
    let mut recordings = Vec::new();
    for delta in &deltas {
        let next = crate::apply_durable_batch(&partitioned, std::slice::from_ref(delta))?;
        partitioned = next.state;
        recordings.extend(next.recordings);
    }
    assert_eq!(partitioned, batch.state);
    assert_eq!(recordings, batch.recordings);
    let mut bytes = encode_snapshot("fixture", UnixMillis(0), JournalSequence(0), &before)?;
    bytes.extend(encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas,
    })?);
    let restored = replay(&bytes);
    assert_eq!(restored.corruption, None);
    assert_eq!(restored.state, batch.state);
    assert_eq!(app.durable, before);
    Ok(())
}

#[test]
fn checked_batch_rejects_inconsistent_preparation_and_discards_partial_recordings()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    assert!(matches!(
        apply_ok(&mut app, Command::Worker(WorkerCommand::ReserveNext)).reply,
        SuccessReply::Reserved(Some(_))
    ));
    let reserved = app.durable.clone();
    let observation = media_observation("synthetic-content");
    let prepared = apply_ok(
        &mut app,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation)),
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let mut malformed = prepared.durable;
    let Some(DurableDelta::ItemPrepared { spec }) = malformed.last_mut() else {
        return Err("missing preparation".into());
    };
    let Some(source) = &mut spec.source else {
        return Err("missing prepared source".into());
    };
    source.facts.width = 1;
    assert!(crate::apply_durable_batch(&reserved, &malformed).is_err());
    let before = app.durable.clone();
    let terminal = DurableDelta::ItemFinished {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        outcome: ItemOutcome::Incomplete,
        at: UnixMillis(100),
        phase_spans: Vec::new(),
    };
    assert!(crate::apply_durable_batch(&before, &[terminal.clone(), terminal]).is_err());
    assert_eq!(app.durable, before);
    Ok(())
}

#[test]
fn checked_batch_excludes_skips_and_reservation_only_terminals()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    assert!(matches!(
        apply_ok(&mut app, Command::Worker(WorkerCommand::ReserveNext)).reply,
        SuccessReply::Reserved(Some(_))
    ));
    let terminal = DurableDelta::ItemFinished {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        outcome: ItemOutcome::Failed(FailureFacts::new(
            FailureKind::Internal,
            "synthetic preparation failure",
        )),
        at: UnixMillis(100),
        phase_spans: Vec::new(),
    };
    let reservation = crate::apply_durable_batch(&app.durable, &[terminal])?;
    assert!(reservation.recordings.is_empty());
    assert!(reservation.state.conversion_runs.is_empty());
    let mut app = active_state();
    let terminal = DurableDelta::ItemFinished {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        outcome: ItemOutcome::Skipped {
            reason: SkipReason::OutputExists,
        },
        at: UnixMillis(100),
        phase_spans: Vec::new(),
    };
    let skipped = crate::apply_durable_batch(&app.durable, &[terminal])?;
    assert!(skipped.recordings.is_empty());
    app.durable = skipped.state;
    assert!(observations(&app.durable).is_empty());
    Ok(())
}

#[test]
fn session_aggregates_absorb_counts_every_outcome_and_live_evidence() {
    let mut aggregates = SessionAggregates::default();
    aggregates.absorb(&ItemOutcome::Analyzed, &[]);
    aggregates.absorb(
        &ItemOutcome::Converted(CompletionEvidence::LiveEncode {
            input_size: 1_000,
            output_size: 400,
            encode_decode: DecodeMode::Software,
        }),
        &[
            PhaseSpan {
                phase: JobPhase::Analyzing,
                duration: DurationMs(30_000),
            },
            PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(90_000),
            },
        ],
    );
    aggregates.absorb(
        &ItemOutcome::Remuxed(CompletionEvidence::LiveRemux {
            input_size: 500,
            output_size: 480,
        }),
        &[],
    );
    // A crash-recovered success counts the item but measured no bytes.
    aggregates.absorb(
        &ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        &[],
    );
    aggregates.absorb(
        &ItemOutcome::NotWorthwhile {
            assessment: crate::SourceAssessment::Matched,
            attempts: Vec::new(),
        },
        &[],
    );
    aggregates.absorb(&ItemOutcome::Stopped, &[]);
    aggregates.absorb(&ItemOutcome::Incomplete, &[]);
    aggregates.absorb(
        &ItemOutcome::Skipped {
            reason: SkipReason::OutputExists,
        },
        &[],
    );
    aggregates.absorb(
        &ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
        &[],
    );
    assert_eq!(
        aggregates,
        SessionAggregates {
            completed: 2,
            failed: 1,
            skipped: 1,
            stopped: 1,
            incomplete: 1,
            not_worthwhile: 1,
            analyzed: 1,
            remuxed: 1,
            input_bytes: 1_500,
            output_bytes: 880,
            encode_duration_ms: 90_000,
        }
    );
}

#[test]
fn session_start_zeroes_the_aggregates_for_the_new_run() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    // Leftover totals from a previous session are display state, not history.
    state.aggregates.completed = 5;
    let started = start_session(&mut state);
    assert_eq!(started.reply, SuccessReply::Accepted);
    assert_eq!(
        started.ephemeral,
        vec![
            EphemeralDelta::SessionChanged(SessionState::Running),
            EphemeralDelta::SessionAggregates(SessionAggregates::default()),
        ]
    );
    assert_eq!(state.aggregates, SessionAggregates::default());
}

#[test]
fn terminal_and_abandonment_emit_the_updated_aggregates() {
    let mut state = active_state();
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(2_000),
            phase_spans: vec![PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(1_500),
            }],
            final_telemetry: None,
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    let expected = SessionAggregates {
        failed: 1,
        encode_duration_ms: 1_500,
        ..SessionAggregates::default()
    };
    assert_eq!(
        terminal.ephemeral.last(),
        Some(&EphemeralDelta::SessionAggregates(expected))
    );
    assert_eq!(state.aggregates, expected);

    // An abandoned reservation finishes as Stopped and counts as one.
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    let expected = SessionAggregates {
        stopped: 1,
        ..SessionAggregates::default()
    };
    assert_eq!(
        stopped.ephemeral,
        vec![EphemeralDelta::SessionAggregates(expected)]
    );
    assert_eq!(state.aggregates, expected);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn failed_terminal_invariants_check_conflict_state_and_diagnostic_bound() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("failed-content"))),
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared run");

    let conflict_failure = ItemOutcome::Failed(FailureFacts::new(
        FailureKind::OutputConflict,
        "output settled as a conflict",
    ));
    // OutputConflict asserts a conflicted transaction; without one it lies.
    assert!(validate_terminal_evidence(run, None, &conflict_failure).is_err());
    let mut conflicted = transaction(
        OutputState::Conflict {
            kind: ConflictKind::InspectionFailed,
            detail: "fixture".to_owned(),
        },
        Replacement::KeepOriginal,
    );
    conflicted.run_id = RunId(2);
    assert!(validate_terminal_evidence(run, Some(&conflicted), &conflict_failure).is_ok());
    assert!(validate_terminal_evidence(run, Some(&conflicted), &ItemOutcome::Stopped).is_err());
    assert!(validate_terminal_evidence(run, Some(&conflicted), &ItemOutcome::Incomplete).is_err());
    // Other failure kinds carry no output requirement.
    let plain_failure = ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture"));
    assert!(validate_terminal_evidence(run, None, &plain_failure).is_ok());

    // Replay-side bound enforcement: transparent deserialization can produce
    // an oversized tail, which the terminal validation must reject.
    let oversized = format!("\"{}\"", "a".repeat(crate::DIAGNOSTIC_TAIL_MAX_BYTES + 1));
    let tail: crate::DiagnosticTail =
        serde_json::from_str(&oversized).expect("transparent deserialization succeeds");
    let unbounded = ItemOutcome::Failed(
        FailureFacts::new(FailureKind::Internal, "fixture").with_diagnostic(tail),
    );
    assert!(validate_terminal_evidence(run, None, &unbounded).is_err());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn reserved_item_can_be_durably_stopped_before_preparation() {
    let mut state = AppState::default();
    let mut durable = Vec::new();
    durable.extend(apply_ok(&mut state, add_command("video.mkv")).durable);
    let _started = start_session(&mut state);
    durable.extend(apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext)).durable);
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    durable.extend(stopped.durable);
    assert!(matches!(
        state.durable.queue.first().expect("queue item").state,
        QueueItemState::Finished(ItemOutcome::Stopped)
    ));

    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: durable,
    };
    let replayed = replay(&encode_record(&envelope).expect("reservation journal"));
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

/// Applies `command` live and replays `delta` (the durable record the same
/// command emits) from a snapshot of the prior state, asserting both
/// boundaries agree on acceptance and, when accepted, on the folded state.
fn assert_live_and_replay_agree(
    state: &mut AppState,
    command: Command,
    delta: DurableDelta,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let before = state.clone();
    let applied = crate::apply(state, command);
    let mut bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &before.durable)?;
    bytes.extend(encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![delta],
    })?);
    let restored = replay(&bytes);
    assert_eq!(restored.corruption.is_none(), accepted);
    if accepted {
        let Ok(applied) = applied else {
            panic!("valid transition was rejected");
        };
        assert_eq!(applied.reply, SuccessReply::Accepted);
        assert_eq!(applied.durable.len(), 1);
        assert_eq!(restored.state, state.durable);
        let compacted = replay(&encode_snapshot(
            "test",
            UnixMillis(0),
            restored.next_sequence,
            &restored.state,
        )?);
        assert_eq!(compacted.corruption, None);
        assert_eq!(compacted.state, restored.state);
        assert_eq!(
            observations(&compacted.state),
            observations(&state.durable),
            "the observation view agrees across live and replayed state"
        );
    } else {
        assert!(applied.is_err());
        assert_eq!(*state, before);
        assert_eq!(restored.state, before.durable);
    }
    Ok(())
}

#[test]
fn incomplete_media_and_content_size_changes_fail_live_replay_and_snapshots()
-> Result<(), serde_json::Error> {
    let mut state = basic_scan_state();
    let observed = media_observation("synthetic-content");
    let valid = observe_row(&mut state, 1, &observed);
    assert_eq!(valid.durable.len(), 1);
    let invalid_cases: [fn(&mut MediaObservation); 4] = [
        |observed| observed.metadata.width = 0,
        |observed| observed.metadata.duration_ms = 0,
        |observed| observed.metadata.size_bytes += 1,
        |observed| {
            observed.path_hash = PathHash("another-synthetic-path".to_owned());
            observed.binding.identity.size += 1;
            observed.metadata.size_bytes += 1;
        },
    ];
    for corrupt in invalid_cases {
        let mut invalid = observed.clone();
        corrupt(&mut invalid);
        let invalid = Box::new(invalid);
        let delta = DurableDelta::MediaObserved {
            observation: invalid.clone(),
        };
        assert_live_and_replay_agree(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(1),
                observation: invalid,
                import_paths: Vec::new(),
            }),
            delta.clone(),
            false,
        )?;
        let mut forged = state.durable.clone();
        crate::fold(&mut forged, &delta);
        let bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(1), &forged)?;
        assert!(replay(&bytes).corruption.is_some());
    }
    Ok(())
}

#[test]
fn snapshot_checks_embedded_run_identity_and_analysis_assessment()
-> Result<(), Box<dyn std::error::Error>> {
    let state = active_state().durable;
    let corruption = |state: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(0), JournalSequence(1), state)
            .map(|bytes| replay(&bytes).corruption)
    };
    assert!(corruption(&state)?.is_none());
    let invalid_cases: [fn(&mut ConversionRun); 4] = [
        |run| run.spec.run_id = RunId(1),
        |run| run.started_at = None,
        |run| run.search_assessment = Some(crate::SourceAssessment::PropertiesChanged),
        |run| {
            if let Some(result) = &mut run.analysis {
                result.measurement.score = QualityScore(u16::MAX);
            }
        },
    ];
    for corrupt in invalid_cases {
        let mut invalid = state.clone();
        corrupt(
            invalid
                .conversion_runs
                .get_mut(&RunId(2))
                .ok_or("missing run")?,
        );
        assert!(corruption(&invalid)?.is_some());
    }
    Ok(())
}

fn assert_started_at_live_and_replay_boundaries(
    state: &mut AppState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let at = UnixMillis(1_000);
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Started {
            item_id,
            claim_id,
            run_id,
            at,
        }),
        DurableDelta::ItemRunning {
            item_id,
            claim_id,
            run_id,
            at,
        },
        accepted,
    )
}

fn assert_analysis_at_live_and_replay_boundaries(
    state: &mut AppState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let result = Box::new(analysis());
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id,
            claim_id,
            run_id,
            result: result.clone(),
        }),
        DurableDelta::AnalysisRecorded {
            assessment: crate::SourceAssessment::Matched,
            run_id,
            result,
        },
        accepted,
    )
}

fn assert_output_started_at_live_and_replay_boundaries(
    state: &mut AppState,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = run_id;
    let delta = OutputDelta::OutputStarted {
        transaction: Box::new(started),
    };
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Output(delta.clone())),
        DurableDelta::Output(delta),
        accepted,
    )
}

fn fail_active_run(state: &mut AppState) {
    let failed = apply_ok(
        state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture failure",
            )),
            at: UnixMillis(2_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
}

#[test]
fn analysis_requires_the_same_active_claim_in_live_state_and_replay()
-> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(prepared_video())),
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(99),
        false,
    )?;
    // The durable delta names only the run, so a command whose item or claim
    // disagrees with that run's spec has no replay counterpart.
    for (item, claim) in [(99, 1), (1, 99)] {
        let before = state.clone();
        let _mismatched = apply_rejected(
            &mut state,
            Command::Worker(WorkerCommand::RecordAnalysis {
                assessment: crate::SourceAssessment::Matched,
                item_id: QueueItemId(item),
                claim_id: ClaimId(claim),
                run_id: RunId(2),
                result: Box::new(analysis()),
            }),
        );

        assert_eq!(state, before);
    }
    let assessment = crate::SourceAssessment::PropertiesChanged;
    let result = Box::new(analysis());
    assert_live_and_replay_agree(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: result.clone(),
        }),
        DurableDelta::AnalysisRecorded {
            assessment,
            run_id: RunId(2),
            result,
        },
        false,
    )?;
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    Ok(())
}

#[test]
fn finished_run_rejects_analysis_in_live_state_and_replay() -> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let claimed = reserve_and_prepare(&mut state);
    assert!(matches!(claimed.reply, SuccessReply::Claimed(Some(_))));
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    fail_active_run(&mut state);
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )
}

#[test]
fn output_requires_an_active_run_in_live_state_and_replay() -> Result<(), serde_json::Error> {
    let mut state = active_state();
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(99), false)?;
    let mut finished = state.clone();
    fail_active_run(&mut finished);
    assert_output_started_at_live_and_replay_boundaries(&mut finished, RunId(2), false)?;
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), true)?;
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), false)
}

#[test]
fn snapshot_rejects_an_output_that_disagrees_with_the_prepared_source()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = active_state();
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), true)?;
    let snapshot = |state: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), state)
    };
    assert!(replay(&snapshot(&state.durable)?).corruption.is_none());

    let output = state
        .durable
        .outputs
        .get_mut(&RunId(2))
        .ok_or("expected active output")?;
    output.input = PathBuf::from("different.mkv");
    assert!(replay(&snapshot(&state.durable)?).corruption.is_some());
    Ok(())
}

#[test]
fn started_requires_the_same_prepared_claim_in_live_state_and_replay()
-> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: None,
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    for (item, claim, run) in [(99, 1, 2), (1, 99, 2), (1, 1, 99)] {
        assert_started_at_live_and_replay_boundaries(
            &mut state,
            QueueItemId(item),
            ClaimId(claim),
            RunId(run),
            false,
        )?;
    }
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    Ok(())
}

#[test]
fn output_ledger_rejects_skipped_and_mismatched_transitions() -> Result<(), serde_json::Error> {
    let mut state = active_state();
    let _skipped = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputCommitted {
            run_id: RunId(2),
            final_identity: identity("encoded", 8),
        })),
    );

    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let accepted = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    assert_eq!(accepted.reply, SuccessReply::Accepted);
    let _ready_without_staging = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(2),
            staging_identity: identity("staging", 8),
        })),
    );

    let staging_created = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("staging", 0),
        })),
    );
    assert_eq!(staging_created.reply, SuccessReply::Accepted);
    let _repeated_staging = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("staging", 0),
        })),
    );
    let _empty_ready = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(2),
            staging_identity: identity("staging", 0),
        })),
    );

    let _foreign_ready = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(2),
            staging_identity: identity("other", 8),
        })),
    );

    for (assessment, accepted) in [
        (crate::SourceAssessment::IdentityDiffers, false),
        (crate::SourceAssessment::Matched, true),
    ] {
        let ready = OutputDelta::OutputReady {
            assessment,
            run_id: RunId(2),
            staging_identity: identity("staging", 8),
        };
        assert_live_and_replay_agree(
            &mut state,
            Command::Worker(WorkerCommand::Output(ready.clone())),
            DurableDelta::Output(ready),
            accepted,
        )?;
    }
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn journal_ignores_only_an_unterminated_final_record() {
    let delta = DurableDelta::QueueAdded {
        items: vec![crate::QueueItem {
            id: QueueItemId(1),
            input: PathBuf::from("one.mkv"),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Queued,
        }],
    };
    let first = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![delta.clone()],
    };
    let second = JournalEnvelope {
        sequence: JournalSequence(1),
        deltas: vec![delta],
    };
    let mut bytes = encode_record(&first).expect("first record");
    let intact_len = bytes.len();
    let mut torn = encode_record(&second).expect("second record");
    assert_eq!(torn.pop(), Some(b'\n'));
    bytes.extend(torn);
    let replayed = replay(&bytes);
    assert!(replayed.ignored_torn_tail);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.next_sequence, JournalSequence(1));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn journal_degrades_on_nonfinal_corruption() {
    let first = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![DurableDelta::QueueAdded {
            items: vec![crate::QueueItem {
                id: QueueItemId(1),
                input: PathBuf::from("one.mkv"),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
                state: QueueItemState::Queued,
            }],
        }],
    };
    let mut bytes = encode_record(&first).expect("first record");
    let intact_len = bytes.len();
    bytes.extend(b"not-json\n");
    bytes.extend(encode_record(&first).expect("following record"));
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert!(!replayed.ignored_torn_tail);
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

fn queue_added_delta(id: u64, name: &str) -> DurableDelta {
    DurableDelta::QueueAdded {
        items: vec![crate::QueueItem {
            id: QueueItemId(id),
            input: PathBuf::from(name),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Queued,
        }],
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn snapshot_head_seeds_state_and_continues_sequence_numbering() {
    let mut compacted = crate::DurableState::default();
    crate::fold(&mut compacted, &queue_added_delta(1, "one.mkv"));
    let mut bytes = encode_snapshot("1.2.3", UnixMillis(1_000), JournalSequence(7), &compacted)
        .expect("snapshot");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(7),
            deltas: vec![queue_added_delta(2, "two.mkv")],
        })
        .expect("tail record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert!(!replayed.ignored_torn_tail);
    assert_eq!(replayed.state.queue.len(), 2);
    assert_eq!(replayed.next_sequence, JournalSequence(8));
    assert_eq!(replayed.valid_prefix_len, bytes.len());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_a_snapshot_after_the_journal_head() {
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![queue_added_delta(1, "one.mkv")],
    })
    .expect("head record");
    let intact_len = bytes.len();
    bytes.extend(
        encode_snapshot(
            "1.2.3",
            UnixMillis(1_000),
            JournalSequence(1),
            &crate::DurableState::default(),
        )
        .expect("snapshot"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("snapshot after head");
    assert_eq!(corruption.offset, intact_len);
    assert!(corruption.reason.contains("snapshot"));
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_a_mismatched_sequence_after_a_snapshot() {
    let mut bytes = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        JournalSequence(7),
        &crate::DurableState::default(),
    )
    .expect("snapshot");
    let intact_len = bytes.len();
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            deltas: vec![queue_added_delta(1, "one.mkv")],
        })
        .expect("stale record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert_eq!(replayed.next_sequence, JournalSequence(7));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_reports_old_and_future_schema_versions_before_decoding_the_payload() {
    for unsupported in [JOURNAL_SCHEMA_VERSION - 1, JOURNAL_SCHEMA_VERSION + 1] {
        let line =
            format!("{{\"schema_version\":{unsupported},\"record\":{{\"Unknown\":null}}}}\n");
        let replayed = replay(line.as_bytes());
        let corruption = replayed.corruption.expect("unsupported schema");
        assert_eq!(
            corruption.reason,
            format!("unsupported journal schema {unsupported}")
        );
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn torn_tail_after_a_snapshot_still_seeds_the_snapshot_state() {
    let mut state = crate::DurableState::default();
    crate::fold(&mut state, &queue_added_delta(1, "one.mkv"));
    let mut bytes =
        encode_snapshot("1.2.3", UnixMillis(1_000), JournalSequence(3), &state).expect("snapshot");
    let intact_len = bytes.len();
    let mut torn = encode_record(&JournalEnvelope {
        sequence: JournalSequence(3),
        deltas: vec![queue_added_delta(2, "two.mkv")],
    })
    .expect("torn record");
    assert_eq!(torn.pop(), Some(b'\n'));
    bytes.extend(torn);
    let replayed = replay(&bytes);
    assert!(replayed.ignored_torn_tail);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state);
    assert_eq!(replayed.next_sequence, JournalSequence(3));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn compacting_a_replayed_journal_preserves_state_and_sequence() {
    let mut bytes = Vec::new();
    for sequence in 0..3_u64 {
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(sequence),
                deltas: vec![queue_added_delta(sequence + 1, &format!("{sequence}.mkv"))],
            })
            .expect("journal record"),
        );
    }
    let original = replay(&bytes);
    assert!(original.corruption.is_none());
    let mut compacted = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        original.next_sequence,
        &original.state,
    )
    .expect("snapshot");
    let tail = encode_record(&JournalEnvelope {
        sequence: original.next_sequence,
        deltas: vec![queue_added_delta(4, "after.mkv")],
    })
    .expect("tail record");
    bytes.extend(tail.clone());
    compacted.extend(tail);
    let replayed_original = replay(&bytes);
    let replayed_compacted = replay(&compacted);
    assert!(replayed_original.corruption.is_none());
    assert!(replayed_compacted.corruption.is_none());
    assert_eq!(replayed_compacted.state, replayed_original.state);
    assert_eq!(
        replayed_compacted.next_sequence,
        replayed_original.next_sequence
    );
}

#[test]
fn compaction_size_policy_requires_floor_and_ratio_or_hard_cap() {
    assert!(!compaction_due(COMPACTION_IDLE_MIN_JOURNAL_BYTES - 1, 0));
    assert!(compaction_due(
        COMPACTION_IDLE_MIN_JOURNAL_BYTES,
        COMPACTION_IDLE_MIN_JOURNAL_BYTES / COMPACTION_IDLE_MIN_RATIO
    ));
    assert!(!compaction_due(
        COMPACTION_IDLE_MIN_JOURNAL_BYTES,
        COMPACTION_IDLE_MIN_JOURNAL_BYTES
    ));
    assert!(compaction_due(COMPACTION_HARD_LIMIT_BYTES, u64::MAX));
}

#[test]
fn compaction_waits_for_an_idle_session_and_settled_queue() {
    let mut settled = AppState::default();
    crate::fold(&mut settled.durable, &queue_added_delta(1, "one.mkv"));
    assert!(compaction_quiescent(&settled));
    assert!(!compaction_quiescent(&active_state()));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_semantically_impossible_durable_transition() {
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![DurableDelta::ItemRunning {
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            at: UnixMillis(1_000),
        }],
    };
    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_applies_one_atomic_pending_order() {
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            queue_added_delta(1, "one.mkv"),
            queue_added_delta(2, "two.mkv"),
            queue_added_delta(3, "three.mkv"),
            DurableDelta::QueueReordered {
                pending_order: vec![QueueItemId(3), QueueItemId(1), QueueItemId(2)],
            },
        ],
    };
    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_none());
    assert_eq!(
        replayed
            .state
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(3), QueueItemId(1), QueueItemId(2)],
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_an_incomplete_pending_order_with_its_entire_batch() {
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            queue_added_delta(1, "one.mkv"),
            queue_added_delta(2, "two.mkv"),
            DurableDelta::QueueReordered {
                pending_order: vec![QueueItemId(2)],
            },
        ],
    };
    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_an_entire_semantically_invalid_batch() {
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            DurableDelta::QueueAdded {
                items: vec![crate::QueueItem {
                    id: QueueItemId(1),
                    input: PathBuf::from("video.mkv"),
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                    state: QueueItemState::Queued,
                }],
            },
            DurableDelta::ItemRunning {
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id: RunId(3),
                at: UnixMillis(1_000),
            },
        ],
    };
    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_invalid_queue_output_targets_before_folding() {
    let invalid_target = || OutputTarget::Suffix {
        suffix: "../escape".to_owned(),
    };

    let mut invalid_add = queue_added_delta(1, "one.mkv");
    let DurableDelta::QueueAdded { items } = &mut invalid_add else {
        panic!("queue fixture must add an item");
    };
    items.first_mut().expect("queue fixture item").output_target = invalid_target();
    let replayed = replay(
        &encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            deltas: vec![invalid_add],
        })
        .expect("invalid add record"),
    );
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());

    let replayed = replay(
        &encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            deltas: vec![
                queue_added_delta(1, "one.mkv"),
                DurableDelta::QueueEdited {
                    item_id: QueueItemId(1),
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: invalid_target(),
                    overwrite: OverwriteDecision::FollowSettings,
                },
            ],
        })
        .expect("invalid edit record"),
    );
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());

    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            queue_added_delta(1, "one.mkv"),
            DurableDelta::ItemReserved {
                job: Box::new(crate::ReservedJob {
                    item_id: QueueItemId(1),
                    claim_id: ClaimId(1),
                    run_id: RunId(2),
                    input: PathBuf::from("one.mkv"),
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                }),
            },
            DurableDelta::ItemFinished {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Stopped,
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
            },
        ],
    })
    .expect("finished item record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            deltas: vec![DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: invalid_target(),
                overwrite: OverwriteDecision::FollowSettings,
            }],
        })
        .expect("invalid retry record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert!(
        replayed
            .state
            .queue
            .first()
            .is_some_and(|item| matches!(item.state, QueueItemState::Finished(_)))
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_adoption_when_carried_facts_do_not_match_parked_record() {
    let import_path = ImportPath("c:/videos/imported.mkv".to_owned());
    let parked = parked_record(ParkedStatus::Converted);
    let mut mismatched = parked.clone();
    mismatched.output_size = Some(123);
    let observation = media_observation("imported-content");
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            DurableDelta::HistoryImported {
                records: vec![(import_path.clone(), parked)],
            },
            DurableDelta::MediaObserved {
                observation: Box::new(observation.clone()),
            },
            DurableDelta::ParkedAdopted {
                import_path,
                content_key: observation.binding.content_key,
                imported: mismatched,
                verdict: None,
            },
        ],
    };

    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_some());
    assert_eq!(replayed.state, crate::DurableState::default());
}

#[test]
fn recovery_covers_every_destructive_boundary() {
    let started = transaction(OutputState::Started, Replacement::KeepOriginal);
    let started_facts = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive("empty", 0)),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&started, &started_facts),
        OutputRecoveryAction::Conflict(_)
    ));
    let changed_partial = FileSystemFacts {
        staging: DestructiveObservation::Present(DestructiveIdentity {
            size: 123,
            modified_ns: Some(FileTimeNs(456)),
            ..destructive("empty", 0)
        }),
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&started, &changed_partial),
        OutputRecoveryAction::Conflict(_)
    ));
    let absent_staging = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&started, &absent_staging),
        OutputRecoveryAction::Append(OutputDelta::Abandoned { .. })
    ));

    let staging_created = transaction(
        OutputState::StagingCreated {
            initial: destructive("empty", 0),
        },
        Replacement::KeepOriginal,
    );
    assert!(matches!(
        recover_output(&staging_created, &changed_partial),
        OutputRecoveryAction::Append(OutputDelta::AbandonStagingIntent { .. })
    ));
    assert!(matches!(
        recover_output(&staging_created, &absent_staging),
        OutputRecoveryAction::Append(OutputDelta::Abandoned { .. })
    ));
    let foreign_staging = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive("foreign", 5)),
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&staging_created, &foreign_staging),
        OutputRecoveryAction::Conflict(_)
    ));

    let ready_identity = identity("encoded", 7);
    let ready = transaction(
        OutputState::Ready {
            staging_identity: ready_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    let before_rename = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: Some(ready_identity.clone()),
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&ready, &before_rename),
        OutputRecoveryAction::Promote { .. }
    ));
    let after_rename = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            ready_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: Some(ready_identity.clone()),
    };
    assert!(matches!(
        recover_output(&ready, &after_rename),
        OutputRecoveryAction::Append(OutputDelta::OutputCommitted { .. })
    ));

    let retire = transaction(
        OutputState::RetireIntent {
            final_identity: ready_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert!(matches!(
        recover_output(&retire, &after_rename),
        OutputRecoveryAction::DeleteOriginal { .. }
    ));
    let after_delete = FileSystemFacts {
        original: Some(DestructiveObservation::Absent),
        ..after_rename
    };
    assert!(matches!(
        recover_output(&retire, &after_delete),
        OutputRecoveryAction::Append(OutputDelta::OriginalRetired { .. })
    ));
}

proptest! {
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn replay_equals_live_fold(operations in prop::collection::vec(any::<bool>(), 0..80)) {
        let mut live = AppState::default();
        let mut emitted = Vec::new();
        for (index, remove) in operations.into_iter().enumerate() {
            let added = apply_ok(
                &mut live,
                add_command(PathBuf::from(format!("video-{index}.mkv"))),
            );
            let item_id = match added.durable.first() {
                Some(DurableDelta::QueueAdded { items }) => items.first().expect("queue fixture item").id,
                _ => panic!("expected an added item"),
            };
            emitted.extend(added.durable);
            if remove {
                let removed = apply_ok(
                    &mut live,
                    Command::Queue(QueueCommand::RemoveMany {
                        item_ids: vec![item_id],
                    }),
                );
                prop_assert_eq!(removed.reply, SuccessReply::Accepted);
                emitted.extend(removed.durable);
            }
        }
        let mut bytes = Vec::new();
        for (sequence, delta) in emitted.into_iter().enumerate() {
            let envelope = JournalEnvelope {
                sequence: JournalSequence(u64::try_from(sequence).expect("small sequence")),
                deltas: vec![delta],
            };
            bytes.extend(encode_record(&envelope).expect("serializable delta"));
        }
        let replayed = replay(&bytes);
        prop_assert!(replayed.corruption.is_none());
        prop_assert_eq!(replayed.state, live.durable);
    }
}

fn active_state() -> AppState {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let _running = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    let _analysis = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    state
}

fn prepared_video() -> MediaObservation {
    let mut observation = media_observation("fixture-source");
    observation.binding.identity = destructive("input", 10);
    observation.metadata.size_bytes = 10;
    observation
}

fn reserve_and_prepare(state: &mut AppState) -> crate::Applied {
    reserve_and_prepare_observed(state, Some(prepared_video()))
}

fn reserve_and_prepare_observed(
    state: &mut AppState,
    observation: Option<MediaObservation>,
) -> crate::Applied {
    let reserved = apply_ok(state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        return reserved;
    };
    apply_ok(
        state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            observation: observation.map(Box::new),
            import_paths: Vec::new(),
        }),
    )
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn apply_and_journal(
    state: &mut AppState,
    bytes: &mut Vec<u8>,
    sequence: &mut u64,
    command: Command,
) -> crate::Applied {
    let applied = apply_ok(state, command);
    if !applied.durable.is_empty() {
        let envelope = JournalEnvelope {
            sequence: JournalSequence(*sequence),
            deltas: applied.durable.clone(),
        };
        bytes.extend(encode_record(&envelope).expect("journal delta"));
        *sequence = sequence.saturating_add(1);
    }
    applied
}

/// Fold-level verdict fixture: media observed, run prepared against the
/// content, and an output transaction inserted directly in the given state
/// (the structural fold does not validate transitions).
fn verdict_fixture(
    run: u64,
    key: Option<&str>,
    output: Option<OutputState>,
) -> crate::DurableState {
    let mut state = crate::DurableState::default();
    let deltas = [
        Some(DurableDelta::MediaObserved {
            observation: Box::new(media_observation("verdict-content")),
        }),
        Some(DurableDelta::ItemPrepared {
            spec: Box::new(crate::JobSpec {
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id: RunId(run),
                input: PathBuf::from("video.mkv"),
                source: key.map(|key| crate::PreparedSource::from(&media_observation(key))),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                execution: execution(),
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            }),
        }),
        output.map(|state| {
            let mut transaction = transaction(state, Replacement::KeepOriginal);
            transaction.run_id = RunId(run);
            DurableDelta::Output(OutputDelta::OutputStarted {
                transaction: Box::new(transaction),
            })
        }),
    ];
    for delta in deltas.into_iter().flatten() {
        crate::fold(&mut state, &delta);
    }
    state
}

fn fold_finished(state: &mut crate::DurableState, run: u64, outcome: ItemOutcome, at: u64) {
    crate::fold(
        state,
        &DurableDelta::ItemFinished {
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(run),
            outcome,
            at: UnixMillis(at),
            phase_spans: Vec::new(),
        },
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn decisive_outcomes_upsert_the_record_verdict() {
    let key = "verdict-content";
    let record_verdict = |state: &crate::DurableState| {
        state
            .records
            .get(&ContentKey(key.to_owned()))
            .expect("content record")
            .verdict
            .clone()
    };

    // A settled success names its output content and decides the record.
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: identity("ck-out", 20),
        }),
    );
    fold_finished(
        &mut state,
        3,
        ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        5_000,
    );
    assert_eq!(
        record_verdict(&state),
        Some(crate::Verdict {
            kind: crate::VerdictKind::Converted {
                output_content_key: Some(ContentKey("ck-out".to_owned())),
                input_size: None,
                output_size: None,
                encoding_time: None,
                crf: None,
                metric: QualityMetric::Vmaf,
                score: None,
                target: None,
            },
            source_run: Some(RunId(3)),
            decided_at: UnixMillis(5_000),
        })
    );

    // An unsettled success cannot name its artifact: no verdict.
    let mut unsettled = verdict_fixture(3, Some(key), Some(OutputState::Started));
    fold_finished(
        &mut unsettled,
        3,
        ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        5_000,
    );
    assert_eq!(record_verdict(&unsettled), None);

    // Not-worthwhile records the summary targets from the run's execution.
    let mut skipped = verdict_fixture(3, Some(key), None);
    fold_finished(
        &mut skipped,
        3,
        ItemOutcome::NotWorthwhile {
            assessment: crate::SourceAssessment::Matched,
            attempts: Vec::new(),
        },
        6_000,
    );
    assert_eq!(
        record_verdict(&skipped),
        Some(crate::Verdict {
            kind: crate::VerdictKind::NotWorthwhile {
                metric: QualityMetric::Vmaf,
                requested: execution().requested_target,
                floor: execution().fallback_floor,
            },
            source_run: Some(RunId(3)),
            decided_at: UnixMillis(6_000),
        })
    );

    // Indecisive outcomes leave the standing verdict untouched.
    fold_finished(
        &mut skipped,
        3,
        ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
        7_000,
    );
    assert_eq!(
        record_verdict(&skipped).map(|verdict| verdict.decided_at),
        Some(UnixMillis(6_000))
    );

    // Without a content key there is nothing to decide about.
    let mut keyless = verdict_fixture(3, None, None);
    fold_finished(
        &mut keyless,
        3,
        ItemOutcome::NotWorthwhile {
            assessment: crate::SourceAssessment::Matched,
            attempts: Vec::new(),
        },
        6_000,
    );
    assert_eq!(record_verdict(&keyless), None);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn latest_decisive_run_wins_the_verdict() {
    let key = "verdict-content";
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: identity("ck-out", 20),
        }),
    );
    fold_finished(
        &mut state,
        3,
        ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        5_000,
    );
    // A later run against the same content re-decides it.
    crate::fold(
        &mut state,
        &DurableDelta::ItemPrepared {
            spec: Box::new(crate::JobSpec {
                item_id: QueueItemId(2),
                claim_id: ClaimId(8),
                run_id: RunId(9),
                input: PathBuf::from("video.mkv"),
                source: Some(crate::PreparedSource::from(&media_observation(key))),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                execution: execution(),
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            }),
        },
    );
    crate::fold(
        &mut state,
        &DurableDelta::ItemFinished {
            item_id: QueueItemId(2),
            claim_id: ClaimId(8),
            run_id: RunId(9),
            outcome: ItemOutcome::NotWorthwhile {
                assessment: crate::SourceAssessment::Matched,
                attempts: Vec::new(),
            },
            at: UnixMillis(9_000),
            phase_spans: Vec::new(),
        },
    );
    let verdict = state
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(verdict.source_run, Some(RunId(9)));
    assert!(matches!(
        verdict.kind,
        crate::VerdictKind::NotWorthwhile { .. }
    ));
}

#[test]
fn verdict_freshness_is_a_full_identity_match_against_the_settled_output() {
    let converted = crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: Some(ContentKey("ck-out".to_owned())),
            input_size: None,
            output_size: None,
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: Some(RunId(3)),
        decided_at: UnixMillis(5_000),
    };
    let settled = destructive("out", 42);
    assert!(crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&settled),
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&settled),
        crate::TimestampReliability::CoarseOrRecent,
    ));
    // Changed size or modification time: the file is no longer the output.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            size: 43,
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            modified_ns: Some(FileTimeNs(7)),
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    // One side missing its modification time is not a match.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            modified_ns: None,
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    // Even full file-id/size equality is conservative when mtime is unknown.
    let unstamped = DestructiveIdentity {
        modified_ns: None,
        ..destructive("out", 42)
    };
    assert!(!crate::verdict_applies(
        &converted,
        Some(&unstamped),
        Some(&unstamped),
        crate::TimestampReliability::Reliable,
    ));
    // Missing file or pruned/unsettled transaction: no answer, not fresh.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        None,
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        None,
        Some(&settled),
        crate::TimestampReliability::Reliable,
    ));

    // Not-worthwhile is content-keyed; path state is irrelevant.
    let not_worthwhile = crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(95),
            floor: QualityTarget(90),
        },
        source_run: Some(RunId(3)),
        decided_at: UnixMillis(5_000),
    };
    assert!(crate::verdict_applies(
        &not_worthwhile,
        None,
        None,
        crate::TimestampReliability::Unknown,
    ));
}

/// A durable state with one observed path/record, optionally carrying a
/// standing verdict. Returns the bound path hash and its full destructive
/// identity (the "file is unchanged" probe).
#[expect(clippy::expect_used, reason = "fixture setup")]
fn enqueue_fixture(
    verdict: Option<crate::Verdict>,
) -> (crate::DurableState, PathHash, DestructiveIdentity) {
    let observation = media_observation("enqueue-content");
    let path_hash = observation.path_hash.clone();
    let identity = observation.binding.identity.clone();
    let content_key = observation.binding.content_key.clone();
    let mut durable = crate::DurableState::default();
    crate::fold(
        &mut durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation),
        },
    );
    if let Some(verdict) = verdict {
        durable
            .records
            .get_mut(&content_key)
            .expect("observed record")
            .verdict = Some(verdict);
    }
    (durable, path_hash, identity)
}

fn converted_verdict(source_run: RunId) -> crate::Verdict {
    crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: Some(ContentKey("ck-out".to_owned())),
            input_size: None,
            output_size: None,
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: Some(source_run),
        decided_at: UnixMillis(5_000),
    }
}

fn not_worthwhile_verdict(source_run: RunId) -> crate::Verdict {
    let execution = execution();
    crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: execution.requested_target,
            floor: execution.fallback_floor,
        },
        source_run: Some(source_run),
        decided_at: UnixMillis(5_000),
    }
}

#[test]
fn enqueue_disposition_is_verdict_aware_and_identity_gated() {
    // Unknown path: nothing cached, nothing to skip on.
    assert_eq!(
        crate::evaluate_enqueue(
            &crate::DurableState::default(),
            &PathHash("path-unknown".to_owned()),
            None,
            crate::TimestampReliability::Unknown,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );

    let (durable, path_hash, identity) = enqueue_fixture(Some(not_worthwhile_verdict(RunId(9))));
    let cases: [(
        Option<&DestructiveIdentity>,
        Operation,
        AnalysisIntent,
        Option<SkipReason>,
    ); 4] = [
        (
            Some(&identity),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            Some(SkipReason::NotWorthwhile {
                source_run: Some(RunId(9)),
            }),
        ),
        // Analyze adds are never verdict-filtered.
        (
            Some(&identity),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            None,
        ),
        // Refresh is the explicit escape hatch.
        (
            Some(&identity),
            Operation::Convert,
            AnalysisIntent::Refresh,
            None,
        ),
        // A missing identity cannot establish the binding still describes the
        // file, so no verdict-based skip fires.
        (None, Operation::Convert, AnalysisIntent::ReuseIfFresh, None),
    ];
    for (identity, operation, intent, expected) in cases {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                identity,
                crate::TimestampReliability::Reliable,
                operation,
                intent,
            ),
            expected,
            "operation {operation:?} intent {intent:?}"
        );
    }

    // A changed file at the known path (stale identity) is re-queueable.
    let changed = DestructiveIdentity {
        size: identity.size + 1,
        ..identity.clone()
    };
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&changed),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );

    // Fresh binding + Converted verdict: the content itself was already
    // processed, so re-converting is duplicate work.
    let (durable, path_hash, identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(SkipReason::ProbableDuplicate {
            source_run: Some(RunId(9)),
        })
    );
    for reliability in [
        crate::TimestampReliability::Unknown,
        crate::TimestampReliability::CoarseOrRecent,
    ] {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                Some(&identity),
                reliability,
                Operation::Convert,
                AnalysisIntent::ReuseIfFresh,
            ),
            None
        );
    }
}

#[test]
fn enqueue_recognizes_the_replace_mode_output_without_a_fresh_binding() {
    // Replace-mode aftermath: the binding still names the ORIGINAL content
    // (source identity size 10_000), but the file now at the path is the settled output of
    // run 9 (size 42). Recognition rides on the output identity alone.
    let (mut durable, path_hash, _identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    durable.outputs.insert(
        RunId(9),
        transaction(
            OutputState::Retired {
                final_identity: identity("out", 42),
            },
            Replacement::RetireOriginal,
        ),
    );
    let output_identity = destructive("out", 42);
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(SkipReason::AlreadyConverted {
            source_run: Some(RunId(9)),
        })
    );
    for reliability in [
        crate::TimestampReliability::Unknown,
        crate::TimestampReliability::CoarseOrRecent,
    ] {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                Some(&output_identity),
                reliability,
                Operation::Convert,
                AnalysisIntent::ReuseIfFresh,
            ),
            None
        );
    }
    // Refresh bypasses even output recognition.
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::Refresh,
        ),
        None
    );
    // A file that matches neither the output nor the original binding is new
    // content at a known path: accept.
    let unrelated = destructive("unrelated", 43);
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&unrelated),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
    // An unsettled or pruned transaction has no artifact to answer for.
    durable.outputs.insert(
        RunId(9),
        transaction(
            OutputState::Ready {
                staging_identity: identity("out", 42),
            },
            Replacement::RetireOriginal,
        ),
    );
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn enqueue_filters_ineligible_cached_metadata_only_when_fresh() {
    let (mut durable, path_hash, identity) = enqueue_fixture(None);
    {
        let record = durable
            .records
            .get_mut(&ContentKey("enqueue-content".to_owned()))
            .expect("observed record");
        record.metadata.codec = VideoCodec::Av1;
        record.metadata.container = MediaContainer::Matroska;
    }
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(SkipReason::AlreadyAv1Matroska)
    );
    // Media-fact skips ignore intent: refreshing cannot make a file eligible.
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::Refresh,
        ),
        Some(SkipReason::AlreadyAv1Matroska)
    );
    // Stale identity: the cached metadata no longer answers for the file.
    let changed = DestructiveIdentity {
        size: identity.size + 1,
        ..identity.clone()
    };
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&changed),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
    // Av1 outside Matroska is remux-eligible work, not a skip.
    {
        let record = durable
            .records
            .get_mut(&ContentKey("enqueue-content".to_owned()))
            .expect("observed record");
        record.metadata.container = MediaContainer::Other("mp4".to_owned());
    }
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
}

#[test]
fn claim_short_circuits_content_with_a_decisive_verdict() {
    let metadata = media_observation("claim-content").metadata;
    let mut record = FileRecord::new(metadata.clone());
    record.verdict = Some(converted_verdict(RunId(4)));

    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution(),
        ),
        JobAction::Skip {
            reason: SkipReason::ProbableDuplicate {
                source_run: Some(RunId(4)),
            },
        }
    );
    // Refresh and Analyze both proceed past the verdict.
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::Refresh,
            &execution(),
        ),
        JobAction::Encode {
            selected_analysis: None,
        }
    );
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            &execution(),
        ),
        JobAction::Analyze {
            selected_analysis: None,
        }
    );
    // A media-fact skip outranks the verdict.
    let mut small = metadata.clone();
    small.width = 640;
    small.height = 480;
    assert_eq!(
        select_job_action(
            Some(&small),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution(),
        ),
        JobAction::Skip {
            reason: SkipReason::LowResolution {
                pixels: 640 * 480,
                minimum: crate::policy::MIN_VIDEO_PIXELS,
            },
        }
    );
    // The verdict outranks the remux branch: re-remuxing already-processed
    // content is still duplicate work.
    let mut av1_mp4 = metadata.clone();
    av1_mp4.codec = VideoCodec::Av1;
    av1_mp4.container = MediaContainer::Other("mp4".to_owned());
    assert_eq!(
        select_job_action(
            Some(&av1_mp4),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution(),
        ),
        JobAction::Skip {
            reason: SkipReason::ProbableDuplicate {
                source_run: Some(RunId(4)),
            },
        }
    );
    record.verdict = None;
    assert_eq!(
        select_job_action(
            Some(&av1_mp4),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution(),
        ),
        JobAction::Remux
    );
}

#[test]
fn claim_not_worthwhile_skip_respects_the_fallback_floor() {
    let metadata = media_observation("claim-floor").metadata;
    let mut record = FileRecord::new(metadata.clone());
    record.verdict = Some(not_worthwhile_verdict(RunId(4)));
    let execution = execution();
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution,
        ),
        JobAction::Skip {
            reason: SkipReason::NotWorthwhile {
                source_run: Some(RunId(4)),
            },
        }
    );
    // A ladder reaching below the decided floor is untried ground.
    let mut deeper = execution.clone();
    deeper.fallback_floor = QualityTarget(execution.fallback_floor.0 - 1);
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &deeper,
        ),
        JobAction::Encode {
            selected_analysis: None,
        }
    );
}

#[test]
fn enqueue_time_skip_reasons_are_never_terminal_outcomes() {
    let spec = crate::JobSpec {
        item_id: QueueItemId(1),
        claim_id: ClaimId(2),
        run_id: RunId(3),
        input: PathBuf::from("video.mkv"),
        source: None,
        operation: Operation::Convert,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: OutputTarget::Replace,
        execution: execution(),
        action: JobAction::Encode {
            selected_analysis: None,
        },
    };
    let run = crate::ConversionRun {
        search_assessment: None,
        spec,
        analysis: None,
        output_content_key: None,
        outcome: None,
        started_at: None,
        finished_at: None,
        phase_spans: Vec::new(),
    };
    for reason in [
        SkipReason::AlreadyQueued,
        SkipReason::AlreadyConverted {
            source_run: Some(RunId(9)),
        },
    ] {
        assert!(
            validate_terminal_evidence(
                &run,
                None,
                &ItemOutcome::Skipped {
                    reason: reason.clone()
                }
            )
            .is_err(),
            "{reason:?} must be rejected as a terminal outcome"
        );
    }
}

#[test]
fn add_many_judges_each_request_and_reports_one_summary() {
    // A fresh-bound path whose content carries a Converted verdict — the
    // enqueue tier's ProbableDuplicate case.
    let (durable, path_hash, identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    let mut state = AppState {
        durable,
        ..AppState::default()
    };
    let batch = Command::Queue(QueueCommand::AddMany {
        requests: vec![
            // Fresh binding + decisive verdict: filtered at add.
            QueueAddRequest {
                path_hash: Some(path_hash.clone()),
                identity: Some(identity.clone()),
                timestamp_reliability: crate::TimestampReliability::Reliable,
                ..add_request("known.mkv")
            },
            // No enqueue facts: fails open and enqueues.
            add_request("new.mkv"),
            // Same path as a request accepted earlier in this batch.
            add_request("new.mkv"),
            // Refresh bypasses the verdict skip even on the known content.
            QueueAddRequest {
                path_hash: Some(path_hash),
                identity: Some(identity),
                timestamp_reliability: crate::TimestampReliability::Reliable,
                intent: AnalysisIntent::Refresh,
                ..add_request("known-again.mkv")
            },
        ],
    });
    let applied = apply_ok(&mut state, batch);
    let added_ids: Vec<QueueItemId> = state.durable.queue.iter().map(|item| item.id).collect();
    assert_eq!(added_ids, vec![QueueItemId(1), QueueItemId(2)]);
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 2,
            skipped: vec![
                (
                    SkipReason::ProbableDuplicate {
                        source_run: Some(RunId(9))
                    },
                    1
                ),
                (SkipReason::AlreadyQueued, 1),
            ],
        })
    );
}

#[cfg(any(unix, windows))]
#[test]
fn add_many_skips_paths_the_journal_cannot_store() {
    #[cfg(unix)]
    let unsupported = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let unsupported = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800])
    };
    let mut state = AppState::default();
    let applied = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![
                add_request(unsupported.clone()),
                QueueAddRequest {
                    output_target: OutputTarget::SeparateFolder {
                        directory: PathBuf::from("output"),
                        source_root: Some(PathBuf::from(unsupported)),
                    },
                    ..add_request("video.mkv")
                },
                add_request("other.mkv"),
            ],
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 1,
            skipped: vec![(SkipReason::PathNotPersistable, 2)],
        })
    );
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(1)]
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn add_many_skips_a_queued_path_until_it_finishes() {
    let mut state = AppState::default();
    let first = apply_ok(&mut state, add_command("video.mkv"));
    assert_eq!(first.reply, added_without_skips(1));
    // The path is pending: a re-add counts into the summary and adds nothing.
    let readd = apply_ok(&mut state, add_command("video.mkv"));
    assert!(readd.durable.is_empty());
    assert_eq!(
        readd.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 0,
            skipped: vec![(SkipReason::AlreadyQueued, 1)],
        })
    );
    // Once the standing item is finished, the same path enqueues again.
    state.durable.queue.first_mut().expect("queued item").state =
        QueueItemState::Finished(ItemOutcome::Stopped);
    let after_finish = apply_ok(&mut state, add_command("video.mkv"));
    assert_eq!(after_finish.durable.len(), 1);
    assert_eq!(state.durable.queue.len(), 2);
}

#[test]
fn add_many_allocates_ids_only_for_accepted_requests() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("one.mkv"));
    let applied = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![
                add_request("one.mkv"),
                add_request("two.mkv"),
                add_request("two.mkv"),
                add_request("three.mkv"),
            ],
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 2,
            skipped: vec![(SkipReason::AlreadyQueued, 2)]
        })
    );
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(1), QueueItemId(2), QueueItemId(3)]
    );
    assert_eq!(state.durable.queue_item_id_high_water, 3);
}

#[test]
fn add_many_is_allowed_while_a_session_runs() {
    let mut state = active_state();
    assert_eq!(state.session, SessionState::Running);
    let applied = apply_ok(&mut state, add_command("late.mkv"));
    assert_eq!(applied.reply, added_without_skips(1));
    assert_eq!(applied.durable.len(), 1);
}

#[test]
fn prepare_resolves_overwrite_from_the_item_not_the_settings() {
    let cases = [
        (OverwriteDecision::FollowSettings, true, true),
        (OverwriteDecision::FollowSettings, false, false),
        (OverwriteDecision::Allow, false, true),
        (OverwriteDecision::Deny, true, false),
    ];
    for (decision, settings_overwrite, expected) in cases {
        let mut state = AppState::default();
        state.settings.output.overwrite_existing = settings_overwrite;
        let added = apply_ok(
            &mut state,
            Command::Queue(QueueCommand::AddMany {
                requests: vec![QueueAddRequest {
                    overwrite: decision,
                    ..add_request("video.mkv")
                }],
            }),
        );
        assert_eq!(added.reply, added_without_skips(1));
        let _started = start_session(&mut state);
        let claimed = reserve_and_prepare(&mut state);
        let SuccessReply::Claimed(Some(job)) = claimed.reply else {
            panic!("expected a claim for {decision:?}");
        };
        assert_eq!(
            job.spec.execution.overwrite_existing, expected,
            "{decision:?} under overwrite_existing={settings_overwrite}"
        );
    }
}

/// A settled queue for the admin-command decision tables: items 1 (Failed)
/// and 2 (Stopped) are finished, item 3 takes the given state, items 4 and 5
/// are queued. Item and session states are set directly — the command flows
/// that produce them are exercised by the lifecycle tests.
#[expect(clippy::expect_used, reason = "fixture setup")]
fn admin_fixture(third: QueueItemState, session: SessionState) -> AppState {
    let mut state = AppState::default();
    for id in 1..=5 {
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    state
        .durable
        .queue
        .first_mut()
        .expect("first administrative fixture item")
        .state = QueueItemState::Finished(ItemOutcome::Failed(FailureFacts::new(
        FailureKind::Internal,
        "fixture",
    )));
    state
        .durable
        .queue
        .get_mut(1)
        .expect("second administrative fixture item")
        .state = QueueItemState::Finished(ItemOutcome::Stopped);
    state
        .durable
        .queue
        .get_mut(2)
        .expect("third administrative fixture item")
        .state = third;
    state.session = session;
    state
}

fn claimed_state() -> QueueItemState {
    QueueItemState::Claimed {
        claim_id: ClaimId(30),
        run_id: RunId(31),
    }
}

#[test]
fn remove_many_is_one_canonical_transition_and_preserves_retained_order() {
    let mut state = admin_fixture(claimed_state(), SessionState::Running);
    let applied = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            // Input is deliberately not in queue order.
            item_ids: vec![QueueItemId(5), QueueItemId(2), QueueItemId(4)],
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(
        applied.durable,
        vec![DurableDelta::QueueItemsRemoved {
            item_ids: vec![QueueItemId(2), QueueItemId(4), QueueItemId(5)]
        }]
    );
    assert_queue_shape(&state, &[1, 3]);
}

#[test]
fn remove_many_rejects_empty_duplicate_unknown_or_active_sets_atomically() {
    let active_states = [
        QueueItemState::Reserved {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
        claimed_state(),
        QueueItemState::Running {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
    ];
    for active in active_states {
        for item_ids in [
            Vec::new(),
            vec![QueueItemId(4), QueueItemId(4)],
            vec![QueueItemId(4), QueueItemId(9)],
            vec![QueueItemId(4), QueueItemId(3)],
        ] {
            let mut state = admin_fixture(active.clone(), SessionState::Running);
            let before = state.durable.clone();
            let _applied = apply_rejected(
                &mut state,
                Command::Queue(QueueCommand::RemoveMany { item_ids }),
            );

            assert_eq!(state.durable, before);
        }
    }
}

#[test]
fn clear_is_refused_while_a_session_is_active() {
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let _applied = apply_rejected(&mut state, Command::Queue(QueueCommand::Clear));

        assert_eq!(state.durable.queue.len(), 5, "{session:?}");
    }
}

#[test]
fn clear_removes_pending_and_finished_items_but_never_an_active_one() {
    // A crash-recovered claim can outlive its session; clear leaves it alone.
    let mut state = admin_fixture(claimed_state(), SessionState::Idle);
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(applied.durable.len(), 1);
    assert_eq!(
        applied.durable,
        vec![DurableDelta::QueueItemsRemoved {
            item_ids: vec![
                QueueItemId(1),
                QueueItemId(2),
                QueueItemId(4),
                QueueItemId(5)
            ]
        }]
    );
    assert_eq!(queue_order(&state), vec![3]);
    // A settled queue clears to empty, and an empty clear is an accepted no-op.
    let mut state = admin_fixture(QueueItemState::Queued, SessionState::Idle);
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(applied.durable.len(), 1);
    assert!(state.durable.queue.is_empty());
    let empty = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(empty.reply, SuccessReply::Accepted);
    assert!(empty.durable.is_empty());
}

#[test]
fn clear_completed_keeps_failed_items_and_runs_in_any_session_state() {
    for session in [
        SessionState::Idle,
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let applied = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
        assert_eq!(applied.reply, SuccessReply::Accepted, "{session:?}");
        assert_eq!(
            applied.durable,
            vec![DurableDelta::QueueItemsRemoved {
                item_ids: vec![QueueItemId(2)]
            }],
            "{session:?}"
        );
        assert_eq!(queue_order(&state), vec![1, 3, 4, 5], "{session:?}");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn clear_completed_removes_every_terminal_outcome_except_failed() {
    let outcomes = [
        ItemOutcome::Analyzed,
        ItemOutcome::Converted(CompletionEvidence::RecoveredAtStartup),
        ItemOutcome::Remuxed(CompletionEvidence::RecoveredAtStartup),
        ItemOutcome::NotWorthwhile {
            assessment: crate::SourceAssessment::Matched,
            attempts: Vec::new(),
        },
        ItemOutcome::Stopped,
        ItemOutcome::Skipped {
            reason: SkipReason::AlreadyAv1Matroska,
        },
        ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
    ];
    let mut state = AppState::default();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let id = u64::try_from(index).expect("small index") + 1;
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
        state
            .durable
            .queue
            .get_mut(index)
            .expect("newly added queue item")
            .state = QueueItemState::Finished(outcome);
    }
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(applied.durable.len(), 1);
    assert_eq!(
        applied.durable,
        vec![DurableDelta::QueueItemsRemoved {
            item_ids: (1..=6).map(QueueItemId).collect()
        }]
    );
    assert_eq!(queue_order(&state), vec![7]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn retry_requeues_a_finished_item_to_the_end_in_any_session_state() {
    for session in [
        SessionState::Idle,
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let applied = apply_ok(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: None,
            }),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted, "{session:?}");
        assert_eq!(
            applied.durable,
            vec![DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            }],
            "{session:?}"
        );
        assert_queue_shape(&state, &[2, 3, 4, 5, 1]);
        let retried = state.durable.queue.last().expect("requeued item");
        assert_eq!(retried.state, QueueItemState::Queued, "{session:?}");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn patched_retry_resolves_every_field_and_requeues_in_one_transition() {
    for (operation, expected_intent) in [
        (Operation::Convert, AnalysisIntent::Refresh),
        (Operation::Analyze, AnalysisIntent::Refresh),
    ] {
        let mut state = admin_fixture(claimed_state(), SessionState::Idle);
        let applied = apply_ok(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit {
                    operation: Some(operation),
                    intent: Some(expected_intent),
                    output_target: Some(OutputTarget::Suffix {
                        suffix: "_recovered".to_owned(),
                    }),
                    overwrite: Some(OverwriteDecision::Allow),
                }),
            }),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted);
        assert_eq!(
            applied.durable,
            vec![DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                operation,
                intent: expected_intent,
                output_target: OutputTarget::Suffix {
                    suffix: "_recovered".to_owned()
                },
                overwrite: OverwriteDecision::Allow,
            }]
        );
        let retried = state.durable.queue.last().expect("retried item");
        assert_eq!(retried.id, QueueItemId(1));
        assert_eq!(retried.operation, operation);
        assert_eq!(retried.intent, expected_intent);
        assert_eq!(retried.state, QueueItemState::Queued);
    }
}

#[test]
fn patched_retry_is_idle_only_even_for_an_identity_patch() {
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let before = state.durable.clone();
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit::default()),
            }),
        );

        assert_eq!(state.durable, before);
    }

    let mut idle = admin_fixture(claimed_state(), SessionState::Idle);
    let identity = apply_ok(
        &mut idle,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: Some(QueueItemEdit::default()),
        }),
    );
    assert_eq!(identity.reply, SuccessReply::Accepted);
    assert_eq!(identity.durable.len(), 1);
    assert_queue_shape(&idle, &[2, 3, 4, 5, 1]);
}

#[test]
fn retry_is_refused_for_missing_active_or_pending_items() {
    let active_states = [
        QueueItemState::Reserved {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
        claimed_state(),
        QueueItemState::Running {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
    ];
    for active in active_states {
        let mut state = admin_fixture(active.clone(), SessionState::Running);
        // Item 3 is active, item 4 is queued, item 9 does not exist.
        for target in [QueueItemId(3), QueueItemId(4), QueueItemId(9)] {
            let _applied = apply_rejected(
                &mut state,
                Command::Queue(QueueCommand::Retry {
                    item_id: target,
                    patch: None,
                }),
            );
        }
        assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    }
}

#[test]
fn retry_flows_through_the_next_reservation_and_replays() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    for input in ["first.mkv", "second.mkv"] {
        let added = apply_and_journal(&mut state, &mut bytes, &mut sequence, add_command(input));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let started = start_session(&mut state);
    assert_eq!(started.reply, SuccessReply::Accepted);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: None,
            import_paths: Vec::new(),
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let failed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    // Retry sends the failure behind the remaining pending item.
    let retried = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: None,
        }),
    );
    assert_eq!(retried.reply, SuccessReply::Accepted);
    assert_queue_shape(&state, &[2, 1]);
    // The next reservation claims item 2 — the retried item waits its turn —
    // and the old run's lineage still records the failure.
    let next = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let SuccessReply::Reserved(Some(job)) = next.reply else {
        panic!("expected a reservation for item 2");
    };
    assert_eq!(job.item_id, QueueItemId(2));
    assert!(
        state
            .durable
            .conversion_runs
            .get(&RunId(2))
            .is_some_and(|run| run.outcome.is_some())
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn edit_resolves_partial_patches_against_the_current_tuple() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    assert_eq!(added.reply, added_without_skips(1));
    let applied = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::Edit {
            item_id: QueueItemId(1),
            patch: QueueItemEdit {
                operation: Some(Operation::Analyze),
                overwrite: Some(OverwriteDecision::Deny),
                ..QueueItemEdit::default()
            },
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    // The journaled delta carries the resolved tuple: patched fields plus the
    // item's unchanged intent and output target.
    assert_eq!(
        applied.durable,
        vec![DurableDelta::QueueEdited {
            item_id: QueueItemId(1),
            operation: Operation::Analyze,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::Deny,
        }]
    );
    let edited_item = state.durable.queue.first().expect("edited queue item");
    assert_eq!(edited_item.operation, Operation::Analyze);
    assert_eq!(edited_item.overwrite, OverwriteDecision::Deny);
    // Patches that change nothing are accepted no-ops with no durable record.
    for patch in [
        QueueItemEdit::default(),
        QueueItemEdit {
            operation: Some(Operation::Analyze),
            ..QueueItemEdit::default()
        },
    ] {
        let noop = apply_and_journal(
            &mut state,
            &mut bytes,
            &mut sequence,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(1),
                patch,
            }),
        );
        assert_eq!(noop.reply, SuccessReply::Accepted);
        assert!(noop.durable.is_empty());
    }
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
fn edit_is_idle_only_and_targets_queued_items() {
    // Session gate: a non-idle session refuses edits even of queued items —
    // the running session's rules are frozen.
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(4),
                patch: QueueItemEdit {
                    operation: Some(Operation::Analyze),
                    ..QueueItemEdit::default()
                },
            }),
        );
    }
    // Item gate while idle: finished, crash-recovered active, and missing
    // items all refuse.
    let mut state = admin_fixture(claimed_state(), SessionState::Idle);
    for target in [QueueItemId(1), QueueItemId(3), QueueItemId(9)] {
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: target,
                patch: QueueItemEdit {
                    operation: Some(Operation::Analyze),
                    ..QueueItemEdit::default()
                },
            }),
        );
    }
    assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn queue_targets_are_validated_before_add_edit_and_patched_retry() {
    let invalid_targets = [
        OutputTarget::Suffix {
            suffix: "../escape".to_owned(),
        },
        OutputTarget::Suffix {
            suffix: "trailing. ".to_owned(),
        },
        OutputTarget::SeparateFolder {
            directory: PathBuf::from("   "),
            source_root: None,
        },
    ];

    for target in &invalid_targets {
        let mut request = add_request("video.mkv");
        request.output_target = target.clone();
        let mut state = AppState::default();
        let _added = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::AddMany {
                requests: vec![request],
            }),
        );

        assert!(state.durable.queue.is_empty());

        let accepted = apply_ok(&mut state, add_command("video.mkv"));
        assert_eq!(accepted.reply, added_without_skips(1));
        let _edited = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(1),
                patch: QueueItemEdit {
                    output_target: Some(target.clone()),
                    ..QueueItemEdit::default()
                },
            }),
        );

        assert_eq!(
            state
                .durable
                .queue
                .first()
                .expect("retained queue item")
                .output_target,
            OutputTarget::Replace
        );

        let mut retry_state = admin_fixture(claimed_state(), SessionState::Idle);
        let _retried = apply_rejected(
            &mut retry_state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit {
                    output_target: Some(target.clone()),
                    ..QueueItemEdit::default()
                }),
            }),
        );

        assert!(matches!(
            retry_state
                .durable
                .queue
                .first()
                .expect("retry fixture item")
                .state,
            QueueItemState::Finished(_)
        ));
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn retry_and_remove_many_survive_compacted_snapshot() {
    let mut state = AppState::default();
    for id in 1..=3 {
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    state.durable.queue.first_mut().expect("queued item").state =
        QueueItemState::Finished(ItemOutcome::Stopped);
    let retried = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: Some(QueueItemEdit {
                operation: Some(Operation::Analyze),
                intent: Some(AnalysisIntent::Refresh),
                ..QueueItemEdit::default()
            }),
        }),
    );
    assert_eq!(retried.reply, SuccessReply::Accepted);
    let removed = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![QueueItemId(2)],
        }),
    );
    assert_eq!(removed.reply, SuccessReply::Accepted);

    let compacted = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        JournalSequence(9),
        &state.durable,
    )
    .expect("compacted snapshot");
    let replayed = replay(&compacted);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.next_sequence, JournalSequence(9));
    assert_eq!(replayed.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_invalid_atomic_removal_sets() {
    for (item_ids, expected) in [
        (Vec::new(), "empty"),
        (vec![QueueItemId(1), QueueItemId(1)], "duplicate"),
        (vec![QueueItemId(9)], "does not exist"),
    ] {
        let mut bytes = encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            deltas: vec![queue_added_delta(1, "one.mkv")],
        })
        .expect("head record");
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(1),
                deltas: vec![DurableDelta::QueueItemsRemoved { item_ids }],
            })
            .expect("removal record"),
        );
        let replayed = replay(&bytes);
        let corruption = replayed.corruption.expect("invalid removal set");
        assert!(corruption.reason.contains(expected), "{corruption:?}");
        assert_eq!(replayed.state.queue.len(), 1);
    }

    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            queue_added_delta(1, "one.mkv"),
            DurableDelta::ItemReserved {
                job: Box::new(crate::ReservedJob {
                    item_id: QueueItemId(1),
                    claim_id: ClaimId(1),
                    run_id: RunId(2),
                    input: PathBuf::from("one.mkv"),
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                }),
            },
        ],
    })
    .expect("active head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            deltas: vec![DurableDelta::QueueItemsRemoved {
                item_ids: vec![QueueItemId(1)],
            }],
        })
        .expect("active removal record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("active removal");
    assert!(corruption.reason.contains("active"));
    assert_eq!(replayed.state.queue.len(), 1);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_retries_of_pending_and_edits_of_finished_items() {
    // A queued item cannot be requeued.
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![queue_added_delta(1, "one.mkv")],
    })
    .expect("head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            deltas: vec![DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            }],
        })
        .expect("requeue record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("requeue of a queued item");
    assert!(corruption.reason.contains("retried item"));

    // A finished item cannot be edited.
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![
            queue_added_delta(1, "one.mkv"),
            DurableDelta::ItemReserved {
                job: Box::new(crate::ReservedJob {
                    item_id: QueueItemId(1),
                    claim_id: ClaimId(1),
                    run_id: RunId(2),
                    input: PathBuf::from("one.mkv"),
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                }),
            },
            DurableDelta::ItemFinished {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Stopped,
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
            },
        ],
    })
    .expect("head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            deltas: vec![DurableDelta::QueueEdited {
                item_id: QueueItemId(1),
                operation: Operation::Analyze,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            }],
        })
        .expect("edit record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("edit of a finished item");
    assert!(corruption.reason.contains("edited item"));
}

#[test]
fn refresh_intent_forces_a_new_search_over_a_qualifying_cached_analysis() {
    let mut record = FileRecord::new(media_observation("refresh-content").metadata);
    record.record_analysis(analysis());
    assert!(matches!(
        select_job_action(
            None,
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution()
        ),
        JobAction::Encode {
            selected_analysis: Some(_)
        }
    ));
    assert_eq!(
        select_job_action(
            None,
            Some(&record),
            Operation::Convert,
            AnalysisIntent::Refresh,
            &execution()
        ),
        JobAction::Encode {
            selected_analysis: None
        }
    );

    // End to end: a Refresh item prepared against cached content journals a
    // spec without reuse, and replay recomputes the same intent-aware action.
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session(&mut state);
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let _prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("refresh-content"))),
            import_paths: Vec::new(),
        }),
    );
    let _recorded = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    );
    let _finished = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    let _refresh_added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![QueueAddRequest {
                intent: AnalysisIntent::Refresh,
                ..add_request("video.mkv")
            }],
        }),
    );
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(2),
            claim_id: ClaimId(3),
            run_id: RunId(4),
            observation: Some(Box::new(media_observation("refresh-content"))),
            import_paths: Vec::new(),
        }),
    );
    let SuccessReply::Claimed(Some(job)) = prepared.reply else {
        panic!("expected refreshed claim");
    };
    assert_eq!(job.spec.intent, AnalysisIntent::Refresh);
    assert_eq!(
        job.spec.action,
        JobAction::Encode {
            selected_analysis: None
        }
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
fn software_fallback_analysis_is_permitted_under_a_hardware_spec() {
    // The pure gate: a software-prepared run has no wider ladder; a
    // hardware-prepared run also accepts its software-decode variant.
    let software = execution();
    assert_eq!(
        permitted_profiles(&software),
        vec![software.profile.clone()]
    );
    let mut hardware = execution();
    hardware.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let mut fallback_profile = hardware.profile.clone();
    fallback_profile.decode_mode = DecodeMode::Software;
    assert_eq!(
        permitted_profiles(&hardware),
        vec![hardware.profile.clone(), fallback_profile.clone()]
    );

    // Reducer + replay: the software-fallback result is recorded under the
    // hardware spec; the journal replays it through the same widened gate.
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session_with_tools(
        &mut state,
        located_with_decoders(&[crate::HardwareDecoder::H264Cuvid]),
    );
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("ladder-content"))),
            import_paths: Vec::new(),
        }),
    );
    let SuccessReply::Claimed(Some(job)) = prepared.reply else {
        panic!("expected hardware-prepared claim");
    };
    assert_eq!(
        job.spec.execution.profile.decode_mode,
        DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid)
    );
    // An unrelated profile is still rejected.
    let mut wrong = analysis();
    wrong.profile = hardware.profile.clone();
    wrong.profile.preset = wrong.profile.preset.saturating_add(1);
    let _rejected = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(wrong),
        }),
    );

    let mut fallback = analysis();
    fallback.profile = fallback_profile;
    let recorded = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(fallback),
        }),
    );
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);

    // The ladder is one-directional: a software-prepared run never records a
    // hardware result.
    let _finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    let _added = apply_ok(&mut state, add_command("again.mkv"));
    let _claimed = reserve_and_prepare(&mut state);
    let mut hardware_result = analysis();
    hardware_result.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let _rejected = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(4),
            claim_id: ClaimId(4),
            run_id: RunId(5),
            result: Box::new(hardware_result),
        }),
    );
}

#[test]
fn worker_rejections_preserve_the_reason() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let record = |run_id| {
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id,
            result: Box::new(analysis()),
        })
    };
    let recorded = apply_ok(&mut state, record(RunId(2)));
    assert_eq!(recorded.reply, SuccessReply::Accepted);

    let duplicate = apply_rejected(&mut state, record(RunId(2)));
    let reason = "analysis is already recorded".to_owned();
    assert_eq!(duplicate.reason, reason.clone());

    let terminal = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Analyzed,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    let reason = "analyzed outcome is incompatible with the run state".to_owned();
    assert_eq!(terminal.reason, reason.clone());
}

#[test]
fn analyses_recorded_under_hardware_decode_are_not_reused_elsewhere() {
    // The decode mode is part of the analysis identity (ADR-007): hardware
    // and software measurements are not interchangeable, and the pin is
    // decoder-granular — a Cuvid analysis re-searches under Qsv.
    let mut hardware = execution();
    hardware.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let mut result = analysis();
    result.profile = hardware.profile.clone();
    let mut record = FileRecord::new(media_observation("pin-content").metadata);
    record.record_analysis(result.clone());
    assert_eq!(crate::policy::select_analysis(&record, &execution()), None);
    let mut qsv = hardware.clone();
    qsv.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Qsv);
    assert_eq!(crate::policy::select_analysis(&record, &qsv), None);
    assert_eq!(
        crate::policy::select_analysis(&record, &hardware),
        Some(result)
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn restage_moves_the_staging_pin_and_is_refused_after_abandonment() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session(&mut state);
    for command in [
        Command::Worker(WorkerCommand::ReserveNext),
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(prepared_video())),
            import_paths: Vec::new(),
        }),
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
        Command::Worker(WorkerCommand::RecordAnalysis {
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(analysis()),
        }),
    ] {
        let _applied = apply_and_journal(&mut state, &mut bytes, &mut sequence, command);
    }
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let _output = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    let _created = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("empty", 0),
        })),
    );
    // The ready pin holds: an artifact on a different file id is rejected.
    let _stale = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(2),
            staging_identity: identity("wrong", 5),
        })),
    );

    for delta in [
        OutputDelta::RetryStaging {
            run_id: RunId(2),
            staging_identity: Some(destructive("empty", 0)),
            next_path: PathBuf::from(".fresh.mkv"),
        },
        OutputDelta::StagingDiscarded { run_id: RunId(2) },
    ] {
        let _committed = apply_and_journal(
            &mut state,
            &mut bytes,
            &mut sequence,
            Command::Worker(WorkerCommand::Output(delta)),
        );
    }
    let restaged = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("fresh", 0),
        })),
    );
    assert_eq!(restaged.reply, SuccessReply::Accepted);
    assert_eq!(
        state
            .durable
            .outputs
            .get(&RunId(2))
            .expect("restaged transaction")
            .state,
        OutputState::StagingCreated {
            initial: destructive("fresh", 0),
        }
    );
    // The ready pin follows the recreated staging file.
    let ready = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(2),
            staging_identity: ArtifactIdentity {
                content_key: ContentKey("ck-retry".to_owned()),
                destructive: destructive("fresh", 9),
            },
        })),
    );
    assert_eq!(ready.reply, SuccessReply::Accepted);
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);

    // Retry-after-abandonment is unrepresentable: a settled transaction
    // refuses to restage.
    let mut abandoned_state = active_state();
    let mut abandoned = transaction(OutputState::Started, Replacement::KeepOriginal);
    abandoned.run_id = RunId(2);
    for delta in [
        OutputDelta::OutputStarted {
            transaction: Box::new(abandoned),
        },
        OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("empty", 0),
        },
        OutputDelta::AbandonStagingIntent {
            run_id: RunId(2),
            staging_identity: destructive("empty", 0),
        },
        OutputDelta::Abandoned { run_id: RunId(2) },
    ] {
        let applied = apply_ok(
            &mut abandoned_state,
            Command::Worker(WorkerCommand::Output(delta)),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted);
    }
    let _refused = apply_rejected(
        &mut abandoned_state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive("fresh", 0),
        })),
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn file_record_round_trips_through_json() {
    let mut record = FileRecord::new(VideoMeta {
        codec: VideoCodec::H264,
        container: MediaContainer::Matroska,
        width: 1_280,
        height: 720,
        rotation_degrees: 0,
        duration_ms: 60_000,
        size_bytes: 10_000,
        audio: vec![crate::AudioStreamMeta {
            codec: crate::AudioCodec::Eac3,
            channels: 6,
        }],
        subtitle_count: 2,
    });
    record.record_analysis(analysis());
    record.verdict = Some(crate::Verdict {
        kind: crate::VerdictKind::Remuxed {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: Some(10_000),
            output_size: Some(9_500),
        },
        source_run: Some(RunId(11)),
        decided_at: UnixMillis(4_000),
    });
    // serde_json rejects non-string map keys, so the profile-keyed index must
    // serialize as an entry list; this fails if that representation regresses.
    let encoded = serde_json::to_string(&record).expect("serialize file record");
    let decoded: FileRecord = serde_json::from_str(&encoded).expect("deserialize file record");
    assert_eq!(decoded, record);
}

#[test]
fn statistics_request_replies_without_publishing_or_touching_state() {
    let mut state = AppState::default();
    let applied = apply_ok(
        &mut state,
        Command::Projection(ProjectionCommand::RequestStatistics {
            utc_offset_minutes: 60,
        }),
    );
    assert!(applied.durable.is_empty());
    assert!(applied.config.is_empty());
    assert!(applied.effects.is_empty());
    assert!(applied.ephemeral.is_empty());
    let SuccessReply::Statistics(payload) = applied.reply else {
        panic!("expected a statistics reply");
    };
    assert_eq!(payload.utc_offset_minutes, 60);
    assert_eq!(payload.converted_files, 0);
    assert_eq!(state, AppState::default());
}

#[test]
fn statistics_request_rejects_an_implausible_offset() {
    let mut state = AppState::default();
    for offset in [i32::MIN, -1_441, 1_441, i32::MAX] {
        let _applied = apply_rejected(
            &mut state,
            Command::Projection(ProjectionCommand::RequestStatistics {
                utc_offset_minutes: offset,
            }),
        );

        assert_eq!(state, AppState::default());
    }
}

#[test]
fn statistics_request_accepts_offsets_at_the_validation_boundaries() {
    let mut state = AppState::default();
    for offset in [-1_440, 0, 1_440] {
        let applied = apply_ok(
            &mut state,
            Command::Projection(ProjectionCommand::RequestStatistics {
                utc_offset_minutes: offset,
            }),
        );
        let SuccessReply::Statistics(payload) = applied.reply else {
            panic!("expected a statistics reply");
        };
        assert_eq!(payload.utc_offset_minutes, offset);
        assert_eq!(state, AppState::default());
    }
}
/// A parked record whose stamp matches `media_observation` (size 10_000,
/// mtime 1 ns) with a full summary.
fn parked_record(status: ParkedStatus) -> ImportedHistoryRecord {
    ImportedHistoryRecord {
        status,
        size: Some(10_000),
        modified_ns: Some(FileTimeNs(1)),
        video_codec: Some(VideoCodec::H264),
        width: Some(1_280),
        height: Some(720),
        duration_ms: Some(60_000),
        output_size: Some(4_000),
        encoding_time: Some(DurationMs(120_000)),
        crf: Some(Crf(30_000)),
        vmaf: Some(QualityScore(9_512)),
        target: Some(QualityTarget(95)),
        requested_target: Some(QualityTarget(94)),
        floor_target: Some(QualityTarget(91)),
        decided_at: UnixMillis(1_000),
    }
}

#[test]
fn resolve_parked_adopts_on_stamp_match_by_status() {
    let observation = media_observation("adopt-content");

    // Decisive statuses adopt their verdict with an import-shaped summary.
    let converted = resolve_parked(&parked_record(ParkedStatus::Converted), &observation);
    let ParkedResolution::Adopt {
        verdict: Some(verdict),
    } = converted
    else {
        panic!("converted stamp match must adopt a verdict");
    };
    assert_eq!(verdict.source_run, None);
    assert_eq!(verdict.decided_at, UnixMillis(1_000));
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::Converted {
            output_content_key: None,
            input_size: Some(10_000),
            output_size: Some(4_000),
            encoding_time: Some(DurationMs(120_000)),
            crf: Some(Crf(30_000)),
            metric: QualityMetric::Vmaf,
            score: Some(QualityScore(9_512)),
            target: Some(QualityTarget(95)),
        }
    );

    let not_worthwhile = resolve_parked(&parked_record(ParkedStatus::NotWorthwhile), &observation);
    let ParkedResolution::Adopt {
        verdict: Some(verdict),
    } = not_worthwhile
    else {
        panic!("not-worthwhile stamp match must adopt a verdict");
    };
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(94),
            floor: QualityTarget(91),
        }
    );

    // Indecisive statuses adopt provenance only.
    for status in [ParkedStatus::Scanned, ParkedStatus::Analyzed] {
        assert_eq!(
            resolve_parked(&parked_record(status), &observation),
            ParkedResolution::Adopt { verdict: None }
        );
    }

    // A missing end takes its default, clamped against the end present.
    let mut requested_only = parked_record(ParkedStatus::NotWorthwhile);
    requested_only.requested_target = Some(QualityTarget(85));
    requested_only.floor_target = None;
    let ParkedResolution::Adopt {
        verdict: Some(verdict),
    } = resolve_parked(&requested_only, &observation)
    else {
        panic!("a requested-only record adopts");
    };
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(85),
            floor: QualityTarget(85),
        }
    );

    // Missing targets fall back to the default target constants.
    let mut bare = parked_record(ParkedStatus::NotWorthwhile);
    bare.requested_target = None;
    bare.floor_target = None;
    let ParkedResolution::Adopt {
        verdict: Some(verdict),
    } = resolve_parked(&bare, &observation)
    else {
        panic!("missing targets still adopt");
    };
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: crate::DEFAULT_VMAF_TARGET,
            floor: crate::MIN_VMAF_FALLBACK_TARGET,
        }
    );
}

#[test]
fn parked_not_worthwhile_range_stays_ordered() {
    let mut record = parked_record(ParkedStatus::NotWorthwhile);
    for (requested, floor, expected) in [
        (Some(94), Some(91), (94, 91)),
        (Some(85), None, (85, 85)),
        (Some(97), None, (97, 90)),
        (None, Some(97), (97, 97)),
        (None, Some(80), (95, 80)),
        (None, None, (95, 90)),
    ] {
        record.requested_target = requested.map(QualityTarget);
        record.floor_target = floor.map(QualityTarget);
        assert!(record.validate().is_ok());
        assert_eq!(
            record.not_worthwhile_range(),
            (QualityTarget(expected.0), QualityTarget(expected.1))
        );
    }
}

#[test]
fn parked_record_validation_rejects_out_of_range_quality() {
    let valid = parked_record(ParkedStatus::Converted);
    assert!(valid.validate().is_ok());
    let mut inverted = valid.clone();
    inverted.requested_target = Some(QualityTarget(90));
    inverted.floor_target = Some(QualityTarget(95));
    let mut score = valid.clone();
    score.vmaf = Some(QualityScore(10_001));
    let mut target = valid;
    target.target = Some(QualityTarget(101));
    for record in [inverted, score, target] {
        assert!(record.validate().is_err());
    }
}

#[test]
fn resolve_parked_stamp_tolerance_and_retirement() {
    let observation = media_observation("adopt-content");

    // Modification time within one second still matches.
    let mut drifted = parked_record(ParkedStatus::Scanned);
    drifted.modified_ns = Some(FileTimeNs(1 + crate::IMPORT_MTIME_TOLERANCE_NS));
    assert_eq!(
        resolve_parked(&drifted, &observation),
        ParkedResolution::Adopt { verdict: None }
    );
    let mut beyond = parked_record(ParkedStatus::Scanned);
    beyond.modified_ns = Some(FileTimeNs(2 + crate::IMPORT_MTIME_TOLERANCE_NS));
    assert_eq!(
        resolve_parked(&beyond, &observation),
        ParkedResolution::Retire
    );

    // A record missing either stamp half never matches.
    let mut sizeless = parked_record(ParkedStatus::Scanned);
    sizeless.size = None;
    assert_eq!(
        resolve_parked(&sizeless, &observation),
        ParkedResolution::Retire
    );
    let mut timeless = parked_record(ParkedStatus::Scanned);
    timeless.modified_ns = None;
    assert_eq!(
        resolve_parked(&timeless, &observation),
        ParkedResolution::Retire
    );

    // Replace-mode: a converted record whose stamp mismatches still adopts
    // when the file now at the path is AV1 — it IS the conversion's output.
    let mut replaced = parked_record(ParkedStatus::Converted);
    replaced.size = Some(99_999);
    let mut av1_observation = media_observation("adopt-content");
    av1_observation.metadata.codec = VideoCodec::Av1;
    let ParkedResolution::Adopt {
        verdict: Some(verdict),
    } = resolve_parked(&replaced, &av1_observation)
    else {
        panic!("replace-mode output must adopt the converted verdict");
    };
    assert!(matches!(verdict.kind, crate::VerdictKind::Converted { .. }));
    // The same mismatch against a non-AV1 file retires the claim.
    assert_eq!(
        resolve_parked(&replaced, &observation),
        ParkedResolution::Retire
    );
}

#[test]
fn imported_provenance_priority_is_total_and_deterministic() {
    let current = ImportedProvenance {
        import_path: ImportPath("c:/videos/z.mkv".to_owned()),
        record: parked_record(ParkedStatus::Analyzed),
    };
    let stronger = ImportedProvenance {
        import_path: ImportPath("c:/videos/y.mkv".to_owned()),
        record: parked_record(ParkedStatus::Converted),
    };
    assert!(stronger.outranks(&current));

    let smaller_path = ImportedProvenance {
        import_path: ImportPath("c:/videos/a.mkv".to_owned()),
        record: parked_record(ParkedStatus::Converted),
    };
    assert!(smaller_path.outranks(&stronger));

    let mut newest = parked_record(ParkedStatus::Scanned);
    newest.decided_at = UnixMillis(1_001);
    let newer = ImportedProvenance {
        import_path: ImportPath("c:/videos/zz.mkv".to_owned()),
        record: newest,
    };
    assert!(newer.outranks(&smaller_path));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn history_deltas_fold_park_adopt_and_retire() {
    let mut state = crate::DurableState::default();
    let key_a = ImportPath("c:/videos/a.mkv".to_owned());
    let key_b = ImportPath("c:/videos/b.mkv".to_owned());
    crate::fold(
        &mut state,
        &DurableDelta::HistoryImported {
            records: vec![
                (key_a.clone(), parked_record(ParkedStatus::Converted)),
                (key_b.clone(), parked_record(ParkedStatus::Scanned)),
            ],
        },
    );
    assert_eq!(state.parked.len(), 2);

    let observation = media_observation("adopt-content");
    crate::fold(
        &mut state,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        },
    );
    let adopted_verdict = crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(95),
            floor: QualityTarget(90),
        },
        source_run: None,
        decided_at: UnixMillis(1_000),
    };
    crate::fold(
        &mut state,
        &DurableDelta::ParkedAdopted {
            import_path: key_a.clone(),
            content_key: observation.binding.content_key.clone(),
            imported: parked_record(ParkedStatus::Converted),
            verdict: Some(adopted_verdict.clone()),
        },
    );
    let record = state
        .records
        .get(&observation.binding.content_key)
        .expect("content record");
    assert_eq!(
        record
            .imported
            .as_ref()
            .map(|imported| &imported.import_path),
        Some(&key_a)
    );
    assert_eq!(record.verdict, Some(adopted_verdict.clone()));
    assert!(!state.parked.contains_key(&key_a));

    // Adoption without a verdict keeps the standing one.
    crate::fold(
        &mut state,
        &DurableDelta::ParkedAdopted {
            import_path: key_b.clone(),
            content_key: observation.binding.content_key.clone(),
            imported: parked_record(ParkedStatus::Scanned),
            verdict: None,
        },
    );
    let record = state
        .records
        .get(&observation.binding.content_key)
        .expect("content record");
    assert_eq!(
        record
            .imported
            .as_ref()
            .map(|imported| &imported.import_path),
        Some(&key_a)
    );
    assert_eq!(record.verdict, Some(adopted_verdict));
    assert!(state.parked.is_empty());
    assert_eq!(state.adopted_imports.len(), 2);
    assert!(state.adopted_imports.contains(&key_a));
    assert!(state.adopted_imports.contains(&key_b));

    let encoded = serde_json::to_string(&state).expect("serialize adopted import guards");
    let restarted: crate::DurableState =
        serde_json::from_str(&encoded).expect("deserialize adopted import guards");
    assert_eq!(restarted.adopted_imports, state.adopted_imports);

    // Retirement just drops the parked entry.
    let key_c = ImportPath("c:/videos/c.mkv".to_owned());
    crate::fold(
        &mut state,
        &DurableDelta::HistoryImported {
            records: vec![(key_c.clone(), parked_record(ParkedStatus::Scanned))],
        },
    );
    crate::fold(
        &mut state,
        &DurableDelta::ParkedRetired { import_path: key_c },
    );
    assert!(state.parked.is_empty());
}

fn imports_with_invalid_quality() -> [ImportedHistoryRecord; 2] {
    [
        ImportedHistoryRecord {
            vmaf: Some(QualityScore(10_001)),
            ..parked_record(ParkedStatus::Converted)
        },
        ImportedHistoryRecord {
            requested_target: Some(QualityTarget(90)),
            floor_target: Some(QualityTarget(95)),
            ..parked_record(ParkedStatus::NotWorthwhile)
        },
    ]
}

#[test]
fn import_quality_agrees_at_live_batch_and_replay_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    for (record, accepted) in imports_with_invalid_quality()
        .into_iter()
        .map(|record| (record, false))
        .chain(std::iter::once((
            parked_record(ParkedStatus::Converted),
            true,
        )))
    {
        let records = vec![(ImportPath("/fixtures/import.mkv".to_owned()), record)];
        let mut state = AppState::default();
        let before = state.clone();
        let live = crate::apply(
            &mut state,
            Command::History(HistoryCommand::Import {
                records: records.clone(),
            }),
        );
        let delta = DurableDelta::HistoryImported { records };
        let batch = crate::apply_durable_batch(&before.durable, std::slice::from_ref(&delta));
        let bytes = encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            deltas: vec![delta.clone()],
        })?;
        let restored = replay(&bytes);
        assert_eq!(live.is_ok(), accepted);
        assert_eq!(batch.is_ok(), accepted);
        assert_eq!(restored.corruption.is_none(), accepted);
        if accepted {
            let applied = live.map_err(|rejection| rejection.reason)?;
            assert_eq!(
                applied.reply,
                SuccessReply::Imported {
                    parked: 1,
                    skipped: 0,
                }
            );
            assert_eq!(applied.durable, vec![delta]);
            let batch = batch?;
            assert_eq!(batch.state, state.durable);
            assert!(batch.recordings.is_empty());
            assert_eq!(restored.state, state.durable);
            assert_eq!(restored.next_sequence, JournalSequence(1));
        } else {
            assert_eq!(state, before);
            assert_eq!(restored.state, before.durable);
            assert_eq!(restored.next_sequence, JournalSequence(0));
            assert_eq!(restored.valid_prefix_len, 0);
        }
    }
    Ok(())
}

#[test]
fn import_quality_rejects_the_whole_batch_when_a_record_is_invalid()
-> Result<(), Box<dyn std::error::Error>> {
    for invalid in imports_with_invalid_quality() {
        let mut state = AppState::default();
        apply_ok(
            &mut state,
            Command::History(HistoryCommand::Import {
                records: vec![(
                    ImportPath("/fixtures/existing.mkv".to_owned()),
                    parked_record(ParkedStatus::Converted),
                )],
            }),
        );
        let before = state.clone();
        let records = vec![
            (
                ImportPath("/fixtures/valid.mkv".to_owned()),
                parked_record(ParkedStatus::Converted),
            ),
            (ImportPath("/fixtures/invalid.mkv".to_owned()), invalid),
        ];
        let rejected = apply_rejected(
            &mut state,
            Command::History(HistoryCommand::Import {
                records: records.clone(),
            }),
        );
        assert!(rejected.reason.starts_with("invalid imported history:"));
        assert_eq!(state, before);
        let delta = DurableDelta::HistoryImported { records };
        assert!(crate::apply_durable_batch(&before.durable, std::slice::from_ref(&delta)).is_err());
        let mut bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(7), &before.durable)?;
        let valid_prefix_len = bytes.len();
        bytes.extend(encode_record(&JournalEnvelope {
            sequence: JournalSequence(7),
            deltas: vec![delta],
        })?);
        let restored = replay(&bytes);
        assert!(restored.corruption.is_some());
        assert_eq!(restored.state, before.durable);
        assert_eq!(restored.next_sequence, JournalSequence(7));
        assert_eq!(restored.valid_prefix_len, valid_prefix_len);
    }
    Ok(())
}

#[test]
fn import_quality_is_validated_in_parked_and_adopted_snapshots() -> Result<(), serde_json::Error> {
    for (record, accepted) in imports_with_invalid_quality()
        .into_iter()
        .map(|record| (record, false))
        .chain(std::iter::once((
            parked_record(ParkedStatus::Converted),
            true,
        )))
    {
        for adopted in [false, true] {
            let mut state = crate::DurableState::default();
            let import_path = ImportPath("/fixtures/import.mkv".to_owned());
            if adopted {
                let observation = media_observation("snapshot-import");
                let mut content = FileRecord::new(observation.metadata);
                content.imported = Some(ImportedProvenance {
                    import_path: import_path.clone(),
                    record: record.clone(),
                });
                state
                    .records
                    .insert(observation.binding.content_key, content);
                state.adopted_imports.insert(import_path);
            } else {
                state.parked.insert(import_path, record.clone());
            }
            let bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(7), &state)?;
            let restored = replay(&bytes);
            assert_eq!(restored.corruption.is_none(), accepted);
            if accepted {
                assert_eq!(restored.state, state);
                assert_eq!(restored.next_sequence, JournalSequence(7));
            } else {
                assert_eq!(restored.state, crate::DurableState::default());
                assert_eq!(restored.next_sequence, JournalSequence(0));
                assert_eq!(restored.valid_prefix_len, 0);
            }
        }
    }
    Ok(())
}

#[test]
fn import_parks_fresh_records_and_skips_known_keys() {
    let mut state = AppState::default();
    let key_a = ImportPath("c:/videos/a.mkv".to_owned());
    let key_b = ImportPath("c:/videos/b.mkv".to_owned());
    let batch = vec![
        (key_a.clone(), parked_record(ParkedStatus::Converted)),
        (key_b.clone(), parked_record(ParkedStatus::Scanned)),
        // A duplicate inside one batch is skipped, not double-parked.
        (key_a.clone(), parked_record(ParkedStatus::Scanned)),
    ];
    let imported = apply_ok(
        &mut state,
        Command::History(HistoryCommand::Import {
            records: batch.clone(),
        }),
    );
    assert_eq!(
        imported.reply,
        SuccessReply::Imported {
            parked: 2,
            skipped: 1
        }
    );
    assert_eq!(imported.durable.len(), 1);
    assert_eq!(state.durable.parked.len(), 2);

    // A full re-import is a counted no-op with no durable write.
    let again = apply_ok(
        &mut state,
        Command::History(HistoryCommand::Import { records: batch }),
    );
    assert_eq!(
        again.reply,
        SuccessReply::Imported {
            parked: 0,
            skipped: 3
        }
    );
    assert!(again.durable.is_empty());

    // An adopted key stays skipped even after its parked entry is gone.
    let observation = media_observation("adopt-content");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        },
    );
    crate::fold(
        &mut state.durable,
        &DurableDelta::ParkedAdopted {
            import_path: key_a.clone(),
            content_key: observation.binding.content_key,
            imported: parked_record(ParkedStatus::Converted),
            verdict: None,
        },
    );
    let after_adoption = apply_ok(
        &mut state,
        Command::History(HistoryCommand::Import {
            records: vec![(key_a, parked_record(ParkedStatus::Converted))],
        }),
    );
    assert_eq!(
        after_adoption.reply,
        SuccessReply::Imported {
            parked: 0,
            skipped: 1
        }
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn prepare_resolves_parked_records_after_the_observation() {
    let mut state = AppState::default();
    let matching = ImportPath("c:/videos/match.mkv".to_owned());
    let weaker_match = ImportPath("c:/videos/also-match.mkv".to_owned());
    let stale = ImportPath("c:/videos/stale.mkv".to_owned());
    let mut stale_record = parked_record(ParkedStatus::Scanned);
    stale_record.size = Some(99_999);
    let imported = apply_ok(
        &mut state,
        Command::History(HistoryCommand::Import {
            records: vec![
                (matching.clone(), parked_record(ParkedStatus::Converted)),
                (weaker_match.clone(), parked_record(ParkedStatus::Analyzed)),
                (stale.clone(), stale_record),
            ],
        }),
    );
    assert!(matches!(
        imported.reply,
        SuccessReply::Imported { parked: 3, .. }
    ));

    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let observation = media_observation("adopt-content");
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation.clone())),
            import_paths: vec![weaker_match.clone(), stale.clone(), matching.clone()],
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    // The observation folds before any adoption delta.
    let observed_at = prepared
        .durable
        .iter()
        .position(|delta| matches!(delta, DurableDelta::MediaObserved { .. }))
        .expect("media observed");
    let adopted_at = prepared
        .durable
        .iter()
        .position(|delta| matches!(delta, DurableDelta::ParkedAdopted { .. }))
        .expect("parked adopted");
    assert!(observed_at < adopted_at);
    assert!(
        prepared
            .durable
            .iter()
            .any(|delta| matches!(delta, DurableDelta::ParkedRetired { .. }))
    );

    assert!(state.durable.parked.is_empty());
    assert!(state.durable.adopted_imports.contains(&matching));
    assert!(state.durable.adopted_imports.contains(&weaker_match));
    let record = state
        .durable
        .records
        .get(&observation.binding.content_key)
        .expect("content record");
    assert_eq!(
        record
            .imported
            .as_ref()
            .map(|imported| &imported.import_path),
        Some(&matching)
    );
    let verdict = record.verdict.clone().expect("adopted verdict");
    assert_eq!(verdict.source_run, None);
    assert!(matches!(
        verdict.kind,
        crate::VerdictKind::Converted {
            output_content_key: None,
            ..
        }
    ));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn adoption_never_overwrites_a_native_verdict() {
    let mut state = AppState::default();
    let key = ImportPath("c:/videos/native.mkv".to_owned());
    apply_ok(
        &mut state,
        Command::History(HistoryCommand::Import {
            records: vec![(key.clone(), parked_record(ParkedStatus::Converted))],
        }),
    );
    // The content is already natively decided.
    let observation = media_observation("adopt-content");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        },
    );
    let native = crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(95),
            floor: QualityTarget(90),
        },
        source_run: Some(RunId(6)),
        decided_at: UnixMillis(9_000),
    };
    state
        .durable
        .records
        .get_mut(&observation.binding.content_key)
        .expect("content record")
        .verdict = Some(native.clone());

    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let prepared = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::PrepareReserved {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation.clone())),
            import_paths: vec![key.clone()],
        }),
    );
    assert!(matches!(prepared.reply, SuccessReply::Claimed(Some(_))));
    let record = state
        .durable
        .records
        .get(&observation.binding.content_key)
        .expect("content record");
    // Provenance lands, the native verdict stands, the inbox empties.
    assert_eq!(
        record
            .imported
            .as_ref()
            .map(|imported| &imported.import_path),
        Some(&key)
    );
    assert_eq!(record.verdict, Some(native));
    assert!(state.durable.parked.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn finished_verdict_absorbs_the_measured_summary() {
    let key = "verdict-content";
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: identity("ck-out", 20),
        }),
    );
    crate::fold(
        &mut state,
        &DurableDelta::AnalysisRecorded {
            assessment: crate::SourceAssessment::Matched,
            run_id: RunId(3),
            result: Box::new(analysis()),
        },
    );
    crate::fold(
        &mut state,
        &DurableDelta::ItemFinished {
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            outcome: ItemOutcome::Converted(CompletionEvidence::LiveEncode {
                input_size: 10_000,
                output_size: 4_000,
                encode_decode: DecodeMode::Software,
            }),
            at: UnixMillis(5_000),
            phase_spans: vec![
                PhaseSpan {
                    phase: JobPhase::Analyzing,
                    duration: DurationMs(30_000),
                },
                PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(100_000),
                },
                PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(20_000),
                },
                PhaseSpan {
                    phase: JobPhase::Verifying,
                    duration: DurationMs(5_000),
                },
            ],
        },
    );
    let verdict = state
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::Converted {
            output_content_key: Some(ContentKey("ck-out".to_owned())),
            input_size: Some(10_000),
            output_size: Some(4_000),
            encoding_time: Some(DurationMs(120_000)),
            crf: Some(Crf(30_000)),
            metric: QualityMetric::Vmaf,
            score: Some(QualityScore(9_500)),
            target: Some(QualityTarget(95)),
        }
    );

    // A remux carries its sizes and nothing analysis-shaped.
    let mut remuxed = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: identity("ck-out", 20),
        }),
    );
    crate::fold(
        &mut remuxed,
        &DurableDelta::ItemFinished {
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            outcome: ItemOutcome::Remuxed(CompletionEvidence::LiveRemux {
                input_size: 10_000,
                output_size: 9_800,
            }),
            at: UnixMillis(5_000),
            phase_spans: Vec::new(),
        },
    );
    let verdict = remuxed
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::Remuxed {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: Some(10_000),
            output_size: Some(9_800),
        }
    );
}

#[test]
fn adopted_verdicts_apply_only_by_content_identity() {
    let adopted_converted = crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: None,
            input_size: Some(10_000),
            output_size: Some(4_000),
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: None,
        decided_at: UnixMillis(1_000),
    };
    // No transaction can ever be resolved for an adopted conversion, so it
    // never vouches for the file at a path.
    assert!(!crate::verdict_applies(
        &adopted_converted,
        None,
        Some(&destructive("adopted-output", 4_000)),
        crate::TimestampReliability::Reliable,
    ));
    let adopted_not_worthwhile = crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            metric: QualityMetric::Vmaf,
            requested: QualityTarget(95),
            floor: QualityTarget(90),
        },
        source_run: None,
        decided_at: UnixMillis(1_000),
    };
    assert!(crate::verdict_applies(
        &adopted_not_worthwhile,
        None,
        None,
        crate::TimestampReliability::Unknown,
    ));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn new_reservation_cannot_reuse_a_prepared_run_identity() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("first.mkv"));
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let _started = start_session(&mut state);
    // Prepare then finish the first item so RunId(2) keeps a conversion run
    // that outlives its reservation.
    let _prepared = reserve_and_prepare(&mut state);
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert!(state.durable.conversion_runs.contains_key(&RunId(2)));

    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected second reservation");
    };
    assert_eq!((job.claim_id, job.run_id), (ClaimId(3), RunId(4)));

    let _abandoned = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(2),
            claim_id: ClaimId(4),
            run_id: RunId(2),
            at: UnixMillis(2_000),
        }),
    );

    assert!(matches!(
        state
            .durable
            .queue
            .iter()
            .find(|item| item.id == QueueItemId(2))
            .expect("second item")
            .state,
        QueueItemState::Reserved { .. }
    ));
}

fn expect_conflict(action: OutputRecoveryAction, detail: &str) {
    let OutputRecoveryAction::Conflict(conflict) = action else {
        panic!("expected a recovery conflict, got {action:?}");
    };
    assert_eq!(conflict.detail, detail);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn not_worthwhile_terminal_validates_attempt_consistency() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _prepared = reserve_and_prepare(&mut state);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared encode run");
    // Not-worthwhile requires an encode run that never produced analysis or output.
    assert!(run.analysis.is_none());

    // Every attempt sits inside the requested/floor fallback window (90..=95)
    // with a valid measurement, so the verdict is coherent with the job.
    let coherent = ItemOutcome::NotWorthwhile {
        assessment: crate::SourceAssessment::Matched,
        attempts: vec![
            crate::AnalysisAttempt {
                target: QualityTarget(95),
                last_measurement: Some(analysis().measurement),
            },
            crate::AnalysisAttempt {
                target: QualityTarget(90),
                last_measurement: None,
            },
        ],
    };
    assert!(validate_terminal_evidence(run, None, &coherent).is_ok());

    // An attempt above the requested target cannot belong to this job.
    let above_requested = ItemOutcome::NotWorthwhile {
        assessment: crate::SourceAssessment::Matched,
        attempts: vec![crate::AnalysisAttempt {
            target: QualityTarget(96),
            last_measurement: None,
        }],
    };
    assert!(validate_terminal_evidence(run, None, &above_requested).is_err());

    // No attempts at all is likewise inconsistent with a not-worthwhile claim.
    let no_attempts = ItemOutcome::NotWorthwhile {
        assessment: crate::SourceAssessment::Matched,
        attempts: Vec::new(),
    };
    assert!(validate_terminal_evidence(run, None, &no_attempts).is_err());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn output_exists_skip_terminal_requires_producing_run_without_output() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _prepared = reserve_and_prepare(&mut state);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared encode run");
    assert!(run.spec.action.produces_output());

    let skip = ItemOutcome::Skipped {
        reason: SkipReason::OutputExists,
    };
    // An output-producing run that wrote nothing may skip because the target
    // already exists on disk.
    assert!(validate_terminal_evidence(run, None, &skip).is_ok());

    // A settled output transaction contradicts an output-exists skip.
    let committed = transaction(
        OutputState::Committed {
            final_identity: identity("encoded", 7),
        },
        Replacement::KeepOriginal,
    );
    assert!(validate_terminal_evidence(run, Some(&committed), &skip).is_err());
}

#[test]
fn recover_abandon_intent_deletes_staging_or_conflicts() {
    let staging_identity = destructive("encoded", 7);
    let abandon = transaction(
        OutputState::AbandonIntent {
            staging_identity: staging_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    let base = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: None,
    };

    // Staging already removed: the abandonment is complete.
    assert_eq!(
        recover_output(&abandon, &base),
        OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: abandon.run_id,
        })
    );

    // Staging still present and unchanged: delete the recorded staging file.
    let staging_present = FileSystemFacts {
        staging: DestructiveObservation::Present(staging_identity.clone()),
        ..base.clone()
    };
    assert!(matches!(
        recover_output(&abandon, &staging_present),
        OutputRecoveryAction::DeleteStaging { .. }
    ));

    // Staging path now holds a different file: refuse to delete it.
    let staging_changed = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive("stranger", 3)),
        ..base
    };
    expect_conflict(
        recover_output(&abandon, &staging_changed),
        "staging changed after discard intent",
    );
}

#[test]
fn recover_committed_branches_on_replacement_and_guards_identity() {
    let final_identity = identity("encoded", 7);
    let committed_facts = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            final_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: Some(final_identity.clone()),
    };

    // Keep-original conversions are done once the output is committed.
    let keep = transaction(
        OutputState::Committed {
            final_identity: final_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    assert_eq!(
        recover_output(&keep, &committed_facts),
        OutputRecoveryAction::None
    );

    // Retire-original conversions still owe the original's retirement.
    let retire = transaction(
        OutputState::Committed {
            final_identity: final_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert_eq!(
        recover_output(&retire, &committed_facts),
        OutputRecoveryAction::Append(OutputDelta::RetireOriginalIntent {
            run_id: retire.run_id,
        })
    );

    // The committed final file was replaced by something else after commit.
    let changed_final = FileSystemFacts {
        final_artifact: None,
        ..committed_facts
    };
    expect_conflict(
        recover_output(&keep, &changed_final),
        "committed output identity changed",
    );
}

#[test]
fn recover_ready_promotes_commits_or_conflicts_on_mismatch() {
    let ready_identity = identity("encoded", 7);
    let ready = transaction(
        OutputState::Ready {
            staging_identity: ready_identity.clone(),
        },
        Replacement::KeepOriginal,
    );

    // Crash before the rename: staging is the recorded artifact, promote it.
    let before_rename = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: Some(ready_identity.clone()),
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&ready, &before_rename),
        OutputRecoveryAction::Promote { .. }
    ));

    // Crash after the rename: the final file is the artifact, record commit.
    let after_rename = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            ready_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: Some(ready_identity.clone()),
    };
    assert!(matches!(
        recover_output(&ready, &after_rename),
        OutputRecoveryAction::Append(OutputDelta::OutputCommitted { .. })
    ));

    // Neither the staging artifact nor a committed final file is present:
    // the on-disk world does not match the recorded ready state.
    let neither = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: None,
    };
    expect_conflict(
        recover_output(&ready, &neither),
        "output files do not match the recorded ready state",
    );
}

#[test]
fn recover_retire_intent_deletes_original_or_conflicts() {
    let final_identity = identity("encoded", 7);
    let retire = transaction(
        OutputState::RetireIntent {
            final_identity: final_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    let with_final = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            final_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: Some(final_identity.clone()),
    };

    // Original still present and unchanged: it is safe to delete.
    assert!(matches!(
        recover_output(&retire, &with_final),
        OutputRecoveryAction::DeleteOriginal { .. }
    ));

    // Original already gone: record the retirement.
    let original_gone = FileSystemFacts {
        original: Some(DestructiveObservation::Absent),
        ..with_final.clone()
    };
    assert_eq!(
        recover_output(&retire, &original_gone),
        OutputRecoveryAction::Append(OutputDelta::OriginalRetired {
            run_id: retire.run_id,
        })
    );

    // The final output changed out from under the retirement intent.
    let final_changed = FileSystemFacts {
        final_artifact: None,
        ..with_final.clone()
    };
    expect_conflict(
        recover_output(&retire, &final_changed),
        "output changed before original retirement",
    );

    // A different file now occupies the original's path: do not delete it.
    let original_changed = FileSystemFacts {
        original: Some(DestructiveObservation::Present(destructive("replaced", 42))),
        ..with_final
    };
    assert!(matches!(
        recover_output(&retire, &original_changed),
        OutputRecoveryAction::Append(OutputDelta::Retained {
            artifact: crate::RetainedArtifact {
                assessment: crate::SourceAssessment::IdentityDiffers,
                location: crate::RetainedLocation::Destination,
                ..
            },
            ..
        })
    ));
}

#[test]
fn recover_settled_states_take_no_action() {
    let facts = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive("anything", 1)),
        final_path: Some(DestructiveObservation::Present(destructive("anything", 1))),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: Some(identity("anything", 1)),
        final_artifact: Some(identity("anything", 1)),
    };
    for state in [
        OutputState::Retired {
            final_identity: identity("encoded", 7),
        },
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::IdentityMismatch,
            detail: "already conflicted".to_owned(),
        },
    ] {
        let settled = transaction(state, Replacement::RetireOriginal);
        assert_eq!(
            recover_output(&settled, &facts),
            OutputRecoveryAction::None,
            "settled state must not schedule further recovery work"
        );
    }
}

#[test]
fn recover_started_refuses_to_delete_a_file_without_an_owner() {
    let started = transaction(OutputState::Started, Replacement::KeepOriginal);
    let base = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive("input", 10))),
        staging_artifact: None,
        final_artifact: None,
    };

    // Staging never appeared: nothing was written, so the run is abandoned.
    assert_eq!(
        recover_output(&started, &base),
        OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: started.run_id,
        })
    );

    for occupant in [
        DestructiveIdentity {
            size: 123,
            modified_ns: Some(FileTimeNs(456)),
            ..destructive("empty", 0)
        },
        destructive("hijack", 5),
    ] {
        let present = FileSystemFacts {
            staging: DestructiveObservation::Present(occupant),
            ..base.clone()
        };
        assert!(matches!(
            recover_output(&started, &present),
            OutputRecoveryAction::Conflict(_)
        ));
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn ready_abandonment_checks_identity_at_live_and_replay_boundaries() {
    let artifact = identity("ready", 20);
    let mut different_size = artifact.destructive.clone();
    different_size.size += 1;
    let mut different_time = artifact.destructive.clone();
    different_time.modified_ns = Some(FileTimeNs(42));
    for observed in [
        artifact.destructive.clone(),
        different_size,
        different_time,
        identity("other", 20).destructive,
    ] {
        let expected = observed == artifact.destructive;
        let mut state = active_state();
        let mut output = transaction(
            OutputState::Ready {
                staging_identity: artifact.clone(),
            },
            Replacement::KeepOriginal,
        );
        output.run_id = RunId(2);
        state.durable.outputs.insert(RunId(2), output);
        let mut bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &state.durable)
            .expect("snapshot");
        let delta = OutputDelta::AbandonStagingIntent {
            run_id: RunId(2),
            staging_identity: observed,
        };
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(0),
                deltas: vec![DurableDelta::Output(delta.clone())],
            })
            .expect("record"),
        );
        let applied = crate::apply(&mut state, Command::Worker(WorkerCommand::Output(delta)));
        assert_eq!(applied.is_ok(), expected);
        let recovered = replay(&bytes);
        assert_eq!(recovered.corruption.is_none(), expected);
        if expected {
            assert_eq!(recovered.state, state.durable);
        }
    }
}

#[test]
fn abandonment_authority_ends_at_promotion_and_partial_staging_keeps_its_owner() {
    let artifact = identity("staging", 20);
    let mut grown = artifact.destructive.clone();
    grown.size += 10;
    let partial = transaction(
        OutputState::StagingCreated {
            initial: artifact.destructive.clone(),
        },
        Replacement::KeepOriginal,
    );
    assert!(partial.can_abandon_staging(&grown));
    assert!(!partial.can_abandon_staging(&identity("replacement", 20).destructive));
    for state in [
        OutputState::Committed {
            final_identity: artifact.clone(),
        },
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        OutputState::Retired {
            final_identity: artifact.clone(),
        },
        OutputState::Abandoned,
    ] {
        assert!(
            !transaction(state, Replacement::KeepOriginal)
                .can_abandon_staging(&artifact.destructive)
        );
    }
}

#[test]
fn force_stop_without_a_reserved_run_still_cancels_session_work() {
    let mut state = AppState {
        session: SessionState::Running,
        ..AppState::default()
    };
    let stopped = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    assert_eq!(
        stopped.effects,
        vec![Effect::KillActiveRun { run_id: None }]
    );
    assert_eq!(state.session, SessionState::ForceStopping);
    let _restart = apply_rejected(&mut state, Command::Session(SessionCommand::Start));

    let finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Idle);
}

#[test]
fn graceful_stop_before_a_run_waits_for_worker_completion() {
    let mut state = AppState {
        session: SessionState::Running,
        ..AppState::default()
    };
    let stopped = apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    assert!(stopped.effects.is_empty());
    assert_eq!(state.session, SessionState::StopAfterCurrent);
    let _restart = apply_rejected(&mut state, Command::Session(SessionCommand::Start));

    let finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Idle);
}
#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn reservation_identity_survives_removal_restart_and_compaction() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("first.mkv"),
    );
    start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation");
    };
    assert_eq!((job.claim_id, job.run_id), (ClaimId(1), RunId(2)));
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(1),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    let removed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![job.item_id],
        }),
    );
    assert_eq!(removed.reply, SuccessReply::Accepted);
    assert!(state.durable.queue.is_empty());
    assert!(state.durable.conversion_runs.is_empty());
    let compacted = encode_snapshot(
        "test",
        UnixMillis(2),
        JournalSequence(sequence),
        &state.durable,
    )
    .expect("snapshot");
    for journal in [&bytes, &compacted] {
        let replayed = replay(journal);
        assert!(replayed.corruption.is_none());
        assert_eq!(replayed.state.runtime_id_high_water, 2);
        let mut restarted = AppState {
            durable: replayed.state,
            ..AppState::default()
        };
        apply_ok(&mut restarted, add_command("second.mkv"));
        start_session(&mut restarted);
        let next = apply_ok(&mut restarted, Command::Worker(WorkerCommand::ReserveNext));
        let SuccessReply::Reserved(Some(job)) = next.reply else {
            panic!("expected next reservation");
        };
        assert_eq!((job.claim_id, job.run_id), (ClaimId(3), RunId(4)));
    }
}

#[test]
fn runtime_identity_exhaustion_is_atomic_and_does_not_consume_empty_reservations() {
    for mark in [
        crate::DurableState::MAX_RUNTIME_ID - 1,
        crate::DurableState::MAX_RUNTIME_ID,
        u64::MAX,
    ] {
        let mut state = AppState::default();
        state.durable.runtime_id_high_water = mark;
        start_session(&mut state);
        let empty = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
        assert_eq!(empty.reply, SuccessReply::Reserved(None));
        assert!(empty.durable.is_empty());
        apply_ok(&mut state, add_command("video.mkv"));
        let before = state.durable.clone();
        let _exhausted = apply_rejected(&mut state, Command::Worker(WorkerCommand::ReserveNext));

        assert_eq!(state.durable, before);
    }
    let mut state = AppState::default();
    state.durable.runtime_id_high_water = crate::DurableState::MAX_RUNTIME_ID - 3;
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let last = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = last.reply else {
        panic!("expected final safe pair");
    };
    assert_eq!(job.run_id.0, crate::DurableState::MAX_RUNTIME_ID - 1);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn replay_rejects_nonsequential_runtime_pairs_atomically() {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let initial = state.durable.clone();
    let reserved = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation");
    };
    for (claim, run) in [(0, 0), (2, 1), (3, 4), (1, 1), (u64::MAX - 1, u64::MAX)] {
        let mut invalid = job.clone();
        invalid.claim_id = ClaimId(claim);
        invalid.run_id = RunId(run);
        let mut bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &initial).expect("snapshot");
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(0),
                deltas: vec![DurableDelta::ItemReserved { job: invalid }],
            })
            .expect("record"),
        );
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.state, initial);
    }
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn snapshot_rejects_a_mark_below_retained_ids_or_above_wire_precision() {
    let state = active_state();
    for mark in [0, 1, crate::DurableState::MAX_RUNTIME_ID + 1] {
        let mut invalid = state.durable.clone();
        invalid.runtime_id_high_water = mark;
        let bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &invalid).expect("snapshot");
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.valid_prefix_len, 0);
    }
    let exhausted = crate::DurableState {
        runtime_id_high_water: crate::DurableState::MAX_RUNTIME_ID - 1,
        ..crate::DurableState::default()
    };
    let bytes =
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), &exhausted).expect("snapshot");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, exhausted);
}

#[test]
fn snapshot_revalidates_terminal_evidence_and_the_derived_verdict()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    reserve_and_prepare(&mut state);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::NotWorthwhile {
                attempts: vec![crate::AnalysisAttempt {
                    target: crate::DEFAULT_VMAF_TARGET,
                    last_measurement: None,
                }],
                assessment: crate::SourceAssessment::Matched,
            },
            at: UnixMillis(10),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    let read = |snapshot: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(20), JournalSequence(5), snapshot)
            .map(|bytes| replay(&bytes))
    };
    assert_eq!(read(&state.durable)?.state, state.durable);

    let mut altered = state.durable.clone();
    let run = altered
        .conversion_runs
        .get_mut(&RunId(2))
        .ok_or("missing run")?;
    let Some(ItemOutcome::NotWorthwhile { assessment, .. }) = run.outcome.as_mut() else {
        return Err("missing terminal outcome".into());
    };
    *assessment = crate::SourceAssessment::PropertiesChanged;
    assert!(read(&altered)?.corruption.is_some());

    let verdict = state
        .durable
        .records
        .values_mut()
        .find_map(|record| record.verdict.as_mut())
        .ok_or("missing verdict")?;
    verdict.decided_at = UnixMillis(11);
    assert!(read(&state.durable)?.corruption.is_some());
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn snapshot_rejects_queue_ids_outside_the_mark_or_repeated() {
    let mut state = active_state();
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let valid = state.durable;
    assert_eq!(valid.queue_item_id_high_water, 2);
    assert!(!valid.conversion_runs.is_empty());
    let corruptions: [fn(&mut crate::DurableState); 5] = [
        |durable| durable.queue_item_id_high_water = crate::DurableState::MAX_RUNTIME_ID + 1,
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(0);
            }
        },
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(3);
            }
        },
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(1);
            }
        },
        |durable| {
            for run in durable.conversion_runs.values_mut() {
                run.spec.item_id = QueueItemId(3);
            }
        },
    ];
    for corrupt in corruptions {
        let mut invalid = valid.clone();
        corrupt(&mut invalid);
        let bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &invalid).expect("snapshot");
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.valid_prefix_len, 0);
    }
    let bytes =
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), &valid).expect("snapshot");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, valid);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and journal assertions")]
fn reservation_release_preserves_order_and_replays_without_an_outcome() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let _first = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("first.mkv"),
    );
    let _second = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("second.mkv"),
    );
    let _started = start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation")
    };
    let before = state.durable.queue.clone();
    state.session = SessionState::Idle;
    let release = Command::Worker(WorkerCommand::ReleaseReservation {
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
    });
    let released = apply_and_journal(&mut state, &mut bytes, &mut sequence, release.clone());
    assert_eq!(released.reply, SuccessReply::Accepted);
    assert!(released.ephemeral.is_empty());
    assert_eq!(state.aggregates, SessionAggregates::default());
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        before.iter().map(|item| item.id).collect::<Vec<_>>()
    );
    assert_eq!(
        state.durable.queue.first().expect("first item").state,
        QueueItemState::Queued
    );
    assert!(state.durable.conversion_runs.is_empty());
    let restored = replay(&bytes);
    assert!(restored.corruption.is_none());
    assert_eq!(restored.state, state.durable);
    let _rejection = apply_rejected(&mut state, release.clone());
    assert_eq!(state.durable.runtime_id_high_water, 2);
    let compacted = encode_snapshot(
        "test",
        UnixMillis(0),
        JournalSequence(sequence),
        &state.durable,
    )
    .expect("snapshot");
    let mut restarted = AppState {
        durable: replay(&compacted).state,
        ..AppState::default()
    };
    let _started = start_session(&mut restarted);
    let next = apply_ok(&mut restarted, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(next)) = next.reply else {
        panic!("fresh reservation expected")
    };
    assert_eq!((next.claim_id, next.run_id), (ClaimId(3), RunId(4)));
    restarted.session = SessionState::Idle;
    let _rejection = apply_rejected(&mut restarted, release);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and journal assertions")]
fn reservation_failure_records_reason_and_replays_without_a_prepared_run() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("input.mkv"),
    );
    let _started = start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::ReserveNext),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation")
    };
    let _stop = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(10),
            disposition: crate::ReservationDisposition::Stopped,
        }),
    );

    let facts = FailureFacts::new(
        FailureKind::Internal,
        "preparation rejected invalid execution settings",
    );
    let failed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(10),
            disposition: crate::ReservationDisposition::Failed(facts.clone()),
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    assert_eq!(
        state.durable.queue.first().expect("item").state,
        QueueItemState::Finished(ItemOutcome::Failed(facts))
    );
    assert_eq!(state.aggregates.failed, 1);
    assert_eq!(state.aggregates.stopped, 0);
    assert!(state.durable.conversion_runs.is_empty());
    let restored = replay(&bytes);
    assert!(restored.corruption.is_none());
    assert_eq!(restored.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and terminal assertions")]
fn incomplete_is_retained_and_retry_preserves_its_previous_run() {
    let mut state = active_state();
    let run = state
        .durable
        .conversion_runs
        .values()
        .next()
        .expect("run")
        .clone();
    let _stopped = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: run.spec.item_id,
            claim_id: run.spec.claim_id,
            run_id: run.spec.run_id,
            outcome: ItemOutcome::Stopped,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );

    let incomplete = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: run.spec.item_id,
            claim_id: run.spec.claim_id,
            run_id: run.spec.run_id,
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(incomplete.reply, SuccessReply::Accepted);
    assert_eq!(state.aggregates.incomplete, 1);
    let _finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    let clear = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
    assert!(clear.durable.is_empty());
    let retry = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id: run.spec.item_id,
            patch: None,
        }),
    );
    assert_eq!(retry.reply, SuccessReply::Accepted);
    assert_eq!(
        state.durable.queue.first().expect("item").state,
        QueueItemState::Queued
    );
    assert_eq!(
        state
            .durable
            .conversion_runs
            .get(&run.spec.run_id)
            .expect("previous run")
            .outcome,
        Some(ItemOutcome::Incomplete)
    );
    assert_eq!(
        state
            .durable
            .conversion_runs
            .get(&run.spec.run_id)
            .expect("previous run")
            .analysis,
        run.analysis
    );
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and replay assertions")]
fn interrupted_terminals_reject_output_evidence_and_replay_rejects_unsettled_failure() {
    let state = active_state();
    let run = state.durable.conversion_runs.values().next().expect("run");
    for outcome in [ItemOutcome::Incomplete, ItemOutcome::Stopped] {
        assert!(validate_terminal_evidence(run, None, &outcome).is_ok());
        let abandoned = transaction(OutputState::Abandoned, Replacement::KeepOriginal);
        assert!(validate_terminal_evidence(run, Some(&abandoned), &outcome).is_ok());
        for output_state in [
            OutputState::Started,
            OutputState::Committed {
                final_identity: identity("output", 4),
            },
            OutputState::Conflict {
                kind: ConflictKind::InspectionFailed,
                detail: "fixture conflict".to_owned(),
            },
        ] {
            let output = transaction(output_state, Replacement::KeepOriginal);
            assert!(validate_terminal_evidence(run, Some(&output), &outcome).is_err());
        }
    }
    let mut unfinished = state.durable.clone();
    let mut output = transaction(OutputState::Started, Replacement::KeepOriginal);
    output.run_id = run.spec.run_id;
    unfinished.outputs.insert(output.run_id, output);
    let snapshot =
        encode_snapshot("test", UnixMillis(0), JournalSequence(1), &unfinished).expect("snapshot");
    let terminal = DurableDelta::ItemFinished {
        item_id: run.spec.item_id,
        claim_id: run.spec.claim_id,
        run_id: run.spec.run_id,
        outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture failure")),
        at: UnixMillis(2000),
        phase_spans: Vec::new(),
    };
    let record = encode_record(&JournalEnvelope {
        sequence: JournalSequence(1),
        deltas: vec![terminal],
    })
    .expect("record");
    let restored = replay(&[snapshot, record].concat());
    assert!(restored.corruption.is_some());
    assert_eq!(restored.state, unfinished);
}

#[test]
fn release_rejects_prepared_or_output_bearing_reservations() {
    let mut state = active_state();
    let release = Command::Worker(WorkerCommand::ReleaseReservation {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
    });
    state.session = SessionState::Idle;
    let _rejection = apply_rejected(&mut state, release.clone());
    if let Some(item) = state.durable.queue.first_mut() {
        item.state = QueueItemState::Reserved {
            claim_id: ClaimId(1),
            run_id: RunId(2),
        };
    }
    let _rejection = apply_rejected(&mut state, release.clone());
    state.durable.conversion_runs.clear();
    let mut output = transaction(OutputState::Started, Replacement::KeepOriginal);
    output.run_id = RunId(2);
    state.durable.outputs.insert(RunId(2), output);
    let _rejection = apply_rejected(&mut state, release);
}

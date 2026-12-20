use crate::test_support::{
    add_command, add_request, added_without_skips, apply_ok, apply_rejected, media_observation,
    reserve_and_prepare, reserve_and_prepare_observed, start_session, start_session_with_tools,
    verified_execution, verified_tools_with_decoders,
};
use crate::{
    AnalysisProfile, AppState, Command, DecodeMode, DecodePreference, DefaultOutputMode, Effect,
    ExecutionSettings, MediaTool, OverwriteDecision, Preparation, QualityMetric, QualityScore,
    QualityTarget, SessionState, Settings, SettingsCommand, SuccessReply, SystemCommand,
    ToolsCommand,
};

#[test]
fn base_profile_is_valid_only_until_revisions_are_required() {
    let base = ExecutionSettings::production(AnalysisProfile::production(), false);
    assert_eq!(base.validate_base(), Ok(()));
    assert_eq!(base.validate(), Err("tool revisions must not be empty"));
    assert_eq!(verified_execution().validate(), Ok(()));
    assert_eq!(
        verified_execution().validate_base(),
        Err("base profile must not carry tool revisions")
    );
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
fn privacy_edits_preserve_current_preferences_without_rediscovery_or_journal_work() {
    let mut state = AppState {
        session: SessionState::Running,
        ..AppState::default()
    };
    state.settings.output.overwrite_existing = true;
    state.settings.hardware_decode = false;
    state.settings.log_folder = Some("synthetic-logs".into());
    state.settings.tools.ffprobe = Some(std::env::temp_dir().join("fixture-ffprobe"));

    let mut expected = state.settings.clone();
    expected.privacy.anonymize_logs = true;
    expected.privacy.anonymize_history = true;
    let applied = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::SetPrivacy {
            privacy: expected.privacy.clone(),
        }),
    );
    assert_eq!(state.settings, expected);
    assert!(applied.durable.is_none());
    assert!(applied.ephemeral.is_empty());
    assert_eq!(
        applied.effects,
        vec![Effect::WriteSettings { settings: expected }]
    );
}

#[test]
fn active_sessions_lock_execution_settings_but_allow_other_preferences() {
    let edits: [fn(&mut Settings); 5] = [
        |s| s.scan_extensions.clear(),
        |s| s.output.overwrite_existing = true,
        |s| s.hardware_decode = false,
        |s| s.background_analysis_cores = std::num::NonZeroU16::new(2),
        |s| s.tools.ffprobe = Some(std::env::temp_dir().join("fixture-ffprobe")),
    ];
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = AppState {
            session,
            ..AppState::default()
        };
        let before = state.clone();
        for edit in edits {
            let mut settings = before.settings.clone();
            edit(&mut settings);
            settings.privacy.anonymize_history = true;
            let refusal = apply_rejected(
                &mut state,
                Command::Settings(SettingsCommand::Set { settings }),
            );
            assert!(refusal.reason.contains("until the queue is idle"));
            assert_eq!(state, before);
        }
        let _refused = apply_rejected(&mut state, Command::Tools(ToolsCommand::Rediscover));
        let _refused = apply_rejected(
            &mut state,
            Command::Settings(SettingsCommand::SetToolPath {
                tool: MediaTool::Ffprobe,
                path: None,
            }),
        );
        let _refused = apply_rejected(
            &mut state,
            Command::System(SystemCommand::ConfigureExecution {
                base: ExecutionSettings::default(),
            }),
        );
        assert_eq!(state, before);

        let mut settings = state.settings.clone();
        settings.privacy.anonymize_logs = true;
        settings.privacy.anonymize_history = true;
        settings.last_input_folder = Some("fixture-start".into());
        settings.log_folder = Some("fixture-logs".into());
        let accepted = apply_ok(
            &mut state,
            Command::Settings(SettingsCommand::SetPreferences {
                settings: settings.clone(),
            }),
        );
        assert_eq!(state.settings, settings);
        assert_eq!(accepted.effects, vec![Effect::WriteSettings { settings }]);
    }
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
            verified_tools_with_decoders(&[crate::HardwareDecoder::H264Qsv]),
        );
        let prepared =
            reserve_and_prepare_observed(&mut state, Some(media_observation("decode-content")));
        let SuccessReply::Prepared(Preparation::Claimed(job)) = prepared.reply else {
            panic!("expected claimed job");
        };
        assert!(job.spec.execution.overwrite_existing);
        assert_eq!(job.spec.execution.decode_preference, preference);
        assert_eq!(job.spec.execution.profile.decode_mode, decode_mode);
        assert_eq!(job.spec.execution.profile.revisions.ab_av1, "test-ab-av1");
    }
}

#[test]
fn base_execution_is_configured_before_claims_compose_from_it() {
    let mut state = AppState::default();
    // A base already naming tool facts would let two sources disagree.
    let mut claim_time = ExecutionSettings::default();
    claim_time.profile.revisions.ffmpeg = "stale".to_owned();
    let _rejected = apply_rejected(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution { base: claim_time }),
    );

    assert_eq!(state.execution, ExecutionSettings::default());

    let mut configured = ExecutionSettings {
        fallback: crate::test_support::range(90, 80, 1),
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
    let SuccessReply::Prepared(Preparation::Claimed(job)) = prepared.reply else {
        panic!("expected claimed job");
    };
    assert_eq!(job.spec.execution.fallback.requested(), QualityTarget(90));
    assert_eq!(job.spec.execution.fallback.floor(), QualityTarget(80));
    assert_eq!(job.spec.execution.profile.preset, 4);
    let mut expected = verified_execution();
    expected.fallback = crate::test_support::range(90, 80, 1);
    expected.profile.preset = 4;
    assert_eq!(job.spec.execution, expected);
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
        let mut request = add_request("video.mkv");
        request.parameters.overwrite = decision;
        let added = apply_ok(
            &mut state,
            Command::AddToQueue {
                requests: vec![request],
            },
        );
        assert_eq!(added.reply, added_without_skips(1));
        let _started = start_session(&mut state);
        let claimed = reserve_and_prepare(&mut state);
        let SuccessReply::Prepared(Preparation::Claimed(job)) = claimed.reply else {
            panic!("expected a claim for {decision:?}");
        };
        assert_eq!(
            job.spec.execution.overwrite_existing, expected,
            "{decision:?} under overwrite_existing={settings_overwrite}"
        );
    }
}

#[test]
fn fallback_order_and_step_are_checked_on_construction_and_decode()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::FallbackRange;
    for (requested, floor, step) in [(90, 95, 1), (95, 90, 0)] {
        assert!(FallbackRange::new(QualityTarget(requested), QualityTarget(floor), step).is_err());
        let mut settings = serde_json::to_value(ExecutionSettings::default())?;
        *settings.get_mut("fallback").ok_or("missing fallback")? =
            serde_json::json!({ "requested": requested, "floor": floor, "step": step });
        assert!(serde_json::from_value::<ExecutionSettings>(settings).is_err());
    }
    let valid = FallbackRange::new(QualityTarget(1), QualityTarget(0), 2)?;
    assert_eq!(valid.next(valid.requested()), None);
    assert_eq!(
        serde_json::from_value::<FallbackRange>(serde_json::to_value(valid)?)?,
        valid
    );
    Ok(())
}

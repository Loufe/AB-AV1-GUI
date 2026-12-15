//! Native tool contract (ADR-023): real FFmpeg/ffprobe (from `CRFTY_FFMPEG`
//! and `CRFTY_FFPROBE`, copied into a directory whose path contains spaces and
//! non-ASCII characters) configured through Settings paths, verified by the
//! session-start capability probe, and executed through the full coordinator
//! pipeline. Tool paths, media paths, and the probe all meet the hostile
//! characters, and the probed revisions must be the provenance recorded on
//! the claim.

#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]

pub mod support;

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisIntent, AnalysisProfile, DecodeMode, DecodePreference, DurableDelta, ExecutionSettings,
    Operation, OutputTarget, OverwriteDecision, QualityTarget, QueueAddRequest, SessionCommand,
    Settings, SettingsCommand, ToolAvailability, ToolLocationFailure, ToolPathSettings, ToolSource,
    ToolVerification,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    driver::DriverEvent,
    tools::discovery::DiscoveryEnvironment,
};
use object::Object;

const CONTRACT_TARGET: QualityTarget = QualityTarget(80);
const CONTRACT_PRESET: u8 = 12;
const CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS: u32 = 50_000;
/// Generous bound for two real probe encodes plus a two-second conversion on
/// a CI runner; the probe's own per-step timeout is far shorter.
const EVENT_TIMEOUT: Duration = Duration::from_secs(600);

#[test]
#[ignore = "requires CRFTY_FFMPEG and CRFTY_FFPROBE with libsvtav1 and libvmaf"]
#[expect(clippy::expect_used, reason = "test assertion")]
fn configured_tools_are_probed_and_execute_from_a_spaces_and_unicode_directory()
-> support::TestResult {
    let source_ffmpeg = support::absolute_environment_path("CRFTY_FFMPEG")?;
    let source_ffprobe = support::absolute_environment_path("CRFTY_FFPROBE")?;
    let fixture_dir = support::temp_dir("tools tëst … 動画")?;
    let base = fixture_dir.path();
    let tools_dir = base.join("media tööls");
    fs::create_dir_all(&tools_dir).expect("create tools directory");
    let ffmpeg = copy_tool(&source_ffmpeg, &tools_dir);
    let ffprobe = copy_tool(&source_ffprobe, &tools_dir);

    // No overrides and no search path: only the Settings paths can locate
    // the tools, so the discovery tier under test is the one that wins.
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: base.to_path_buf(),
        config_path: base.join("config.json"),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: execution(),
    })
    .expect("start coordinator in unicode directory");
    let _snapshot = engine.events.recv().expect("startup snapshot");
    let missing = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| matches!(tools, ToolAvailability::Missing { .. }),
        "missing tools before configuration",
    )?;
    assert!(matches!(
        missing,
        ToolAvailability::Missing { ref failures }
            if failures.iter().all(|failure| matches!(failure, ToolLocationFailure::NotOnSearchPath { .. }))
    ));

    let settings = Settings {
        tools: ToolPathSettings {
            ab_av1: Some(PathBuf::from(
                env::var_os("CRFTY_AB_AV1").expect("CRFTY_AB_AV1"),
            )),
            ffmpeg: Some(ffmpeg.clone()),
            ffprobe: Some(ffprobe.clone()),
        },
        ..Settings::default()
    };
    engine
        .commands
        .submit_settings(SettingsCommand::Set { settings })
        .expect("settings reply");
    let located = support::wait_for_tools(
        &engine.events,
        EVENT_TIMEOUT,
        |tools| matches!(tools, ToolAvailability::Located { .. }),
        "tools located from settings paths",
    )?;
    let ToolAvailability::Located {
        tools,
        verification: ToolVerification::Pending,
    } = located
    else {
        panic!("expected pending located tools: {located:?}");
    };
    assert_eq!(tools.ffmpeg.source, ToolSource::Settings);
    assert_eq!(tools.ffprobe.source, ToolSource::Settings);
    assert_eq!(tools.ffmpeg.path, ffmpeg);
    assert_eq!(tools.ffprobe.path, ffprobe);

    let input = base.join("sample tëst….mkv");
    support::native_media::generate_fixture(&ffmpeg, &input, "2", "1280x720")?;
    assert_eq!(
        engine
            .commands
            .queue_add_requests(vec![QueueAddRequest {
                input: input.clone(),
                path_hash: None,
                identity: None,
                timestamp_reliability: crfty_core::TimestampReliability::Unknown,
                parameters: crfty_core::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Suffix {
                        suffix: "_av1".to_owned(),
                    },
                    overwrite: OverwriteDecision::FollowSettings,
                },
            }])
            .expect("queue reply"),
        crfty_core::QueueAddSummary {
            added: 1,
            skipped: Vec::new()
        }
    );
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start reply");

    let verified = support::wait_for_tools(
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
        "verified tools",
    )?;
    let ToolAvailability::Located {
        verification: ToolVerification::Verified { revisions, .. },
        ..
    } = verified
    else {
        unreachable!();
    };
    let worker = crfty_engine::worker::executor::capabilities(
        &crfty_engine::tools::MediaTools::from(&tools),
        &crfty_engine::job::CancellationSource::new().token(),
    )?;
    assert_eq!(
        revisions.ab_av1,
        crfty_engine::tools::executable_revision(&tools.ab_av1.path)?
    );
    assert_eq!(
        revisions.ffmpeg,
        crfty_engine::tools::executable_revision(&source_ffmpeg)?
    );
    assert_eq!(worker.revisions.ab_av1, revisions.ab_av1);
    assert_eq!(worker.revisions.ffmpeg, revisions.ffmpeg);
    if revisions.encoder.starts_with("probe:") {
        if env::var_os("CRFTY_REQUIRE_BUNDLED").is_some() {
            let data = object::ReadCache::new(fs::File::open(&source_ffmpeg)?);
            for import in object::File::parse(&data)?.import_libraries()? {
                let name = import?.name();
                if name
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(b))
                {
                    eprintln!("CI FFmpeg import: {}", String::from_utf8_lossy(name));
                }
            }
            return Err("expected bundled CI build".into());
        }
        assert!(worker.revisions.encoder.starts_with("probe:"));
        assert_ne!(worker.revisions.encoder, revisions.encoder);
    } else {
        assert_eq!(revisions.encoder, format!("bundled:{}", revisions.ffmpeg));
        assert_eq!(worker.revisions, revisions);
    }

    let prepared = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Durable(DurableDelta::ItemPrepared { .. })
            )
        },
        "prepared claim",
    )?;
    let Some(DriverEvent::Durable(DurableDelta::ItemPrepared { spec, .. })) = prepared.last()
    else {
        unreachable!();
    };
    assert_eq!(spec.execution.profile.revisions.ab_av1, revisions.ab_av1);
    assert_eq!(spec.execution.profile.revisions.ffmpeg, revisions.ffmpeg);
    assert_eq!(spec.execution.profile.revisions.encoder, revisions.encoder);

    let finished = support::drain_until(
        &engine.events,
        EVENT_TIMEOUT,
        |event| {
            matches!(
                event,
                DriverEvent::Durable(DurableDelta::ItemFinished { .. })
            )
        },
        "finished item",
    )?;
    let Some(DriverEvent::Durable(DurableDelta::ItemFinished { outcome, .. })) = finished.last()
    else {
        unreachable!();
    };
    assert!(
        matches!(
            outcome,
            crfty_core::ItemOutcome::Converted(crfty_core::EncodeCompletion::LiveEncode { .. })
        ),
        "unexpected outcome: {outcome:?}"
    );
    let output = base.join("sample tëst…_av1.mkv");
    assert_eq!(
        support::native_media::probe_codec(&ffprobe, &output)?,
        "av1"
    );
    engine.shutdown().expect("coordinator shutdown");
    Ok(())
}

fn execution() -> ExecutionSettings {
    ExecutionSettings {
        fallback: crfty_core::FallbackRange::fixed(CONTRACT_TARGET),
        overwrite_existing: false,
        decode_preference: DecodePreference::SoftwareOnly,
        profile: AnalysisProfile {
            metric: crfty_core::QualityMetric::Vmaf,
            preset: CONTRACT_PRESET,
            max_encoded_percent_basis_points: CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS,
            samples: Some(1),
            sample_duration_ms: 1_000,
            thorough: false,
            decode_mode: DecodeMode::Software,
            revisions: Default::default(),
        },
    }
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn copy_tool(source: &Path, tools_dir: &Path) -> PathBuf {
    let file_name = source.file_name().expect("tool file name");
    let destination = tools_dir.join(file_name);
    fs::copy(source, &destination).expect("copy tool into unicode directory");
    destination
}

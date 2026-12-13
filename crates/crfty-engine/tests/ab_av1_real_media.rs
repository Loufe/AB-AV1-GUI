#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, MutexGuard},
    thread,
    time::Duration,
};

use crfty_core::{
    AnalysisIntent, AnalysisProfile, DecodeMode, DecodePreference, DurableDelta, ExecutionSettings,
    Operation, OutputTarget, OverwriteDecision, QualityMetric, QualityTarget, QueueAddRequest,
    QueueCommand, SessionCommand,
};

fn add_convert_with_suffix(input: &Path, suffix: &str) -> QueueCommand {
    QueueCommand::AddMany {
        requests: vec![QueueAddRequest {
            input: input.to_path_buf(),
            path_hash: None,
            identity: None,
            timestamp_reliability: crfty_core::TimestampReliability::Unknown,
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Suffix {
                suffix: suffix.to_owned(),
            },
            overwrite: OverwriteDecision::FollowSettings,
        }],
    }
}

const REAL_CONTRACT_TARGET: QualityTarget = QualityTarget(80);
const REAL_CONTRACT_PRESET: u8 = 12;
const REAL_CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS: u32 = 50_000;
const REAL_CONTRACT_SAMPLE_COUNT: u64 = 1;
const REAL_CONTRACT_SAMPLE_DURATION_MS: u64 = 1_000;
const REAL_COORDINATOR_FIXTURE_DURATION: &str = "2";
const REAL_COORDINATOR_FIXTURE_SIZE: &str = "1280x720";
const REAL_FIXTURE_FRAME_RATE: u8 = 24;
const REAL_FIXTURE_AUDIO_FREQUENCY: u16 = 1_000;
const REAL_FIXTURE_AUDIO_SAMPLE_RATE: u32 = 48_000;
const REAL_FIXTURE_AV1_PRESET: &str = "12";
const REAL_FIXTURE_AV1_CRF: &str = "35";
static REAL_MEDIA_TEST_LOCK: Mutex<()> = Mutex::new(());
use crfty_engine::ab_av1::attempt::{EncodeAttempt, MediaRun, RunWorkspace, SearchAttempt};
use crfty_engine::ab_av1::{
    AbAv1Runtime, EncodeRequest, FaultInjection, JobTerminal, SearchRequest,
};
use crfty_engine::coordinator::{EngineConfig, EngineRuntime};
use crfty_engine::tools::MediaTools;

#[test]
#[ignore = "requires CRFTY_FFMPEG and CRFTY_FFPROBE with libsvtav1 and libvmaf"]
fn real_isolated_attempts_reuse_one_input_and_clean_only_their_workspace()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = lock_real_media_tests();
    let tools = tools_from_environment();
    let root = tempfile::tempdir()?;
    let unrelated = root.path().join("input.mkv");
    fs::write(&unrelated, b"unrelated")?;
    let workspace = RunWorkspace::create(root.path(), crfty_core::VideoExtension::Mkv)?;
    generate_fixture(&tools.ffmpeg, workspace.input(), "3", "256x144");
    let input = fs::read(workspace.input())?;
    let runtime = AbAv1Runtime::start()?;
    let run = MediaRun::isolated(&runtime, &tools, &workspace);
    let profile = real_engine_config(root.path(), &tools).execution.profile;
    let report = run
        .search(SearchAttempt {
            background_cores: std::num::NonZeroU16::new(1),
            target: REAL_CONTRACT_TARGET,
            profile: &profile,
        })?
        .wait()?;
    let JobTerminal::Completed(search) = report.terminal else {
        return Err(format!("isolated search failed: {:?}", report.terminal).into());
    };
    let attempt = EncodeAttempt {
        crf: crfty_core::Crf((search.crf * crfty_core::CRF_FIXED_SCALE as f32).round() as u32),
        preset: profile.preset,
        decode_mode: profile.decode_mode,
    };
    let report = run.encode(workspace.candidate(), attempt)?.wait()?;
    assert_eq!(report.terminal, JobTerminal::Completed(()));
    assert_eq!(probe_codec(&tools.ffprobe, workspace.candidate()), "av1");
    assert_eq!(fs::read(workspace.input())?, input);
    assert_eq!(
        fs::read_dir(workspace.input().parent().ok_or("missing workspace")?)?.count(),
        2
    );
    runtime.shutdown()?;
    workspace.close()?;
    assert_eq!(fs::read_dir(root.path())?.count(), 1);
    assert_eq!(fs::read(unrelated)?, b"unrelated");
    Ok(())
}

#[test]
#[ignore = "requires CRFTY_FFMPEG and CRFTY_FFPROBE with libsvtav1 and libvmaf"]
#[expect(clippy::expect_used, reason = "test assertion")]
fn real_search_encode_cancel_panic_and_reuse() {
    let _guard = lock_real_media_tests();
    let tools = tools_from_environment();
    let directory = env::temp_dir().join(format!(
        "crfty-real-media-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&directory).expect("create real-media directory");
    let short = directory.join("short.mkv");
    let long = directory.join("long.mkv");
    generate_fixture(&tools.ffmpeg, &short, "3", "256x144");
    generate_fixture(&tools.ffmpeg, &long, "20", "480x270");

    let runtime = AbAv1Runtime::start().expect("start adapter runtime");

    let blocked = directory.join("hang-claim tést.mkv");
    fs::hard_link(&short, &blocked).expect("link blocked input");
    let marker = blocked.with_extension("heartbeat");
    let mut stalled = tools.clone();
    stalled.ffprobe = directory.join(format!("ffprobe{}", env::consts::EXE_SUFFIX));
    fs::copy(
        env!("CARGO_BIN_EXE_crfty-contract-fixture"),
        &stalled.ffprobe,
    )
    .expect("install blocking inspector");
    let scratch = tempfile::tempdir_in(&directory).expect("search scratch");
    let mut request = search_request(&blocked);
    request.scratch = scratch.path().to_owned();
    let job = runtime
        .start_search(stalled, request)
        .expect("start blocked search");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "internal probe did not start"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        fs::read_dir(scratch.path())
            .expect("active scratch")
            .count(),
        1
    );
    job.cancel();
    assert_eq!(job.expect_report().terminal, JobTerminal::Cancelled);
    assert_eq!(
        fs::read_dir(scratch.path())
            .expect("settled scratch")
            .count(),
        0
    );
    scratch.close().expect("close search scratch");
    let stopped = fs::read(&marker).expect("heartbeat at settlement");
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        fs::read(marker).expect("heartbeat after settlement"),
        stopped
    );

    let cancelled_search = runtime
        .start_search(tools.clone(), search_request(&long))
        .expect("start cancellable search");
    thread::sleep(Duration::from_millis(200));
    cancelled_search.cancel();
    assert_eq!(
        cancelled_search.expect_report().terminal,
        JobTerminal::Cancelled
    );

    let search = runtime
        .start_search(tools.clone(), search_request(&short))
        .expect("start real search")
        .expect_report();
    let crf = match search.terminal {
        JobTerminal::Completed(outcome) => {
            assert!(outcome.vmaf >= 80.0);
            outcome.crf
        }
        terminal => panic!("real search failed: {terminal:?}"),
    };

    let encoded = directory.join("encoded.mkv");
    let report = runtime
        .start_encode(tools.clone(), encode_request(&short, &encoded, crf, 12))
        .expect("start real encode")
        .expect_report();
    assert!(matches!(report.terminal, JobTerminal::Completed(_)));
    assert_eq!(probe_codec(&tools.ffprobe, &encoded), "av1");

    let cancelled_output = directory.join("cancelled.mkv");
    let cancelled = runtime
        .start_encode(
            tools.clone(),
            encode_request(&long, &cancelled_output, crf, 4),
        )
        .expect("start cancellable encode");
    wait_for_telemetry(&cancelled);
    cancelled.cancel();
    assert_eq!(cancelled.expect_report().terminal, JobTerminal::Cancelled);
    assert!(!cancelled_output.exists());

    let panicked_output = directory.join("panicked.mkv");
    let panicked = runtime
        .start_encode_with_fault(
            tools.clone(),
            encode_request(&long, &panicked_output, crf, 4),
            FaultInjection::PanicAfterFirstProgress,
        )
        .expect("start fault-injected encode")
        .expect_report();
    assert!(matches!(
        panicked.terminal,
        JobTerminal::Panicked {
            cleanup_failure: None
        }
    ));
    assert!(!panicked_output.exists());

    let reused = directory.join("reused.mkv");
    let report = runtime
        .start_encode(tools.clone(), encode_request(&short, &reused, crf, 12))
        .expect("start encode after panic")
        .expect_report();
    assert!(matches!(report.terminal, JobTerminal::Completed(_)));
    assert_eq!(probe_codec(&tools.ffprobe, &reused), "av1");

    runtime.shutdown().expect("shutdown adapter runtime");
    fs::remove_dir_all(directory).expect("remove real-media directory");
}

#[test]
#[ignore = "requires CRFTY_FFMPEG and CRFTY_FFPROBE with libsvtav1 and libvmaf"]
#[expect(clippy::expect_used, reason = "test assertion")]
fn real_coordinator_analyzes_encodes_verifies_and_promotes() {
    let _guard = lock_real_media_tests();
    let tools = tools_from_environment();
    let directory = env::temp_dir().join(format!(
        "crfty-real-coordinator-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&directory).expect("create coordinator directory");
    let input = directory.join("input.mkv");
    generate_fixture(
        &tools.ffmpeg,
        &input,
        REAL_COORDINATOR_FIXTURE_DURATION,
        REAL_COORDINATOR_FIXTURE_SIZE,
    );
    let engine =
        EngineRuntime::start(real_engine_config(&directory, &tools)).expect("start coordinator");
    let _snapshot = engine.events.recv().expect("startup snapshot");
    engine
        .commands
        .submit_queue(add_convert_with_suffix(&input, "_av1"))
        .expect("queue command");
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start command");
    let run_id = loop {
        let event = engine
            .events
            .recv_timeout(Duration::from_secs(60))
            .expect("coordinator event");
        if let crfty_engine::driver::DriverEvent::Fatal { message } = &event {
            panic!("{message}");
        }
        if let crfty_engine::driver::DriverEvent::Durable(DurableDelta::ItemFinished {
            run_id,
            outcome,
            ..
        }) = event
        {
            assert!(
                matches!(
                    outcome,
                    crfty_core::ItemOutcome::Converted(
                        crfty_core::EncodeCompletion::LiveEncode { .. }
                    )
                ),
                "unexpected outcome: {outcome:?}"
            );
            break run_id;
        }
    };
    let output = directory.join("input_av1.mkv");
    assert_eq!(probe_codec(&tools.ffprobe, &output), "av1");
    engine.shutdown().expect("coordinator shutdown");

    let restarted =
        EngineRuntime::start(real_engine_config(&directory, &tools)).expect("restart coordinator");
    let crfty_engine::driver::DriverEvent::Snapshot(snapshot) =
        restarted.events.recv().expect("restart snapshot")
    else {
        panic!("expected a restart snapshot");
    };
    assert!(matches!(
        snapshot
            .durable
            .conversion_runs
            .get(&run_id)
            .and_then(|run| run.outcome.as_ref()),
        Some(crfty_core::ItemOutcome::Converted(_))
    ));
    restarted
        .shutdown()
        .expect("shutdown restarted coordinator");

    let mut store =
        crfty_engine::history_store::HistoryStore::open(&directory).expect("open stored History");
    let entry = store
        .detail(&crfty_core::ObservationId::Native(run_id))
        .expect("read History")
        .expect("find committed History observation");
    let crfty_core::Observation::Native(observation) = entry.observation else {
        panic!("expected a native observation");
    };
    assert!(matches!(
        observation.outcome,
        crfty_core::ObservedOutcome::Converted { .. }
    ));
    assert_eq!(entry.paths.expect("recorded paths").source, input);
    drop(store);
    fs::remove_dir_all(directory).expect("remove coordinator directory");
}

#[test]
#[ignore = "requires CRFTY_FFMPEG and CRFTY_FFPROBE with libsvtav1"]
#[expect(clippy::expect_used, reason = "test assertion")]
fn real_coordinator_remuxes_av1_mp4_without_reencoding() {
    let _guard = lock_real_media_tests();
    let tools = tools_from_environment();
    let directory = env::temp_dir().join(format!(
        "crfty-real-remux-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    fs::create_dir_all(&directory).expect("create real-remux directory");
    let input = directory.join("input.mp4");
    generate_av1_mp4_fixture(&tools.ffmpeg, &input);
    let engine = EngineRuntime::start(real_engine_config(&directory, &tools))
        .expect("start remux coordinator");
    let _snapshot = engine.events.recv().expect("startup snapshot");
    engine
        .commands
        .submit_queue(add_convert_with_suffix(&input, "_remuxed"))
        .expect("queue remux command");
    engine
        .commands
        .submit_session(SessionCommand::Start)
        .expect("start remux command");
    loop {
        if let crfty_engine::driver::DriverEvent::Durable(DurableDelta::ItemFinished {
            outcome,
            ..
        }) = engine.events.recv().expect("remux coordinator event")
        {
            assert!(
                matches!(
                    outcome,
                    crfty_core::ItemOutcome::Remuxed(crfty_core::RemuxCompletion::LiveRemux { .. })
                ),
                "unexpected outcome: {outcome:?}"
            );
            break;
        }
    }
    let output = directory.join("input_remuxed.mkv");
    assert_eq!(probe_codec(&tools.ffprobe, &output), "av1");
    assert_eq!(
        probe_video_packet_hashes(&tools.ffprobe, &input),
        probe_video_packet_hashes(&tools.ffprobe, &output)
    );
    assert_eq!(
        probe_stream_inventory(&tools.ffprobe, &input),
        probe_stream_inventory(&tools.ffprobe, &output)
    );
    engine.shutdown().expect("remux coordinator shutdown");
    fs::remove_dir_all(directory).expect("remove real-remux directory");
}

trait ExpectReport<T> {
    fn expect_report(
        self,
    ) -> crfty_engine::job::JobReport<JobTerminal<T>, crfty_engine::ab_av1::Telemetry>;
}

impl<T: Send + 'static> ExpectReport<T>
    for crfty_engine::job::JobHandle<JobTerminal<T>, crfty_engine::ab_av1::Telemetry>
{
    #[expect(clippy::expect_used, reason = "fixture setup")]
    fn expect_report(
        mut self,
    ) -> crfty_engine::job::JobReport<JobTerminal<T>, crfty_engine::ab_av1::Telemetry> {
        self.recv_report(Duration::from_secs(60))
            .expect("receive adapter report")
            .expect("adapter report deadline")
    }
}

#[expect(
    clippy::expect_used,
    reason = "explicit tool paths required by the ignored native contract"
)]
fn tools_from_environment() -> MediaTools {
    MediaTools {
        ab_av1: std::env::var_os("CRFTY_AB_AV1")
            .map(std::path::PathBuf::from)
            .expect("CRFTY_AB_AV1 is set"),
        ffmpeg: absolute_environment_path("CRFTY_FFMPEG"),
        ffprobe: absolute_environment_path("CRFTY_FFPROBE"),
    }
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn absolute_environment_path(name: &str) -> PathBuf {
    let path = PathBuf::from(env::var_os(name).expect("media tool environment variable"));
    assert!(
        path.is_absolute() && path.is_file(),
        "invalid {name}: {}",
        path.display()
    );
    path
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn generate_fixture(ffmpeg: &Path, output: &Path, duration: &str, size: &str) {
    let status = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .arg("-i")
        .arg(format!(
            "testsrc2=size={size}:rate={REAL_FIXTURE_FRAME_RATE}:duration={duration}"
        ))
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "sine=frequency={REAL_FIXTURE_AUDIO_FREQUENCY}:sample_rate={REAL_FIXTURE_AUDIO_SAMPLE_RATE}:duration={duration}"
        ))
        .args(["-c:v", "ffv1", "-c:a", "pcm_s16le"])
        .arg(output)
        .status()
        .expect("run fixture-generation ffmpeg");
    assert!(status.success(), "fixture generation failed: {status}");
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn generate_av1_mp4_fixture(ffmpeg: &Path, output: &Path) {
    let status = Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .arg("-i")
        .arg(format!(
            "testsrc2=size={REAL_COORDINATOR_FIXTURE_SIZE}:rate={REAL_FIXTURE_FRAME_RATE}:duration={REAL_COORDINATOR_FIXTURE_DURATION}"
        ))
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "sine=frequency={REAL_FIXTURE_AUDIO_FREQUENCY}:sample_rate={REAL_FIXTURE_AUDIO_SAMPLE_RATE}:duration={REAL_COORDINATOR_FIXTURE_DURATION}"
        ))
        .args([
            "-c:v",
            "libsvtav1",
            "-preset",
            REAL_FIXTURE_AV1_PRESET,
            "-crf",
            REAL_FIXTURE_AV1_CRF,
            "-c:a",
            "aac",
        ])
        .arg(output)
        .status()
        .expect("run AV1 fixture-generation ffmpeg");
    assert!(status.success(), "AV1 fixture generation failed: {status}");
}

fn real_engine_config(directory: &Path, tools: &MediaTools) -> EngineConfig {
    EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: crfty_engine::coordinator::ToolsConfig::Fixed(
            crfty_engine::coordinator::FixedTools {
                tools: crfty_core::LocatedTools {
                    ab_av1: (crfty_core::LocatedTool {
                        source: crfty_core::ToolSource::Environment,
                        path: tools.ab_av1.clone(),
                    })
                    .clone(),
                    ffmpeg: crfty_core::LocatedTool {
                        source: crfty_core::ToolSource::Environment,
                        path: tools.ffmpeg.clone(),
                    },
                    ffprobe: crfty_core::LocatedTool {
                        source: crfty_core::ToolSource::Environment,
                        path: tools.ffprobe.clone(),
                    },
                },
                revisions: crfty_core::ToolRevisions {
                    ab_av1: "real-contract".to_owned(),
                    ffmpeg: "real-contract".to_owned(),
                    encoder: "real-contract".to_owned(),
                },
                hardware_decoders: std::collections::BTreeSet::new(),
            },
        ),
        execution: ExecutionSettings {
            requested_target: REAL_CONTRACT_TARGET,
            fallback_floor: REAL_CONTRACT_TARGET,
            fallback_step: crfty_core::VMAF_FALLBACK_STEP,
            overwrite_existing: false,
            decode_preference: DecodePreference::SoftwareOnly,
            profile: AnalysisProfile {
                preset: REAL_CONTRACT_PRESET,
                max_encoded_percent_basis_points: REAL_CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS,
                samples: Some(REAL_CONTRACT_SAMPLE_COUNT),
                sample_duration_ms: REAL_CONTRACT_SAMPLE_DURATION_MS,
                thorough: false,
                metric: QualityMetric::Vmaf,
                decode_mode: DecodeMode::Software,
                ab_av1_revision: String::new(),
                ffmpeg_revision: String::new(),
                encoder_revision: String::new(),
            },
        },
    }
}

fn probe_video_packet_hashes(ffprobe: &Path, input: &Path) -> Vec<u8> {
    probe_output(
        ffprobe,
        input,
        &[
            "-select_streams",
            "v:0",
            "-show_packets",
            "-show_entries",
            "packet=data_hash",
            "-show_data_hash",
            "sha256",
            "-of",
            "json",
        ],
    )
}

fn probe_stream_inventory(ffprobe: &Path, input: &Path) -> Vec<u8> {
    probe_output(
        ffprobe,
        input,
        &[
            "-show_entries",
            "stream=codec_type,codec_name",
            "-of",
            "csv=p=0",
        ],
    )
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn probe_output(ffprobe: &Path, input: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new(ffprobe)
        .args(["-v", "error"])
        .args(arguments)
        .arg(input)
        .output()
        .expect("run contract ffprobe");
    assert!(
        output.status.success(),
        "contract probe failed: {}",
        output.status
    );
    output.stdout
}

fn search_request(input: &Path) -> SearchRequest {
    SearchRequest {
        background_cores: None,
        scratch: std::env::temp_dir(),
        input: input.to_owned(),
        target_vmaf: 80.0,
        max_encoded_percent: 500.0,
        preset: 12,
        samples: Some(1),
        sample_duration: Duration::from_secs(1),
        thorough: false,
        decode_mode: DecodeMode::Software,
    }
}

fn encode_request(input: &Path, output: &Path, crf: f32, preset: u8) -> EncodeRequest {
    EncodeRequest {
        input: input.to_owned(),
        output: output.to_owned(),
        crf,
        preset,
        decode_mode: DecodeMode::Software,
    }
}

fn wait_for_telemetry<T: Send + 'static>(
    job: &crfty_engine::job::JobHandle<JobTerminal<T>, crfty_engine::ab_av1::Telemetry>,
) {
    for _attempt in 0..6_000 {
        if job.latest_telemetry().is_some() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("real encode produced no telemetry");
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn probe_codec(ffprobe: &Path, input: &Path) -> String {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(input)
        .output()
        .expect("run output ffprobe");
    assert!(
        output.status.success(),
        "output probe failed: {}",
        output.status
    );
    String::from_utf8(output.stdout)
        .expect("ffprobe returned UTF-8")
        .trim()
        .to_owned()
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos()
}

fn lock_real_media_tests() -> MutexGuard<'static, ()> {
    REAL_MEDIA_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

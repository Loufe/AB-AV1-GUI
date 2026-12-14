#![forbid(unsafe_code)]

mod installed_desktop;
mod native_media;
pub mod scenario;

use std::{
    env,
    error::Error,
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{self, Command},
    thread,
    time::Duration,
};

use crfty_core::{
    AnalysisIntent, AnalysisProfile, DEFAULT_VMAF_TARGET, DecodeMode, DecodePreference,
    EncodeCompletion, ExecutionSettings, HardwareDecoder, ItemOutcome, MIN_VMAF_FALLBACK_TARGET,
    Operation, OutputTarget, OverwriteDecision, QualityMetric, QueueAddRequest, QueueItemId,
    SessionCommand, VMAF_FALLBACK_STEP,
};

use scenario::{Capability, ENCODED_MEDIA, MediaScenario, Probe, Render, Search};

const CONTRACT_PRESET: u8 = 12;
const CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS: u32 = 50_000;
const CONTRACT_SAMPLE_COUNT: u64 = 1;
const CONTRACT_SAMPLE_DURATION_MS: u64 = 1_000;
const CONTRACT_EXPECTED_FINISHED_ITEMS: u8 = 4;
const CONTRACT_EVENT_TIMEOUT: Duration = Duration::from_secs(10);
const NOISY_STDERR_BYTES: usize = 32 * 1024;
use crfty_engine::ab_av1::{
    AbAv1Runtime, EncodeRequest, FaultInjection, JobTerminal, SearchRequest, StartJobError,
};
use crfty_engine::coordinator::{EngineConfig, EngineRuntime, FixedTools, ToolsConfig};
use crfty_engine::tools::MediaTools;

/// Content identity hashes the bytes independently of the media scenario.
fn write_distinct_media(path: &Path, seed: u8) -> io::Result<()> {
    fs::write(path, vec![seed; 8192])
}

/// A one-element add batch with no enqueue facts: absent facts fail open, so
/// enqueue-time filtering is inert and claim-time policy stays the tier
/// under test.
fn add_one(
    input: &Path,
    operation: Operation,
    intent: AnalysisIntent,
    output_target: OutputTarget,
) -> Vec<QueueAddRequest> {
    vec![QueueAddRequest {
        input: input.to_path_buf(),
        path_hash: None,
        identity: None,
        timestamp_reliability: crfty_core::TimestampReliability::Unknown,
        operation,
        intent,
        output_target,
        overwrite: OverwriteDecision::FollowSettings,
    }]
}

fn fixed_tools(tools: MediaTools, hardware_decoders: &[HardwareDecoder]) -> ToolsConfig {
    ToolsConfig::Fixed(FixedTools {
        tools: crfty_core::LocatedTools {
            ab_av1: (crfty_core::LocatedTool {
                source: crfty_core::ToolSource::Environment,
                path: tools.ab_av1,
            })
            .clone(),
            ffmpeg: crfty_core::LocatedTool {
                source: crfty_core::ToolSource::Environment,
                path: tools.ffmpeg,
            },
            ffprobe: crfty_core::LocatedTool {
                source: crfty_core::ToolSource::Environment,
                path: tools.ffprobe,
            },
        },
        revisions: crfty_core::ToolRevisions {
            ab_av1: "contract".to_owned(),
            ffmpeg: "contract".to_owned(),
            encoder: "contract".to_owned(),
        },
        hardware_decoders: hardware_decoders.iter().copied().collect(),
    })
}

fn main() {
    if let Err(error) = dispatch() {
        eprintln!("{error}");
        process::exit(1);
    }
}

fn dispatch() -> Result<(), Box<dyn Error>> {
    let mut arguments = env::args_os();
    let _executable = arguments.next();
    if arguments.next().as_deref() == Some(OsString::from("heartbeat").as_os_str()) {
        let path = arguments
            .next()
            .map(PathBuf::from)
            .ok_or("heartbeat path is missing")?;
        if arguments.next().as_deref() == Some(OsString::from("closed").as_os_str()) {
            fs::write(path.with_extension("closed"), b"ready")?;
        }
        return heartbeat(&path);
    }

    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--relay-proof")
    {
        let marker =
            PathBuf::from(env::var_os("CRFTY_ROUTING_MARKER").ok_or("missing relay marker")?);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(marker)?;
        writeln!(file, "{:?}", env::args_os().skip(2).collect::<Vec<_>>())?;
        return Ok(());
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "crf-search")
    {
        return fake_ab_av1();
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--relay-exit")
    {
        println!("relay stdout");
        eprintln!("relay stderr");
        process::exit(37);
    }
    if env::args_os().any(|argument| {
        matches!(
            argument.to_str(),
            Some("-show_entries" | "-show_streams" | "-show_program_version")
        )
    }) {
        return fake_ffprobe();
    }
    if env::args_os()
        .nth(1)
        .is_some_and(|argument| argument.as_encoded_bytes().starts_with(b"-"))
    {
        return fake_ffmpeg();
    }

    let mut arguments = env::args_os();
    let _executable = arguments.next();
    match arguments.next().as_deref() {
        Some(argument) if argument == "run" => run_contract(arguments),
        Some(argument) if argument == "coordinate" => run_coordinator_contract(arguments),
        Some(argument) if argument == "installed-desktop" => installed_desktop::run(arguments),
        Some(argument) if argument == "source-continuity" => {
            run_source_continuity_contract(media_config(arguments)?)
        }
        Some(argument) if argument == "protect-input" => protect_input(media_config(arguments)?),
        Some(argument) if argument == "worker-attempt" => worker_attempt(media_config(arguments)?),
        Some(argument) if argument == "ladder" => run_ladder_contract(arguments),
        Some(argument) if argument == "cleanup-ladder" => run_cleanup_ladder_contract(arguments),
        Some(argument) if argument == "cli-case" => run_cli_case(arguments),
        _ => Err("expected: crfty-contract-fixture run INPUT OUTPUT-DIR FFMPEG FFPROBE".into()),
    }
}

fn fake_ffprobe() -> Result<(), Box<dyn Error>> {
    if env::args_os().any(|argument| argument == "-show_program_version") {
        let mut stdout = io::stdout().lock();
        stdout.write_all(
            br#"{"program_version": {"version": "fixture-8.1.2", "copyright": "fixture", "compiler_ident": "fixture", "configuration": ""}}"#,
        )?;
        stdout.write_all(b"\n")?;
        return Ok(());
    }
    let input = env::args_os()
        .next_back()
        .map(PathBuf::from)
        .ok_or("missing probe input")?;
    // Restricted Linux probes open a pinned descriptor for the same media.
    #[cfg(target_os = "linux")]
    let input = if input.starts_with("/proc") {
        fs::canonicalize(input)?
    } else {
        input
    };
    let scenario = scenario::load(&input)?.probe;
    match &scenario {
        Probe::RejectNoisy => {
            let mut stderr = io::stderr().lock();
            // Split the path at the retained tail's leading edge.
            let name = input.file_name().ok_or("missing probe file name")?;
            let message = format!("\nfixture rejected {}\n", name.display());
            let padding = 4096 - message.len() - 40;
            write!(
                stderr,
                "{}fixture rejection: {}{}{}",
                "x".repeat(100),
                input.display(),
                "x".repeat(padding),
                message,
            )?;
            process::exit(1);
        }
        Probe::Invalid => {
            writeln!(
                io::stderr().lock(),
                "broken metadata for {}",
                input.display()
            )?;
            io::stdout().write_all(b"not a probe document")?;
            return Ok(());
        }
        Probe::Oversized => {
            writeln!(
                io::stderr().lock(),
                "oversized metadata for {}",
                input.display()
            )?;
            io::stdout().write_all(&vec![b' '; 1024 * 1024 + 1])?;
            return Ok(());
        }
        Probe::Reject => return Err(format!("fixture rejected {}", input.display()).into()),
        Probe::WaitForSource(path) => {
            fs::File::open(&input)?.read_exact(&mut [0; 1])?;
            wait_for_source_read(path)?;
        }
        Probe::Append => fs::OpenOptions::new()
            .append(true)
            .open(&input)?
            .write_all(b"x")?,
        Probe::Link => fs::hard_link(&input, input.with_extension("link"))?,
        _ => {}
    }
    if matches!(scenario, Probe::Hang)
        || (matches!(scenario, Probe::HangAfterFirst) && probed_before(&input)?)
    {
        hang_with_heartbeat(&input.with_extension("heartbeat"))?;
    }
    let _concurrency = if matches!(scenario, Probe::Concurrent) {
        Some(fake_probe_concurrency_guard(&input)?)
    } else {
        None
    };
    const PROBE: &str = r#"{
        "streams": [{
            "index": 0,
            "codec_name": "h264",
            "codec_type": "video",
            "codec_tag_string": "[0][0][0][0]",
            "codec_tag": "0x0000",
            "r_frame_rate": "30/1",
            "avg_frame_rate": "30/1",
            "time_base": "1/1000",
            "width": 1280,
            "height": 720,
            "pix_fmt": "yuv420p",
            "disposition": {
                "default": 0,
                "dub": 0,
                "original": 0,
                "comment": 0,
                "lyrics": 0,
                "karaoke": 0,
                "forced": 0,
                "hearing_impaired": 0,
                "visual_impaired": 0,
                "clean_effects": 0,
                "attached_pic": 0,
                "timed_thumbnails": 0
            }
        }],
        "format": {
            "filename": "fixture.mkv",
            "nb_streams": 1,
            "nb_programs": 0,
            "format_name": "matroska",
            "format_long_name": "Matroska",
            "duration": "10",
            "size": "8192",
            "probe_score": 100
        }
    }"#;
    let format_name = if matches!(scenario, Probe::Mp4 | Probe::Av1Mp4) {
        "mov,mp4,m4a,3gp,3g2,mj2"
    } else {
        "matroska,webm"
    };
    let mut probe = PROBE.replace("matroska", format_name);
    if matches!(scenario, Probe::Av1 | Probe::Av1Mp4 | Probe::ShortAv1) || is_encoded_media(&input)?
    {
        probe = probe.replace("\"codec_name\": \"h264\"", "\"codec_name\": \"av1\"");
    }
    if matches!(scenario, Probe::ShortAv1) {
        probe = probe.replace("\"duration\": \"10\"", "\"duration\": \"2\"");
    } else if matches!(scenario, Probe::ExtraAudio) {
        probe = probe.replace(
            "}],",
            r#"}, {"index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2}],"#,
        );
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(probe.as_bytes())?;
    stdout.write_all(b"\n")?;
    if matches!(scenario, Probe::Count) {
        stdout.flush()?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(input.with_extension("probes"))?
            .write_all(b".")?;
    }
    Ok(())
}

struct ProbeConcurrencyGuard {
    marker: PathBuf,
}

impl Drop for ProbeConcurrencyGuard {
    fn drop(&mut self) {
        let _result = fs::remove_file(&self.marker);
    }
}

fn is_encoded_media(input: &Path) -> io::Result<bool> {
    // Bound inspection even when a fixture uses real media.
    let mut bytes = Vec::new();
    fs::File::open(input)?
        .take(ENCODED_MEDIA.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes == ENCODED_MEDIA)
}

fn fake_probe_concurrency_guard(input: &Path) -> Result<ProbeConcurrencyGuard, Box<dyn Error>> {
    let directory = input
        .parent()
        .ok_or("probe media has no parent directory")?;
    let marker = directory.join(format!(".scan-active-{}", process::id()));
    fs::write(&marker, b"active")?;
    let active = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".scan-active-")
        })
        .count();
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("scan-concurrency.log"))?;
    log.write_all(format!("{active}\n").as_bytes())?;
    thread::sleep(Duration::from_millis(100));
    Ok(ProbeConcurrencyGuard { marker })
}

fn run_coordinator_contract(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let input = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("input path is missing")?;
    let output_dir = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("output directory is missing")?;
    let tools = MediaTools {
        ab_av1: std::env::current_exe().unwrap_or_default(),
        ffmpeg: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffmpeg path is missing")?,
        ffprobe: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffprobe path is missing")?,
    };
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: output_dir.to_path_buf(),
        config_path: output_dir.join("config.json"),
        tools: fixed_tools(tools, &[]),
        execution: ExecutionSettings {
            requested_target: DEFAULT_VMAF_TARGET,
            fallback_floor: MIN_VMAF_FALLBACK_TARGET,
            fallback_step: VMAF_FALLBACK_STEP,
            overwrite_existing: false,
            decode_preference: DecodePreference::SoftwareOnly,
            profile: AnalysisProfile {
                preset: CONTRACT_PRESET,
                max_encoded_percent_basis_points: CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS,
                samples: Some(CONTRACT_SAMPLE_COUNT),
                sample_duration_ms: CONTRACT_SAMPLE_DURATION_MS,
                thorough: false,
                metric: QualityMetric::Vmaf,
                decode_mode: DecodeMode::Software,
                ab_av1_revision: String::new(),
                ffmpeg_revision: String::new(),
                encoder_revision: String::new(),
            },
        },
    })?;
    let _snapshot = engine.events.recv()?;
    // One item per path: the convert item owns input.mkv, so the analyze item
    // works a byte-identical copy — same content key, same record, and the
    // recorded analysis is still reused across the two paths.
    let analyze_input = output_dir.join("input-analyzed.mkv");
    fs::copy(&input, &analyze_input)?;
    engine.commands.queue_add_requests(add_one(
        &analyze_input,
        Operation::Analyze,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Replace,
    ))?;
    let incompatible_input = output_dir.join("incompatible-av1.mp4");
    write_distinct_media(&incompatible_input, 2)?;
    scenario::set(
        &incompatible_input,
        &MediaScenario {
            probe: Probe::Av1Mp4,
            remux: Render::Reject,
            ..MediaScenario::default()
        },
    )?;
    engine.commands.queue_add_requests(add_one(
        &incompatible_input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_must-fail".to_owned(),
        },
    ))?;
    engine.commands.queue_add_requests(add_one(
        &input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_coordinated".to_owned(),
        },
    ))?;
    let remux_input = output_dir.join("already-av1.mp4");
    write_distinct_media(&remux_input, 3)?;
    scenario::set(
        &remux_input,
        &MediaScenario {
            probe: Probe::Av1Mp4,
            ..MediaScenario::default()
        },
    )?;
    engine.commands.queue_add_requests(add_one(
        &remux_input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_remuxed".to_owned(),
        },
    ))?;
    engine.commands.submit_session(SessionCommand::Start)?;

    let mut finished = 0_u8;
    let mut searches = 0_u8;
    let mut prepared_with_reuse = 0_u8;
    let mut first_content = None;
    let mut content_changed = false;
    let mut first_profile = None;
    let mut profile_changed = false;
    let mut remuxed = 0_u8;
    let mut remux_failures = 0_u8;
    let mut encode_evidence = None;
    while finished < CONTRACT_EXPECTED_FINISHED_ITEMS {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemPrepared { spec, observation },
            ) => {
                if let Some(observation) = observation {
                    if let Some(first) = &first_content {
                        content_changed |= first != &observation.binding.content_key;
                    } else {
                        first_content = Some(observation.binding.content_key.clone());
                    }
                }
                if let Some(first) = &first_profile {
                    profile_changed |= first != &spec.execution.profile;
                } else {
                    first_profile = Some(spec.execution.profile.clone());
                }
                if spec.action.selected_analysis().is_some() {
                    prepared_with_reuse = prepared_with_reuse.saturating_add(1);
                }
                if matches!(spec.action, crfty_core::JobAction::Remux) {
                    remuxed = remuxed.saturating_add(1);
                }
            }
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::AnalysisRecorded { .. },
            ) => searches = searches.saturating_add(1),
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemFinished {
                    item_id, outcome, ..
                },
            ) => {
                if item_id == QueueItemId(3) {
                    let ItemOutcome::Converted(evidence) = &outcome else {
                        return Err(format!("coordinated encode failed: {outcome:?}").into());
                    };
                    encode_evidence = Some(evidence.clone());
                }
                if item_id == QueueItemId(2)
                    && matches!(&outcome, crfty_core::ItemOutcome::Failed { .. })
                {
                    remux_failures = remux_failures.saturating_add(1);
                }
                finished = finished.saturating_add(1);
            }
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::CommandRejected { reason },
            ) => return Err(format!("coordinator command rejected: {reason}").into()),
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::WorkerCrashed { message },
            )
            | crfty_engine::driver::DriverEvent::Fatal { message } => {
                return Err(format!("coordinator worker failed: {message}").into());
            }
            _ => {}
        }
    }
    if searches != 1 {
        return Err(format!(
            "analysis reuse expected one search, observed {searches}; prepared reuse count {prepared_with_reuse}; content changed {content_changed}; profile changed {profile_changed}"
        )
        .into());
    }
    let expected_encode_evidence = EncodeCompletion::LiveEncode {
        input_size: 8192,
        output_size: 4096,
        encode_decode: DecodeMode::Software,
    };
    if encode_evidence != Some(expected_encode_evidence) {
        return Err(format!(
            "coordinated encode did not use settled artifact sizes: {encode_evidence:?}"
        )
        .into());
    }
    if remuxed != 2
        || !remux_input
            .with_file_name("already-av1_remuxed.mkv")
            .exists()
    {
        return Err("coordinator did not complete the typed remux job".into());
    }
    if remux_failures != 1 || output_dir.join("incompatible-av1_must-fail.mkv").exists() {
        return Err("failed remux did not remain a terminal lossless failure".into());
    }
    let expected = input.with_file_name("input_coordinated.mkv");
    if !expected.exists() {
        return Err(format!("coordinator did not promote {}", expected.display()).into());
    }
    wait_for_idle(&engine.events)?;
    // Re-converting content that already carries a Converted verdict needs
    // the Refresh escape hatch — ReuseIfFresh would skip it as a duplicate.
    scenario::set(
        &input,
        &MediaScenario {
            encode: Render::Hang,
            ..MediaScenario::default()
        },
    )?;
    engine.commands.queue_add_requests(add_one(
        &input,
        Operation::Convert,
        AnalysisIntent::Refresh,
        OutputTarget::Suffix {
            suffix: "_cancelled".to_owned(),
        },
    ))?;
    engine.commands.submit_session(SessionCommand::Start)?;
    wait_for_encoding(&engine)?;
    engine.commands.submit_session(SessionCommand::ForceStop)?;
    wait_for_stopped(&engine)?;
    if input.with_file_name("input_cancelled.mkv").exists() {
        return Err("force-stopped coordinator promoted an output".into());
    }
    let partial_remains = fs::read_dir(&output_dir)?.any(|entry| {
        entry.ok().is_some_and(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "part")
        })
    });
    if partial_remains {
        return Err("force-stopped coordinator left a staging file".into());
    }
    wait_for_idle(&engine.events)?;
    detach_during_encode(engine, &output_dir)
}

fn detach_during_encode(engine: EngineRuntime, directory: &Path) -> Result<(), Box<dyn Error>> {
    let input = directory.join("detach-during-encode.mkv");
    write_distinct_media(&input, 47)?;
    scenario::set(
        &input,
        &MediaScenario {
            encode: Render::WaitForSource,
            ..MediaScenario::default()
        },
    )?;
    let (owner, connection) = engine.into_parts();
    let host = connection.commands.clone();
    let converted = host.read_statistics(0)?.converted_files;
    host.queue_add_requests(add_one(
        &input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_published".to_owned(),
        },
    ))?;
    host.submit_session(SessionCommand::Start)?;

    // The supervised encoder cannot finish until the only subscriber has gone.
    wait_for_file(&input.with_extension("opened"))?;
    drop(connection);
    fs::write(input.with_extension("read"), b"read")?;
    let deadline = std::time::Instant::now() + CONTRACT_EVENT_TIMEOUT;
    while host.read_statistics(0)?.converted_files == converted {
        if std::time::Instant::now() >= deadline {
            return Err("detached encode did not commit".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        directory
            .join("detach-during-encode_published.mkv")
            .is_file()
    );
    owner.shutdown()?;
    Ok(())
}

/// Proves both hardware→software retry ladders end to end against the fake
/// tools: a search that fails under hardware decode records a
/// software-profile analysis under the widened gate, and a reused
/// hardware-profile analysis whose full encode fails under hardware restages
/// the still-Started transaction and completes with software-decode evidence.
fn run_ladder_contract(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let input = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("input path is missing")?;
    let output_dir = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("output directory is missing")?;
    let tools = MediaTools {
        ab_av1: std::env::current_exe().unwrap_or_default(),
        ffmpeg: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffmpeg path is missing")?,
        ffprobe: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffprobe path is missing")?,
    };
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: output_dir.to_path_buf(),
        config_path: output_dir.join("ladder-config.json"),
        tools: fixed_tools(tools, &[HardwareDecoder::H264Cuvid]),
        execution: ExecutionSettings {
            requested_target: DEFAULT_VMAF_TARGET,
            fallback_floor: MIN_VMAF_FALLBACK_TARGET,
            fallback_step: VMAF_FALLBACK_STEP,
            overwrite_existing: false,
            decode_preference: DecodePreference::HardwarePreferred,
            profile: AnalysisProfile {
                preset: CONTRACT_PRESET,
                max_encoded_percent_basis_points: CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS,
                samples: Some(CONTRACT_SAMPLE_COUNT),
                sample_duration_ms: CONTRACT_SAMPLE_DURATION_MS,
                thorough: false,
                metric: QualityMetric::Vmaf,
                decode_mode: DecodeMode::Software,
                ab_av1_revision: String::new(),
                ffmpeg_revision: String::new(),
                encoder_revision: String::new(),
            },
        },
    })?;
    let _snapshot = engine.events.recv()?;
    // Distinct content: item 1's conversion writes a Converted verdict for
    // its content, which must not shadow items 2 and 3.
    let search_input = output_dir.join("search-ladder.mkv");
    write_distinct_media(&search_input, 2)?;
    scenario::set(
        &search_input,
        &MediaScenario {
            search: Search::RejectHardware,
            ..MediaScenario::default()
        },
    )?;
    let encode_input = output_dir.join("encode-ladder.mkv");
    fs::copy(&input, &encode_input)?;
    scenario::set(
        &encode_input,
        &MediaScenario {
            encode: Render::RejectHardware,
            ..MediaScenario::default()
        },
    )?;
    // Items 2 and 3 must share content (the analysis reuse under test) but
    // one item per path forces the analyze onto its own byte-identical copy.
    let analyze_input = output_dir.join("analyze-ladder.mkv");
    fs::copy(&input, &analyze_input)?;
    // 1: the hardware search fails; the ladder records a software analysis
    //    and the encode runs software from the start.
    engine.commands.queue_add_requests(add_one(
        &search_input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_sw".to_owned(),
        },
    ))?;
    // 2: the hardware search succeeds (same content, sample encodes pass) and
    //    records a hardware-profile analysis. Same content as item 3 but a
    //    distinct path — one item per path.
    engine.commands.queue_add_requests(add_one(
        &analyze_input,
        Operation::Analyze,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Replace,
    ))?;
    // 3: reuses that hardware analysis; the full staging encode fails under
    //    hardware and retries in place with software.
    engine.commands.queue_add_requests(add_one(
        &encode_input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Suffix {
            suffix: "_hw".to_owned(),
        },
    ))?;
    engine.commands.submit_session(SessionCommand::Start)?;

    let hardware = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);
    let mut finished = 0_u8;
    let mut prepared_decodes = Vec::new();
    let mut reused_analyses = 0_u8;
    let mut recorded_decodes = Vec::new();
    // A repeated StagingCreated for the same run is the encode retry's
    // restage.
    let mut stagings: std::collections::BTreeMap<crfty_core::RunId, u8> =
        std::collections::BTreeMap::new();
    let mut restages = 0_u8;
    let mut outcomes = Vec::new();
    while finished < 3 {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemPrepared { spec, .. },
            ) => {
                prepared_decodes.push(spec.execution.profile.decode_mode);
                if spec.action.selected_analysis().is_some() {
                    reused_analyses = reused_analyses.saturating_add(1);
                }
            }
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::AnalysisRecorded { result, .. },
            ) => recorded_decodes.push(result.profile.decode_mode),
            crfty_engine::driver::DriverEvent::Durable(crfty_core::DurableDelta::Output(
                crfty_core::OutputDelta::StagingCreated { run_id, .. },
            )) => {
                let count = stagings.entry(run_id).or_insert(0);
                *count = count.saturating_add(1);
                if *count > 1 {
                    restages = restages.saturating_add(1);
                }
            }
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemFinished {
                    item_id, outcome, ..
                },
            ) => {
                outcomes.push((item_id, outcome));
                finished = finished.saturating_add(1);
            }
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::CommandRejected { reason },
            ) => return Err(format!("ladder command rejected: {reason}").into()),
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::WorkerCrashed { message },
            )
            | crfty_engine::driver::DriverEvent::Fatal { message } => {
                return Err(format!("ladder worker failed: {message}").into());
            }
            _ => {}
        }
    }
    if prepared_decodes != vec![hardware, hardware, hardware] {
        return Err(
            format!("ladder specs were not hardware-prepared: {prepared_decodes:?}").into(),
        );
    }
    if reused_analyses != 1 {
        return Err(format!(
            "the hardware analysis was not reused exactly once: {reused_analyses}"
        )
        .into());
    }
    if recorded_decodes != vec![DecodeMode::Software, hardware] {
        return Err(format!(
            "recorded analyses have the wrong decode provenance: {recorded_decodes:?}"
        )
        .into());
    }
    if restages != 1 {
        return Err(format!("expected exactly one staging restage, observed {restages}").into());
    }
    let software_encodes = outcomes
        .iter()
        .filter(|(item_id, outcome)| {
            (*item_id == QueueItemId(1) || *item_id == QueueItemId(3))
                && matches!(
                    outcome,
                    ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                        encode_decode: DecodeMode::Software,
                        ..
                    })
                )
        })
        .count();
    let analyzed = outcomes
        .iter()
        .any(|(item_id, outcome)| *item_id == QueueItemId(2) && *outcome == ItemOutcome::Analyzed);
    if software_encodes != 2 || !analyzed {
        return Err(format!("ladder outcomes are wrong: {outcomes:?}").into());
    }
    if !output_dir.join("search-ladder_sw.mkv").exists()
        || !output_dir.join("encode-ladder_hw.mkv").exists()
    {
        return Err("ladder encodes did not promote their outputs".into());
    }
    engine.shutdown()?;
    Ok(())
}

fn wait_for_idle(
    events: &std::sync::mpsc::Receiver<crfty_engine::driver::DriverEvent>,
) -> Result<(), Box<dyn Error>> {
    loop {
        match events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::SessionChanged(crfty_core::SessionState::Idle),
            ) => return Ok(()),
            crfty_engine::driver::DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
}

fn wait_for_encoding(engine: &EngineRuntime) -> Result<(), Box<dyn Error>> {
    loop {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::Telemetry(crfty_core::Telemetry {
                    phase: crfty_core::JobPhase::Encoding,
                    ..
                }),
            ) => return Ok(()),
            crfty_engine::driver::DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
}

fn wait_for_stopped(engine: &EngineRuntime) -> Result<(), Box<dyn Error>> {
    loop {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemFinished {
                    outcome: crfty_core::ItemOutcome::Stopped,
                    ..
                },
            ) => return Ok(()),
            crfty_engine::driver::DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
}

fn wait_for_source_read(input: &Path) -> Result<(), Box<dyn Error>> {
    let mut source = fs::File::open(input)?;
    fs::write(input.with_extension("opened"), b"opened")?;
    wait_for_file(&input.with_extension("read"))?;
    source.read_exact(&mut [0; 1])?;
    Ok(())
}

fn media_config(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<EngineConfig, Box<dyn Error>> {
    let directory = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("missing data directory")?;
    let ffmpeg = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("missing ffmpeg")?;
    let ffprobe = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("missing ffprobe")?;
    Ok(EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: fixed_tools(
            MediaTools {
                ab_av1: env::current_exe()?,
                ffmpeg,
                ffprobe,
            },
            &[HardwareDecoder::H264Cuvid],
        ),
        execution: ExecutionSettings::production(AnalysisProfile::production(), false),
    })
}

fn protect_input(config: EngineConfig) -> Result<(), Box<dyn Error>> {
    use crfty_core::{DurableDelta, FailureKind};
    use crfty_engine::driver::DriverEvent;

    let original = config.data_dir.join("film.mp4");
    let queued = original.with_extension("mkv");
    write_distinct_media(&original, 1)?;
    write_distinct_media(&queued, 2)?;
    let engine = EngineRuntime::start(config)?;
    let requests = [
        (original.clone(), Operation::Convert),
        (queued.clone(), Operation::Analyze),
    ]
    .map(|(input, operation)| QueueAddRequest {
        input,
        path_hash: None,
        identity: None,
        timestamp_reliability: crfty_core::TimestampReliability::Unknown,
        operation,
        intent: AnalysisIntent::Refresh,
        output_target: OutputTarget::Replace,
        overwrite: OverwriteDecision::Allow,
    });
    engine.commands.queue_add_requests(requests.into())?;
    engine.commands.submit_session(SessionCommand::Start)?;
    let mut outcomes = Vec::new();
    loop {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            DriverEvent::Durable(DurableDelta::ItemFinished { outcome, .. }) => {
                outcomes.push(outcome)
            }
            DriverEvent::Ephemeral(crfty_core::EphemeralDelta::SessionChanged(
                crfty_core::SessionState::Idle,
            )) => break,
            DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
    engine.shutdown()?;
    if fs::read(&queued)? != vec![2; 8192] || fs::read(&original)? != vec![1; 8192] {
        return Err("replacement modified a protected input".into());
    }
    if !matches!(outcomes.as_slice(), [ItemOutcome::Failed(failure), ItemOutcome::Analyzed] if failure.kind == FailureKind::OutputPrepare)
    {
        return Err(format!("unexpected conflict outcomes: {outcomes:?}").into());
    }
    Ok(())
}

fn run_source_continuity_contract(config: EngineConfig) -> Result<(), Box<dyn Error>> {
    use crfty_core::{
        Crf, DurableDelta, FailureKind, JobProgress, OutputDelta, QualityScore, QualityTarget,
        RetainedLocation, SearchTrial, SourceAssessment,
    };
    use crfty_engine::driver::DriverEvent;

    let directory = &config.data_dir;
    let (owner, mut engine) = EngineRuntime::start(config.clone())?.into_parts();
    let mut retained_runs = Vec::new();
    let mut interrupted_search = None;
    let cases = [
        (
            "change-during-search.mkv",
            0,
            None,
            MediaScenario {
                search: Search::SourceChangesOnFallback,
                ..MediaScenario::default()
            },
        ),
        (
            "change-during-encode.mkv",
            1,
            Some(RetainedLocation::Staging),
            MediaScenario {
                encode: Render::WaitForSource,
                ..MediaScenario::default()
            },
        ),
        (
            "change-during-remux-already-av1.mp4",
            0,
            Some(RetainedLocation::Staging),
            MediaScenario {
                probe: Probe::Av1Mp4,
                remux: Render::WaitForSource,
                ..MediaScenario::default()
            },
        ),
        (
            "change-before-software-retry.mkv",
            1,
            None,
            MediaScenario {
                encode: Render::RejectHardwareAfterSourceRead,
                ..MediaScenario::default()
            },
        ),
        (
            "change-after-promotion.mp4",
            1,
            Some(RetainedLocation::Destination),
            MediaScenario::default(),
        ),
    ];
    for (seed, (name, expected_analyses, retained_location, scenario)) in (1_u8..).zip(cases) {
        let search_case = scenario.search == Search::SourceChangesOnFallback;
        let software_retry_case = scenario.encode == Render::RejectHardwareAfterSourceRead;
        let promoted = retained_location == Some(RetainedLocation::Destination);
        let fallback_target = QualityTarget(DEFAULT_VMAF_TARGET.0 - VMAF_FALLBACK_STEP);
        let input = directory.join(name);
        let output_target = if promoted {
            OutputTarget::Replace
        } else {
            OutputTarget::Suffix {
                suffix: "_converted".to_owned(),
            }
        };
        write_distinct_media(&input, seed)?;
        scenario::set(&input, &scenario)?;
        if promoted {
            scenario::set(
                &input.with_extension("mkv"),
                &MediaScenario {
                    probe: Probe::WaitForSource(input.clone()),
                    ..MediaScenario::default()
                },
            )?;
        }
        engine.commands.queue_add_requests(add_one(
            &input,
            Operation::Convert,
            AnalysisIntent::Refresh,
            output_target,
        ))?;
        engine.commands.submit_session(SessionCommand::Start)?;
        if search_case {
            let (started_at, _) = wait_for_search_progress(&engine, DEFAULT_VMAF_TARGET, false)?;
            if !engine.reconnect_events()? {
                return Err("the desktop could not reconnect during a silent first trial".into());
            }
            let DriverEvent::ViewSnapshot(snapshot) =
                engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)?
            else {
                return Err("the desktop received no reconnect snapshot".into());
            };
            let Some(JobProgress::Search {
                target,
                started_at: reconnected,
                last_trial: None,
            }) = snapshot
                .telemetry
                .values()
                .next()
                .map(|update| &update.progress)
            else {
                return Err("the reconnect snapshot lost the active search".into());
            };
            assert_eq!((*target, *reconnected), (DEFAULT_VMAF_TARGET, started_at));

            fs::write(input.with_extension("start-trial"), b"continue")?;
            let (still_started, trial) =
                wait_for_search_progress(&engine, DEFAULT_VMAF_TARGET, true)?;
            assert_eq!(still_started, started_at);
            assert_eq!(
                trial,
                Some(SearchTrial {
                    completed: 1,
                    crf: Crf(34_250),
                    vmaf: QualityScore(9_400)
                })
            );

            fs::write(input.with_extension("finish-trial"), b"continue")?;
            let (fallback_started, _) = wait_for_search_progress(&engine, fallback_target, false)?;
            assert_eq!(fallback_started, started_at);
        }
        let opened = input.with_extension("opened");
        let previous_size = fs::metadata(&input)?.len();
        let mut mutation = None;
        let mut analysis_records = 0;
        let mut preparations = 0;
        // Reaching the final probe can require several child launches. Only the
        // child's open marker authorizes mutation, even on a slow runner.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let (run_id, changed_size) = loop {
            if mutation.is_none() && opened.try_exists()? {
                if promoted {
                    assert_eq!(fs::read(input.with_extension("mkv"))?, ENCODED_MEDIA);
                }
                fs::OpenOptions::new()
                    .append(true)
                    .open(&input)?
                    .write_all(b"external write")?;
                let size = fs::metadata(&input)?.len();
                if size <= previous_size {
                    return Err("fixture did not change the source".into());
                }
                mutation = Some(size);
                fs::write(input.with_extension("read"), b"read")?;
            }
            let event = if mutation.is_some() {
                engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)?
            } else {
                if std::time::Instant::now() >= deadline {
                    return Err(format!("child did not open {name} for the mutation").into());
                }
                match engine.events.recv_timeout(Duration::from_millis(10)) {
                    Ok(event) => event,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(error) => return Err(error.into()),
                }
            };
            match event {
                DriverEvent::Durable(DurableDelta::ItemPrepared { .. }) => preparations += 1,
                DriverEvent::Durable(DurableDelta::AnalysisRecorded { .. }) => {
                    analysis_records += 1;
                }
                DriverEvent::Durable(DurableDelta::ItemFinished {
                    run_id, outcome, ..
                }) => {
                    let Some(changed_size) = mutation else {
                        return Err(format!("{name} finished before mutation: {outcome:?}").into());
                    };
                    let ItemOutcome::Failed(facts) = outcome else {
                        return Err(format!("unexpected terminal outcome for {name}").into());
                    };
                    if facts.kind
                        != (FailureKind::SourceConflict {
                            assessment: SourceAssessment::PropertiesChanged,
                        })
                    {
                        return Err(format!("unexpected failure kind for {name}").into());
                    }
                    if software_retry_case {
                        assert!(
                            facts
                                .message
                                .contains("before retrying with software decode")
                        );
                        assert_eq!(preparations, 1, "retry must use the prepared job");
                        assert!(!input.with_extension("software").exists());
                    }
                    match (search_case, facts.unqualified_search) {
                        (true, Some(search)) => {
                            let [first, fallback] = search.attempts.as_slice() else {
                                return Err("expected two unqualified search attempts".into());
                            };
                            if first.target != DEFAULT_VMAF_TARGET
                                || fallback.target != fallback_target
                                || first.last_measurement.is_none()
                                || fallback.last_measurement.is_none()
                            {
                                return Err("unqualified search lost its measured attempts".into());
                            }
                            assert_eq!(
                                facts.message,
                                "The source's file size changed during quality search. Stopped before encoding. Retry once the file is stable."
                            );
                            assert!(facts.diagnostic.as_str().contains(&format!(
                                "File size: {previous_size} bytes → {changed_size} bytes"
                            )));
                            interrupted_search = Some((run_id, search));
                        }
                        (false, None) => {}
                        _ => {
                            return Err("unqualified evidence was assigned to the wrong run".into());
                        }
                    }
                    break (run_id, changed_size);
                }
                DriverEvent::Durable(DurableDelta::Output(_)) if search_case => {
                    return Err(
                        "encoding reached output staging after a search source change".into(),
                    );
                }
                DriverEvent::Durable(DurableDelta::Output(OutputDelta::RetireOriginalIntent {
                    ..
                })) if promoted => {
                    return Err("a changed original was authorized for retirement".into());
                }
                DriverEvent::Fatal { message } => return Err(message.into()),
                _ => {}
            }
        };
        if analysis_records != expected_analyses {
            return Err("only the unaffected search may publish reusable evidence".into());
        }
        if let Some(location) = retained_location {
            retained_runs.push((run_id, expected_analyses > 0, location, changed_size));
        }
        wait_for_idle(&engine.events)?;
    }
    owner.shutdown()?;

    let restarted = EngineRuntime::start(config)?;
    let DriverEvent::Snapshot(snapshot) = restarted.events.recv()? else {
        return Err("missing recovered snapshot".into());
    };
    let compacted_bytes = crfty_core::encode_snapshot(
        "fixture",
        crfty_core::UnixMillis(10),
        crfty_core::JournalSequence(1),
        &snapshot.durable,
    )?;
    let compacted = crfty_core::replay(&compacted_bytes);
    if compacted.corruption.is_some() {
        return Err("compacted output records are invalid".into());
    }
    let (search_run, evidence) = interrupted_search.ok_or("missing interrupted search")?;
    for state in [&snapshot.durable, &compacted.state] {
        let run = state
            .conversion_runs
            .get(&search_run)
            .ok_or("missing search run")?;
        let Some(ItemOutcome::Failed(facts)) = run.outcome() else {
            return Err("search conflict did not survive replay".into());
        };
        if facts.unqualified_search.as_deref() != Some(evidence.as_ref())
            || run.analysis.is_some()
            || state.outputs.contains_key(&search_run)
        {
            return Err("replay changed rejected search evidence or qualified it".into());
        }
    }
    for (run_id, has_analysis, location, changed_size) in retained_runs {
        for state in [&snapshot.durable, &compacted.state] {
            assert_retained_source_conflict(state, run_id, has_analysis, location, changed_size)?;
        }
    }
    restarted.shutdown()?;
    Ok(())
}

fn wait_for_search_progress(
    engine: &crfty_engine::coordinator::EngineConnection,
    expected_target: crfty_core::QualityTarget,
    trial_completed: bool,
) -> Result<(std::time::Instant, Option<crfty_core::SearchTrial>), Box<dyn Error>> {
    use crfty_core::{DurableDelta, EphemeralDelta, JobProgress};
    use crfty_engine::driver::DriverEvent;

    loop {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update)) => {
                if let JobProgress::Search {
                    target,
                    started_at,
                    last_trial,
                } = update.progress
                    && target == expected_target
                    && last_trial.is_some() == trial_completed
                {
                    assert_eq!(update.phase, crfty_core::JobPhase::Analyzing);
                    assert!(update.fps_centi.is_none() && update.eta_ms.is_none());
                    return Ok((started_at, last_trial));
                }
            }
            DriverEvent::Durable(
                DurableDelta::AnalysisRecorded { .. } | DurableDelta::ItemFinished { .. },
            ) => {
                return Err(format!(
                    "search finished before reporting progress for {expected_target:?}"
                )
                .into());
            }
            DriverEvent::Fatal { message } => return Err(message.into()),
            _ => {}
        }
    }
}

fn assert_retained_source_conflict(
    state: &crfty_core::DurableState,
    run_id: crfty_core::RunId,
    has_analysis: bool,
    location: crfty_core::RetainedLocation,
    changed_size: u64,
) -> Result<(), Box<dyn Error>> {
    use crfty_core::{FailureKind, OutputState, RetainedLocation, SourceAssessment};

    let transaction = state.outputs.get(&run_id).ok_or("missing output ledger")?;
    let retained = transaction
        .retained_path()
        .ok_or("verified output was not retained")?;
    let OutputState::Retained { artifact } = &transaction.state else {
        return Err("verified output is missing from the ledger".into());
    };
    assert_eq!(artifact.assessment, SourceAssessment::PropertiesChanged);
    assert_eq!(artifact.identity.destructive.size, 4096);
    assert_eq!(artifact.location, location);
    assert_eq!(fs::read(retained)?, ENCODED_MEDIA);
    assert_eq!(fs::metadata(&transaction.input)?.len(), changed_size);
    match location {
        RetainedLocation::Staging => assert!(!transaction.final_path.exists()),
        RetainedLocation::Destination => assert!(!transaction.staging.exists()),
    }
    let run = state
        .conversion_runs
        .get(&run_id)
        .ok_or("missing conversion run")?;
    let Some(ItemOutcome::Failed(facts)) = run.outcome() else {
        return Err("source conflict did not survive replay".into());
    };
    assert_eq!(
        facts.kind,
        FailureKind::SourceConflict {
            assessment: SourceAssessment::PropertiesChanged,
        }
    );
    if run.analysis.is_some() != has_analysis
        || run.output_content_key(state.outputs.get(&run_id)).is_some()
    {
        return Err(
            "the failed encode must keep its qualified search and produce no verdict".into(),
        );
    }
    let record = run
        .spec
        .content_key()
        .and_then(|key| state.records.get(key));
    if record.is_none_or(|record| record.verdict.is_some()) {
        return Err(
            "source conflict did not preserve the original undecided content record".into(),
        );
    }
    let observation = crfty_core::observations(state)
        .into_iter()
        .find(|entry| entry.run_id == run_id)
        .ok_or("missing source-conflict observation")?;
    let observation = crfty_core::Observation::Native(Box::new(observation));
    let facts = crfty_core::HistoryBrowseFacts::of(&observation);
    assert_eq!(
        crfty_core::HistoryOutcome::of(&observation),
        crfty_core::HistoryOutcome::Failed
    );
    assert_eq!((facts.before, facts.after), (None, None));
    Ok(())
}

fn fake_ffmpeg() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if arguments.iter().any(|argument| argument == "lavfi") {
        return fake_capability_probe(&arguments);
    }
    // Hardware decoder availability probe (`-h decoder=NAME`): only
    // h264_cuvid is "installed" on this fixture machine.
    if let Some(decoder) = arguments
        .iter()
        .find_map(|argument| argument.to_str()?.strip_prefix("decoder="))
    {
        return if decoder == "h264_cuvid" {
            Ok(())
        } else {
            Err("fixture decoder is not available".into())
        };
    }
    let structured_remux = arguments.windows(2).any(|pair| {
        pair.first().is_some_and(|argument| argument == "-progress")
            && pair.get(1).is_some_and(|argument| argument == "pipe:1")
    }) && arguments.windows(2).any(|pair| {
        pair.first().is_some_and(|argument| argument == "-c")
            && pair.get(1).is_some_and(|argument| argument == "copy")
    });
    if structured_remux && !arguments.iter().any(|argument| argument == "libsvtav1") {
        return fake_remux(&arguments);
    }
    let scoring = arguments
        .iter()
        .any(|argument| argument.to_string_lossy().contains("libvmaf"));
    if scoring {
        emit_progress()?;
        eprintln!("[Parsed_libvmaf_0] VMAF score: 95.000000");
        return Ok(());
    }
    let input = argument_value(&arguments, "-i")
        .map(Path::new)
        .ok_or("missing encode input")?;
    let output = arguments
        .last()
        .map(PathBuf::from)
        .ok_or("missing encode output")?;
    let source = scenario::load(input)?;
    let render = render_scenario(source.encode, scenario::load(&output)?.encode);
    let hardware = arguments.iter().any(|argument| argument == "h264_cuvid");
    match render {
        Render::RejectHardware if hardware => return Err("fixture hardware decode failure".into()),
        Render::RejectHardwareAfterSourceRead if hardware => {
            wait_for_source_read(input)?;
            return Err("fixture hardware decoder failed".into());
        }
        Render::RejectHardwareAfterSourceRead => {
            fs::write(input.with_extension("software"), b"unexpected retry")?;
        }
        Render::WaitForSource => wait_for_source_read(input)?,
        _ => {}
    }

    if output != Path::new("-") {
        write_encoded_media(&output, source.staged_probe)?;
    }
    emit_progress()?;
    thread::sleep(Duration::from_millis(50));
    hang_render(render, &output)?;

    println!("frame=30\nfps=2\nout_time_us=10000000\nprogress=end");
    eprintln!(
        "video:1KiB audio:2KiB subtitle:0KiB other streams:1KiB global headers:0KiB muxing overhead: 0.0%"
    );
    Ok(())
}

fn argument_value<'a>(arguments: &'a [OsString], name: &str) -> Option<&'a OsString> {
    arguments.windows(2).find_map(|pair| {
        pair.first().filter(|argument| *argument == name)?;
        pair.get(1)
    })
}

fn fixture_tool_directory() -> io::Result<PathBuf> {
    // Keep the directory of the invoked alias, including when it is a symlink.
    let executable = env::args_os().next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "fixture executable is missing")
    })?;
    Path::new(&executable)
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "fixture executable has no directory",
            )
        })
}

/// Capability probes use synthetic lavfi inputs and a tool-scoped scenario.
fn fake_capability_probe(arguments: &[OsString]) -> Result<(), Box<dyn Error>> {
    let directory = fixture_tool_directory()?;
    let capability = scenario::load_capability(&directory)?;
    let targets_encoder = arguments.iter().any(|argument| argument == "libsvtav1");
    if targets_encoder {
        match capability {
            Capability::HangEncoder => {
                return hang_with_heartbeat(
                    &scenario::capability_path(&directory).with_extension("heartbeat"),
                );
            }
            Capability::MissingEncoder => {
                return Err("fixture: libsvtav1 is not available in this build".into());
            }
            _ => {}
        }
    }
    if let Some(output) = arguments
        .last()
        .map(Path::new)
        .filter(|path| *path != Path::new("-"))
    {
        fs::write(output, ENCODED_MEDIA)?;
        if matches!(capability, Capability::HangSearch) {
            scenario::set(
                output,
                &MediaScenario {
                    search: Search::ProbeCapability,
                    ..MediaScenario::default()
                },
            )?;
        }
    }
    Ok(())
}

fn render_scenario(source: Render, output: Render) -> Render {
    if output == Render::Pass {
        source
    } else {
        output
    }
}

fn write_encoded_media(output: &Path, probe: Probe) -> io::Result<()> {
    fs::write(output, ENCODED_MEDIA)?;
    if !matches!(probe, Probe::Pass) {
        scenario::set(
            output,
            &MediaScenario {
                probe,
                ..MediaScenario::default()
            },
        )?;
    }
    Ok(())
}

fn hang_render(render: Render, output: &Path) -> Result<(), Box<dyn Error>> {
    match render {
        Render::HangWithDescendant => hang_with_heartbeat(&output.with_extension("heartbeat")),
        Render::Hang => {
            thread::sleep(Duration::from_secs(30));
            Err("render cancellation did not arrive".into())
        }
        _ => Ok(()),
    }
}

fn fake_remux(arguments: &[OsString]) -> Result<(), Box<dyn Error>> {
    let input = argument_value(arguments, "-i")
        .map(Path::new)
        .ok_or("remux input argument is missing")?;
    let output = arguments
        .last()
        .map(Path::new)
        .ok_or("remux output argument is missing")?;
    let source = scenario::load(input)?;
    let render = render_scenario(source.remux, scenario::load(output)?.remux);
    match render {
        Render::WaitForSource => wait_for_source_read(input)?,
        Render::Reject | Render::RejectNoisy => {
            if render == Render::RejectNoisy {
                eprintln!("{}", "x".repeat(NOISY_STDERR_BYTES));
            }
            eprintln!("fixture container rejected an incompatible stream");
            return Err("fixture remux failed".into());
        }
        _ => {}
    }
    write_encoded_media(output, source.staged_probe)?;
    println!("out_time_us=1000000");
    println!("progress=continue");
    io::stdout().flush()?;
    hang_render(render, output)?;

    println!("out_time_us=2000000");
    println!("progress=end");
    io::stdout().flush()?;
    Ok(())
}

fn emit_progress() -> Result<(), Box<dyn Error>> {
    eprint!(
        "frame=    1 fps= 2 q=40.0 size=       1kB time=00:00:01.00 bitrate=8.0kbits/s speed=1x    \r"
    );
    println!("frame=1\nfps=2\nout_time_us=1000000\nprogress=continue");
    io::stdout().flush()?;
    Ok(())
}

fn heartbeat(path: &Path) -> Result<(), Box<dyn Error>> {
    // Termination can land between truncation and a write. Keep every completed beat.
    let mut marker = fs::File::create(path)?;
    loop {
        marker.write_all(b".")?;
        thread::sleep(Duration::from_millis(20));
    }
}

fn run_contract(mut arguments: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let input = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("input path is missing")?;
    let output_dir = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("output directory is missing")?;
    let tools = MediaTools {
        ab_av1: std::env::current_exe().unwrap_or_default(),
        ffmpeg: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffmpeg path is missing")?,
        ffprobe: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffprobe path is missing")?,
    };

    let runtime = AbAv1Runtime::start()?;
    AbAv1Runtime::start()?.shutdown()?;
    cancel_search_and_reuse(&runtime, &tools, &input, &output_dir)?;
    successful_search(&runtime, &tools, &input)?;
    successful_encode(&runtime, &tools, &input, &output_dir)?;
    cancel_descendant_and_reuse(&runtime, &tools, &input, &output_dir)?;
    panic_and_reuse(&runtime, &tools, &input, &output_dir)?;
    runtime.shutdown()?;
    shutdown_cancels_active_job(&tools, &input, &output_dir)?;
    Ok(())
}

fn cancel_search_and_reuse(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    input: &Path,
    output_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    let cancel_input = output_dir.join("cancel-search.mkv");
    fs::copy(input, &cancel_input)?;
    scenario::set(
        &cancel_input,
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    let job = runtime.start_search(tools.clone(), search_request(&cancel_input))?;
    wait_for_file(&cancel_input.with_extension("heartbeat"))?;
    job.cancel();
    let report = job.wait()?;
    if report.terminal != JobTerminal::Cancelled {
        return Err(format!(
            "search cancel returned the wrong terminal: {:?}",
            report.terminal
        )
        .into());
    }
    Ok(())
}

fn successful_search(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    input: &Path,
) -> Result<(), Box<dyn Error>> {
    let report = runtime
        .start_search(tools.clone(), search_request(input))?
        .wait()?;
    match report.terminal {
        JobTerminal::Completed(outcome) if outcome.vmaf == 95.0 => {}
        terminal => {
            return Err(format!("search did not complete with typed data: {terminal:?}").into());
        }
    }
    if report.final_telemetry.is_none() {
        return Err("search report omitted final telemetry".into());
    }
    Ok(())
}

fn successful_encode(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    input: &Path,
    output_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    let output = output_dir.join("first.mkv");
    let report = runtime
        .start_encode(tools.clone(), encode_request(input, &output))?
        .wait()?;
    verify_encode(report.terminal, &output)?;
    if report.final_telemetry.is_none() {
        return Err("encode report omitted final telemetry".into());
    }
    Ok(())
}

fn cancel_descendant_and_reuse(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    input: &Path,
    output_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    let cancelled = output_dir.join("cancel-descendant.mkv");
    scenario::set(
        &cancelled,
        &MediaScenario {
            encode: Render::HangWithDescendant,
            ..MediaScenario::default()
        },
    )?;
    let heartbeat = cancelled.with_extension("heartbeat");
    let job = runtime.start_encode(tools.clone(), encode_request(input, &cancelled))?;
    wait_for_telemetry(&job)?;
    wait_for_file(&heartbeat)?;
    if !matches!(
        runtime.start_encode(
            tools.clone(),
            encode_request(input, &output_dir.join("busy.mkv")),
        ),
        Err(StartJobError::Busy)
    ) {
        return Err("runtime accepted a concurrent job".into());
    }
    job.cancel();
    let report = job.wait()?;
    if report.terminal != JobTerminal::Cancelled {
        return Err(format!("cancel returned the wrong terminal: {:?}", report.terminal).into());
    }
    if cancelled.exists() {
        return Err("cancelled encode left its output behind".into());
    }
    let heartbeat_value = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    if fs::read(&heartbeat)? != heartbeat_value {
        return Err("cancelled encode left a running descendant".into());
    }

    let second = output_dir.join("second.mkv");
    verify_encode(
        runtime
            .start_encode(tools.clone(), encode_request(input, &second))?
            .wait()?
            .terminal,
        &second,
    )
}

fn panic_and_reuse(
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    input: &Path,
    output_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    let output = output_dir.join("panic.mkv");
    scenario::set(
        &output,
        &MediaScenario {
            encode: Render::Hang,
            ..MediaScenario::default()
        },
    )?;
    let report = runtime
        .start_encode_with_fault(
            tools.clone(),
            encode_request(input, &output),
            FaultInjection::PanicAfterFirstProgress,
        )?
        .wait()?;
    if !matches!(
        report.terminal,
        JobTerminal::Panicked {
            cleanup_failure: None
        }
    ) {
        return Err(format!("panic returned the wrong terminal: {:?}", report.terminal).into());
    }
    if output.exists() {
        return Err("panicked encode left its output behind".into());
    }

    let after = output_dir.join("after-fault.mkv");
    verify_encode(
        runtime
            .start_encode(tools.clone(), encode_request(input, &after))?
            .wait()?
            .terminal,
        &after,
    )
}

fn shutdown_cancels_active_job(
    tools: &MediaTools,
    input: &Path,
    output_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    let runtime = AbAv1Runtime::start()?;
    let output = output_dir.join("cancel-shutdown.mkv");
    scenario::set(
        &output,
        &MediaScenario {
            encode: Render::Hang,
            ..MediaScenario::default()
        },
    )?;
    let job = runtime.start_encode(tools.clone(), encode_request(input, &output))?;
    wait_for_telemetry(&job)?;
    runtime.shutdown()?;
    let report = job.wait()?;
    if report.terminal != JobTerminal::Cancelled || output.exists() {
        return Err(format!(
            "shutdown did not cleanly cancel the active job: {:?}",
            report.terminal
        )
        .into());
    }
    Ok(())
}

fn verify_encode(terminal: JobTerminal<()>, output: &Path) -> Result<(), Box<dyn Error>> {
    if terminal != JobTerminal::Completed(()) {
        return Err(format!("encode did not complete successfully: {terminal:?}").into());
    }
    let output_size = fs::metadata(output)?.len();
    if output_size != 4096 {
        return Err(format!("encode wrote {output_size} bytes instead of 4096").into());
    }
    Ok(())
}

fn search_request(input: &Path) -> SearchRequest {
    SearchRequest {
        background_cores: None,
        scratch: input.parent().unwrap_or(input).to_path_buf(),
        input: input.to_owned(),
        target_vmaf: 90.0,
        max_encoded_percent: 500.0,
        preset: 12,
        samples: Some(1),
        sample_duration: Duration::from_secs(1),
        thorough: false,
        decode_mode: DecodeMode::Software,
    }
}

fn encode_request(input: &Path, output: &Path) -> EncodeRequest {
    EncodeRequest {
        input: input.to_owned(),
        output: output.to_owned(),
        crf: 30.0,
        preset: 12,
        decode_mode: DecodeMode::Software,
    }
}

fn wait_for_telemetry<T: Send + 'static, P: Clone + Send + 'static>(
    job: &crfty_engine::job::JobHandle<crfty_engine::ab_av1::JobTerminal<T>, P>,
) -> Result<(), Box<dyn Error>> {
    for _attempt in 0..500 {
        if job.latest_telemetry().is_some() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err("job produced no telemetry".into())
}

fn wait_for_file(path: &Path) -> Result<(), Box<dyn Error>> {
    for _attempt in 0..500 {
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!("file was not created: {}", path.display()).into())
}

fn probed_before(input: &Path) -> io::Result<bool> {
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(input.with_extension("probe-seen"))
    {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(true),
        Err(error) => Err(error),
    }
}

fn hang_with_heartbeat(marker: &Path) -> Result<(), Box<dyn Error>> {
    let _child = Command::new(env::current_exe()?)
        .arg("heartbeat")
        .arg(marker)
        .spawn()?;
    loop {
        thread::sleep(Duration::from_secs(1));
    }
}

fn block_search_input(input: &Path, probe: bool) -> Result<(), Box<dyn Error>> {
    let marker = input.with_extension("heartbeat");
    if probe {
        let status = Command::new("ffprobe")
            .arg("heartbeat")
            .arg(marker)
            .status()?;
        return Err(format!("blocked internal probe exited: {status}").into());
    }
    // Keep the writer open without supplying bytes, like a stalled input stream.
    let (mut reader, _writer) = io::pipe()?;
    let _heartbeat = thread::spawn(move || heartbeat(&marker).map_err(|error| error.to_string()));
    reader.read_exact(&mut [0])?;
    Err("blocked input read completed".into())
}

fn fake_ab_av1() -> Result<(), Box<dyn Error>> {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    let input = argument_value(&arguments, "--input")
        .map(Path::new)
        .ok_or("missing search input")?;
    let target = argument_value(&arguments, "--min-vmaf")
        .and_then(|value| value.to_str())
        .ok_or("missing search target")?
        .parse::<f32>()?;
    let hardware = argument_value(&arguments, "--enc-input")
        .is_some_and(|argument| argument == "c:v=h264_cuvid");
    let search = scenario::load(input)?.search;
    let retry_search_for_source_change =
        search == Search::SourceChangesOnFallback && target == f32::from(DEFAULT_VMAF_TARGET.0);
    match search {
        Search::RejectHardware if hardware => return Err("fixture hardware decoder failure".into()),
        Search::ExhaustRemoteLadder if hardware && target < f32::from(DEFAULT_VMAF_TARGET.0) => {
            return Err("fixture hardware decoder failure at the fallback target".into());
        }
        Search::CleanupFailure => return reject_with_locked_workspace(&arguments, input),
        Search::SourceChangesOnFallback if retry_search_for_source_change => {
            wait_for_file(&input.with_extension("start-trial"))?;
        }
        Search::SourceChangesOnFallback => wait_for_source_read(input)?,
        Search::ProbeCapability => {
            return block_search_input(
                &scenario::capability_path(&fixture_tool_directory()?),
                true,
            );
        }
        Search::ProbeBefore | Search::ReadBefore => {
            return block_search_input(input, search == Search::ProbeBefore);
        }
        Search::Hang => return hang_with_heartbeat(&input.with_extension("heartbeat")),
        Search::WaitForRelease => {
            fs::write(input.with_extension("search-started"), b"started")?;
            wait_for_file(&input.with_extension("search-release"))?;
        }
        Search::Relay => {
            let base = input.parent().ok_or("missing relay fixture directory")?;
            for tool in ["ffmpeg", "ffprobe"] {
                let status = Command::new(tool)
                    .args(["--relay-proof", "space path tést", ""])
                    .env("CRFTY_ROUTING_MARKER", base.join("routing.marker"))
                    .status()?;
                if !status.success() {
                    return Err("selected tool relay rejected".into());
                }
            }
        }
        Search::Invalid => {
            println!("human output");
            return Ok(());
        }
        Search::Oversized => {
            println!("{}", "x".repeat(128 * 1024));
            return Ok(());
        }
        Search::Missing => return Ok(()),
        Search::Noisy => eprintln!("{}", "x".repeat(128 * 1024)),
        _ => {}
    }
    let vmaf = if search == Search::ExhaustRemoteLadder {
        if hardware { 80.0 } else { target - 1.0 }
    } else if retry_search_for_source_change {
        94.0
    } else {
        95.0
    };
    let outcome = serde_json::json!({"type":"sample-encode-done", "crf":34.25, "vmaf":vmaf, "from_cache":false, "predicted_encode_size":4096, "predicted_encode_percent":50.0, "predicted_encode_seconds":5.0});
    println!("{outcome}");
    io::stdout().flush()?;
    if matches!(search, Search::ProbeDuring | Search::ReadDuring) {
        return block_search_input(input, search == Search::ProbeDuring);
    }
    if retry_search_for_source_change {
        wait_for_file(&input.with_extension("finish-trial"))?;
    }
    if matches!(search, Search::Reject | Search::ExhaustRemoteLadder)
        || retry_search_for_source_change
    {
        println!("{{\"type\":\"crf-search-error\",\"message\":\"no good crf\"}}");
        return Err("no good CRF".into());
    }
    let mut done = outcome;
    *done.get_mut("type").ok_or("missing JSON type")? = "crf-search-done".into();
    println!("{done}");
    if search == Search::Orphan {
        let _child = Command::new(env::current_exe()?)
            .arg("heartbeat")
            .arg(input.with_extension("heartbeat"))
            .spawn()?;
        wait_for_file(&input.with_extension("heartbeat"))?;
    }
    if search == Search::Disagree {
        return Err("nonzero after success JSON".into());
    }
    Ok(())
}

/// Rejects the search after leaving a subtree the workspace owner cannot
/// remove, recording each invocation and the locked path for the contract.
fn reject_with_locked_workspace(
    arguments: &[OsString],
    input: &Path,
) -> Result<(), Box<dyn Error>> {
    let workspace = arguments
        .windows(2)
        .find_map(|pair| {
            (pair.first()?.as_os_str() == "--temp-dir")
                .then(|| pair.get(1))
                .flatten()
        })
        .map(PathBuf::from)
        .ok_or("missing search workspace")?;
    let mut searches = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(input.with_extension("searches"))?;
    writeln!(searches, "search")?;
    let locked = workspace.join("locked");
    fs::create_dir(&locked)?;
    fs::write(locked.join("residue"), b"residue")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))?;
    }
    fs::write(
        input.with_extension("locked"),
        locked.as_os_str().as_encoded_bytes(),
    )?;
    let outcome = serde_json::json!({"type":"sample-encode-done", "crf":34.25, "vmaf":80.0, "from_cache":false, "predicted_encode_size":4096, "predicted_encode_percent":50.0, "predicted_encode_seconds":5.0});
    println!("{outcome}");
    println!("{{\"type\":\"crf-search-error\",\"message\":\"Failed to find a suitable crf\"}}");
    Err("no good CRF".into())
}

/// Proves a search workspace that cannot be removed ends the quality ladder:
/// the item fails after one search, with the cleanup failure in its outcome.
fn run_cleanup_ladder_contract(
    mut arguments: impl Iterator<Item = OsString>,
) -> Result<(), Box<dyn Error>> {
    let output_dir = arguments
        .next()
        .map(PathBuf::from)
        .ok_or("output directory is missing")?;
    let tools = MediaTools {
        ab_av1: env::current_exe()?,
        ffmpeg: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffmpeg path is missing")?,
        ffprobe: arguments
            .next()
            .map(PathBuf::from)
            .ok_or("ffprobe path is missing")?,
    };
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: output_dir.to_path_buf(),
        config_path: output_dir.join("cleanup-ladder-config.json"),
        tools: fixed_tools(tools, &[]),
        execution: ExecutionSettings {
            requested_target: DEFAULT_VMAF_TARGET,
            fallback_floor: MIN_VMAF_FALLBACK_TARGET,
            fallback_step: VMAF_FALLBACK_STEP,
            overwrite_existing: false,
            decode_preference: DecodePreference::SoftwareOnly,
            profile: AnalysisProfile {
                preset: CONTRACT_PRESET,
                max_encoded_percent_basis_points: CONTRACT_MAX_ENCODED_PERCENT_BASIS_POINTS,
                samples: Some(CONTRACT_SAMPLE_COUNT),
                sample_duration_ms: CONTRACT_SAMPLE_DURATION_MS,
                thorough: false,
                metric: QualityMetric::Vmaf,
                decode_mode: DecodeMode::Software,
                ab_av1_revision: String::new(),
                ffmpeg_revision: String::new(),
                encoder_revision: String::new(),
            },
        },
    })?;
    let _snapshot = engine.events.recv()?;
    let input = output_dir.join("cleanup-ladder.mkv");
    write_distinct_media(&input, 7)?;
    scenario::set(
        &input,
        &MediaScenario {
            search: Search::CleanupFailure,
            ..MediaScenario::default()
        },
    )?;
    engine.commands.queue_add_requests(add_one(
        &input,
        Operation::Analyze,
        AnalysisIntent::ReuseIfFresh,
        OutputTarget::Replace,
    ))?;
    engine.commands.submit_session(SessionCommand::Start)?;
    let outcome = loop {
        match engine.events.recv_timeout(CONTRACT_EVENT_TIMEOUT)? {
            crfty_engine::driver::DriverEvent::Durable(
                crfty_core::DurableDelta::ItemFinished { outcome, .. },
            ) => break outcome,
            crfty_engine::driver::DriverEvent::Ephemeral(
                crfty_core::EphemeralDelta::WorkerCrashed { message },
            )
            | crfty_engine::driver::DriverEvent::Fatal { message } => {
                return Err(format!("cleanup ladder worker failed: {message}").into());
            }
            _ => {}
        }
    };
    engine.shutdown()?;
    let searches = fs::read_to_string(input.with_extension("searches"))?
        .lines()
        .count();
    if searches != 1 {
        return Err(
            format!("the ladder continued after cleanup failure: {searches} searches").into(),
        );
    }
    match outcome {
        ItemOutcome::Failed(facts)
            if facts.kind == crfty_core::FailureKind::SearchRun
                && facts.message.contains("search workspace cleanup failed") =>
        {
            Ok(())
        }
        outcome => Err(format!("cleanup failure was not terminal: {outcome:?}").into()),
    }
}

fn run_cli_case(mut arguments: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let mode = arguments.next().ok_or("missing case")?;
    let base = PathBuf::from(arguments.next().ok_or("missing directory")?);
    let search = match mode.to_str() {
        Some("decoy") => Search::Pass,
        Some("invalid") => Search::Invalid,
        Some("oversized") => Search::Oversized,
        Some("missing") => Search::Missing,
        Some("disagree") => Search::Disagree,
        Some("reject") => Search::Reject,
        Some("noisy") => Search::Noisy,
        Some("probe-before") => Search::ProbeBefore,
        Some("probe-during") => Search::ProbeDuring,
        Some("read-before") => Search::ReadBefore,
        Some("read-during") => Search::ReadDuring,
        Some("orphan") => Search::Orphan,
        Some("route") => Search::Relay,
        _ => return Err("unknown CLI boundary scenario".into()),
    };
    let input = base.join("input.mkv");
    fs::write(&input, b"fixture")?;
    scenario::set(
        &input,
        &MediaScenario {
            search,
            ..MediaScenario::default()
        },
    )?;
    let executable = env::current_exe()?;
    let ffmpeg = base.join(if cfg!(windows) {
        "selected encoder tést.exe"
    } else {
        "selected encoder tést"
    });
    let ffprobe = base.join(if cfg!(windows) {
        "selected inspector tést.exe"
    } else {
        "selected inspector tést"
    });
    fs::hard_link(&executable, &ffmpeg)?;
    fs::hard_link(&executable, &ffprobe)?;
    let ab_av1 = if cfg!(windows) && mode == "decoy" {
        let ab = base.join("ab-av1.exe");
        fs::hard_link(&executable, &ab)?;
        fs::hard_link(&executable, base.join("ffmpeg.exe"))?;
        ab
    } else {
        executable.clone()
    };
    let tools = MediaTools {
        ab_av1,
        ffmpeg,
        ffprobe,
    };
    let runtime = AbAv1Runtime::start()?;
    let job = runtime.start_search(tools.clone(), search_request(&input))?;
    let blocked = matches!(
        search,
        Search::ProbeBefore | Search::ProbeDuring | Search::ReadBefore | Search::ReadDuring
    );
    if blocked {
        wait_for_file(&input.with_extension("heartbeat"))?;
        job.cancel();
    }
    let report = job.wait()?;
    let expected = if blocked {
        matches!(report.terminal, JobTerminal::Cancelled)
    } else if search == Search::Reject {
        matches!(
            report.terminal,
            JobTerminal::Failed(crfty_engine::ab_av1::JobFailure {
                kind: crfty_engine::ab_av1::JobFailureKind::NoGoodCrf { .. },
                ..
            })
        )
    } else if matches!(search, Search::Noisy | Search::Orphan | Search::Relay) {
        matches!(report.terminal, JobTerminal::Completed(_))
    } else {
        matches!(report.terminal, JobTerminal::Failed(_))
    };
    if !expected {
        return Err(format!("wrong {mode:?} terminal: {:?}", report.terminal).into());
    }
    if blocked || search == Search::Orphan {
        let marker = input.with_extension("heartbeat");
        let before = fs::read(&marker)?;
        thread::sleep(Duration::from_millis(120));
        if before != fs::read(&marker)? {
            return Err("CLI descendant survived terminal publication".into());
        }
    }
    if blocked {
        let next = base.join("next.mkv");
        fs::write(&next, b"next")?;
        let report = runtime.start_search(tools, search_request(&next))?.wait()?;
        if !matches!(report.terminal, JobTerminal::Completed(_)) {
            return Err(format!("search after cancellation: {:?}", report.terminal).into());
        }
    }
    if search == Search::Relay {
        let records = fs::read_to_string(base.join("routing.marker"))?;
        let expected = format!(
            "{:?}\n",
            vec![OsString::from("space path tést"), OsString::new()]
        );
        if records != expected.repeat(2) {
            return Err(format!("relay changed arguments: {records:?}").into());
        }
    }
    runtime.shutdown()?;
    Ok(())
}

fn worker_attempt(config: EngineConfig) -> Result<(), Box<dyn Error>> {
    use crfty_engine::{
        ab_av1::attempt::RunWorkspace,
        job::CancellationSource,
        tools::executable_revision,
        worker::{Operation, Outcome, executor},
    };

    let ToolsConfig::Fixed(fixed) = config.tools else {
        return Err("fixture requires explicit tools".into());
    };
    let tools = MediaTools::from(&fixed.tools);
    let source = CancellationSource::new();
    let facts = executor::capabilities(&tools, &source.token())?;
    let mut profile = config.execution.profile;
    profile.ab_av1_revision = executable_revision(&tools.ab_av1)?;
    profile.ffmpeg_revision = executable_revision(&tools.ffmpeg)?;
    profile.encoder_revision = profile.ffmpeg_revision.clone();
    assert!(facts.supports(&profile));
    profile.decode_mode = DecodeMode::Hardware(HardwareDecoder::H264Qsv);
    assert!(!facts.supports(&profile));
    profile.decode_mode = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);
    assert!(facts.supports(&profile));
    let mut changed = profile.clone();
    changed.ffmpeg_revision.push('0');
    assert!(!facts.supports(&changed));

    let runtime = AbAv1Runtime::start()?;
    let root = config.data_dir.join("cancel-search");
    fs::create_dir(&root)?;
    let workspace = RunWorkspace::create(&root, crfty_core::VideoExtension::Mkv)?;
    write_distinct_media(workspace.input(), 1)?;
    scenario::set(
        workspace.input(),
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    let heartbeat = workspace.input().with_extension("heartbeat");
    let search = Operation::Search {
        target: DEFAULT_VMAF_TARGET,
    };
    let token = source.token();
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let running = scope.spawn(|| {
            executor::execute(
                &runtime,
                &tools,
                &workspace,
                search,
                &profile,
                &token,
                |_| {},
            )
        });
        let ready = wait_for_file(&heartbeat);
        source.cancel();
        let report = running.join().map_err(|_| "attempt panicked")??;
        ready?;
        assert_eq!(report, Outcome::Cancelled);
        Ok(())
    })?;
    let stopped = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(&heartbeat)?, stopped);
    assert_eq!(
        executor::execute(
            &runtime,
            &tools,
            &workspace,
            Operation::Encode {
                crf: crfty_core::Crf(30_000)
            },
            &profile,
            &source.token(),
            |_| {},
        )?,
        Outcome::Cancelled
    );
    assert!(!workspace.candidate().exists());
    workspace.close()?;
    let workspace = RunWorkspace::create(&config.data_dir, crfty_core::VideoExtension::Mkv)?;
    write_distinct_media(workspace.input(), 2)?;
    let next = CancellationSource::new();
    let encode = |crf| {
        executor::execute(
            &runtime,
            &tools,
            &workspace,
            Operation::Encode {
                crf: crfty_core::Crf(crf),
            },
            &profile,
            &next.token(),
            |_| {},
        )
    };
    assert_eq!(encode(70_001)?, Outcome::Failed);
    assert!(!workspace.candidate().exists());
    assert_eq!(encode(70_000)?, Outcome::Encoded { bytes: 4096 });
    workspace.close()?;
    runtime.shutdown()?;
    Ok(())
}

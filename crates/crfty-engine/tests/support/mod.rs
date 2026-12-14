pub mod journal;
pub mod native_media;

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisActivity, AnalysisGenerationId, AnalysisResult, AnalysisSnapshot, Crf, EphemeralDelta,
    ExecutionSettings, LocatedTool, LocatedTools, QualityScore, SearchMeasurement,
    ToolAvailability, ToolRevisions, ToolSource, ToolVerification, fold_analysis,
};
use crfty_engine::{
    coordinator::{EngineConfig, FixedTools, ToolsConfig},
    driver::DriverEvent,
    tools::MediaTools,
};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub fn temp_dir(label: &str) -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(&format!("crfty-{label}-"))
        .tempdir()
}

// Serial process tests share no data that can become inconsistent after a panic.
pub fn lock_engine() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn contract_fixture() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_crfty-contract-fixture"))
}

pub fn tool_file_name(tool: &str) -> String {
    format!("{tool}{}", std::env::consts::EXE_SUFFIX)
}

pub fn install_contract_tool(directory: &Path, tool: &str) -> io::Result<PathBuf> {
    let destination = directory.join(tool_file_name(tool));
    let fixture = contract_fixture();
    // A concurrent fork can inherit a writable copy descriptor until exec,
    // causing ETXTBSY when another test starts a copied fixture.
    #[cfg(unix)]
    if destination.is_symlink() {
        assert_eq!(fs::read_link(&destination)?, fixture);
    } else {
        std::os::unix::fs::symlink(fixture, &destination)?;
    }
    #[cfg(not(unix))]
    fs::copy(fixture, &destination)?;
    Ok(destination)
}

pub fn absolute_environment_path(name: &str) -> TestResult<PathBuf> {
    let path = PathBuf::from(std::env::var_os(name).ok_or_else(|| format!("missing {name}"))?);
    assert!(
        path.is_absolute() && path.is_file(),
        "invalid {name}: {}",
        path.display()
    );
    Ok(path)
}

pub fn revisions(label: &str) -> ToolRevisions {
    ToolRevisions {
        ab_av1: label.to_owned(),
        ffmpeg: label.to_owned(),
        encoder: label.to_owned(),
    }
}

pub fn located(media: MediaTools, source: ToolSource) -> LocatedTools {
    LocatedTools {
        ab_av1: LocatedTool {
            source,
            path: media.ab_av1,
        },
        ffmpeg: LocatedTool {
            source,
            path: media.ffmpeg,
        },
        ffprobe: LocatedTool {
            source,
            path: media.ffprobe,
        },
    }
}

pub fn fixed_tools(media: MediaTools, source: ToolSource, revisions: ToolRevisions) -> ToolsConfig {
    ToolsConfig::Fixed(FixedTools {
        tools: located(media, source),
        revisions,
        hardware_decoders: BTreeSet::new(),
    })
}

pub fn fixture_available() -> ToolAvailability {
    ToolAvailability::Located {
        tools: located(
            MediaTools {
                ab_av1: contract_fixture().to_path_buf(),
                ffmpeg: "fixture-ffmpeg".into(),
                ffprobe: "fixture-ffprobe".into(),
            },
            ToolSource::SearchPath,
        ),
        verification: ToolVerification::Verified {
            revisions: revisions("fixture"),
            hardware_decoders: BTreeSet::new(),
        },
    }
}

pub fn engine_config(
    directory: &Path,
    tools: ToolsConfig,
    execution: ExecutionSettings,
) -> EngineConfig {
    EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools,
        execution,
    }
}

pub fn probe_config(
    directory: &Path,
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    revision: &str,
) -> EngineConfig {
    engine_config(
        directory,
        fixed_tools(
            MediaTools {
                ab_av1: ffmpeg.clone(),
                ffmpeg,
                ffprobe,
            },
            ToolSource::Environment,
            revisions(revision),
        ),
        ExecutionSettings::default(),
    )
}

pub fn wait_for_activity(
    events: &mpsc::Receiver<DriverEvent>,
    snapshot: &mut AnalysisSnapshot,
    generation: AnalysisGenerationId,
    activity: AnalysisActivity,
    timeout: Duration,
) -> TestResult {
    drain_until(
        events,
        timeout,
        |event| {
            if let DriverEvent::Ephemeral(EphemeralDelta::Analysis(delta)) = event {
                fold_analysis(snapshot, delta);
            }
            snapshot
                .current
                .as_ref()
                .is_some_and(|current| current.id == generation && current.activity == activity)
        },
        &format!("analysis activity {activity:?} for {generation:?}"),
    )?;
    Ok(())
}

pub fn fixture_analysis(settings: &ExecutionSettings) -> AnalysisResult {
    AnalysisResult {
        requested_target: settings.requested_target,
        successful_target: settings.requested_target,
        fallback_floor: settings.fallback_floor,
        fallback_step: settings.fallback_step,
        failed_attempts: Vec::new(),
        measurement: SearchMeasurement {
            crf: Crf(30_000),
            score: QualityScore(9_500),
            predicted_size: 1_000,
            predicted_percent_basis_points: 5_000,
            predicted_duration_ms: 60_000,
            background_cores: None,
            from_cache: false,
        },
        profile: settings.profile.clone(),
    }
}

pub fn drain_until(
    events: &mpsc::Receiver<DriverEvent>,
    timeout: Duration,
    mut predicate: impl FnMut(&DriverEvent) -> bool,
    label: &str,
) -> TestResult<Vec<DriverEvent>> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| format!("timed out waiting for {label}"))?;
        let event = events
            .recv_timeout(remaining)
            .map_err(|error| format!("stream ended waiting for {label}: {error}"))?;
        if let DriverEvent::Fatal { message } = &event {
            return Err(format!("engine failed before {label}: {message}").into());
        }
        let matched = predicate(&event);
        seen.push(event);
        if matched {
            return Ok(seen);
        }
    }
}

pub fn wait_for_tools(
    events: &mpsc::Receiver<DriverEvent>,
    timeout: Duration,
    predicate: impl Fn(&ToolAvailability) -> bool,
    label: &str,
) -> TestResult<ToolAvailability> {
    let mut seen = drain_until(
        events,
        timeout,
        |event| {
            matches!(
                event,
                DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(tools)) if predicate(tools)
            )
        },
        label,
    )?;
    match seen.pop() {
        Some(DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(tools))) => Ok(tools),
        other => Err(format!("drained past the matching tools event: {other:?}").into()),
    }
}

pub fn wait_for_file(path: &Path, timeout: Duration) -> TestResult {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(format!("fixture did not create {}", path.display()).into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

pub fn bounded<T: Send + 'static>(
    timeout: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> TestResult<T> {
    let (finished, settled) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || finished.send(work()));
    let result = settled.recv_timeout(timeout)?;
    worker
        .join()
        .map_err(|_| "process fixture panicked")?
        .map_err(|_| "fixture receiver disconnected")?;
    Ok(result)
}

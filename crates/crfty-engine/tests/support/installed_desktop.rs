//! Seeds a disposable queue and checks the packaged desktop's persisted results.

use std::{
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisIntent, AnalysisProfile, CompletionEvidence, EncodeMeasurement, ExecutionSettings,
    ItemOutcome, Observation, ObservedOutcome, Operation, QueueItemState, Reply, Settings,
    SettingsCommand, ToolPathSettings,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, EngineStartError, ToolsConfig},
    driver::DriverEvent,
    history_store::{Direction, Order, PageRequest},
    tools::{discovery::DiscoveryEnvironment, executable_revision},
};

use super::native_media::{generate_fixture, probe_codec};

const INPUT: &str = "synthetic clip.mkv";
const OUTPUT: &str = "synthetic clip_av1.mkv";
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn run(mut arguments: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let mode = arguments.next().ok_or("missing fixture mode")?;
    let data = next_path(&mut arguments)?;
    let config = EngineConfig {
        config_path: data.join("config.json"),
        data_dir: data.clone(),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: ExecutionSettings::production(AnalysisProfile::production(), false),
    };
    match mode.to_str() {
        Some("seed") => {
            let ab_av1 = next_path(&mut arguments)?;
            let ffmpeg = next_path(&mut arguments)?;
            let ffprobe = next_path(&mut arguments)?;
            seed(
                config,
                &data,
                ToolPathSettings {
                    ab_av1: Some(ab_av1),
                    ffmpeg: Some(ffmpeg),
                    ffprobe: Some(ffprobe),
                },
            )
        }
        Some("locked") => match EngineRuntime::start(config) {
            Err(EngineStartError::AlreadyRunning { .. }) => {
                println!("A second engine could not acquire the desktop's data directory");
                Ok(())
            }
            Err(error) => Err(error.into()),
            Ok(engine) => {
                engine.shutdown()?;
                Err("a second engine acquired the desktop's data directory".into())
            }
        },
        Some("verify") => verify(config, &data),
        _ => Err("expected seed, locked, or verify".into()),
    }
}

fn next_path(arguments: &mut impl Iterator<Item = OsString>) -> Result<PathBuf, Box<dyn Error>> {
    let path = PathBuf::from(arguments.next().ok_or("missing absolute fixture path")?);
    if !path.is_absolute() {
        return Err("fixture paths must be absolute".into());
    }
    Ok(path)
}

fn seed(config: EngineConfig, data: &Path, tools: ToolPathSettings) -> Result<(), Box<dyn Error>> {
    let input = data.join(INPUT);
    generate_fixture(tools.ffmpeg.as_deref().ok_or("missing FFmpeg")?, &input)?;
    let engine = EngineRuntime::start(config)?;
    let settings = Settings {
        hardware_decode: false,
        tools,
        ..Settings::default()
    };
    let reply = engine
        .commands
        .submit_settings(SettingsCommand::Set { settings })?;
    if reply != Reply::Accepted {
        return Err(format!("fixture Settings rejected: {reply:?}").into());
    }
    let summary = engine.commands.queue_add_paths(
        vec![input],
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
    )?;
    if summary.added != 1 || !summary.skipped.is_empty() {
        return Err(format!("fixture queue item was not added: {summary:?}").into());
    }
    engine.shutdown()?;
    Ok(())
}

fn verify(config: EngineConfig, data: &Path) -> Result<(), Box<dyn Error>> {
    let engine = EngineRuntime::start(config)?;
    let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(SNAPSHOT_TIMEOUT)? else {
        return Err("no persisted queue snapshot".into());
    };
    let [item] = snapshot.durable.queue.as_slice() else {
        return Err("expected one restored queue item".into());
    };
    if !matches!(
        item.state,
        QueueItemState::Finished(ItemOutcome::Converted(
            CompletionEvidence::LiveEncode { .. }
        ))
    ) {
        return Err(format!("installed encode did not finish: {:?}", item.state).into());
    }
    let ffprobe = snapshot
        .settings
        .tools
        .ffprobe
        .as_deref()
        .ok_or("missing persisted ffprobe path")?;
    let output = data.join(OUTPUT);
    if probe_codec(ffprobe, &output)? != "av1" {
        return Err("installed output is not AV1".into());
    }
    let history = engine.history_reader().browse(PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: None,
        search: None,
        after: None,
        limit: 2,
    })?;
    let [entry] = history.entries.as_slice() else {
        return Err("expected one restored History entry".into());
    };
    let Observation::Native(native) = &entry.observation else {
        return Err("expected native History evidence".into());
    };
    let ObservedOutcome::Converted { search, encode } = &native.outcome else {
        return Err("expected search and encode evidence in History".into());
    };
    let EncodeMeasurement::Live { sizes, .. } = &encode.measurement else {
        return Err("expected measured output in History".into());
    };
    let ab_av1 = snapshot
        .settings
        .tools
        .ab_av1
        .as_deref()
        .ok_or("missing persisted ab-av1 path")?;
    if search.duration.is_none()
        || native.revisions.ab_av1 != executable_revision(ab_av1)?
        || native.revisions.ffmpeg.is_empty()
        || native.revisions.encoder != native.revisions.ffmpeg
        || sizes.input != fs::metadata(data.join(INPUT))?.len()
        || sizes.output != fs::metadata(output)?.len()
    {
        return Err("History is missing live search, tool provenance, or measured sizes".into());
    }
    println!(
        "Restored converted queue item and native History evidence (FFmpeg {})",
        native.revisions.ffmpeg
    );
    engine.shutdown()?;
    Ok(())
}

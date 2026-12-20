//! Prepares synthetic media and checks the packaged desktop's persisted results.

use std::{
    error::Error,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisActivity, AnalysisDelta, AnalysisIntent, AnalysisProfile, AnalysisQueueExclusion,
    AnalysisQueueRequest, AnalysisSelection, EncodeCompletion, EncodeMeasurement, EphemeralDelta,
    ExecutionSettings, HistoryOutcome, ItemOutcome, Observation, ObservedOutcome, Operation,
    QueueItemState, Settings, SettingsCommand, ToolAvailability, ToolPathSettings,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, EngineStartError, ToolsConfig},
    driver::DriverEvent,
    history_import::load_import_file,
    history_store::{Direction, Order, PageRequest, workload},
    tools::{discovery::DiscoveryEnvironment, executable_revision},
};

use super::native_media::{generate_fixture, probe_codec};
use super::scenario::{self, MediaScenario, Search};

const INPUT: &str = "synthetic clip.mkv";
const OUTPUT: &str = "synthetic clip_av1.mkv";
const WORKFLOW_MEDIA: &str = "workflow media";
const WORKFLOW_ANALYZE: &str = "Review.mkv";
const WORKFLOW_INPUT: &str = "Conversion.mkv";
const WORKFLOW_OUTPUT: &str = "Conversion_av1.mkv";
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
        Some("seed-degraded") => {
            workload::seed_degraded_history_with_paths(&data)?;
            println!("{}", crfty_core::DISPLAY_PAGE_SIZE + 1);
            Ok(())
        }
        Some("verify-degraded") => workload::verify_degraded_history(&data),
        Some("verify-import") => verify_import(config, &next_path(&mut arguments)?),
        Some("seed" | "seed-headless") => {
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
                mode == "seed-headless",
            )
        }
        Some("seed-remote") => {
            let input = next_path(&mut arguments)?;
            let ffmpeg = next_path(&mut arguments)?;
            generate_fixture(&ffmpeg, &input, "2", "1280x720")?;
            let engine = EngineRuntime::start(config)?;
            save_settings(&engine, &data, ToolPathSettings::default())?;
            engine.shutdown()?;
            Ok(())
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
        Some("verify" | "verify-headless") => verify(config, &data, mode == "verify-headless"),
        Some("prepare-workflow") => {
            let ffmpeg = next_path(&mut arguments)?;
            let media = data.join(WORKFLOW_MEDIA);
            fs::create_dir(&media)?;
            generate_fixture(&ffmpeg, &media.join(WORKFLOW_ANALYZE), "2", "1280x720")?;
            fs::copy(media.join(WORKFLOW_ANALYZE), media.join(WORKFLOW_INPUT))?;
            Ok(())
        }
        Some("verify-workflow") => {
            let tools = ToolPathSettings {
                ab_av1: Some(next_path(&mut arguments)?),
                ffmpeg: Some(next_path(&mut arguments)?),
                ffprobe: Some(next_path(&mut arguments)?),
            };
            verify_workflow(config, &data.join(WORKFLOW_MEDIA), &tools)
        }
        _ => Err("unknown installed fixture mode".into()),
    }
}

fn next_path(arguments: &mut impl Iterator<Item = OsString>) -> Result<PathBuf, Box<dyn Error>> {
    let path = PathBuf::from(arguments.next().ok_or("missing absolute fixture path")?);
    if !path.is_absolute() {
        return Err("fixture paths must be absolute".into());
    }
    Ok(path)
}

fn seed(
    config: EngineConfig,
    data: &Path,
    tools: ToolPathSettings,
    headless: bool,
) -> Result<(), Box<dyn Error>> {
    let input = data.join(INPUT);
    generate_fixture(
        tools.ffmpeg.as_deref().ok_or("missing FFmpeg")?,
        &input,
        "2",
        "1280x720",
    )?;

    let engine = EngineRuntime::start(config)?;
    save_settings(&engine, data, tools)?;
    while !matches!(
        engine.events.recv_timeout(SNAPSHOT_TIMEOUT)?,
        DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(
            ToolAvailability::Located { .. }
        ))
    ) {}

    // The search fixture blocks on these two inputs so the installed app can
    // stop one run explicitly and lose the other during an abrupt exit.
    let stopped = data.join("cancel-search-stop.mkv");
    fs::copy(&input, &stopped)?;
    scenario::set(
        &stopped,
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    if headless {
        enqueue(&engine, vec![stopped], Operation::Analyze)?;
        enqueue(&engine, vec![input], Operation::Convert)?;
        engine.shutdown()?;
        return Ok(());
    }
    let media = data.join("scan");
    fs::create_dir(&media)?;
    let broken = media.join("reject-broken.mkv");
    fs::write(&broken, b"invalid media")?;
    fs::copy(&input, media.join("prediction.mkv"))?;
    let interrupted = data.join("cancel-search-interrupt.mkv");
    fs::copy(&input, &interrupted)?;
    scenario::set(
        &interrupted,
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    enqueue(
        &engine,
        vec![stopped, interrupted, broken],
        Operation::Analyze,
    )?;

    let generation = engine.commands.begin_analysis_discovery(vec![media])?;
    let wait_for = |expected| -> Result<(), Box<dyn Error>> {
        loop {
            if let DriverEvent::Ephemeral(EphemeralDelta::Analysis(
                AnalysisDelta::ActivityChanged { activity, .. },
            )) = engine.events.recv_timeout(SNAPSHOT_TIMEOUT)?
            {
                if activity == expected {
                    return Ok(());
                }
                if !activity.is_live() {
                    return Err(format!("scan ended before {expected:?}: {activity:?}").into());
                }
            }
        }
    };
    wait_for(AnalysisActivity::Discovered)?;
    engine
        .commands
        .begin_analysis_basic_scan(generation, AnalysisSelection::AllFiles)?;
    wait_for(AnalysisActivity::Ready)?;
    let summary = engine.commands.enqueue_analysis(AnalysisQueueRequest {
        generation,
        selection: AnalysisSelection::AllFiles,
        operation: Operation::Analyze,
    })?;
    if summary.added != 1 || summary.excluded != [(AnalysisQueueExclusion::ScanFailed, 1)] {
        return Err(format!("unexpected partial scan: {summary:?}").into());
    }
    // Queue owns one row per path. Convert a byte-identical copy to check reuse.
    enqueue(&engine, vec![input], Operation::Convert)?;
    engine.shutdown()?;
    Ok(())
}

fn save_settings(
    engine: &EngineRuntime,
    data: &Path,
    tools: ToolPathSettings,
) -> Result<(), Box<dyn Error>> {
    let mut settings = Settings {
        hardware_decode: false,
        log_folder: Some(data.join("private logs")),
        tools,
        ..Settings::default()
    };
    settings.privacy.anonymize_history = true;
    settings.privacy.anonymize_logs = true;
    engine
        .commands
        .submit_settings(SettingsCommand::Set { settings })
        .map_err(|error| format!("fixture Settings rejected: {error:?}"))?;
    Ok(())
}

fn enqueue(
    engine: &EngineRuntime,
    paths: Vec<PathBuf>,
    operation: Operation,
) -> Result<(), Box<dyn Error>> {
    let count = paths.len();
    let summary =
        engine
            .commands
            .queue_add_paths(paths, operation, AnalysisIntent::ReuseIfFresh)?;
    if summary.added as usize != count || !summary.skipped.is_empty() {
        return Err(format!("fixture queue items were not added: {summary:?}").into());
    }
    Ok(())
}

fn verify(config: EngineConfig, data: &Path, headless: bool) -> Result<(), Box<dyn Error>> {
    let engine = EngineRuntime::start(config)?;
    let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(SNAPSHOT_TIMEOUT)? else {
        return Err("no persisted queue snapshot".into());
    };
    let queue = &snapshot.durable.queue;
    let [stopped, middle @ .., converted] = queue.as_slice() else {
        return Err("missing restored queue items".into());
    };
    use QueueItemState::Finished;
    if !matches!(stopped.state, Finished(ItemOutcome::Stopped))
        || !matches!(
            converted.state,
            Finished(ItemOutcome::Converted(EncodeCompletion::LiveEncode { .. }))
        )
    {
        return Err(format!("unexpected restored queue: {queue:?}").into());
    }
    let expected: &[HistoryOutcome] = match (headless, middle) {
        (true, []) => &[HistoryOutcome::Stopped, HistoryOutcome::Converted],
        (false, [interrupted, failed, analyzed])
            if matches!(interrupted.state, Finished(ItemOutcome::Incomplete))
                && matches!(&failed.state, Finished(ItemOutcome::Failed(facts)) if !facts.message.is_empty())
                && matches!(analyzed.state, Finished(ItemOutcome::Analyzed)) =>
        {
            &[
                HistoryOutcome::Stopped,
                HistoryOutcome::Incomplete,
                HistoryOutcome::Failed,
                HistoryOutcome::Analyzed,
                HistoryOutcome::Converted,
            ]
        }
        _ => return Err(format!("unexpected restored queue: {queue:?}").into()),
    };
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
    let history = verify_history(&engine, expected)?;
    if headless {
        engine.shutdown()?;
        return Ok(());
    }
    let [.., analysis, conversion] = history.as_slice() else {
        return Err("missing History results".into());
    };
    verify_prediction_and_measurement(
        analysis,
        conversion,
        &snapshot.settings.tools,
        &data.join(INPUT),
        &output,
    )?;
    println!("Restored five outcomes and verified prediction selection in pathless History");
    engine.shutdown()?;
    Ok(())
}

fn verify_workflow(
    config: EngineConfig,
    media: &Path,
    tools: &ToolPathSettings,
) -> Result<(), Box<dyn Error>> {
    let engine = EngineRuntime::start(config)?;
    let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(SNAPSHOT_TIMEOUT)? else {
        return Err("no persisted workflow snapshot".into());
    };
    if &snapshot.settings.tools != tools {
        return Err("Settings did not retain the three configured executable paths".into());
    }
    let [analyzed, converted] = snapshot.durable.queue.as_slice() else {
        return Err("expected two queue entries added through Analysis".into());
    };
    let input = media.join(WORKFLOW_INPUT);
    let output = media.join(WORKFLOW_OUTPUT);
    if analyzed.input != media.join(WORKFLOW_ANALYZE)
        || analyzed.state != QueueItemState::Finished(ItemOutcome::Analyzed)
        || converted.input != input
        || !matches!(
            converted.state,
            QueueItemState::Finished(ItemOutcome::Converted(EncodeCompletion::LiveEncode { .. }))
        )
    {
        return Err("unexpected Analysis and conversion outcomes after restart".into());
    }
    let ffprobe = tools
        .ffprobe
        .as_deref()
        .ok_or("missing configured ffprobe")?;
    if probe_codec(ffprobe, &output)? != "av1" {
        return Err("installed workflow output is not AV1".into());
    }
    let history = verify_history(
        &engine,
        &[HistoryOutcome::Analyzed, HistoryOutcome::Converted],
    )?;
    let [analysis, conversion] = history.as_slice() else {
        return Err("missing installed workflow History results".into());
    };
    verify_prediction_and_measurement(analysis, conversion, tools, &input, &output)?;
    engine.shutdown()?;
    println!(
        "Verified Settings, native AV1 output and prediction selection across two pathless runs"
    );
    Ok(())
}

fn verify_import(config: EngineConfig, export: &Path) -> Result<(), Box<dyn Error>> {
    let records = load_import_file(export)?;
    let [first, second, _duplicate, _conflict] = records.as_slice() else {
        return Err("unexpected import fixture".into());
    };
    let engine = EngineRuntime::start(config)?;
    let page = engine.history_reader().browse(PageRequest {
        order: Order::Recorded,
        direction: Direction::Ascending,
        outcomes: None,
        search: None,
        after: None,
        limit: 2,
    })?;
    engine.shutdown()?;
    // Only the original import and scrub can advance the revision.
    if page.matched != 2 || page.entries.len() != 2 || page.revision != 2 {
        return Err("expected two records and two changes after import, scrub and retry".into());
    }
    for (entry, (seq, expected)) in page.entries.iter().zip([(1, first), (2, second)]) {
        if entry.seq != seq
            || entry.paths.is_some()
            || !matches!(&entry.observation, Observation::Translated(row) if **row == expected.observation)
        {
            return Err(format!("imported record {seq} changed or regained a path").into());
        }
    }
    Ok(())
}

fn verify_history(
    engine: &EngineRuntime,
    expected: &[HistoryOutcome],
) -> Result<Vec<Observation>, Box<dyn Error>> {
    let reader = engine.history_reader();
    let mut entries = Vec::new();
    let mut after = None;
    let mut previous_run = None;
    let outcomes: std::collections::BTreeSet<_> = [
        HistoryOutcome::Converted,
        HistoryOutcome::Remuxed,
        HistoryOutcome::NotWorthwhile,
        HistoryOutcome::Analyzed,
        HistoryOutcome::Failed,
        HistoryOutcome::Stopped,
        HistoryOutcome::Incomplete,
    ]
    .into_iter()
    .collect();
    for &outcome in expected {
        let page = reader.browse(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: Some(outcomes.clone()),
            search: None,
            after: after.as_ref(),
            limit: 1,
        })?;
        let [entry] = page.entries.as_slice() else {
            return Err("expected one record in each bounded History page".into());
        };
        let Observation::Native(native) = &entry.observation else {
            return Err("expected native installed History".into());
        };
        if page.matched != expected.len() as u64
            || entry.paths.is_some()
            || HistoryOutcome::of(&entry.observation) != outcome
            || previous_run.is_some_and(|run| run >= native.run_id)
        {
            return Err(format!("invalid History observation for {outcome:?}").into());
        }
        previous_run = Some(native.run_id);
        entries.push(entry.observation.clone());
        after = page.next;
        if after.is_some() != (entries.len() < expected.len()) {
            return Err("unexpected continuation for installed History".into());
        }
    }
    Ok(entries)
}

fn verify_prediction_and_measurement(
    analysis: &Observation,
    conversion: &Observation,
    tools: &ToolPathSettings,
    input: &Path,
    output: &Path,
) -> Result<(), Box<dyn Error>> {
    let (Observation::Native(prediction), Observation::Native(native)) = (analysis, conversion)
    else {
        return Err("expected native History evidence".into());
    };
    let ObservedOutcome::Analyzed { search: original } = &prediction.outcome else {
        return Err("missing initial prediction".into());
    };
    let ObservedOutcome::Converted { search, encode } = &native.outcome else {
        return Err("expected search and encode evidence in History".into());
    };
    let EncodeMeasurement::Live { sizes, .. } = &encode.measurement else {
        return Err("expected measured output in History".into());
    };
    let ab_av1 = tools
        .ab_av1
        .as_deref()
        .ok_or("missing persisted ab-av1 path")?;
    let ffmpeg = tools
        .ffmpeg
        .as_deref()
        .ok_or("missing persisted FFmpeg path")?;
    let reused = search.duration.is_none();
    if original.duration.is_none()
        || reused != (prediction.revisions == native.revisions)
        || (reused && original.analysis != search.analysis)
        || native.revisions.ab_av1 != executable_revision(ab_av1)?
        || native.revisions.ffmpeg != executable_revision(ffmpeg)?
        || !(native.revisions.encoder.starts_with("probe:")
            || native.revisions.encoder == format!("bundled:{}", native.revisions.ffmpeg))
        || sizes.input != fs::metadata(input)?.len()
        || sizes.output != fs::metadata(output)?.len()
    {
        return Err("History is missing live search, tool provenance, or measured sizes".into());
    }
    Ok(())
}

use std::time::{Duration, Instant};

use crfty_core::{
    AnalysisActivity, AnalysisSelection, HistoryOutcome, LocatedTool, LocatedTools, Operation,
    SessionState, ToolRevisions, ToolSource,
    queue_projection::{AddSummary, Status},
};
use crfty_engine::{
    coordinator::FixedTools,
    history_store::{Direction, Order},
};

use super::*;
use crate::wire::{AnalysisPage, HistoryFilter, QueueEdit};

fn wait_for_analysis(host: &Host, expected: AnalysisActivity) -> TestResult<AnalysisPage> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Response::Analysis(Some(page)) = host.handle(Request::Analysis { offset: 0 })
            && page.activity == expected
        {
            return Ok(page);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Err("Analysis did not reach expected activity".into())
}

fn discover(host: &Host) -> TestResult<AnalysisPage> {
    let source = select(host, LibraryRole::Input, None, "Films")?;
    assert_eq!(
        host.handle(Request::Discover { source }),
        Response::Accepted
    );
    wait_for_analysis(host, AnalysisActivity::Discovered)
}

fn queue(host: &Host) -> TestResult<crate::wire::QueueView> {
    let Response::View(view) = host.handle(Request::View { offset: 0 }) else {
        return Err("missing queue".into());
    };
    Ok(view)
}

fn fixture() -> TestResult<tempfile::TempDir> {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("input/season"))?;
    fs::create_dir(tmp.path().join("output"))?;
    fs::create_dir(tmp.path().join("outside"))?;
    fs::write(tmp.path().join("outside/hidden.mkv"), b"outside")?;
    symlink(tmp.path().join("outside"), tmp.path().join("input/escape"))?;
    fs::hard_link(
        tmp.path().join("outside/hidden.mkv"),
        tmp.path().join("input/alias.mkv"),
    )?;
    Ok(tmp)
}

#[test]
fn discovery_is_bounded_relative_and_generation_scoped_through_restart() -> TestResult {
    let tmp = fixture()?;
    for index in 0..=DISPLAY_PAGE_SIZE {
        fs::write(
            tmp.path()
                .join(format!("input/season/episode:{index:03}?.mkv")),
            b"clip",
        )?;
    }
    let (owner, connection) = start(tmp.path())?.into_parts();
    let host = Host::start(connection)?;
    let page = discover(&host)?;
    assert_eq!(page.total, DISPLAY_PAGE_SIZE + 1);
    assert_eq!(page.rows.len(), DISPLAY_PAGE_SIZE as usize);
    let first = page.rows.first().ok_or("empty page")?;
    assert_eq!(first.display_path.text, "season/episode:000?.mkv");
    let json = serde_json::to_string(&Response::Analysis(Some(page.clone())))?;
    assert!(!json.contains("/input/"));
    assert!(json.len() < 1024 * 1024);
    let Response::Analysis(Some(last)) = host.handle(Request::Analysis { offset: u64::MAX }) else {
        return Err("missing last page".into());
    };
    assert_eq!(last.offset, DISPLAY_PAGE_SIZE);
    assert_eq!(last.rows.len(), 1);
    assert_eq!(last.generation, page.generation);
    assert!(!serde_json::to_string(&queue(&host)?)?.contains("episode"));
    let stale = Request::CancelScan {
        generation: page.generation.clone(),
    };
    let second = discover(&host)?;
    assert_ne!(page.generation, second.generation);
    assert_eq!(
        host.handle(Request::Enqueue {
            generation: page.generation.clone(),
            selection: AnalysisSelection::Selected {
                row_ids: vec![first.id],
            },
            operation: Operation::Analyze,
            destination: None
        }),
        Response::Rejected
    );
    assert_eq!(queue(&host)?.queue.pending, 0);
    assert_eq!(host.handle(stale.clone()), Response::Rejected);
    assert_eq!(
        host.handle(Request::BasicScan {
            generation: page.generation,
            selection: AnalysisSelection::AllFiles,
        }),
        Response::Rejected
    );
    for row_ids in [vec![], vec![first.id; DISPLAY_PAGE_SIZE as usize + 1]] {
        let selection = AnalysisSelection::Selected { row_ids };
        assert_eq!(
            host.handle(Request::BasicScan {
                generation: second.generation.clone(),
                selection: selection.clone(),
            }),
            Response::Rejected
        );
        assert_eq!(
            host.handle(Request::Enqueue {
                generation: second.generation.clone(),
                selection,
                operation: Operation::Analyze,
                destination: None,
            }),
            Response::Rejected
        );
    }
    host.shutdown()?;
    owner.shutdown()?;

    let (owner, connection) = start(tmp.path())?.into_parts();
    let host = Host::start(connection)?;
    let current = discover(&host)?;
    assert_eq!(host.handle(stale), Response::Rejected);
    assert_eq!(
        host.handle(Request::CancelScan {
            generation: current.generation
        }),
        Response::Accepted
    );
    wait_for_analysis(&host, AnalysisActivity::Cancelled)?;
    host.shutdown()?;
    owner.shutdown()?;
    Ok(())
}

#[test]
fn selected_analysis_enforces_roles_and_edits_cannot_authorize_replacement() -> TestResult {
    let tmp = fixture()?;
    let input = tmp.path().join("input/season");
    fs::write(input.join("a.mkv"), b"clip")?;
    fs::write(input.join("b.mkv"), b"other")?;
    let (owner, connection) = start(tmp.path())?.into_parts();
    let host = Host::start(connection)?;
    let page = discover(&host)?;
    let [a, b] = page.rows.as_slice() else {
        return Err("wrong discovery count".into());
    };
    let destination = select(&host, LibraryRole::Output, None, "Converted")?;
    let enqueue = |id, operation, destination| {
        host.handle(Request::Enqueue {
            generation: page.generation.clone(),
            selection: AnalysisSelection::Selected { row_ids: vec![id] },
            operation,
            destination,
        })
    };
    assert_eq!(
        enqueue(a.id, Operation::Convert, None),
        Response::FileError(FileError::Denied)
    );
    assert!(matches!(
        enqueue(a.id, Operation::Analyze, None),
        Response::Added(AddSummary { added: 1, .. })
    ));
    assert!(matches!(
        enqueue(b.id, Operation::Convert, Some(destination)),
        Response::Added(AddSummary { added: 1, .. })
    ));
    let view = queue(&host)?;
    let [first, second] = view.queue.rows.as_slice() else {
        return Err("missing queue entries".into());
    };
    let edit = |edit| host.handle(Request::Edit(edit));
    assert_eq!(first.actions.change_to, None);
    assert_eq!(second.actions.change_to, Some(Operation::Analyze));
    assert!(!first.actions.move_up && first.actions.move_down);
    assert!(second.actions.move_up && !second.actions.move_down);
    assert_eq!(
        edit(QueueEdit::Operation {
            id: first.id,
            operation: Operation::Convert
        }),
        Response::Rejected
    );
    assert_eq!(
        edit(QueueEdit::Operation {
            id: second.id,
            operation: Operation::Analyze
        }),
        Response::Accepted
    );
    let updated = queue(&host)?;
    assert_eq!(
        updated
            .queue
            .rows
            .last()
            .and_then(|row| row.actions.change_to),
        Some(Operation::Convert)
    );
    assert_eq!(
        edit(QueueEdit::Operation {
            id: second.id,
            operation: Operation::Convert
        }),
        Response::Accepted
    );
    assert_eq!(
        edit(QueueEdit::Move {
            id: first.id,
            up: true
        }),
        Response::Rejected
    );
    assert_eq!(
        edit(QueueEdit::Move {
            id: second.id,
            up: true
        }),
        Response::Accepted
    );
    assert_eq!(
        queue(&host)?.queue.rows.first().map(|row| row.id),
        Some(second.id)
    );
    assert_eq!(
        edit(QueueEdit::Move {
            id: second.id,
            up: true
        }),
        Response::Rejected
    );
    assert_eq!(edit(QueueEdit::Retry { id: first.id }), Response::Rejected);
    assert_eq!(edit(QueueEdit::Remove { id: first.id }), Response::Accepted);
    fs::rename(&input, tmp.path().join("moved"))?;
    symlink(tmp.path().join("outside"), &input)?;
    assert!(matches!(
        enqueue(a.id, Operation::Analyze, None),
        Response::FileError(_)
    ));
    host.shutdown()?;
    owner.shutdown()?;

    let (owner, connection) = start(tmp.path())?.into_parts();
    let DriverEvent::Snapshot(snapshot) = connection.events.recv()? else {
        return Err("expected snapshot".into());
    };
    let [item] = snapshot.durable.queue.as_slice() else {
        return Err("unexpected queue".into());
    };
    assert_eq!(item.input, input.join("b.mkv"));
    assert_eq!(
        item.parameters.output_target,
        OutputTarget::SeparateFolder {
            directory: tmp.path().join("output"),
            source_root: Some(tmp.path().join("input")),
        }
    );
    assert_eq!(item.parameters.overwrite, OverwriteDecision::Deny);
    owner.shutdown()?;
    Ok(())
}

#[test]
fn server_settings_expose_only_remote_preferences() -> TestResult {
    let tmp = fixture()?;
    let config = config(tmp.path());
    let mut local_settings = crfty_core::Settings {
        last_input_folder: Some(tmp.path().join("private-input")),
        log_folder: Some(tmp.path().join("private-logs")),
        tools: crfty_core::ToolPathSettings {
            ffprobe: Some(tmp.path().join("private-ffprobe")),
            ..Default::default()
        },
        ..Default::default()
    };
    local_settings.output.separate_folder = Some(tmp.path().join("private-output"));
    fs::create_dir_all(config.data_dir)?;
    fs::write(config.config_path, serde_json::to_vec(&local_settings)?)?;
    let (owner, connection) = start(tmp.path())?.into_parts();
    let commands = connection.commands.clone();
    let host = Host::start(connection)?;
    let response = host.handle(Request::Settings);
    let json = serde_json::to_value(&response)?;
    let Response::Settings(mut settings) = response else {
        return Err("missing settings".into());
    };
    let body = json
        .get("settings")
        .and_then(serde_json::Value::as_object)
        .ok_or("missing settings body")?;
    assert_eq!(body.len(), 4);
    for field in ["last_input_folder", "log_folder", "output", "tools"] {
        assert!(!body.contains_key(field));
        let mut request = serde_json::to_value(Request::SaveSettings(settings.clone()))?;
        request
            .get_mut("save_settings")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("missing settings update body")?
            .insert(field.into(), serde_json::Value::Null);
        assert!(serde_json::from_value::<Request>(request).is_err());
    }
    settings.hardware_decode = !settings.hardware_decode;
    settings.background_analysis_cores = std::num::NonZeroU16::new(2);
    settings.privacy.anonymize_history = true;
    settings.scan_extensions = [crfty_core::VideoExtension::Mkv].into();
    assert_eq!(
        host.handle(Request::SaveSettings(settings.clone())),
        Response::Accepted
    );
    local_settings.scan_extensions = settings.scan_extensions.clone();
    local_settings.hardware_decode = settings.hardware_decode;
    local_settings.background_analysis_cores = settings.background_analysis_cores;
    local_settings.privacy = settings.privacy.clone();
    assert_eq!(commands.read_settings()?, local_settings);
    assert_eq!(host.handle(Request::Settings), Response::Settings(settings));
    fs::write(tmp.path().join("input/ignored.mp4"), b"clip")?;
    assert_eq!(discover(&host)?.total, 0);
    host.shutdown()?;
    owner.shutdown()?;
    Ok(())
}

fn missing_tools(base: &Path) -> TestResult<EngineRuntime> {
    let libraries = Libraries::restricted(
        [("Films".to_owned(), base.join("input"))].into(),
        [("Converted".to_owned(), base.join("output"))].into(),
    )?;
    let tool = LocatedTool {
        source: ToolSource::Settings,
        path: base.join("missing"),
    };
    let mut config = config(base);
    config.tools = ToolsConfig::Fixed(FixedTools {
        tools: LocatedTools {
            ab_av1: tool.clone(),
            ffmpeg: tool.clone(),
            ffprobe: tool,
        },
        revisions: ToolRevisions {
            ab_av1: "fixture".into(),
            ffmpeg: "fixture".into(),
            encoder: "fixture".into(),
        },
        hardware_decoders: Default::default(),
    });
    Ok(EngineRuntime::start_with_options(
        config,
        None,
        SleepPolicy::Allow,
        crfty_engine::coordinator::EngineOptions {
            libraries,
            ..Default::default()
        },
        || {},
    )?)
}

#[test]
fn failed_scans_hide_diagnostics_and_history_pages_remain_bound_to_the_query() -> TestResult {
    let tmp = fixture()?;
    for index in 0..=DISPLAY_PAGE_SIZE {
        fs::write(
            tmp.path()
                .join(format!("input/season/episode{index:03}.mkv")),
            b"clip",
        )?;
    }
    let (owner, connection) = missing_tools(tmp.path())?.into_parts();
    let host = Host::start(connection)?;
    let generation = discover(&host)?.generation;
    assert_eq!(
        host.handle(Request::BasicScan {
            generation,
            selection: AnalysisSelection::AllFiles,
        }),
        Response::Accepted
    );
    let scanned = wait_for_analysis(&host, AnalysisActivity::Ready)?;
    assert!(scanned.rows.iter().all(|row| row.standing.is_err()));
    let json = serde_json::to_string(&scanned)?;
    assert!(!json.contains("/input/"));
    assert!(!json.contains("supervise"));
    assert!(!json.contains("diagnostic"));
    let generation = discover(&host)?.generation;
    assert!(matches!(
        host.handle(Request::Enqueue {
            generation,
            selection: AnalysisSelection::AllFiles,
            operation: Operation::Analyze,
            destination: None
        }),
        Response::Added(AddSummary { added, .. }) if u64::from(added) == DISPLAY_PAGE_SIZE + 1
    ));
    assert_eq!(host.handle(Request::Start), Response::Accepted);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let view = queue(&host)?;
        if view.queue.session == SessionState::Idle && view.queue.pending == 0 {
            assert!(
                view.queue
                    .rows
                    .iter()
                    .all(|row| row.status == Status::Failed)
            );
            break;
        }
        if Instant::now() >= deadline {
            return Err("server queue did not complete".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let filter = HistoryFilter {
        search: "episode".into(),
        outcome: Some(HistoryOutcome::Failed),
        order: Order::Recorded,
        direction: Direction::Descending,
    };
    let Response::History(first) = host.handle(Request::History {
        cursor: None,
        filter: filter.clone(),
    }) else {
        return Err("missing history".into());
    };
    assert_eq!(first.matched, DISPLAY_PAGE_SIZE + 1);
    assert_eq!(first.entries.len(), DISPLAY_PAGE_SIZE as usize);
    let cursor = first.next.ok_or("missing next cursor")?;
    let json = serde_json::to_string(&first.entries)?;
    assert!(!json.contains("/input/"));
    assert!(json.len() < 1024 * 1024);
    let changed = HistoryFilter {
        search: "other".into(),
        ..filter.clone()
    };
    assert_eq!(
        host.handle(Request::History {
            cursor: Some(cursor.clone()),
            filter: changed
        }),
        Response::Rejected
    );
    let Response::History(last) = host.handle(Request::History {
        cursor: Some(cursor),
        filter,
    }) else {
        return Err("missing second page".into());
    };
    assert_eq!(last.revision, first.revision);
    assert_eq!(last.entries.len(), 1);
    assert!(last.next.is_none());
    assert_eq!(
        host.handle(Request::Statistics {
            utc_offset_minutes: i32::MAX
        }),
        Response::Rejected
    );
    let Response::Statistics { native, imported } = host.handle(Request::Statistics {
        utc_offset_minutes: 0,
    }) else {
        return Err("missing statistics".into());
    };
    assert_eq!(u64::from(native.runs.failed), DISPLAY_PAGE_SIZE + 1);
    assert!(imported.is_none());
    host.shutdown()?;
    owner.shutdown()?;
    Ok(())
}

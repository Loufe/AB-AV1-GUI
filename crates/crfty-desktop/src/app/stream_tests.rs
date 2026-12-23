use std::{
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisIntent, ExecutionSettings, JobPhase, JobProgress, Operation, QueueCommand, QueueItemId,
    RunId, SettingsCommand, Telemetry,
};
use crfty_engine::coordinator::{
    EngineConfig, EngineRuntime, PUBLIC_EVENT_CHANNEL_CAPACITY, ToolsConfig,
};

use super::*;

const TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn config(directory: &Path) -> EngineConfig {
    EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: ExecutionSettings::default(),
    }
}

pub(super) fn desktop(engine: EngineRuntime) -> Desktop {
    let (owner, connection) = engine.into_parts();
    let mut desktop = Desktop::default();
    desktop.actions.controller = Controller::attach(connection, Some(owner));
    desktop
}

/// Whether each labelled action is enabled in a connected local Queue view
/// of `durable` after selecting `row`. Clear completed lives in the More
/// menu, so it is reported last, after opening that menu.
pub(crate) fn local_queue_actions(
    durable: crfty_core::DurableState,
    tools: crfty_core::ToolAvailability,
    row: &str,
    labels: &[&str],
) -> Result<(Vec<bool>, bool), Box<dyn std::error::Error>> {
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };
    let directory = tempfile::tempdir()?;
    let mut desktop = desktop(EngineRuntime::start(config(directory.path()))?);
    let context = egui::Context::default();
    wait_until("a writable Queue that accepts commands", || {
        desktop.poll(&context);
        desktop.model.writable() && desktop.actions.can_control()
    })?;
    desktop.model.read.snapshot.durable = durable;
    desktop.model.read.tools = tools;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .build_ui_state(
            |ui, desktop: &mut Desktop| {
                let summary = desktop.queue.summary(&desktop.model);
                desktop
                    .queue
                    .show(ui, &desktop.model, &summary, &mut desktop.actions, false);
            },
            desktop,
        );
    harness.run();
    harness.get_by_role_and_label(egui::Role::Row, row).click();
    harness.run_steps(3);
    let enabled = |harness: &Harness<'_, Desktop>, label: &str| {
        harness
            .query_by_label(label)
            .is_some_and(|node| !node.accesskit_node().is_disabled())
    };
    let actions = labels
        .iter()
        .map(|label| enabled(&harness, label))
        .collect();
    harness.get_by_label("More").click();
    harness.run_steps(3);
    Ok((actions, enabled(&harness, "Clear completed")))
}

fn wait_until(expected: &str, mut step: impl FnMut() -> bool) -> Result<(), String> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if step() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Desktop did not reach the expected state: {expected}"
            ));
        }
        thread::sleep(Duration::from_millis(1));
    }
}

fn order(desktop: &Desktop) -> Vec<QueueItemId> {
    desktop
        .model
        .read
        .snapshot
        .durable
        .queue
        .iter()
        .map(|item| item.id)
        .collect()
}

fn file(directory: &Path, name: &str) -> std::io::Result<PathBuf> {
    let path = directory.join(name);
    std::fs::write(&path, b"synthetic video")?;
    Ok(path)
}

#[test]
fn stalled_desktop_recovers_committed_state_while_direct_results_keep_arriving()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let (wake, wakes) = mpsc::channel();
    let engine = EngineRuntime::start_with_options(
        config(directory.path()),
        None,
        crfty_engine::coordinator::SleepPolicy::Allow,
        Default::default(),
        move || {
            let _ = wake.send(());
        },
    )?;
    let commands = engine.commands.clone();
    let mut desktop = desktop(engine);
    let context = egui::Context::default();
    let media = directory.path().join("media");
    std::fs::create_dir(&media)?;
    let initial = file(&media, "initial.mkv")?;
    let old_generation = commands.begin_analysis_discovery(vec![media.clone()])?;
    commands.queue_add_paths(
        vec![initial],
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
    )?;
    wait_until("the first queued item and its completed discovery", || {
        desktop.poll_engine_events(&context)
            && desktop.model.writable()
            && desktop.model.read.snapshot.durable.queue.len() == 1
            && desktop
                .model
                .read
                .analysis
                .current
                .as_ref()
                .is_some_and(|analysis| {
                    analysis.id == old_generation
                        && analysis.activity == crfty_core::AnalysisActivity::Discovered
                })
    })?;
    assert!(desktop.model.history_browse_changed);
    desktop.model.history_browse_changed = false;
    desktop.model.notice(
        "Queue",
        NoticeSeverity::Info,
        "Synthetic reconnect notice".to_owned(),
    );
    desktop.model.read.session = SessionState::StopAfterCurrent;
    desktop.model.read.aggregates.runs.failed = 1;
    desktop.model.read.telemetry.insert(
        RunId(7),
        Telemetry {
            run_id: RunId(7),
            sequence: 1,
            phase: JobPhase::Encoding,
            progress: JobProgress::OutputPositionMs(100),
            fps_centi: None,
            eta_ms: None,
        },
    );

    // Queue addition and the discovery's reset, root row, file row and completion.
    // An uncounted wake would end the overflow wait before the buffer overflows.
    for _ in 0..5 {
        wakes.recv_timeout(TIMEOUT)?;
    }
    for _ in 0..PUBLIC_EVENT_CHANNEL_CAPACITY {
        assert!(matches!(
            commands.submit_queue(QueueCommand::ReorderPending {
                pending_order: Vec::new()
            }),
            Err(crfty_engine::driver::CommandError::Rejected { .. })
        ));
    }
    let hidden = file(&media, "while-stalled.mkv")?;
    desktop
        .actions
        .files(&context, View::Queue, "add while stalled", move |sender| {
            sender
                .queue_add_paths(
                    vec![hidden],
                    Operation::Convert,
                    AnalysisIntent::ReuseIfFresh,
                )
                .map(Completion::queued)
        });
    // The committed queue addition overflows the buffer and triggers the last wake.
    for _ in 0..=PUBLIC_EVENT_CHANNEL_CAPACITY {
        wakes.recv_timeout(TIMEOUT)?;
    }
    let fresh_generation = commands.begin_analysis_discovery(vec![media.clone()])?;
    let mut settings = desktop.model.read.snapshot.settings.clone();
    settings.hardware_decode = !settings.hardware_decode;
    commands.submit_settings(SettingsCommand::SetPreferences {
        settings: settings.clone(),
    })?;
    let (scoped_reply, scoped_ready) = mpsc::channel();
    desktop.actions.analysis_command(
        &context,
        old_generation,
        "cancel replaced analysis",
        move |sender| {
            let result = sender.cancel_analysis(old_generation);
            scoped_reply
                .send(result.is_err())
                .map_err(|error| error.to_string())?;
            result.map_err(|error| error.to_string())?;
            Ok(Completion::Done)
        },
    );
    assert!(scoped_ready.recv_timeout(TIMEOUT)?);

    // Later commits cannot wake the desktop once the overflow has ended its stream.
    assert_eq!(wakes.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(!desktop.poll_engine_events(&context));
    assert!(desktop.model.writable());
    wait_until("the file action settled while events are stalled", || {
        desktop
            .actions
            .settle(&context, &mut desktop.settings, &mut desktop.model, false);
        desktop.actions.files.is_none()
    })?;
    assert!(desktop.actions.control.is_some());
    assert_eq!(order(&desktop), [QueueItemId(1)]);
    assert_eq!(
        desktop
            .model
            .notices
            .back()
            .map(|notice| notice.message.as_str()),
        Some("Added 1 to the queue")
    );

    wait_until("reconnecting after the event buffer overflowed", || {
        desktop.poll_engine_events(&context);
        matches!(desktop.model.read.health, ReadHealth::Reconnecting)
    })?;
    assert_eq!(order(&desktop), [QueueItemId(1)]);
    assert!(!desktop.actions.can_use_files());
    assert!(!desktop.model.history_browse_changed);
    wait_until("a fresh snapshot with both queued items", || {
        desktop.poll_engine_events(&context)
            && desktop.model.writable()
            && desktop.model.read.snapshot.durable.queue.len() == 2
    })?;
    assert_eq!(order(&desktop), [QueueItemId(1), QueueItemId(2)]);
    assert!(desktop.actions.can_use_files());
    assert_eq!(desktop.model.read.snapshot.settings, settings);
    assert_eq!(desktop.model.read.session, SessionState::Idle);
    assert_eq!(desktop.model.read.aggregates, Default::default());
    assert!(desktop.model.read.telemetry.is_empty());
    assert_eq!(
        desktop
            .model
            .read
            .analysis
            .current
            .as_ref()
            .map(|analysis| analysis.id),
        Some(fresh_generation),
    );
    assert!(desktop.model.history_browse_changed);
    wait_until("the replaced Analysis command settled", || {
        desktop
            .actions
            .settle(&context, &mut desktop.settings, &mut desktop.model, true);
        desktop.actions.control.is_none()
    })?;
    assert!(!desktop.actions.feedback.contains_key(&View::Analysis));
    assert_eq!(
        desktop
            .model
            .notices
            .iter()
            .map(|notice| notice.message.as_str())
            .collect::<Vec<_>>(),
        ["Synthetic reconnect notice", "Added 1 to the queue"],
    );

    let after = file(&media, "after-reconnect.mkv")?;
    let (publish, committed) = mpsc::channel();
    let (release, finish) = mpsc::channel();
    desktop.actions.files(
        &context,
        View::Queue,
        "add after reconnect",
        move |sender| {
            let result = sender.queue_add_paths(
                vec![after],
                Operation::Convert,
                AnalysisIntent::ReuseIfFresh,
            );
            publish.send(()).map_err(|error| error.to_string())?;
            finish
                .recv_timeout(TIMEOUT)
                .map_err(|error| error.to_string())?;
            result.map(Completion::queued)
        },
    );
    committed.recv_timeout(TIMEOUT)?;
    let revision = desktop.model.queue_revision;
    wait_until("the third queued item", || {
        desktop.poll(&context);
        desktop.model.read.snapshot.durable.queue.len() == 3
    })?;
    let committed_order = [QueueItemId(1), QueueItemId(2), QueueItemId(3)];
    assert!(desktop.actions.files.is_some());
    assert_eq!(order(&desktop), committed_order);
    release.send(())?;
    wait_until("the file action settled after its commit", || {
        desktop.poll(&context);
        desktop.actions.files.is_none()
    })?;
    assert_eq!(order(&desktop), committed_order);
    assert_eq!(desktop.model.queue_revision, revision.wrapping_add(1));
    assert_eq!(
        desktop
            .model
            .notices
            .back()
            .map(|notice| notice.message.as_str()),
        Some("Added 1 to the queue"),
    );
    Ok(())
}

#[test]
fn close_during_startup_joins_the_unpublished_engine() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    let context = egui::Context::default();
    let config = config(path);
    let starting = config.clone();
    let (opened, ready) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let task = Task::spawn(&context, "startup", move || {
        let engine = EngineRuntime::start(starting).map_err(|error| error.to_string())?;
        opened.send(()).map_err(|error| error.to_string())?;
        wait.recv_timeout(TIMEOUT)
            .map_err(|error| error.to_string())?;
        Ok(engine)
    })?;
    let mut desktop = Desktop::default();
    desktop.actions.controller = Controller::Starting(Box::new(task));
    ready.recv_timeout(TIMEOUT)?;
    let sentinel = path.join("crfty.sentinel");
    assert!(sentinel.exists());
    let mut input = egui::RawInput::default();
    input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let output = context.run_logic(&input, |ctx| desktop.poll(ctx));
    assert!(
        !output
            .viewport_commands
            .values()
            .any(|commands| commands.contains(&egui::ViewportCommand::CancelClose))
    );
    release.send(())?;
    drop(desktop);
    assert!(!sentinel.exists());
    EngineRuntime::start(config)?.shutdown()?;
    Ok(())
}

#[test]
fn close_waits_for_recovery_or_fatal_state_without_using_the_stale_session() {
    let context = egui::Context::default();
    let mut desktop = Desktop {
        model: Model {
            read: crfty_engine::driver::read_model::ReadModel {
                health: ReadHealth::Reconnecting,
                session: SessionState::Running,
                ..Default::default()
            },
            ..Model::default()
        },
        ..Desktop::default()
    };
    let mut input = egui::RawInput::default();
    input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let closing = context.run_logic(&input, |ctx| desktop.poll_close(ctx, false));
    assert!(desktop.close == Close::WaitingForWorkers);
    assert!(
        closing
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .is_some_and(
                |commands| commands.contains(&egui::ViewportCommand::CancelClose)
                    && !commands.contains(&egui::ViewportCommand::Close),
            )
    );

    desktop.model.read.health = ReadHealth::Fatal("The engine stopped unexpectedly.".to_owned());
    let stopped = context.run_logic(&egui::RawInput::default(), |ctx| {
        desktop.poll_close(ctx, true)
    });
    assert!(desktop.close == Close::Ready);
    assert!(
        stopped
            .viewport_commands
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|commands| commands.contains(&egui::ViewportCommand::Close))
    );
}

#[test]
fn statistics_refresh_discards_a_reply_from_before_a_committed_import()
-> Result<(), Box<dyn std::error::Error>> {
    use egui_kittest::{Harness, kittest::Queryable};

    let directory = tempfile::tempdir()?;
    let export = directory.path().join("import.json");
    std::fs::write(
        &export,
        r#"{"import_version":2,"records":[{"record_key":"0000000000000001","status":"converted"}]}"#,
    )?;
    let engine = EngineRuntime::start(config(directory.path()))?;
    let commands = engine.commands.clone();
    let mut desktop = desktop(engine);
    desktop.view = View::Statistics;
    let context = egui::Context::default();
    let (published, ready) = mpsc::channel();
    let renderer = thread::current().id();
    context.set_repaint_observer(move |_| {
        if thread::current().id() != renderer {
            let _ = published.send(());
        }
    });

    desktop.poll(&context);
    let revision = desktop.model.read.revisions.statistics;
    context
        .run_ui(egui::RawInput::default(), |ui| desktop.render(ui))
        .drop_without_applying_deltas();
    ready.recv_timeout(TIMEOUT)?;
    assert!(desktop.actions.control.is_some());
    commands
        .import_history(&export)
        .map_err(|error| format!("import fixture failed: {error:?}"))?;
    wait_until("Statistics invalidated by the import", || {
        desktop.poll_engine_events(&context) && desktop.model.read.revisions.statistics != revision
    })?;
    wait_until("the outdated Statistics request settled", || {
        desktop
            .actions
            .settle(&context, &mut desktop.settings, &mut desktop.model, true);
        desktop.actions.control.is_none()
    })?;
    assert!(desktop.model.statistics.is_none());

    let mut harness = Harness::builder()
        .with_size(egui::vec2(1000.0, 660.0))
        .build_ui_state(
            |ui, desktop: &mut Desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            desktop,
        );
    wait_until("imported History shown in Statistics", || {
        harness.step();
        harness.query_by_label("Imported V2 History").is_some()
    })?;
    harness.get_by_label("Sizes recorded for 0 of 1");

    let desktop = harness.state_mut();
    let revision = desktop.model.read.revisions.statistics;
    let failure = "Synthetic Statistics read failure";
    assert!(
        desktop
            .actions
            .statistics_command(&context, revision, move |_| { Err(failure.to_owned()) })
    );
    ready.recv_timeout(TIMEOUT)?;
    desktop.actions.controller.disconnect_events()?;
    desktop.poll(&context);
    assert!(desktop.actions.control.is_some());
    assert!(desktop.model.statistics.is_some());
    wait_until("reconnected with the Statistics request settled", || {
        desktop.poll(&context);
        desktop.model.writable() && desktop.actions.control.is_none()
    })?;
    assert_ne!(desktop.model.read.revisions.statistics, revision);
    assert!(!desktop.actions.feedback.contains_key(&View::Statistics));
    assert!(desktop.model.notices.is_empty());

    assert!(desktop.actions.statistics_command(
        &context,
        desktop.model.read.revisions.statistics,
        move |_| Err(failure.to_owned())
    ));
    wait_until("the failed Statistics request settled", || {
        desktop.poll(&context);
        desktop.actions.control.is_none()
    })?;
    assert!(desktop.model.statistics.is_none());
    assert_eq!(
        desktop
            .actions
            .feedback
            .get(&View::Statistics)
            .and_then(|feedback| feedback.result.as_ref().err())
            .map(String::as_str),
        Some(failure)
    );
    Ok(())
}

pub(super) fn pending_queue(
    root: &Path,
    engine: EngineRuntime,
) -> Result<egui_kittest::Harness<'static, Desktop>, Box<dyn std::error::Error>> {
    let added = engine.commands.queue_add_paths(
        vec![
            file(root, "one.mkv")?,
            file(root, "two.mkv")?,
            file(root, "three.mkv")?,
        ],
        Operation::Analyze,
        AnalysisIntent::ReuseIfFresh,
    )?;
    assert_eq!(added.added, 3);
    let mut harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1000.0, 660.0))
        .build_ui_state(
            |ui, desktop: &mut Desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            desktop(engine),
        );
    wait_until("three pending items in a writable Queue", || {
        harness.step();
        order(harness.state()).len() == 3 && harness.state().model.writable()
    })?;
    Ok(harness)
}

#[test]
fn start_shortcut_cannot_confirm_queue_removal() -> Result<(), Box<dyn std::error::Error>> {
    use crate::ui::keys;
    use egui_kittest::kittest::Queryable;

    let directory = tempfile::tempdir()?;
    let engine = EngineRuntime::start(config(directory.path()))?;
    let mut harness = pending_queue(directory.path(), engine)?;
    let original = order(harness.state());
    harness.get_by_label("More").click();
    harness.run_steps(3);
    harness.get_by_label("Clear queue…").click();
    harness.run_steps(3);
    harness.get_by_label("Clear queue").focus();
    harness.run_steps(3);
    assert!(harness.get_by_label("Clear queue").is_focused());
    harness.key_press_modifiers(keys::START.modifiers, keys::START.logical_key);
    harness.run_steps(3);
    assert!(harness.get_by_label("Clear queue").is_focused());
    assert_eq!(order(harness.state()), original);
    harness.key_press(egui::Key::Enter);
    wait_until("an empty Queue after confirming the removal", || {
        harness.step();
        order(harness.state()).is_empty()
    })?;
    Ok(())
}

#[test]
fn queue_rejection_preserves_committed_order_and_remaining_keyboard_selection()
-> Result<(), Box<dyn std::error::Error>> {
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let engine = EngineRuntime::start(config(root))?;
    let commands = engine.commands.clone();
    let mut harness = pending_queue(root, engine)?;
    harness
        .get_by_role_and_label(egui::Role::Row, "two.mkv, Analyze, Pending")
        .click();
    harness.run_steps(3);
    harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
    harness.run_steps(3);
    let focus = harness
        .ctx
        .memory(|memory| memory.focused())
        .ok_or("missing table focus")?;
    harness.get_by_label("2 selected");
    harness.get_by_label("3 pending");

    let row = |harness: &Harness<'_, Desktop>, name: &str| {
        harness
            .get_by_role_and_label(egui::Role::Row, &format!("{name}.mkv, Analyze, Pending"))
            .rect()
    };
    let drag_block = |harness: &mut Harness<'_, Desktop>| {
        let source = row(harness, "two").center();
        let first = row(harness, "one");
        let destination = egui::pos2(source.x, first.top() + 2.0);
        harness.hover_at(source);
        harness.drag_at(source);
        harness.step();
        harness.hover_at(destination);
        harness.step();
        assert!(egui::DragAndDrop::has_payload_of_type::<
            fastframe_ui::TableRows,
        >(&harness.ctx));
        destination
    };
    let release_at = |harness: &Harness<'_, Desktop>, pos| {
        harness.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
    };
    let drop = drag_block(&mut harness);
    let revision = harness.state().model.queue_revision;
    harness.state_mut().actions.controller.disconnect_events()?;
    wait_until("reconnected with a new Queue revision", || {
        harness.step();
        harness.state().model.writable() && harness.state().model.queue_revision != revision
    })?;
    release_at(&harness, drop);
    harness.step();
    assert!(harness.state().actions.can_control());
    assert_eq!(
        order(harness.state()),
        [QueueItemId(1), QueueItemId(2), QueueItemId(3)]
    );
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(focus));
    harness.get_by_label("2 selected");

    let drop = drag_block(&mut harness);
    release_at(&harness, drop);
    wait_until("the dragged items moved to the front", || {
        harness.step();
        order(harness.state()) == [QueueItemId(2), QueueItemId(3), QueueItemId(1)]
            && harness.state().actions.can_control()
    })?;
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(focus));
    harness.get_by_label("2 selected");

    harness.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowDown);
    wait_until("the keyboard reorder back to the original order", || {
        harness.step();
        order(harness.state()) == [QueueItemId(1), QueueItemId(2), QueueItemId(3)]
            && harness.state().actions.can_control()
    })?;

    let context = harness.ctx.clone();
    let (release, wait) = mpsc::channel();
    assert!(harness.state_mut().actions.command(
        &context,
        View::Queue,
        "submit stale reorder",
        move |sender| {
            wait.recv_timeout(TIMEOUT)
                .map_err(|error| error.to_string())?;
            accepted(sender.submit_queue(QueueCommand::ReorderPending {
                pending_order: vec![QueueItemId(2), QueueItemId(3), QueueItemId(1)],
            }))?;
            Ok(Completion::Done)
        },
    ));
    commands.submit_queue(QueueCommand::RemoveMany {
        item_ids: vec![QueueItemId(2)],
    })?;
    wait_until("the second item removed", || {
        harness.step();
        order(harness.state()) == [QueueItemId(1), QueueItemId(3)]
    })?;
    release.send(())?;
    wait_until("the stale reorder rejected", || {
        harness.step();
        harness
            .state()
            .actions
            .feedback
            .get(&View::Queue)
            .is_some_and(|feedback| feedback.result.is_err())
    })?;
    assert_eq!(order(harness.state()), [QueueItemId(1), QueueItemId(3)]);
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(focus));
    harness.get_by_label("1 selected");
    harness.get_by_label("2 pending");
    let reason = harness
        .state()
        .actions
        .feedback
        .get(&View::Queue)
        .and_then(|feedback| feedback.result.as_ref().err())
        .ok_or("missing reorder rejection")?;
    harness.get_by_label(reason);

    let move_up = harness.get_by_role_and_label(egui::Role::Button, "Move up");
    assert!(!move_up.accesskit_node().is_disabled());
    harness.key_press_modifiers(egui::Modifiers::ALT, egui::Key::ArrowUp);
    wait_until("the third item moved to the front", || {
        harness.step();
        order(harness.state()) == [QueueItemId(3), QueueItemId(1)]
            && harness.state().actions.can_control()
    })?;
    assert!(!harness.state().actions.feedback.contains_key(&View::Queue));
    assert_eq!(harness.ctx.memory(|memory| memory.focused()), Some(focus));
    Ok(())
}

#[test]
fn queue_rejection_behind_history_keeps_history_focus_and_queue_selection()
-> Result<(), Box<dyn std::error::Error>> {
    use egui_kittest::kittest::{NodeT, Queryable};

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let export = root.join("import.json");
    std::fs::write(
        &export,
        r#"{"import_version":2,"records":[{"record_key":"0000000000000001","status":"converted"}]}"#,
    )?;
    let engine = EngineRuntime::start(config(root))?;
    let commands = engine.commands.clone();
    commands
        .import_history(&export)
        .map_err(|error| format!("import fixture failed: {error:?}"))?;
    let mut harness = pending_queue(root, engine)?;
    harness
        .get_by_role_and_label(egui::Role::Row, "two.mkv, Analyze, Pending")
        .click();
    harness.run_steps(3);
    harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowDown);
    harness.run_steps(3);
    harness.get_by_label("2 selected");

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    wait_until("the History table", || {
        harness.step();
        harness
            .query_by_role_and_label(egui::Role::Table, "Conversion history")
            .is_some()
    })?;
    let history_focus = harness
        .ctx
        .memory(|memory| memory.focused())
        .ok_or("missing History table focus")?;
    assert!(
        harness
            .get_by_role_and_label(egui::Role::Table, "Conversion history")
            .is_focused()
    );

    let context = harness.ctx.clone();
    let (release, wait) = mpsc::channel();
    assert!(harness.state_mut().actions.command(
        &context,
        View::Queue,
        "submit stale reorder",
        move |sender| {
            wait.recv_timeout(TIMEOUT)
                .map_err(|error| error.to_string())?;
            accepted(sender.submit_queue(QueueCommand::ReorderPending {
                pending_order: vec![QueueItemId(2), QueueItemId(3), QueueItemId(1)],
            }))?;
            Ok(Completion::Done)
        },
    ));
    commands.submit_queue(QueueCommand::RemoveMany {
        item_ids: vec![QueueItemId(2)],
    })?;
    wait_until("the second item removed", || {
        harness.step();
        order(harness.state()) == [QueueItemId(1), QueueItemId(3)]
    })?;
    release.send(())?;
    wait_until("the stale reorder rejected", || {
        harness.step();
        harness
            .state()
            .actions
            .feedback
            .get(&View::Queue)
            .is_some_and(|feedback| feedback.result.is_err())
    })?;
    harness.run_steps(3);
    assert!(harness.state().view == View::History);
    assert_eq!(
        harness.ctx.memory(|memory| memory.focused()),
        Some(history_focus)
    );
    assert!(
        harness
            .get_by_role_and_label(egui::Role::Table, "Conversion history")
            .is_focused()
    );
    harness.get_by_label("A request failed in the Queue view.");

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num1);
    harness.run_steps(3);
    let reason = harness
        .state()
        .actions
        .feedback
        .get(&View::Queue)
        .and_then(|feedback| feedback.result.as_ref().err())
        .ok_or("missing reorder rejection")?
        .clone();
    harness.get_by_label(&reason);
    harness.get_by_label("1 selected");
    harness.get_by_label("2 pending");
    assert_eq!(
        harness
            .get_by_role_and_label(egui::Role::Row, "three.mkv, Analyze, Pending")
            .accesskit_node()
            .toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    assert_eq!(
        harness
            .get_by_role_and_label(egui::Role::Row, "one.mkv, Analyze, Pending")
            .accesskit_node()
            .toggled(),
        Some(egui::accesskit::Toggled::False)
    );

    for (key, expected) in [
        (egui::Key::ArrowUp, [QueueItemId(3), QueueItemId(1)]),
        (egui::Key::ArrowDown, [QueueItemId(1), QueueItemId(3)]),
    ] {
        harness.key_press_modifiers(egui::Modifiers::ALT, key);
        wait_until("the selected item moved by the keyboard", || {
            harness.step();
            order(harness.state()) == expected && harness.state().actions.can_control()
        })?;
    }
    Ok(())
}

#[test]
fn history_reads_only_while_it_is_the_active_view() -> Result<(), Box<dyn std::error::Error>> {
    use egui_kittest::kittest::Queryable;

    let directory = tempfile::tempdir()?;
    let export = directory.path().join("import.json");
    std::fs::write(
        &export,
        r#"{"import_version":2,"records":[{"record_key":"0000000000000001","status":"converted"}]}"#,
    )?;
    let engine = EngineRuntime::start(config(directory.path()))?;
    let commands = engine.commands.clone();
    let mut harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(1000.0, 660.0))
        .build_ui_state(
            |ui, desktop: &mut Desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            desktop(engine),
        );
    wait_until("a writable desktop outside History", || {
        harness.step();
        assert!(!crate::history::tests::requested(&harness.state().history));
        harness.state().model.writable()
    })?;
    let revision = harness.state().model.read.revisions.history;
    commands
        .import_history(&export)
        .map_err(|error| format!("import fixture failed: {error:?}"))?;
    wait_until("History invalidated by the import", || {
        harness.step();
        assert!(!crate::history::tests::requested(&harness.state().history));
        harness.state().model.read.revisions.history != revision
    })?;
    for _ in 0..5 {
        harness.step();
        assert!(!crate::history::tests::requested(&harness.state().history));
    }

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    harness.step();
    assert!(harness.state().view == View::History);
    wait_until("the imported record in History", || {
        harness.step();
        harness
            .query_by_label("Record 1 · Path unavailable, Converted")
            .is_some()
    })?;
    Ok(())
}

#[test]
fn disconnected_command_and_event_channels_disable_submissions()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = config(directory.path());
    let mut stopped = EngineRuntime::start(config.clone())?;
    let commands = stopped.commands.clone();
    let events = std::mem::replace(&mut stopped.events, mpsc::channel().1);
    stopped.shutdown()?;

    // Retain the closed endpoints across restart to exercise the failed
    // resubscription without adding a driver shutdown command to the UI.
    let mut engine = EngineRuntime::start(config)?;
    engine.commands = commands;
    engine.events = events;
    let mut desktop = desktop(engine);
    desktop.poll(&egui::Context::default());
    assert!(matches!(desktop.model.read.health, ReadHealth::Fatal(_)));
    assert!(!desktop.actions.can_control());
    assert!(!desktop.actions.can_use_files());
    Ok(())
}

#[test]
fn closing_prompts_for_an_owned_session_and_leaves_a_borrowed_session_running()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let config = config(directory.path());
    let (owner, connection) = EngineRuntime::start(config.clone())?.into_parts();
    let host = connection.commands.clone();
    let context = egui::Context::default();
    let mut window = Desktop::default();
    window.actions.controller = Controller::attach(connection, None);
    wait_until("a writable borrowed window", || {
        window.poll_engine_events(&context) && window.model.writable()
    })?;
    let media = file(directory.path(), "before.mkv")?;
    host.queue_add_paths(
        vec![media],
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
    )?;
    wait_until("the first item in the borrowed window", || {
        window.poll_engine_events(&context) && order(&window) == [QueueItemId(1)]
    })?;
    window.model.read.session = SessionState::Running;
    let mut input = egui::RawInput::default();
    input
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .events
        .push(egui::ViewportEvent::Close);
    let output = context.run_logic(&input, |ctx| window.poll_close(ctx, true));
    assert!(
        !output
            .viewport_commands
            .values()
            .any(|commands| commands.contains(&egui::ViewportCommand::CancelClose))
    );
    drop(window);
    let media = file(directory.path(), "after.mkv")?;
    let added = host.queue_add_paths(
        vec![media],
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
    )?;
    assert_eq!(added.added, 1);
    owner.shutdown()?;
    let mut reopened = desktop(EngineRuntime::start(config)?);
    wait_until("both items after reopening", || {
        reopened.poll_engine_events(&context)
            && order(&reopened) == [QueueItemId(1), QueueItemId(2)]
    })?;
    reopened.model.read.session = SessionState::Running;
    let output = context.run_logic(&input, |ctx| reopened.poll_close(ctx, true));
    assert!(reopened.close == Close::Confirm);
    assert!(
        output
            .viewport_commands
            .values()
            .any(|commands| commands.contains(&egui::ViewportCommand::CancelClose))
    );
    Ok(())
}

use std::sync::mpsc::{Receiver, channel};

use super::*;
use crate::ui::keys;

const QUEUE: &str = "Conversion queue";
const HISTORY: &str = "Conversion history";

fn window(page: QueueView) -> Result<(Harness<'static, Window>, Receiver<Request>), String> {
    let (record, sent) = channel();
    let mut client = controller()?;
    client.page = page.clone();
    client.requests = Requests::start(move |request| {
        if !matches!(request, Request::View { .. }) {
            let _ = record.send(request);
        }
        Ok(Response::View(page.clone()))
    })?;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    harness.run_steps(3);
    Ok((harness, sent))
}

fn drop_link(harness: &mut Harness<'_, Window>) {
    let controller = &mut harness.state_mut().controller;
    controller.failed("Link lost".into(), true);
    harness.run_steps(3);
}

fn receive(harness: &mut Harness<'_, Window>, page: QueueView) {
    harness.state_mut().controller.accept(Update {
        page: Ok(page),
        reply: None,
        notice: None,
    });
    harness.run_steps(3);
}

fn open(harness: &mut Harness<'_, Window>, key: egui::Key) {
    harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
    harness.run_steps(3);
}

fn select(harness: &mut Harness<'_, Window>, row: &str) {
    harness.get_by_role_and_label(egui::Role::Row, row).click();
    harness.run_steps(3);
    assert!(selected(harness, row));
}

#[track_caller]
fn enabled(harness: &Harness<'_, Window>, label: &str) -> bool {
    let node = harness.query_by_label(label);
    assert!(node.is_some(), "{label}");
    node.is_some_and(|node| !node.accesskit_node().is_disabled())
}

fn press(harness: &mut Harness<'_, Window>, shortcut: egui::KeyboardShortcut) {
    harness.key_press_modifiers(shortcut.modifiers, shortcut.logical_key);
    harness.run_steps(3);
}

#[test]
fn a_selected_job_keeps_focus_but_accepts_no_action_until_the_page_is_confirmed()
-> Result<(), String> {
    let pending = |id, name| (id, name, QueueItemState::Queued);
    let before = [
        pending(1, "a.mkv"),
        pending(2, "b.mkv"),
        pending(3, "c.mkv"),
    ];
    // Another edit committed while the link was down.
    let after = [
        pending(3, "c.mkv"),
        pending(2, "b.mkv"),
        pending(1, "a.mkv"),
    ];
    let row = "b.mkv, Analyze, Pending";
    let mut reconnecting = served(&queue(&before), &SessionState::Idle);
    reconnecting.health = Health::Reconnecting;
    for interruption in [None, Some(reconnecting)] {
        let (mut harness, sent) = window(served(&queue(&before), &SessionState::Idle))?;
        select(&mut harness, row);
        assert!(focused(&harness, QUEUE));
        let controls = ["Remove selected", "Move up", "Move down"];
        assert!(controls.iter().all(|label| enabled(&harness, label)));

        match interruption {
            None => drop_link(&mut harness),
            Some(page) => receive(&mut harness, page),
        }
        assert!(selected(&harness, row) && focused(&harness, QUEUE));
        assert!(!controls.iter().any(|label| enabled(&harness, label)));
        for shortcut in [keys::REMOVE, keys::UP, keys::DOWN, keys::START] {
            press(&mut harness, shortcut);
        }
        assert!(sent.try_recv().is_err());
        assert!(!harness.state().controller.requests.busy());

        receive(&mut harness, served(&queue(&after), &SessionState::Idle));
        assert!(selected(&harness, row) && focused(&harness, QUEUE));
        assert!(controls.iter().all(|label| enabled(&harness, label)));
        press(&mut harness, keys::REMOVE);
        assert_eq!(
            sent.recv_timeout(Duration::from_secs(5)),
            Ok(Request::Edit(QueueEdit::Remove { id: 2 }))
        );
    }
    Ok(())
}

#[test]
fn a_reconnect_clears_a_job_that_left_the_page_and_holds_back_a_retry() -> Result<(), String> {
    let pending = (1, "a.mkv", QueueItemState::Queued);
    let failed = (
        2,
        "b.mkv",
        QueueItemState::Finished(ItemOutcome::Incomplete),
    );
    let page = served(&queue(&[pending.clone(), failed]), &SessionState::Idle);
    let (mut harness, _sent) = window(page.clone())?;
    let row = "b.mkv, Analyze, Interrupted";
    select(&mut harness, row);
    assert!(enabled(&harness, "Retry"));
    drop_link(&mut harness);
    assert!(selected(&harness, row) && !enabled(&harness, "Retry"));
    receive(&mut harness, page);
    assert!(selected(&harness, row) && enabled(&harness, "Retry"));

    drop_link(&mut harness);
    receive(
        &mut harness,
        served(&queue(&[pending]), &SessionState::Idle),
    );
    assert!(
        harness
            .state()
            .controller
            .workspace
            .queue
            .selection
            .is_empty()
    );
    assert!(harness.query_by_label("Remove selected").is_none());
    Ok(())
}

#[test]
fn an_open_cancel_menu_accepts_no_action_until_the_page_is_confirmed() -> Result<(), String> {
    use crfty_core::queue_projection::{ActiveRow, Activity, Progress};
    use crfty_core::{JobPhase, RunId};
    let mut page = page();
    page.queue.session = SessionState::Running;
    let row = page.queue.rows.first_mut().ok_or("missing queue row")?;
    row.status = Status::Active;
    row.actions = RowActions {
        cancel: true,
        ..RowActions::default()
    };
    let active = ActiveRow {
        run_id: RunId(42),
        row: row.clone(),
        slot: None,
        progress: Progress {
            phase: JobPhase::Receiving,
            activity: Activity::Working,
            fps_centi: None,
            eta_ms: None,
        },
    };
    page.queue.active.push(active);
    let (mut harness, sent) = window(page.clone())?;
    let (menu, stop) = ("Cancel this file…", "Stop this file");
    harness
        .get_by_role_and_label(egui::Role::Table, QUEUE)
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::ArrowDown);
    harness.run_steps(3);
    harness.get_by_label(menu).click();
    harness.run_steps(3);
    assert!(enabled(&harness, stop));

    // The harness renders without polling, so the exchange stays outstanding.
    let ctx = harness.ctx.clone();
    let controller = &mut harness.state_mut().controller;
    controller.submit(&ctx, Request::View { offset: 0 });
    harness.run_steps(3);
    assert!(!enabled(&harness, menu) && !enabled(&harness, stop));
    harness.get_by_label(stop).click();
    harness.run_steps(3);
    let controller = &mut harness.state_mut().controller;
    let deadline = Instant::now() + Duration::from_secs(5);
    while controller.requests.busy() && Instant::now() < deadline {
        controller.poll(&ctx);
        std::thread::yield_now();
    }
    assert!(!controller.requests.busy());
    assert!(sent.try_recv().is_err());
    // The click closed the menu, even on a disabled button.
    harness.run_steps(3);
    harness.get_by_label(menu).click();
    harness.run_steps(3);
    assert!(enabled(&harness, stop));
    drop_link(&mut harness);
    assert!(!enabled(&harness, menu));
    assert!(
        harness
            .query_by_label(stop)
            .is_none_or(|node| node.accesskit_node().is_disabled())
    );

    receive(&mut harness, page);
    harness.get_by_label(menu).click();
    harness.run_steps(3);
    harness.get_by_label(stop).click();
    harness.run_steps(3);
    assert_eq!(
        sent.recv_timeout(Duration::from_secs(5)),
        Ok(Request::CancelRun { run_id: RunId(42) })
    );
    Ok(())
}

#[test]
fn a_reconnect_keeps_a_history_record_only_while_the_first_page_lists_it() -> Result<(), String> {
    let (mut harness, _sent) = window(page())?;
    open(&mut harness, egui::Key::Num3);
    respond(&mut harness, Response::History(history_page(1, 1)));
    let row = "clip-2.mkv, Stopped";
    select(&mut harness, row);
    assert!(focused(&harness, HISTORY));
    // The first refresh reports a new revision, the second one drops the record.
    for (first, survives) in [(1, true), (3, false)] {
        drop_link(&mut harness);
        assert!(selected(&harness, row) && focused(&harness, HISTORY));
        assert!(!enabled(&harness, "Next page"));
        assert!(!enabled(&harness, "Refresh History"));

        let mut confirmed = harness.state().controller.page.clone();
        if survives {
            confirmed.revisions.history += 1;
        }
        receive(&mut harness, confirmed);
        assert!(!enabled(&harness, "Refresh History"));
        assert_eq!(
            harness.query_by_label("Next page").is_some(),
            !survives,
            "a new revision discards the last page"
        );
        let (requested, query) = respond(
            &mut harness,
            Response::History(history_page(first, first + 1)),
        );
        assert!(requested);
        assert!(matches!(query, Request::History { cursor: None, .. }));
        assert!(focused(&harness, HISTORY));
        assert_eq!(harness.query_by_label("Close details").is_some(), survives);
        if survives {
            assert!(selected(&harness, row));
        }
    }
    Ok(())
}

#[test]
fn a_reconnect_from_the_end_of_a_later_history_page_shows_the_top_of_the_first()
-> Result<(), String> {
    let (mut harness, _sent) = window(page())?;
    open(&mut harness, egui::Key::Num3);
    respond(&mut harness, Response::History(history_page(1, 1)));
    harness.get_by_label("Next page").click();
    harness.run_steps(3);
    respond(
        &mut harness,
        Response::History(history_page(DISPLAY_PAGE_SIZE + 1, 1)),
    );
    harness
        .get_by_role_and_label(egui::Role::Table, HISTORY)
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::End);
    harness.run_steps(3);
    let last = format!("clip-{}.mkv, Stopped", 2 * DISPLAY_PAGE_SIZE);
    assert!(selected(&harness, &last));

    drop_link(&mut harness);
    receive(&mut harness, page());
    assert!(selected(&harness, &last));
    respond(&mut harness, Response::History(history_page(1, 1)));
    assert!(!selected(&harness, "clip-1.mkv, Stopped"));
    Ok(())
}

#[test]
fn a_changed_namespace_clears_every_selection_and_cursor_despite_matching_ids() -> Result<(), String>
{
    for disconnected in [false, true] {
        let (mut harness, _sent) = window(page())?;
        let job = "Episode 01.mkv, Analyze, Pending";
        let file = "Films/Clip: 01?.mkv, Discovered, —";
        let second = DISPLAY_PAGE_SIZE + 1;
        let record = format!("clip-{second}.mkv, Stopped");
        select(&mut harness, job);
        open(&mut harness, egui::Key::Num2);
        respond(
            &mut harness,
            Response::Analysis(Some(analysis_page("host-1"))),
        );
        select(&mut harness, file);
        open(&mut harness, egui::Key::Num3);
        respond(&mut harness, Response::History(history_page(1, 1)));
        harness.get_by_label("Next page").click();
        harness.run_steps(3);
        respond(&mut harness, Response::History(history_page(second, 1)));
        select(&mut harness, &record);
        assert!(matches!(
            harness.state().controller.workspace.query(0),
            Request::History {
                cursor: Some(_),
                ..
            }
        ));

        if disconnected {
            drop_link(&mut harness);
        }
        let mut restarted = page();
        restarted.namespace = "replacement".into();
        receive(&mut harness, restarted);
        harness.get_by_label("Reading History");
        // The replacement lists the same record on its first page.
        let (requested, query) = respond(&mut harness, Response::History(history_page(second, 1)));
        assert!(requested);
        assert!(matches!(query, Request::History { cursor: None, .. }));
        assert!(!selected(&harness, &record));

        open(&mut harness, egui::Key::Num2);
        assert!(
            harness
                .query_by_role_and_label(egui::Role::Row, file)
                .is_none()
        );
        respond(
            &mut harness,
            Response::Analysis(Some(analysis_page("replacement-1"))),
        );
        assert!(!selected(&harness, file));
        harness.get_by_label("Scan all (1)");

        open(&mut harness, egui::Key::Num1);
        assert!(!selected(&harness, job));
        assert!(harness.query_by_label("Remove selected").is_none());
    }
    Ok(())
}

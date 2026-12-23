mod evidence;
mod landing;
#[cfg(target_os = "linux")]
mod lifecycle;
mod polling;
mod reconnect;

use super::*;
use crate::ui::Density;
use crfty_core::{
    AnalysisIntent, AnalysisRowId, AnalysisSelection, DISPLAY_PAGE_SIZE, DurableState, ItemOutcome,
    LocatedTool, LocatedTools, Operation, OutputTarget, OverwriteDecision, QueueItem, QueueItemId,
    QueueItemState, SessionState, SkipKind, ToolAvailability, ToolSource, ToolVerification,
    queue_projection::{RowActions, Status, queue_page},
};
use crfty_engine::libraries::LibraryRole;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use std::cell::RefCell;

fn located_tools() -> ToolAvailability {
    let tool = |name: &str| LocatedTool {
        source: ToolSource::SearchPath,
        path: name.into(),
    };
    ToolAvailability::Located {
        tools: LocatedTools {
            ab_av1: tool("ab-av1"),
            ffmpeg: tool("ffmpeg"),
            ffprobe: tool("ffprobe"),
        },
        verification: ToolVerification::Pending,
    }
}

fn queue(items: &[(u64, &str, QueueItemState)]) -> DurableState {
    DurableState {
        queue: items
            .iter()
            .map(|(id, name, state)| QueueItem {
                id: QueueItemId(*id),
                last_run: state.active_run_id(),
                input: (*name).into(),
                parameters: crfty_core::JobParameters {
                    operation: Operation::Analyze,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
                state: state.clone(),
            })
            .collect(),
        ..DurableState::default()
    }
}

fn served(durable: &DurableState, session: &SessionState) -> QueueView {
    QueueView {
        namespace: "host".into(),
        revisions: Default::default(),
        queue: queue_page(
            durable,
            session,
            &located_tools(),
            &Default::default(),
            Instant::now(),
            0,
        ),
        health: Health::Ready,
        add: None,
    }
}

fn page() -> QueueView {
    served(
        &queue(&[(12, "Episode 01.mkv", QueueItemState::Queued)]),
        &SessionState::Idle,
    )
}

fn controller() -> Result<Controller, String> {
    let profile = Profile::new(1, "a".repeat(64)).map_err(|error| error.to_string())?;
    let client = Arc::new(Client::new(profile).map_err(|error| error.to_string())?);
    let requests = {
        let client = Arc::clone(&client);
        Requests::start(move |request| client.request(request))?
    };
    Ok(Controller {
        client,
        page: page(),
        requests,
        polling: false,
        waiting: None,
        adding: false,
        workspace: Workspace::default(),
        browser: None,
        refresh_at: None,
        disconnected: None,
        notice: None,
    })
}

#[test]
fn lost_start_acknowledgement_is_followed_only_by_a_view() {
    for lost in [Err(RequestError::Unavailable), Ok(Response::Unknown)] {
        let sent = RefCell::new(Vec::new());
        let committed = served(
            &queue(&[(12, "Episode 01.mkv", QueueItemState::Queued)]),
            &SessionState::Running,
        );
        let result = exchange(Request::Start, 50, |request| {
            sent.borrow_mut().push(request.clone());
            match request {
                Request::Start => lost.clone(),
                _ => Ok(Response::View(committed.clone())),
            }
        });
        assert_eq!(
            sent.into_inner(),
            [Request::Start, Request::View { offset: 50 }]
        );
        assert_eq!(result.page, Ok(committed));
        assert!(result.notice.is_some());
    }
}

#[test]
fn connection_loss_freezes_actions_until_a_fresh_view() -> Result<(), String> {
    let mut client = controller()?;
    assert!(client.allows(&Request::Start));
    client.failed("Disconnected".into(), true);
    assert!(!client.allows(&Request::Start));
    assert!(client.allows(&Request::View { offset: 0 }));
    client.page = served(
        &queue(&[(12, "Episode 01.mkv", QueueItemState::Queued)]),
        &SessionState::Running,
    );
    assert!(!client.allows(&Request::Drain));
    client.disconnected = None;
    client.page.health = Health::Reconnecting;
    assert!(!client.allows(&Request::Drain));
    client.page.health = Health::Ready;
    assert!(client.allows(&Request::Drain));
    assert!(!client.allows(&Request::Start));
    client.failed("Unauthorized".into(), false);
    assert!(client.refresh_at.is_none());
    Ok(())
}

#[test]
fn cancellation_targets_only_the_current_assignment() -> Result<(), String> {
    use crfty_core::queue_projection::{ActiveRow, Activity, Progress};
    use crfty_core::{ExecutionSlotId, JobPhase, RunId};
    let mut client = controller()?;
    let request = Request::CancelRun { run_id: RunId(42) };
    let mut active = ActiveRow {
        run_id: RunId(42),
        row: client
            .page
            .queue
            .rows
            .first()
            .ok_or("missing queue row")?
            .clone(),
        slot: Some(ExecutionSlotId::FIRST_REMOTE),
        progress: Progress {
            phase: JobPhase::Receiving,
            activity: Activity::Transfer {
                received_bytes: 1,
                total_bytes: 10,
            },
            fps_centi: None,
            eta_ms: None,
        },
    };
    active.row.status = Status::Active;
    client.page.queue.active.push(active.clone());
    assert!(!client.allows(&request));
    active.row.actions = RowActions {
        cancel: true,
        ..RowActions::default()
    };
    client.page.queue.active = vec![active.clone()];
    assert!(client.allows(&request));
    active.run_id = RunId(43);
    client.page.queue.active = vec![active];
    assert!(!client.allows(&request));
    Ok(())
}

#[test]
fn start_shortcut_never_activates_the_server_browser_or_drain() -> Result<(), String> {
    use crate::ui::keys;

    for session in [SessionState::Idle, SessionState::Running] {
        let mut client = controller()?;
        let (record, requests) = std::sync::mpsc::channel();
        client.page = served(
            &queue(&[(12, "Episode 01.mkv", QueueItemState::Queued)]),
            &session,
        );
        client.requests = Requests::start(move |request| {
            let _ = record.send(request.clone());
            match request {
                Request::View { .. } => Ok(Response::View(page())),
                _ => Ok(Response::Accepted),
            }
        })?;
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, window: &mut Window| window.render(ui),
                Window::new(&egui::Context::default(), client, "home".into(), false),
            );
        let idle = session == SessionState::Idle;
        let label = if idle {
            "Add from server…"
        } else {
            crate::queue::DRAIN_LABEL
        };
        harness.get_by_label(label).focus();
        harness.run_steps(3);
        assert!(harness.get_by_label(label).is_focused());
        harness.key_press_modifiers(keys::START.modifiers, keys::START.logical_key);
        harness.run_steps(3);
        assert!(harness.state().controller.browser.is_none());
        drop(harness);
        let sent: Vec<_> = requests.into_iter().collect();
        if idle {
            assert_eq!(sent, [Request::Start, Request::View { offset: 0 }]);
        } else {
            assert!(sent.is_empty());
        }
    }
    Ok(())
}

#[test]
fn a_single_analysis_job_cannot_move_or_convert_without_an_output() -> Result<(), String> {
    let client = controller()?;
    for edit in [
        QueueEdit::Move { id: 12, up: true },
        QueueEdit::Move { id: 12, up: false },
        QueueEdit::Operation {
            id: 12,
            operation: Operation::Convert,
        },
    ] {
        assert!(!client.allows(&Request::Edit(edit)));
    }
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    harness.run();
    harness
        .get_by_role_and_label(egui::Role::Row, "Episode 01.mkv, Analyze, Pending")
        .click();
    harness.run();
    for label in ["Move up", "Move down", "Change to Convert"] {
        assert!(harness.get_by_label(label).accesskit_node().is_disabled());
    }
    assert!(
        !harness
            .get_by_label("Remove selected")
            .accesskit_node()
            .is_disabled()
    );
    Ok(())
}

#[test]
fn remote_queue_renders_without_local_controls() -> Result<(), String> {
    for density in [Density::Compact, Density::Standard] {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780., 520.))
                .build_ui_state(
                    move |ui, state: &mut Window| {
                        ui.ctx().set_theme(theme);
                        if Density::current(ui.ctx()) != density {
                            density.apply(ui.ctx());
                        }
                        state.render(ui);
                    },
                    Window::new(
                        &egui::Context::default(),
                        controller()?,
                        "home".into(),
                        false,
                    ),
                );
            harness.run();
            harness.get_by_label("Start queue");
            harness.get_by_label("Add from server…");
            harness.get_by_label("Contribute");
            harness.get_by_label("Episode 01.mkv, Analyze, Pending");
            assert!(harness.query_by_label("Add files…").is_none());
            assert!(harness.query_by_label("Verifying media tools").is_none());
        }
    }
    Ok(())
}

#[test]
fn a_failed_contribution_start_keeps_server_controls_and_explains_retry() -> Result<(), String> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| {
                window.poll(ui.ctx());
                window.render(ui);
            },
            Window::new(
                &egui::Context::default(),
                controller()?,
                "invalid/name".into(),
                true,
            ),
        );
    let deadline = Instant::now() + Duration::from_secs(2);
    while harness.query_by_label("Retry contribution").is_none() && Instant::now() < deadline {
        std::thread::yield_now();
        harness.step();
    }
    for label in ["Retry contribution", "Start queue", "Add from server…"] {
        assert!(!harness.get_by_label(label).accesskit_node().is_disabled());
    }
    harness.get_by_label("Last failure · Starting contribution");
    assert!(harness.query_by_label("invalid/name").is_none());
    Ok(())
}

#[test]
fn lost_add_acknowledgement_refreshes_without_replaying_the_selection() {
    use crfty_network::wire::FileRef;
    let add = Request::Add {
        source: FileRef("input".into()),
        destination: FileRef("output".into()),
    };
    let sent = RefCell::new(Vec::new());
    let update = exchange(add.clone(), 0, |request| {
        sent.borrow_mut().push(request.clone());
        match request {
            Request::Add { .. } => Err(RequestError::Unavailable),
            _ => Ok(Response::View(page())),
        }
    });
    assert_eq!(sent.into_inner(), [add, Request::View { offset: 0 }]);
    assert!(update.notice.is_some());
    assert_eq!(update.page, Ok(page()));
}

#[test]
fn disconnect_discards_server_selections() -> Result<(), String> {
    let mut client = controller()?;
    let browser = browser::Browser::default();
    let request = browser.browse(0);
    assert!(client.allows(&request));
    client.browser = Some(browser);
    client.failed("Disconnected".into(), true);
    assert!(client.browser.is_none());
    assert!(!client.allows(&request));
    Ok(())
}

#[test]
fn every_add_result_uses_the_local_wording_and_flags_only_skips_that_need_action() {
    let summary = |added, skipped: &[(SkipKind, u32)], unavailable| AddSummary {
        added,
        skipped: skipped.to_vec(),
        unavailable,
    };
    for (summary, attention, text) in [
        (summary(1, &[], 0), false, "Added 1 to the queue"),
        (summary(0, &[], 0), true, "Added 0 to the queue"),
        (
            summary(2, &[(SkipKind::AlreadyConverted, 4)], 0),
            false,
            "Added 2 to the queue\n4 skipped · Already converted",
        ),
        (
            summary(1, &[(SkipKind::PathNotPersistable, 1)], 0),
            true,
            "Added 1 to the queue\n1 skipped · Path cannot be stored",
        ),
        (
            summary(3, &[(SkipKind::AlreadyQueued, 1)], 1),
            true,
            "Added 3 to the queue\n1 skipped · Already queued\n1 skipped · Unavailable",
        ),
    ] {
        let report = crate::display::add_report(&summary);
        assert_eq!((report.attention, report.text.as_str()), (attention, text));
        for notice in [
            add_notice(Some(&AddStatus::Finished(AddOutcome::Added(
                summary.clone(),
            )))),
            command_notice(&Request::View { offset: 0 }, &Response::Added(summary)),
        ] {
            assert!(match notice {
                Some(Notice::Warning(notice)) => attention && notice == text,
                Some(Notice::Success(notice)) => !attention && notice == text,
                None => false,
            });
        }
    }
}

#[test]
fn an_accepted_add_reports_its_outcome_from_a_later_view() -> Result<(), String> {
    use crfty_network::wire::{FileError, FileRef};
    let add = Request::Add {
        source: FileRef("input".into()),
        destination: FileRef("output".into()),
    };
    let mut running = page();
    running.add = Some(AddStatus::Running);
    let mut finished = page();
    finished.add = Some(AddStatus::Finished(AddOutcome::FileError(
        FileError::Denied,
    )));
    let mut client = controller()?;
    client.page.add = Some(AddStatus::Finished(AddOutcome::Rejected));
    client.accept(exchange(add.clone(), 0, |request| match request {
        Request::Add { .. } => Ok(Response::Accepted),
        _ => Ok(Response::View(running.clone())),
    }));
    assert!(client.adding && client.notice.is_none());
    client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
        Ok(Response::View(finished.clone()))
    }));
    assert!(
        matches!(&client.notice, Some(Notice::Warning(text)) if *text == FileError::Denied.to_string())
    );
    assert!(!client.adding);
    client.notice = None;
    client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
        Ok(Response::View(finished.clone()))
    }));
    assert!(client.notice.is_none());

    // An add that finishes before the first view still reports once, and a
    // restarted server that lost it reports an unconfirmed action.
    client.accept(exchange(add.clone(), 0, |request| match request {
        Request::Add { .. } => Ok(Response::Accepted),
        _ => Ok(Response::View(finished.clone())),
    }));
    assert!(!client.adding && client.notice.is_some());
    client.notice = None;
    client.accept(exchange(add, 0, |request| match request {
        Request::Add { .. } => Ok(Response::Accepted),
        _ => Ok(Response::View(page())),
    }));
    assert!(matches!(&client.notice, Some(Notice::Warning(text)) if text == UNCONFIRMED));
    Ok(())
}

#[test]
fn every_exchange_runs_on_one_long_lived_thread() -> Result<(), String> {
    let (record, threads) = std::sync::mpsc::channel();
    let mut requests = Requests::start(move |request| {
        let _ = record.send(std::thread::current().id());
        match request {
            Request::View { .. } => Ok(Response::View(page())),
            _ => Ok(Response::Accepted),
        }
    })?;
    let ctx = egui::Context::default();
    for request in [
        Request::View { offset: 0 },
        Request::Start,
        Request::View { offset: 0 },
    ] {
        requests.submit(&ctx, request, 0)?;
        assert!(requests.busy());
        let deadline = Instant::now() + Duration::from_secs(5);
        let update = loop {
            if let Some(update) = requests.poll() {
                break update?;
            }
            if Instant::now() >= deadline {
                return Err("request did not finish".into());
            }
            std::thread::yield_now();
        };
        assert_eq!(update.page, Ok(page()));
        assert!(!requests.busy());
    }
    drop(requests);
    let threads: Vec<_> = threads.into_iter().collect();
    assert_eq!(threads.len(), 4);
    assert!(threads.windows(2).all(|pair| pair.first() == pair.last()));
    assert!(!threads.contains(&std::thread::current().id()));
    Ok(())
}

#[test]
fn a_failed_server_read_is_not_reported_as_a_declined_action() {
    let warning = |response: Response| match command_notice(&Request::Settings, &response) {
        Some(Notice::Warning(message)) => message,
        Some(Notice::Success(_)) | None => String::new(),
    };
    let unavailable = warning(Response::Unavailable);
    assert!(unavailable.contains("could not read"));
    assert_ne!(unavailable, warning(Response::Rejected));
}

fn analysis_page(generation: &str) -> crfty_network::wire::AnalysisPage {
    use crfty_core::{AnalysisActivity, AnalysisDisplayText};
    use crfty_network::wire::AnalysisFile;
    let display = |text: &str| AnalysisDisplayText {
        text: text.into(),
        lossy: false,
    };
    crfty_network::wire::AnalysisPage {
        generation: generation.into(),
        activity: AnalysisActivity::Discovered,
        total: 1,
        offset: 0,
        unreadable_folders: 0,
        unavailable_entries: 0,
        rows: vec![AnalysisFile {
            id: AnalysisRowId(12),
            metadata: None,
            standing: Ok(None),
            display_name: display("Clip: 01?.mkv"),
            display_path: display("Films/Clip: 01?.mkv"),
        }],
    }
}

#[test]
fn remote_analysis_preserves_selection_only_within_its_generation() -> Result<(), String> {
    let mut analysis = analysis::Analysis::default();
    analysis.receive(Some(analysis_page("server-1")));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui,
             (analysis, action, browser): &mut (
                analysis::Analysis,
                Option<Request>,
                Option<browser::Browser>,
            )| {
                if let Some(request) = analysis.show(ui, true, true, browser) {
                    *action = Some(request);
                }
            },
            (analysis, None, None),
        );
    harness.run();
    harness
        .get_by_role_and_label(egui::Role::Row, "Films/Clip: 01?.mkv, Discovered, —")
        .click();
    harness.run();
    harness.get_by_label("Scan selected (1)").click();
    harness.run();
    assert_eq!(
        harness.state_mut().1.take(),
        Some(Request::BasicScan {
            generation: "server-1".into(),
            selection: AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(12)]
            }
        })
    );
    let mut failed = analysis_page("server-1");
    failed.activity = crfty_core::AnalysisActivity::Ready;
    failed.rows.first_mut().ok_or("missing test row")?.standing =
        Err(crfty_network::wire::ScanFailure::InvalidOutput);
    harness.state_mut().0.receive(Some(failed));
    harness.run();
    harness.get_by_role_and_label(egui::Role::Row, "Films/Clip: 01?.mkv, Scan failed, —");
    assert!(
        harness
            .query_all_by_value("ffprobe returned invalid media information")
            .next()
            .is_some()
    );
    harness.get_by_label("Scan selected (1)").focus();
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        harness.state_mut().1.take(),
        Some(Request::BasicScan {
            generation: "server-1".into(),
            selection: AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(12)]
            }
        })
    );
    let mut stale = analysis_page("server-1");
    stale.activity = crfty_core::AnalysisActivity::Ready;
    stale.rows.first_mut().ok_or("missing test row")?.standing =
        Ok(Some(Box::new(crfty_core::AnalysisRowStatus {
            applicable: crfty_core::ApplicableLevel::Scanned {
                reuse: crfty_core::ReuseStanding::Inapplicable,
            },
            historical: crfty_core::HistoricalLevel::Analyzed,
            analyze: crfty_core::RowEligibility::Eligible,
            convert: crfty_core::RowEligibility::Eligible,
        })));
    harness.state_mut().0.receive(Some(stale.clone()));
    harness.run();
    harness.get_by_role_and_label(egui::Role::Row, "Films/Clip: 01?.mkv, Scanned · stale, —");
    harness.get_by_label("Queue Analyze to get a current prediction.");
    let reanalyze = "Analyze selected (1)";
    harness.get_by_label(reanalyze).focus();
    harness.run();
    harness.state_mut().0.suspend();
    harness.run();
    assert!(
        harness
            .get_by_label(reanalyze)
            .accesskit_node()
            .is_disabled()
    );
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert!(harness.state().1.is_none());
    harness.state_mut().0.receive(Some(stale));
    harness.run();
    harness.get_by_label(reanalyze).focus();
    harness.run();
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        harness.state_mut().1.take(),
        Some(Request::Enqueue {
            generation: "server-1".into(),
            selection: AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(12)]
            },
            destination: None,
            operation: Operation::Analyze
        })
    );
    harness.get_by_label("Convert selected (1)").click();
    harness.run();
    assert_eq!(
        harness
            .state_mut()
            .2
            .take()
            .ok_or("missing destination browser")?
            .browse(0),
        Request::Browse {
            role: LibraryRole::Output,
            directory: None,
            offset: 0
        }
    );
    harness
        .state_mut()
        .0
        .receive(Some(analysis_page("server-2")));
    harness.run();
    harness.get_by_label("Scan all (1)");
    assert!(harness.query_by_label("Analyze selected (1)").is_none());
    Ok(())
}

#[test]
fn reconnect_resumes_the_page_but_discovering_another_folder_starts_at_the_top()
-> Result<(), String> {
    let mut client = controller()?;
    let workspace = &mut client.workspace;
    workspace.view = View::Analysis;
    let mut page = analysis_page("host-1");
    page.offset = 50;
    page.total = 51;
    workspace.analysis.receive(Some(page.clone()));
    workspace.invalidate();
    assert_eq!(workspace.query(0), Request::Analysis { offset: 50 });
    assert!(!workspace.analysis.current("host-1"));
    workspace.analysis.receive(Some(page));
    let discover = Request::Discover {
        source: crfty_network::wire::FileRef("other".into()),
    };
    workspace.receive(discover.clone(), Response::Rejected);
    assert_eq!(workspace.query(0), Request::Analysis { offset: 50 });
    workspace.receive(discover, Response::Accepted);
    assert_eq!(workspace.query(0), Request::Analysis { offset: 0 });
    assert!(!workspace.analysis.current("host-1"));
    Ok(())
}

#[test]
fn disconnect_requires_fresh_server_state_and_drops_expired_actions() -> Result<(), String> {
    let mut client = controller()?;
    client.workspace.view = View::Analysis;
    client
        .workspace
        .analysis
        .receive(Some(analysis_page("server-1")));
    let old = Request::BasicScan {
        generation: "server-1".into(),
        selection: AnalysisSelection::Selected {
            row_ids: vec![AnalysisRowId(12)],
        },
    };
    assert!(client.allows(&old));
    let remove = Request::Edit(QueueEdit::Remove { id: 12 });
    assert!(client.allows(&remove));
    client.workspace.queue.selection.set([12]);
    client.workspace.reveal = Some(12);
    client.workspace.confirm_clear = true;
    client.accept(Update {
        page: Err(RequestError::Unavailable),
        reply: Some((
            Request::Analysis { offset: 0 },
            Response::Analysis(Some(analysis_page("server-1"))),
        )),
        notice: None,
    });
    assert!(!client.allows(&old));
    assert!(!client.allows(&remove));
    assert_eq!(client.workspace.queue.selection.cursor(), Some(12));
    assert!(client.workspace.reveal.is_none());
    assert!(!client.workspace.confirm_clear);
    client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
        Ok(Response::View(page()))
    }));
    assert!(client.allows(&remove));
    assert_eq!(client.workspace.queue.selection.cursor(), Some(12));
    assert!(client.workspace.refresh);
    assert_eq!(client.workspace.query(0), Request::Analysis { offset: 0 });
    assert!(!client.allows(&old));
    client
        .workspace
        .analysis
        .receive(Some(analysis_page("new-server-1")));
    assert!(!client.allows(&old));
    Ok(())
}

#[test]
fn reconnect_keeps_analysis_focus_and_selection_when_the_server_confirms_the_page()
-> Result<(), String> {
    let mut client = controller()?;
    client.workspace.view = View::Analysis;
    let mut current = analysis_page("host-1");
    client.workspace.analysis.receive(Some(current.clone()));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    let table_focused = |harness: &Harness<'_, Window>| {
        harness
            .get_by_role_and_label(egui::Role::Table, "Analysis files")
            .is_focused()
    };
    harness
        .get_by_role_and_label(egui::Role::Table, "Analysis files")
        .focus();
    harness.run();
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert!(table_focused(&harness));
    assert!(
        !harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );

    let request = Request::BasicScan {
        generation: "host-1".into(),
        selection: AnalysisSelection::Selected {
            row_ids: vec![AnalysisRowId(12)],
        },
    };
    harness
        .state_mut()
        .controller
        .failed("Link lost".into(), true);
    harness.run();
    assert!(table_focused(&harness));
    assert!(
        harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );
    assert!(!harness.state().controller.allows(&request));

    harness
        .state_mut()
        .controller
        .accept(exchange(Request::View { offset: 0 }, 0, |_| {
            Ok(Response::View(page()))
        }));
    assert!(!harness.state().controller.allows(&request));
    current.activity = crfty_core::AnalysisActivity::Ready;
    let confirm = |client: &mut Controller, analysis: crfty_network::wire::AnalysisPage| {
        client.workspace.refresh = false;
        client.accept(Update {
            page: Ok(page()),
            reply: Some((
                Request::Analysis { offset: 0 },
                Response::Analysis(Some(analysis)),
            )),
            notice: None,
        });
    };
    confirm(&mut harness.state_mut().controller, current.clone());
    harness.run();
    assert!(table_focused(&harness));
    assert!(harness.state().controller.allows(&request));
    assert!(
        !harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );

    current.generation = "restarted-host-1".into();
    confirm(&mut harness.state_mut().controller, current);
    harness.run();
    assert!(!harness.state().controller.allows(&request));
    assert!(harness.query_by_label("Scan selected (1)").is_none());
    assert!(
        harness
            .get_by_role_and_label(egui::Role::TextInput, "Filter this page")
            .is_focused()
    );
    Ok(())
}

#[test]
fn history_reconnect_fetches_a_fresh_page_and_never_replays_a_queue_edit() -> Result<(), String> {
    use crfty_network::wire::QueueEdit;
    let mut client = controller()?;
    let request = Request::Edit(QueueEdit::Retry { id: 12 });
    let sent = RefCell::new(Vec::new());
    let update = exchange(request.clone(), 0, |action| {
        sent.borrow_mut().push(action);
        Err(RequestError::Unavailable)
    });
    client.accept(update);
    assert_eq!(sent.into_inner(), [request, Request::View { offset: 0 }]);
    client.workspace.view = View::History;
    client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
        Ok(Response::View(page()))
    }));
    assert!(client.workspace.refresh);
    assert!(matches!(
        client.workspace.query(0),
        Request::History { cursor: None, .. }
    ));
    Ok(())
}

fn history_page(first: u64, revision: u64) -> crfty_network::wire::HistoryPage {
    use crfty_network::wire::{HistoryEntry, HistoryPage};
    HistoryPage {
        entries: (first..first + DISPLAY_PAGE_SIZE)
            .map(|seq| HistoryEntry {
                seq,
                name: Some(format!("clip-{seq}.mkv")),
                observation: crate::history::tests::observation(
                    seq,
                    seq,
                    crfty_core::ObservedOutcome::Stopped,
                ),
            })
            .collect(),
        matched: 2 * DISPLAY_PAGE_SIZE,
        revision,
        next: (first == 1).then(|| format!("next-{revision}")),
    }
}

/// The harness renders without polling, so this stands in for the poll that
/// consumes a pending refresh and answers the current view's query.
fn respond(harness: &mut Harness<'_, Window>, response: Response) -> (bool, Request) {
    let controller = &mut harness.state_mut().controller;
    let query = controller.workspace.query(controller.page.queue.offset);
    let requested = std::mem::take(&mut controller.workspace.refresh);
    let page = controller.page.clone();
    controller.accept(Update {
        page: Ok(page),
        reply: Some((query.clone(), response)),
        notice: None,
    });
    harness.run_steps(3);
    (requested, query)
}

fn focused(harness: &Harness<'_, Window>, table: &str) -> bool {
    harness
        .get_by_role_and_label(egui::Role::Table, table)
        .is_focused()
}

fn selected(harness: &Harness<'_, Window>, row: &str) -> bool {
    harness
        .get_by_role_and_label(egui::Role::Row, row)
        .accesskit_node()
        .toggled()
        == Some(egui::accesskit::Toggled::True)
}

#[test]
fn reconnect_applies_each_view_contract_to_selections_made_across_one_window() -> Result<(), String>
{
    let scan = Request::BasicScan {
        generation: "host-1".into(),
        selection: AnalysisSelection::Selected {
            row_ids: vec![AnalysisRowId(12)],
        },
    };

    let client = controller()?;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    harness.run_steps(3);
    harness
        .get_by_role_and_label(egui::Role::Row, "Episode 01.mkv, Analyze, Pending")
        .click();
    harness.run_steps(3);
    assert_eq!(
        harness
            .state()
            .controller
            .workspace
            .queue
            .selection
            .cursor(),
        Some(12)
    );
    harness.get_by_label("Remove selected");

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num2);
    harness.run_steps(3);
    let (requested, query) = respond(
        &mut harness,
        Response::Analysis(Some(analysis_page("host-1"))),
    );
    assert!(requested);
    assert_eq!(query, Request::Analysis { offset: 0 });
    harness
        .get_by_role_and_label(egui::Role::Table, "Analysis files")
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::ArrowDown);
    harness.run_steps(3);
    assert!(harness.state().controller.allows(&scan));
    assert!(
        !harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    harness.run_steps(3);
    let (requested, query) = respond(&mut harness, Response::History(history_page(1, 1)));
    assert!(requested);
    assert!(matches!(query, Request::History { cursor: None, .. }));
    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .click();
    harness.run_steps(3);
    let second = DISPLAY_PAGE_SIZE + 1;
    let (requested, query) = respond(&mut harness, Response::History(history_page(second, 1)));
    assert!(requested);
    assert!(matches!(&query, Request::History { cursor: Some(cursor), .. } if cursor == "next-1"));
    let last_range = format!(
        "{second}–{} of {} records",
        2 * DISPLAY_PAGE_SIZE,
        2 * DISPLAY_PAGE_SIZE
    );
    harness.get_by_label(&last_range);
    harness
        .get_by_role_and_label(egui::Role::Table, "Conversion history")
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::ArrowDown);
    harness.run_steps(3);
    let last_record = format!("clip-{second}.mkv, Stopped");
    assert!(focused(&harness, "Conversion history"));
    assert!(selected(&harness, &last_record));

    harness
        .state_mut()
        .controller
        .failed("Link lost".into(), true);
    harness.run_steps(3);
    assert!(focused(&harness, "Conversion history"));
    harness.get_by_label(&last_range);
    assert!(selected(&harness, &last_record));
    for label in ["Previous page", "Next page"] {
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Button, label)
                .accesskit_node()
                .is_disabled()
        );
    }
    assert!(!harness.state().controller.allows(&scan));
    let remove = Request::Edit(QueueEdit::Remove { id: 12 });
    assert!(!harness.state().controller.allows(&remove));

    harness
        .state_mut()
        .controller
        .accept(exchange(Request::View { offset: 0 }, 0, |_| {
            Ok(Response::View(page()))
        }));
    harness.run_steps(3);
    let (requested, query) = respond(&mut harness, Response::History(history_page(1, 2)));
    assert!(requested);
    assert!(matches!(query, Request::History { cursor: None, .. }));
    harness.get_by_label(&format!(
        "1–{DISPLAY_PAGE_SIZE} of {} records",
        2 * DISPLAY_PAGE_SIZE
    ));
    assert!(focused(&harness, "Conversion history"));
    assert!(harness.query_by_label("Close details").is_none());

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num2);
    harness.run_steps(3);
    assert!(!harness.state().controller.allows(&scan));
    assert!(
        harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );
    let (requested, query) = respond(
        &mut harness,
        Response::Analysis(Some(analysis_page("host-1"))),
    );
    assert!(requested);
    assert_eq!(query, Request::Analysis { offset: 0 });
    assert!(harness.state().controller.allows(&scan));
    assert!(
        !harness
            .get_by_label("Scan selected (1)")
            .accesskit_node()
            .is_disabled()
    );

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num1);
    harness.run_steps(3);
    let (requested, query) = respond(&mut harness, Response::View(page()));
    assert!(requested);
    assert_eq!(query, Request::View { offset: 0 });
    assert!(selected(&harness, "Episode 01.mkv, Analyze, Pending"));
    assert!(harness.state().controller.allows(&remove));
    assert!(
        !harness
            .get_by_label("Remove selected")
            .accesskit_node()
            .is_disabled()
    );
    Ok(())
}

fn server_defaults() -> crfty_network::wire::ServerSettings {
    (&crfty_core::Settings::default()).into()
}

#[test]
fn privacy_changes_require_a_connected_host_and_a_matching_processing_baseline()
-> Result<(), String> {
    let mut client = controller()?;
    let saved = server_defaults();
    let mut edit = saved.clone();
    edit.privacy.anonymize_history = true;
    let privacy = Request::SaveSettings(edit.clone());
    client.page.health = Health::Degraded;
    assert!(!client.allows(&privacy));
    client
        .workspace
        .receive(Request::Settings, Response::Settings(saved));
    assert!(client.allows(&privacy));
    edit.hardware_decode = !edit.hardware_decode;
    assert!(!client.allows(&Request::SaveSettings(edit)));
    for health in [Health::Starting, Health::Reconnecting, Health::Unavailable] {
        client.page.health = health;
        assert!(!client.allows(&Request::Settings));
        assert!(!client.allows(&privacy));
    }
    client.page.health = Health::Degraded;
    client.disconnected = Some("Disconnected".into());
    assert!(!client.allows(&Request::Settings));
    assert!(!client.allows(&privacy));
    Ok(())
}

#[test]
fn connected_settings_are_locked_during_processing_but_privacy_can_save() {
    let saved = server_defaults();
    let mut workspace = Workspace::default();
    workspace.receive(Request::Settings, Response::Settings(saved.clone()));
    let submitted = RefCell::new(None);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, workspace| {
                if let Some(request) =
                    workspace.settings(ui, true, Some(crate::settings::SETTINGS_LOCKED))
                {
                    submitted.replace(Some(request));
                }
            },
            workspace,
        );
    for label in [
        "mkv",
        "Use hardware decoding when available",
        "Limit CPUs and run at low priority",
    ] {
        assert!(harness.get_by_label(label).accesskit_node().is_disabled());
    }
    let privacy = harness.get_by_label("Omit file paths from new History entries and imports");
    assert!(!privacy.accesskit_node().is_disabled());
    privacy.click();
    harness.run();
    harness.get_by_label("Save changes").click();
    harness.run();
    let mut expected = saved;
    expected.privacy.anonymize_history = true;
    assert_eq!(*submitted.borrow(), Some(Request::SaveSettings(expected)));
}

#[test]
fn remote_navigation_and_actions_fit_through_resizes() -> Result<(), String> {
    use crfty_core::{DISPLAY_PAGE_SIZE, ObservedOutcome};
    use crfty_network::wire::{HistoryEntry, HistoryPage};
    for density in [Density::Compact, Density::Standard] {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let mut client = controller()?;
            let mut analysis = analysis_page("host-1");
            analysis.total = DISPLAY_PAGE_SIZE + 1;
            let sample = analysis.rows.pop().ok_or("missing Analysis row")?;
            analysis.rows = (1..=DISPLAY_PAGE_SIZE)
                .map(|id| {
                    let mut row = sample.clone();
                    row.id = AnalysisRowId(id);
                    row.display_name.text = format!("clip-{id}.mkv");
                    row.display_path.text = format!("Films/{}", row.display_name.text);
                    row
                })
                .collect();
            client.workspace.analysis.receive(Some(analysis));
            client
                .workspace
                .receive(Request::Settings, Response::Settings(server_defaults()));
            client.workspace.history.receive(HistoryPage {
                entries: (1..=DISPLAY_PAGE_SIZE)
                    .rev()
                    .map(|seq| HistoryEntry {
                        seq,
                        name: Some(format!("clip-{seq}.mkv")),
                        observation: crate::history::tests::observation(
                            seq,
                            seq,
                            ObservedOutcome::Stopped,
                        ),
                    })
                    .collect(),
                matched: DISPLAY_PAGE_SIZE + 1,
                next: Some("next".into()),
                revision: 0,
            });
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780., 520.))
                .build_ui_state(
                    |ui, window: &mut Window| window.render(ui),
                    Window::new(&egui::Context::default(), client, "home".into(), false),
                );
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            for (key, label) in [
                (egui::Key::Num2, "Choose server folder…"),
                (egui::Key::Num3, "Refresh History"),
                (egui::Key::Num4, "Refresh statistics"),
                (egui::Key::Num5, "Save changes"),
                (egui::Key::Num1, "Start queue"),
            ] {
                harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
                for (width, height, scale) in crate::ui::preview_sizes() {
                    harness
                        .set_pixels_per_point(scale)
                        .set_size(egui::vec2(width, height));
                    harness.run_steps(2);
                    let rect = harness.get_by_label(label).rect();
                    assert!(
                        rect.left() >= 0.
                            && rect.right() <= width
                            && rect.top() >= 0.
                            && rect.bottom() <= height,
                        "{label} {rect:?}"
                    );
                    if matches!(key, egui::Key::Num2 | egui::Key::Num3) {
                        let name = if key == egui::Key::Num2 {
                            "Analysis files"
                        } else {
                            "Conversion history"
                        };
                        let table = harness
                            .get_by_role_and_label(egui::Role::Table, name)
                            .rect();
                        assert!(
                            table.height() > 100. && table.bottom() <= height + 1.,
                            "{name} {table:?} at {width}x{height}"
                        );
                        let next = harness.get_by_label("Next page").rect();
                        assert!(next.right() <= width && next.bottom() <= height);
                    }
                    let contribute = harness.get_by_label("Contribute").rect();
                    assert!(contribute.right() <= width && contribute.bottom() <= height);
                    for local in [
                        "Open source",
                        "Import V2 History…",
                        "Browse…",
                        "Choose folders…",
                    ] {
                        assert!(harness.query_by_label(local).is_none());
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn server_restart_between_polls_discards_the_previous_reply_even_with_matching_revisions()
-> Result<(), String> {
    let mut client = controller()?;
    client.workspace.view = View::Analysis;
    client.workspace.queue.selection.set([12]);
    client.adding = true;
    let mut restarted = page();
    restarted.namespace = "replacement".into();
    restarted.add = Some(AddStatus::Running);
    client.accept(Update {
        page: Ok(restarted),
        reply: Some((
            Request::Analysis { offset: 0 },
            Response::Analysis(Some(analysis_page("host-1"))),
        )),
        notice: None,
    });
    assert!(client.workspace.refresh);
    assert!(!client.workspace.analysis.current("host-1"));
    assert!(client.workspace.queue.selection.is_empty());
    assert!(!client.adding);
    assert!(matches!(client.notice, Some(Notice::Warning(text)) if text == UNCONFIRMED));
    Ok(())
}

#[test]
fn analysis_changes_refresh_idle_pages_and_leave_scans_on_the_poll_interval() -> Result<(), String>
{
    for scanning in [false, true] {
        let mut client = controller()?;
        client.workspace.view = View::Analysis;
        let mut analysis = analysis_page("host-1");
        if scanning {
            analysis.activity = crfty_core::AnalysisActivity::BasicScanning;
        }
        client.workspace.analysis.receive(Some(analysis));
        let mut update = page();
        update.revisions.analysis += 1;
        client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
            Ok(Response::View(update.clone()))
        }));
        assert_eq!(client.workspace.refresh, !scanning);
        assert_eq!(client.workspace.analysis.current("host-1"), scanning);
    }
    Ok(())
}

#[test]
fn a_terminal_between_history_and_queue_reads_refreshes_once() -> Result<(), String> {
    use crfty_network::wire::HistoryPage;
    let mut client = controller()?;
    client.workspace.view = View::History;
    let mut finished = page();
    // A different page can finish between polls without changing this page.
    finished.revisions.history += 1;
    finished.revisions.statistics += 1;
    let send = |request| match request {
        Request::History { .. } => Ok(Response::History(HistoryPage {
            entries: Vec::new(),
            matched: 0,
            revision: 1,
            next: None,
        })),
        Request::View { .. } => Ok(Response::View(finished.clone())),
        _ => Err(RequestError::Incompatible),
    };
    client.accept(exchange(client.workspace.query(0), 0, send));
    assert!(std::mem::take(&mut client.workspace.refresh));
    client.accept(exchange(client.workspace.query(0), 0, send));
    assert!(!client.workspace.refresh);
    Ok(())
}

#[test]
fn filtered_remote_action_targets_only_matches_on_the_current_page() {
    let mut page = analysis_page("server-2");
    page.total = 200;
    let mut analysis = analysis::Analysis::default();
    analysis.receive(Some(page));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, action: &mut Option<Request>| {
                if let Some(request) = analysis.show(ui, true, true, &mut None) {
                    *action = Some(request);
                }
            },
            None,
        );
    harness
        .get_by_role_and_label(egui::Role::TextInput, "Filter this page")
        .click();
    harness.run_steps(3);
    harness.event(egui::Event::Text("clip".to_owned()));
    harness.run_steps(3);
    harness.get_by_label("Scan options").click();
    harness.run_steps(3);
    harness.get_by_label("Scan visible (1)").click();
    harness.run_steps(3);
    assert_eq!(
        harness.state_mut().take(),
        Some(Request::BasicScan {
            generation: "server-2".into(),
            selection: AnalysisSelection::Selected {
                row_ids: vec![AnalysisRowId(12)]
            },
        })
    );
    harness.get_by_label("Scan all (200)");
}

#[test]
fn local_and_remote_views_enable_the_same_queue_actions() -> Result<(), Box<dyn std::error::Error>>
{
    let durable = queue(&[
        (
            1,
            "failed.mkv",
            QueueItemState::Finished(ItemOutcome::Failed(crfty_core::FailureFacts::new(
                crfty_core::FailureKind::Internal,
                "synthetic failure",
            ))),
        ),
        (
            2,
            "interrupted.mkv",
            QueueItemState::Finished(ItemOutcome::Incomplete),
        ),
        (3, "pending.mkv", QueueItemState::Queued),
    ]);
    let labels = ["Start queue", "Remove selected", "Move up", "Retry"];
    for (row, expected) in [
        ("pending.mkv, Analyze, Pending", [true, true, false, false]),
        ("failed.mkv, Analyze, Failed", [true, true, false, true]),
    ] {
        let (local, local_clear) = crate::app::stream_tests::local_queue_actions(
            durable.clone(),
            located_tools(),
            row,
            &labels,
        )?;
        let mut client = controller()?;
        client.page = served(&durable, &SessionState::Idle);
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900., 520.))
            .build_ui_state(
                |ui, window: &mut Window| window.render(ui),
                Window::new(&egui::Context::default(), client, "home".into(), false),
            );
        harness.run();
        harness.get_by_role_and_label(egui::Role::Row, row).click();
        harness.run_steps(3);
        let enabled = |label: &str| {
            harness
                .query_by_label(label)
                .is_some_and(|node| !node.accesskit_node().is_disabled())
        };
        let remote: Vec<_> = labels.iter().map(|label| enabled(label)).collect();
        assert_eq!(local, expected, "local {row}");
        assert_eq!(remote, expected, "remote {row}");
        // Failed and interrupted work stays until it is addressed, so
        // neither view offers a cleanup that would remove nothing.
        assert!(!local_clear && !enabled("Clear completed…"), "{row}");
    }
    Ok(())
}

#[test]
fn retry_conflict_selects_the_existing_job_on_another_page() -> Result<(), String> {
    let offset = crfty_core::DISPLAY_PAGE_SIZE;
    let mut durable = queue(&[(
        1,
        "same.mkv",
        QueueItemState::Finished(ItemOutcome::Incomplete),
    )]);
    for id in 2..=offset {
        durable
            .queue
            .extend(queue(&[(id, &format!("{id}.mkv"), QueueItemState::Queued)]).queue);
    }
    durable
        .queue
        .extend(queue(&[(offset + 1, "same.mkv", QueueItemState::Queued)]).queue);
    let mut client = controller()?;
    client.page = served(&durable, &SessionState::Idle);
    let mut next = client.page.clone();
    next.queue = queue_page(
        &durable,
        &SessionState::Idle,
        &located_tools(),
        &Default::default(),
        Instant::now(),
        offset,
    );
    client.requests = Requests::start(move |request| {
        assert_eq!(request, Request::View { offset });
        Ok(Response::View(next.clone()))
    })?;
    client.workspace.queue.selection.set([1]);
    assert!(!client.allows(&Request::Edit(QueueEdit::Retry { id: 1 })));
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900., 520.))
        .build_ui_state(
            |ui, window: &mut Window| {
                window.poll(ui.ctx());
                window.render(ui);
            },
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    harness.run_steps(3);
    harness.get_by_label("Show existing job").click();
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.state().controller.page.queue.offset != offset {
        assert!(Instant::now() < deadline);
        harness.run_steps(1);
    }
    assert_eq!(
        harness
            .state()
            .controller
            .workspace
            .queue
            .selection
            .cursor(),
        Some(offset + 1)
    );
    Ok(())
}

use super::*;
use crate::ui::Density;
use crfty_core::Operation;
use crfty_network::wire::{QueueRow, Status};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use std::cell::RefCell;

fn page() -> QueueView {
    QueueView {
        offset: 0,
        total: 1,
        pending: 1,
        rows: vec![QueueRow {
            blocked_by: None,
            id: 12,
            name: "Episode 01.mkv".into(),
            operation: Operation::Convert,
            status: Status::Queued,
        }],
        active: Vec::new(),
        health: Health::Ready,
        session: Session::Idle,
        tools: Tools::Pending,
        add: None,
    }
}

fn controller() -> Result<Controller, String> {
    let client = Arc::new(Client::new(Profile::new(1, "a".repeat(64))?)?);
    let requests = {
        let client = Arc::clone(&client);
        Requests::start(move |request| client.request(request))?
    };
    Ok(Controller {
        client,
        page: page(),
        requests,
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
        let mut committed = page();
        committed.session = Session::Running;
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
    client.page.session = Session::Running;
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
    use crfty_core::{ExecutionSlotId, JobPhase, RunId};
    use crfty_network::wire::{ActiveRow, Activity, Progress};
    let mut client = controller()?;
    let request = Request::CancelRun { run_id: RunId(42) };
    client.page.session = Session::Draining;
    let mut active = ActiveRow {
        run_id: RunId(42),
        row: client.page.rows.first().ok_or("missing queue row")?.clone(),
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
    client.page.active.push(active.clone());
    assert!(client.allows(&request));
    active.run_id = RunId(43);
    client.page.active = vec![active];
    assert!(!client.allows(&request));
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
            harness.get_by_label("Episode 01.mkv, Convert, Pending");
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
fn only_complete_adds_report_success() {
    for (added, skipped, unavailable, success) in [
        (1, 0, 0, true),
        (0, 0, 0, false),
        (1, 1, 0, false),
        (3, 2, 1, false),
    ] {
        let notice = add_notice(Some(AddStatus::Finished(AddOutcome::Added(AddSummary {
            added,
            skipped,
            unpersistable: if unavailable == 0 { skipped } else { 0 },
            unavailable,
        }))));
        assert!(notice.is_some());
        if unavailable > 0 {
            assert!(
                matches!(&notice, Some(Notice::Warning(text)) if text == "Added 3 · Skipped 2 (1 unavailable)")
            );
        }
        assert_eq!(matches!(notice, Some(Notice::Success(_))), success);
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
    use crfty_core::{
        AnalysisActivity, AnalysisDisplayText, AnalysisFileScan, AnalysisRow, AnalysisRowEntry,
        AnalysisRowId,
    };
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
        rows: vec![AnalysisRow {
            id: AnalysisRowId(12),
            parent: None,
            entry: AnalysisRowEntry::File {
                scan: AnalysisFileScan::Discovered,
            },
            display_name: display("Clip: 01?.mkv"),
            display_path: display("Films/Clip: 01?.mkv"),
        }],
    }
}

#[test]
fn remote_analysis_preserves_selection_only_within_its_generation() -> Result<(), String> {
    use crfty_network::wire::Selection;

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
            selection: Selection::Rows(vec![12])
        })
    );
    let mut failed = analysis_page("server-1");
    failed.activity = crfty_core::AnalysisActivity::Ready;
    failed.rows.first_mut().ok_or("missing test row")?.entry = crfty_core::AnalysisRowEntry::File {
        scan: crfty_core::AnalysisFileScan::Failed {
            failure: crfty_core::AnalysisScanFailure::Missing,
        },
    };
    harness.state_mut().0.receive(Some(failed));
    harness.run();
    harness.get_by_role_and_label(egui::Role::Row, "Films/Clip: 01?.mkv, Scan failed, —");
    assert!(
        harness
            .query_all_by_value("File is missing")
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
            selection: Selection::Rows(vec![12])
        })
    );
    harness
        .state_mut()
        .0
        .receive(Some(analysis_page("server-1")));
    harness.run();
    harness.get_by_label("Analyze selected (1)").click();
    harness.run();
    assert_eq!(
        harness.state_mut().1.take(),
        Some(Request::Enqueue {
            generation: "server-1".into(),
            selection: Selection::Rows(vec![12]),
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
            role: crfty_network::wire::Role::Output,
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
    use crfty_network::wire::Selection;
    let mut client = controller()?;
    client.workspace.view = View::Analysis;
    client
        .workspace
        .analysis
        .receive(Some(analysis_page("server-1")));
    let old = Request::BasicScan {
        generation: "server-1".into(),
        selection: Selection::Rows(vec![12]),
    };
    assert!(client.allows(&old));
    client.workspace.queue.selection.set([12]);
    client.accept(Update {
        page: Err(RequestError::Unavailable),
        reply: Some((
            Request::Analysis { offset: 0 },
            Response::Analysis(Some(analysis_page("server-1"))),
        )),
        notice: None,
    });
    assert!(!client.allows(&old));
    assert!(client.workspace.queue.selection.is_empty());
    client.accept(exchange(Request::View { offset: 0 }, 0, |_| {
        Ok(Response::View(page()))
    }));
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
        selection: crfty_network::wire::Selection::Rows(vec![12]),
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

#[test]
fn remote_navigation_and_actions_fit_through_resizes() -> Result<(), String> {
    use crfty_network::wire::{HistoryPage, ServerSettings};
    for density in [Density::Compact, Density::Standard] {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            let mut client = controller()?;
            client
                .workspace
                .analysis
                .receive(Some(analysis_page("host-1")));
            let settings = crfty_core::Settings::default();
            client.workspace.receive(
                Request::Settings,
                Response::Settings(ServerSettings {
                    scan_extensions: settings.scan_extensions,
                    hardware_decode: settings.hardware_decode,
                    background_analysis_cores: settings.background_analysis_cores,
                    privacy: settings.privacy,
                }),
            );
            client.workspace.history.receive(HistoryPage {
                entries: Vec::new(),
                matched: 0,
                next: None,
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
            let layouts = [
                (780., 520., 1.),
                (1280., 720., 1.),
                (1920., 1080., 1.),
                (3440., 1440., 1.),
                (3840., 2160., 1.),
                (1920., 1080., 2.),
            ];
            for (key, label) in [
                (egui::Key::Num2, "Choose server folder…"),
                (egui::Key::Num3, "Refresh History"),
                (egui::Key::Num4, "Refresh statistics"),
                (egui::Key::Num5, "Save changes"),
                (egui::Key::Num1, "Start queue"),
            ] {
                harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
                for (width, height, scale) in layouts.into_iter().chain(layouts.into_iter().rev()) {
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
fn a_terminal_between_history_and_queue_reads_refreshes_once() -> Result<(), String> {
    use crfty_network::wire::HistoryPage;
    let mut client = controller()?;
    client.workspace.view = View::History;
    let mut finished = page();
    finished.pending = 0;
    finished.rows.first_mut().ok_or("missing row")?.status = Status::Analyzed;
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
            selection: crfty_network::wire::Selection::Rows(vec![12]),
        })
    );
    harness.get_by_label("Scan all (200)");
}

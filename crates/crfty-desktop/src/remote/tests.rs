use super::*;
use crate::ui::Density;
use crfty_core::Operation;
use crfty_network::wire::{QueueRow, Status};
use egui_kittest::{Harness, kittest::Queryable};
use std::cell::RefCell;

fn page() -> QueueView {
    QueueView {
        offset: 0,
        total: 1,
        pending: 1,
        rows: vec![QueueRow {
            id: 12,
            name: "Episode 01.mkv".into(),
            operation: Operation::Convert,
            status: Status::Queued,
        }],
        active: Vec::new(),
        health: Health::Ready,
        session: Session::Idle,
        tools: Tools::Pending,
    }
}

fn controller() -> Result<Controller, String> {
    Ok(Controller {
        client: Arc::new(Client::new(Profile::new(1, "a".repeat(64))?)?),
        page: page(),
        task: None,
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
                    Window::new(&egui::Context::default(), controller()?),
                );
            harness.run();
            harness.get_by_label("Start queue");
            harness.get_by_label("Add from server…");
            harness.get_by_label("Episode 01.mkv, Convert, Pending");
            assert!(harness.query_by_label("Add files…").is_none());
        }
    }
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
    use crfty_network::wire::FileRef;
    for (added, skipped, success) in [(1, 0, true), (0, 0, false), (1, 1, false)] {
        let update = exchange(
            Request::Add {
                source: FileRef("input".into()),
                destination: FileRef("output".into()),
            },
            0,
            |request| match request {
                Request::Add { .. } => Ok(Response::Added {
                    added,
                    skipped,
                    unpersistable: skipped,
                }),
                _ => Ok(Response::View(page())),
            },
        );
        assert!(update.notice.is_some());
        assert_eq!(matches!(update.notice, Some(Notice::Success(_))), success);
    }
}

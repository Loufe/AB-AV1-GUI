use std::sync::mpsc;

use crfty_core::EphemeralDelta;
use crfty_engine::driver::DriverEvent;
use egui_kittest::{Harness, kittest::Queryable};

use super::*;

#[test]
fn notice_panel_shows_the_latest_eight_and_clears_by_keyboard()
-> Result<(), Box<dyn std::error::Error>> {
    let mut desktop = Desktop {
        view: View::History,
        model: Model {
            read: crfty_engine::driver::read_model::ReadModel {
                health: ReadHealth::Ready,
                ..Default::default()
            },
            ..Model::default()
        },
        ..Desktop::default()
    };
    for number in 0..9 {
        desktop.model.notice(
            "Queue",
            NoticeSeverity::Info,
            format!("Synthetic queue notice {number}"),
        );
    }
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 650.0))
        .build_ui_state(|ui, desktop| desktop.render(ui), desktop);
    activate_by_keyboard(&mut harness, "Notices (8)")?;

    let notices = &harness.state().model.notices;
    assert_eq!(notices.len(), 8);
    assert_eq!(
        notices.front().ok_or("missing oldest notice")?.message,
        "Synthetic queue notice 1"
    );
    let panel = harness.get_by_role_and_label(egui::Role::Window, "Notices");
    let latest = panel.get_by_label("Synthetic queue notice 8");
    let next = panel.get_by_label("Synthetic queue notice 7");
    assert!(latest.rect().top() < next.rect().top());
    assert!(
        panel
            .query_all_by_label_contains("Queue · Info ·")
            .next()
            .is_some()
    );
    assert!(harness.query_by_label("Synthetic queue notice 0").is_none());

    activate_by_keyboard(&mut harness, "Clear notices")?;
    assert!(harness.state().model.notices.is_empty());
    assert!(!harness.state().model.show_notice);
    harness.get_by_label("Notices (0)");
    harness.get_by_label("No notices yet");
    assert!(harness.query_by_label("Dismiss").is_none());
    Ok(())
}

#[test]
fn notice_panel_displays_worker_recovery_without_the_raw_diagnostic()
-> Result<(), Box<dyn std::error::Error>> {
    const PATH: &str = "/tmp/synthetic-private-media.mkv";
    const RECOVERY: &str =
        "The worker stopped unexpectedly. Reopen CRFty before resuming the queue.";
    let mut desktop = Desktop {
        view: View::History,
        model: Model {
            read: crfty_engine::driver::read_model::ReadModel {
                health: ReadHealth::Ready,
                ..Default::default()
            },
            ..Model::default()
        },
        ..Desktop::default()
    };
    let (send, events) = mpsc::channel();
    send.send(DriverEvent::AbnormalShutdown)?;
    send.send(DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed {
        message: format!("panic reading {PATH}"),
    }))?;
    desktop
        .model
        .drain_events(&events, &egui::Context::default());

    let timestamp: jiff::Timestamp = "2026-04-20T03:41:29Z".parse()?;
    for notice in &mut desktop.model.notices {
        notice.at = timestamp;
    }
    let local_time = timestamp
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%H:%M:%S")
        .to_string();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 650.0))
        .build_ui_state(|ui, desktop| desktop.render(ui), desktop);
    harness.get_by_label(RECOVERY);
    assert!(harness.query_by_label_contains(PATH).is_none());

    activate_by_keyboard(&mut harness, "Dismiss")?;
    assert!(harness.query_by_label(RECOVERY).is_none());
    activate_by_keyboard(&mut harness, "Notices (2)")?;
    harness.get_by_label(&format!("Engine · Error · {local_time}"));
    harness.get_by_label(&format!("Startup · Warning · {local_time}"));
    harness.get_by_label(RECOVERY);
    assert!(harness.query_by_label_contains(PATH).is_none());
    Ok(())
}

fn activate_by_keyboard(harness: &mut Harness<'_, Desktop>, label: &str) -> Result<(), String> {
    for _ in 0..32 {
        if harness.get_by_label(label).is_focused() {
            harness.key_press(egui::Key::Enter);
            harness.run();
            return Ok(());
        }
        harness.key_press(egui::Key::Tab);
        harness.run();
    }
    Err(format!("Could not focus {label} using Tab"))
}

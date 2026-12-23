use crfty_core::ObservedOutcome;
use crfty_network::wire::{HistoryEntry, HistoryPage};
use egui::{Key, Role};

use super::*;
use crate::ui::landing::{assert_focused, shortcut};

fn window(client: Controller) -> Harness<'static, Window> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    harness.run_steps(3);
    harness
}

fn history_page() -> HistoryPage {
    HistoryPage {
        entries: vec![HistoryEntry {
            seq: 1,
            name: Some("clip.mkv".into()),
            observation: crate::history::tests::observation(1, 1, ObservedOutcome::Stopped),
        }],
        matched: 1,
        revision: 1,
        next: None,
    }
}

const HEADINGS: [(Key, &str); 4] = [
    (Key::Num2, "Analysis"),
    (Key::Num3, "History"),
    (Key::Num4, "Statistics"),
    (Key::Num5, "Server settings"),
];

#[test]
fn shortcuts_land_on_headings_when_empty_or_degraded() -> Result<(), String> {
    let mut client = controller()?;
    client.page = served(&queue(&[]), &SessionState::Idle);
    let mut harness = window(client);
    for (key, heading) in HEADINGS.into_iter().chain([(Key::Num1, "Remote queue")]) {
        shortcut(&mut harness, key);
        assert_focused(&harness, Role::Label, heading);
    }

    shortcut(&mut harness, Key::Num3);
    harness
        .state_mut()
        .controller
        .workspace
        .history
        .receive(HistoryPage {
            entries: Vec::new(),
            matched: 0,
            ..history_page()
        });
    harness.run_steps(3);
    harness.get_by_label("No completed work yet");
    assert_focused(&harness, Role::Label, "History");

    let mut client = controller()?;
    client.page.health = Health::Degraded;
    let mut harness = window(client);
    for (key, heading) in HEADINGS.into_iter().chain([(Key::Num1, "Queue")]) {
        shortcut(&mut harness, key);
        assert_focused(&harness, Role::Label, heading);
    }
    harness.key_press(Key::Tab);
    harness.run_steps(3);
    assert_focused(&harness, Role::Button, "Browse History");
    Ok(())
}

#[test]
fn shortcuts_land_on_tables_with_rows() -> Result<(), String> {
    let mut client = controller()?;
    client
        .workspace
        .analysis
        .receive(Some(analysis_page("host-1")));
    client.workspace.history.receive(history_page());
    let mut harness = window(client);
    for (key, role, name) in [
        (Key::Num2, Role::Table, "Analysis files"),
        (Key::Num3, Role::Table, "Conversion history"),
        (Key::Num4, Role::Label, "Statistics"),
        (Key::Num5, Role::Label, "Server settings"),
        (Key::Num1, Role::Table, "Conversion queue"),
    ] {
        shortcut(&mut harness, key);
        assert_focused(&harness, role, name);
    }

    shortcut(&mut harness, Key::Num2);
    shortcut(&mut harness, Key::F);
    shortcut(&mut harness, Key::Num2);
    assert_focused(&harness, Role::TextInput, "Filter this page");
    Ok(())
}

#[test]
fn first_pages_take_focus_from_the_heading_unless_the_user_moved_it() -> Result<(), String> {
    for (key, heading, table) in [
        (Key::Num2, "Analysis", "Analysis files"),
        (Key::Num3, "History", "Conversion history"),
    ] {
        for moved in [false, true] {
            let mut harness = window(controller()?);
            shortcut(&mut harness, key);
            assert_focused(&harness, Role::Label, heading);
            if moved {
                harness.get_by_label("Theme").focus();
                harness.run_steps(3);
            }
            let workspace = &mut harness.state_mut().controller.workspace;
            workspace.analysis.receive(Some(analysis_page("host-1")));
            workspace.history.receive(history_page());
            harness.run_steps(3);
            harness.get_by_role_and_label(Role::Table, table);
            if moved {
                assert_focused(&harness, Role::Button, "Theme");
            } else {
                assert_focused(&harness, Role::Table, table);
            }
        }
    }
    Ok(())
}

use std::time::{Duration, Instant};

use crfty_core::{AnalysisActivity, AnalysisGeneration, AnalysisRowId};
use crfty_engine::coordinator::EngineRuntime;
use egui::{Key, Role};
use egui_kittest::{Harness, kittest::Queryable};

use super::*;
use crate::ui::landing::{assert_focused, focused, shortcut};

fn offline(desktop: Desktop) -> Harness<'static, Desktop> {
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(|ui, desktop: &mut Desktop| desktop.render(ui), desktop);
    harness.run_steps(3);
    harness
}

fn wait_for(
    harness: &mut Harness<'_, Desktop>,
    ready: impl Fn(&Harness<'_, Desktop>) -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        harness.step();
        if ready(harness) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(format!("Focus stayed on {:?}", focused(harness)))
}

fn generation(files: &[u64]) -> AnalysisGeneration {
    AnalysisGeneration {
        id: AnalysisGenerationId(1),
        roots: Vec::new(),
        activity: if files.is_empty() {
            AnalysisActivity::Discovering
        } else {
            AnalysisActivity::Discovered
        },
        rows: files
            .iter()
            .map(|&id| {
                let name = format!("clip-{id}.mkv");
                (AnalysisRowId(id), crate::analysis::tests::file(id, &name))
            })
            .collect(),
    }
}

fn discover(harness: &mut Harness<'_, Desktop>, files: &[u64]) {
    let read = &mut harness.state_mut().model.read;
    read.analysis.current = Some(generation(files));
    read.revisions.analysis += 1;
    harness.run_steps(3);
}

const EMPTY: [(Key, &str); 5] = [
    (Key::Num2, "Analysis"),
    (Key::Num3, "History"),
    (Key::Num4, "Statistics"),
    (Key::Num5, "Settings"),
    (Key::Num1, "Queue"),
];

#[test]
fn shortcuts_land_on_the_heading_of_a_view_without_rows() -> Result<(), Box<dyn std::error::Error>>
{
    let mut starting = offline(Desktop::default());
    for (key, heading) in EMPTY {
        shortcut(&mut starting, key);
        assert_focused(&starting, Role::Label, heading);
    }

    let directory = tempfile::tempdir()?;
    let engine = EngineRuntime::start(stream_tests::config(directory.path()))?;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, desktop: &mut Desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            stream_tests::desktop(engine),
        );
    wait_for(&mut harness, |harness| harness.state().model.writable())?;
    for (key, heading) in EMPTY {
        shortcut(&mut harness, key);
        if key == Key::Num3 {
            wait_for(&mut harness, |harness| {
                harness.query_by_label("No completed work yet").is_some()
            })?;
        }
        assert_focused(&harness, Role::Label, heading);
    }
    Ok(())
}

#[test]
fn shortcuts_land_on_the_table_of_a_view_with_rows() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let export = directory.path().join("import.json");
    std::fs::write(
        &export,
        r#"{"import_version":2,"records":[{"record_key":"0000000000000001","status":"converted"}]}"#,
    )?;
    let engine = EngineRuntime::start(stream_tests::config(directory.path()))?;
    engine
        .commands
        .import_history(&export)
        .map_err(|error| format!("import fixture failed: {error:?}"))?;
    let media = directory.path().join("media");
    std::fs::create_dir(&media)?;
    std::fs::write(media.join("clip.mkv"), b"synthetic video")?;
    engine.commands.begin_analysis_discovery(vec![media])?;
    let mut harness = stream_tests::pending_queue(directory.path(), engine)?;

    let analysis = (Role::Table, "Analysis files".to_owned());
    let history = (Role::Table, "Conversion history".to_owned());
    // Discovery and the History read finish on their own threads, so either
    // table can appear after its heading has taken focus.
    for (key, table) in [(Key::Num2, analysis), (Key::Num3, history)] {
        shortcut(&mut harness, key);
        wait_for(&mut harness, |harness| {
            focused(harness).as_ref() == Some(&table)
        })?;
    }
    for (key, role, name) in [
        (Key::Num4, Role::Label, "Statistics"),
        (Key::Num5, Role::Label, "Settings"),
        (Key::Num1, Role::Table, "Conversion queue"),
        (Key::Num2, Role::Table, "Analysis files"),
        (Key::Num3, Role::Table, "Conversion history"),
    ] {
        shortcut(&mut harness, key);
        assert_focused(&harness, role, name);
    }
    Ok(())
}

#[test]
fn a_heading_hands_focus_to_rows_that_arrive_unless_the_user_moved_it() {
    for moved in [false, true] {
        let mut harness = offline(Desktop::default());
        shortcut(&mut harness, Key::Num2);
        assert_focused(&harness, Role::Label, "Analysis");
        discover(&mut harness, &[]);
        assert_focused(&harness, Role::Label, "Analysis");
        // A message above the heading must not cost it the focus.
        harness
            .state_mut()
            .model
            .notice("Queue", NoticeSeverity::Info, "Synthetic notice".into());
        harness.run_steps(3);
        assert_focused(&harness, Role::Label, "Analysis");
        if moved {
            shortcut(&mut harness, Key::F);
        }
        discover(&mut harness, &[1, 2]);
        harness.get_by_role_and_label(Role::Table, "Analysis files");
        if moved {
            assert_focused(&harness, Role::TextInput, "Filter");
        } else {
            assert_focused(&harness, Role::Table, "Analysis files");
            harness.key_press(Key::ArrowDown);
            harness.run_steps(3);
            assert_focused(&harness, Role::Table, "Analysis files");
            harness.get_by_label("Scan selected (1)");
        }
    }
}

#[test]
fn the_shortcut_of_the_current_view_only_fills_missing_focus() {
    let mut harness = offline(Desktop::default());
    shortcut(&mut harness, Key::Num2);
    discover(&mut harness, &[1]);
    shortcut(&mut harness, Key::F);
    shortcut(&mut harness, Key::Num2);
    assert_focused(&harness, Role::TextInput, "Filter");

    harness.key_press(Key::Escape);
    harness.run_steps(3);
    assert!(harness.ctx.memory(|memory| memory.focused()).is_none());
    shortcut(&mut harness, Key::Num2);
    assert_focused(&harness, Role::Table, "Analysis files");
}

#[test]
fn navigation_buttons_leave_focus_alone_and_a_heading_is_not_a_tab_stop() {
    let mut harness = offline(Desktop::default());
    harness
        .get_by_role_and_label(Role::Button, "Settings")
        .click();
    harness.run_steps(3);
    assert!(harness.state().view == View::Settings);
    assert!(harness.ctx.memory(|memory| memory.focused()).is_none());

    shortcut(&mut harness, Key::Num5);
    assert_focused(&harness, Role::Label, "Settings");
    harness.key_press(Key::Tab);
    harness.run_steps(3);
    let first = focused(&harness);
    assert_focused(&harness, Role::Button, "Files & output");
    harness.key_press_modifiers(egui::Modifiers::SHIFT, Key::Tab);
    harness.run_steps(3);
    let before = focused(&harness);
    assert!(before.is_some() && before != Some((Role::Label, "Settings".to_owned())));
    harness.key_press(Key::Tab);
    harness.run_steps(3);
    assert_eq!(focused(&harness), first);
}

#[test]
fn a_dialog_blocks_shortcuts_and_ends_an_unfinished_landing() {
    let mut harness = offline(Desktop::default());
    shortcut(&mut harness, Key::Num2);
    assert_focused(&harness, Role::Label, "Analysis");
    harness.state_mut().close = Close::WaitingForWorkers;
    harness.run_steps(3);
    discover(&mut harness, &[1]);
    harness.get_by_role_and_label(Role::Table, "Analysis files");
    assert!(harness.ctx.memory(|memory| memory.focused()).is_none());
    harness.get_by_label("Keep open").focus();
    harness.run_steps(3);
    shortcut(&mut harness, Key::Num1);
    assert!(harness.state().view == View::Analysis);
    assert_focused(&harness, Role::Button, "Keep open");
}

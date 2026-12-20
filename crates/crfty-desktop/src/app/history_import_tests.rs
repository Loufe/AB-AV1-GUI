use std::time::{Duration, Instant};

use crfty_core::DISPLAY_PAGE_SIZE;
use crfty_engine::{coordinator::EngineRuntime, history_store::workload};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use crate::history::import::import_file;

use super::*;

fn local_desktop(
    directory: &Path,
    view: View,
) -> Result<Harness<'static, Desktop>, Box<dyn std::error::Error>> {
    let engine = EngineRuntime::start(stream_tests::config(directory))?;
    let mut desktop = stream_tests::desktop(engine);
    desktop.view = view;
    Ok(desktop_harness(desktop))
}

fn desktop_harness(desktop: Desktop) -> Harness<'static, Desktop> {
    Harness::builder()
        .with_size(egui::vec2(780.0, 520.0))
        .build_ui_state(
            |ui, desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            desktop,
        )
}

const RESET: &str = "Reset queue data…";
const DISCARD: &str = "Discard queue data";

#[test]
fn keyboard_can_cancel_reset_and_browse_scrubbed_history_and_statistics_with_a_future_queue_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    workload::seed_degraded_history(directory.path())?;
    let mut harness = local_desktop(directory.path(), View::Queue)?;
    wait_for(&mut harness, |harness| {
        harness
            .query_by_label_contains("Queue and conversion are unavailable.")
            .is_some()
    })?;
    harness.get_by_label(RESET).focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.get_by_label("Cancel").is_focused());
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.query_by_label(DISCARD).is_none());

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    let total = DISPLAY_PAGE_SIZE + 1;
    let first_page = format!("1–{DISPLAY_PAGE_SIZE} of {total} records");
    wait_for(&mut harness, |harness| {
        harness.query_by_label(&first_page).is_some()
    })?;
    assert!(
        harness
            .get_by_role_and_label(egui::Role::Button, "Import V2 History…")
            .accesskit_node()
            .is_disabled()
    );
    crate::ui::check_controls(&mut harness, &[&first_page, "Next page"]);

    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Enter);
    let last_page = format!("{total}–{total} of {total} records");
    wait_for(&mut harness, |harness| {
        harness.query_by_label(&last_page).is_some()
    })?;
    harness
        .get_by_role_and_label(egui::Role::Table, "Conversion history")
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Home);
    wait_for(&mut harness, |harness| {
        harness.query_by_label("Source path unavailable").is_some()
    })?;
    harness.get_by_label("Record 1  ·  Converted");
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num4);
    wait_for(&mut harness, |harness| {
        harness.query_by_label("Imported V2 History").is_some()
    })?;
    harness.get_by_label("Files converted");
    assert!(harness.query_by_label("Recorded runs").is_none());
    drop(harness);
    workload::verify_degraded_history(directory.path())
}

#[test]
fn reset_requires_confirmation_and_queue_stays_unavailable_until_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    workload::seed_degraded_history(directory.path())?;
    let mut harness = local_desktop(directory.path(), View::History)?;
    wait_for(&mut harness, |harness| {
        harness.query_by_label(RESET).is_some()
    })?;
    harness.get_by_label(RESET).click();
    harness.run_steps(3);
    crate::ui::check_controls(
        &mut harness,
        &["Permanently reset queue data?", "Cancel", DISCARD],
    );
    harness.get_by_label(DISCARD).focus();
    harness.run_steps(3);
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.get_by_label(DISCARD).is_focused());
    harness.key_press(egui::Key::Enter);
    wait_for(&mut harness, |harness| {
        harness
            .query_by_label_contains("Queue data reset. Restart CRFty")
            .is_some()
    })?;
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num1);
    harness.run_steps(3);
    assert!(harness.state().view == View::Queue);
    assert!(!harness.state().model.writable());
    harness.get_by_label_contains("Queue data reset. Restart CRFty");
    assert!(harness.query_by_label(RESET).is_none());
    drop(harness);

    let mut reopened = local_desktop(directory.path(), View::History)?;
    let first_page = format!("1–{DISPLAY_PAGE_SIZE} of {} records", DISPLAY_PAGE_SIZE + 1);
    wait_for(&mut reopened, |harness| {
        harness.state().model.writable() && harness.query_by_label(&first_page).is_some()
    })?;
    assert!(reopened.query_by_label(RESET).is_none());
    Ok(())
}

#[test]
fn attached_window_can_browse_history_but_cannot_reset_the_host_queue()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    workload::seed_degraded_history(directory.path())?;
    let (owner, connection) =
        EngineRuntime::start(stream_tests::config(directory.path()))?.into_parts();
    let mut desktop = Desktop {
        view: View::History,
        ..Desktop::default()
    };
    desktop.actions.controller = Controller::attach(connection, None);
    let mut harness = desktop_harness(desktop);
    wait_for(&mut harness, |harness| {
        matches!(harness.state().model.read.health, ReadHealth::Degraded(_))
            && harness.query_by_label("Next page").is_some()
    })?;
    assert!(harness.query_by_label(RESET).is_none());
    drop(harness);
    owner.shutdown()?;
    workload::verify_degraded_history(directory.path())
}

#[test]
fn degraded_privacy_changes_and_confirmed_scrub_preserve_the_journal()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    workload::seed_degraded_history_with_paths(directory.path())?;
    let mut harness = local_desktop(directory.path(), View::Queue)?;
    wait_for(&mut harness, |harness| {
        harness.query_by_label(RESET).is_some()
    })?;
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num5);
    harness.run_steps(3);
    for (category, locked) in [
        ("Media tools", "Recheck tool locations"),
        ("Files & output", "Browse for Starting folder…"),
        ("Privacy & data", "Browse for Log folder…"),
    ] {
        harness.get_by_label(category).click();
        harness.run_steps(3);
        assert!(harness.get_by_label(locked).accesskit_node().is_disabled());
    }

    let mut expected = harness.state().model.read.snapshot.settings.clone();
    expected.privacy.anonymize_logs = true;
    expected.privacy.anonymize_history = true;
    for label in [
        "Mask recognized file paths",
        "Omit file paths from new History entries and imports",
    ] {
        harness.get_by_label(label).click();
        harness.run_steps(3);
    }
    harness.get_by_label("Save settings").focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Enter);
    wait_for(&mut harness, |harness| {
        harness.state().model.read.snapshot.settings == expected
            && harness.query_by_label("Settings saved").is_some()
    })?;
    assert!(!harness.state().model.writable());

    harness.get_by_label("Scrub existing logs…").focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    harness.get_by_label("Scrub logs");
    assert!(harness.get_by_label("Cancel").is_focused());
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.query_by_label("Scrub logs").is_none());
    assert!(harness.state().actions.files.is_none());

    harness.get_by_label("Scrub existing History…").focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Enter);
    harness.run_steps(3);
    harness.get_by_label_contains("Paths in the queue, run records and backups remain unchanged.");
    crate::ui::check_controls(&mut harness, &["Cancel", "Scrub History"]);
    assert!(harness.get_by_label("Cancel").is_focused());
    harness.key_press(egui::Key::Tab);
    harness.run_steps(3);
    assert!(harness.get_by_label("Scrub History").is_focused());
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Enter);
    harness.run_steps(3);
    assert!(harness.get_by_label("Scrub History").is_focused());
    harness.key_press(egui::Key::Enter);
    wait_for(&mut harness, |harness| {
        harness
            .query_by_label_contains("Removed paths from")
            .is_some()
    })?;
    assert!(!harness.state().model.writable());
    drop(harness);
    workload::verify_degraded_history(directory.path())?;
    let mut reopened = local_desktop(directory.path(), View::Settings)?;
    wait_for(&mut reopened, |harness| {
        harness.query_by_label(RESET).is_some()
    })?;
    assert_eq!(reopened.state().model.read.snapshot.settings, expected);
    Ok(())
}

#[test]
fn history_import_updates_browse_and_statistics_and_scrub_refreshes_the_open_record()
-> Result<(), Box<dyn std::error::Error>> {
    const SOURCE: &str = "/tmp/imported-source.mkv";
    const REPORT: &str = "History import complete · Added 2 · Duplicates 1 · Conflicts 1";
    const IMPORT: &str = "Import V2 History…";
    let directory = tempfile::tempdir()?;
    let export = directory.path().join("import-fixture.json");
    std::fs::write(
        &export,
        r#"{
            "import_version": 2,
            "records": [
                {"record_key":"0000000000000001","status":"converted","path":"/tmp/imported-source.mkv"},
                {"record_key":"0000000000000002","status":"analyzed","audio":[{"codec":"opus","channels":2,"language":"eng"}],"search_time_ms":65000,"first_seen_ms":86400000},
                {"record_key":"0000000000000001","status":"converted"},
                {"record_key":"0000000000000001","status":"converted","output_size":1234}
            ]
        }"#,
    )?;
    let mut harness = local_desktop(directory.path(), View::Statistics)?;
    wait_for(&mut harness, |harness| {
        harness.state().model.writable() && harness.state().model.statistics.is_some()
    })?;
    assert!(harness.query_by_label("Imported V2 History").is_none());

    harness.state_mut().view = View::History;
    wait_for(&mut harness, |harness| {
        harness.query_by_label("No completed work yet").is_some()
    })?;
    let import_disabled = |harness: &Harness<'_, Desktop>| {
        harness
            .get_by_role_and_label(egui::Role::Button, IMPORT)
            .accesskit_node()
            .is_disabled()
    };
    assert!(!import_disabled(&harness));
    harness.state_mut().model.read.session = SessionState::Running;
    harness.step();
    assert!(import_disabled(&harness));
    harness.state_mut().model.read.session = SessionState::Idle;
    harness.step();
    assert!(!import_disabled(&harness));

    let revision_before = harness.state().model.read.revisions.statistics;
    let ctx = harness.ctx.clone();
    harness
        .state_mut()
        .actions
        .files(&ctx, View::History, "import History", move |sender| {
            Ok(import_file(&sender, &export))
        });
    wait_for(&mut harness, |harness| {
        harness.state().actions.files.is_none() && harness.query_by_label("2 records").is_some()
    })?;
    assert!(harness.state().model.read.revisions.statistics > revision_before);
    let notices = &harness.state().model.notices;
    assert_eq!(notices.len(), 1);
    let notice = notices.back().ok_or("missing import notice")?;
    assert_eq!(notice.source, "History");
    assert!(matches!(notice.severity, NoticeSeverity::Warning));
    assert_eq!(notice.message, REPORT);
    harness.get_by_label("Import conflict details").click();
    harness.run();
    harness.get_by_label("0000000000000001");
    assert!(harness.query_by_label(SOURCE).is_none());

    harness
        .get_by_role_and_label(egui::Role::Row, "Record 2 · Path unavailable, Analyzed")
        .click();
    harness.run();
    harness.get_by_label("Imported from V2 History");
    harness.get_by_label("Audio 1 · Opus · eng · 2 ch");
    harness.get_by_label("Quality search 1:05");
    harness.get_by_label("First seen 1970-01-02 UTC");
    harness.get_by_label("Source path unavailable");
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());
    harness
        .get_by_role_and_label(egui::Role::Row, "imported-source.mkv, Converted")
        .click();
    harness.run();
    harness.get_by_label(SOURCE);
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());

    harness.state_mut().view = View::Settings;
    harness.step();
    harness.get_by_label("Privacy & data").click();
    harness.run();
    for density in [crate::ui::Density::Standard, crate::ui::Density::Compact] {
        for theme in [egui::Theme::Dark, egui::Theme::Light] {
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            harness.run();
            harness.get_by_label("Scrub existing History…").click();
            harness.run();
            harness.get_by_label("Remove paths from existing History?");
            let action = harness.get_by_label("Scrub History").rect();
            assert!(action.right() <= 780.0 && action.bottom() <= 520.0);
            harness.get_by_label("Cancel").click();
            harness.run();
        }
    }
    harness.state_mut().view = View::History;
    harness.run();
    harness.get_by_label(SOURCE);

    harness.state_mut().view = View::Settings;
    harness.step();
    harness.get_by_label("Scrub existing History…").click();
    harness.run();
    assert!(harness.get_by_label("Cancel").is_focused());
    harness.key_press(egui::Key::Tab);
    harness.run_steps(3);
    assert!(harness.get_by_label("Scrub History").is_focused());
    harness.key_press(egui::Key::Enter);
    wait_for(&mut harness, |harness| {
        harness
            .query_by_label("Removed paths from 1 History record.")
            .is_some()
    })?;
    harness.state_mut().view = View::History;
    wait_for(&mut harness, |harness| {
        harness.query_by_label("Source path unavailable").is_some()
    })?;
    harness.get_by_role_and_label(egui::Role::Row, "Record 1 · Path unavailable, Converted");
    harness.get_by_label("Record 1  ·  Converted");
    assert!(harness.query_by_label(SOURCE).is_none());
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());

    harness.state_mut().view = View::Statistics;
    wait_for(&mut harness, |harness| {
        harness.query_by_label("Imported V2 History").is_some()
    })?;
    harness.get_by_label("Analyzed");
    harness.get_by_label("Sizes recorded for 0 of 1");
    assert!(harness.query_by_label("Recorded runs").is_none());
    Ok(())
}

fn wait_for(
    harness: &mut Harness<'_, Desktop>,
    ready: impl Fn(&Harness<'_, Desktop>) -> bool,
) -> Result<(), &'static str> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        harness.step();
        if ready(harness) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("desktop did not render the expected History state")
}

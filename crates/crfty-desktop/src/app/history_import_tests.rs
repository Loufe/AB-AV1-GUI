use std::time::{Duration, Instant};

use crfty_core::ExecutionSettings;
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    tools::discovery::DiscoveryEnvironment,
};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use crate::history::import::import_file;

use super::*;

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
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: ExecutionSettings::default(),
    })?;
    let mut desktop = super::stream_tests::desktop(engine);
    desktop.view = View::Statistics;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780.0, 520.0))
        .build_ui_state(
            |ui, desktop| {
                desktop.poll(ui.ctx());
                desktop.render(ui);
            },
            desktop,
        );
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
    harness.get_by_label("Scrub History").click();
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

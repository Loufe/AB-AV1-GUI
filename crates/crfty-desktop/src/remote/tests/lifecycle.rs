//! Exercise the connected window and Linux host against a temporary History store.

use crfty_engine::coordinator::{EngineConfig, EngineRuntime, ToolsConfig};
use crfty_network::host::Host;

use super::*;

fn wait_for(harness: &mut Harness<'_, Window>, label: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        harness.step();
        if harness.state().controller.available() && harness.query_by_label(label).is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("Connected view did not show {label}"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn import_and_scrub_refresh_reports_even_when_the_queue_is_unchanged()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let export = directory.path().join("import.json");
    std::fs::write(
        &export,
        r#"{"import_version":2,"records":[{"record_key":"0000000000000001","status":"converted","path":"/tmp/fixture.mkv"}]}"#,
    )?;
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: Default::default(),
    })?;
    let commands = engine.commands.clone();
    let (owner, connection) = engine.into_parts();
    let host = Host::start(connection)?;
    let mut client = controller()?;
    client.requests = Requests::start(move |request| Ok(host.handle(request)))?;
    client.workspace.view = View::Statistics;
    client.refresh_at = Some(Instant::now());
    client.page.health = Health::Starting;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| {
                window.poll(ui.ctx());
                window.render(ui);
            },
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    wait_for(&mut harness, "No conversions yet")?;
    commands
        .import_history(&export)
        .map_err(|error| format!("import fixture failed: {error:?}"))?;
    wait_for(&mut harness, "Imported V2 History")?;
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num3);
    let named = "fixture.mkv, Converted";
    wait_for(&mut harness, named)?;
    harness
        .get_by_role_and_label(egui::Role::Row, named)
        .click();
    wait_for(&mut harness, "Record 1  ·  Converted")?;
    let focused = |harness: &Harness<'_, Window>| {
        harness
            .get_by_role_and_label(egui::Role::Table, "Conversion history")
            .is_focused()
    };
    assert!(focused(&harness));
    assert_eq!(commands.scrub_history()?.observations_scrubbed, 1);
    wait_for(&mut harness, "Record 1 · Path unavailable, Converted")?;
    harness.get_by_label("Record 1  ·  Converted");
    harness.get_by_label("Source path unavailable");
    assert!(focused(&harness));
    assert!(harness.query_by_label(named).is_none());
    assert!(harness.query_by_label("Open source").is_none());
    drop(harness);
    owner.shutdown()?;
    Ok(())
}

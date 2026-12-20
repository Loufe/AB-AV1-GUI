//! Exercise the connected window and Linux host against a temporary History store.

use crfty_engine::{
    coordinator::{EngineConfig, EngineOwner, EngineRuntime, ToolsConfig, UserCommandSender},
    history_store::workload,
};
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

fn connected(
    directory: &std::path::Path,
    view: View,
) -> Result<(Harness<'static, Window>, UserCommandSender, EngineOwner), Box<dyn std::error::Error>>
{
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: Default::default(),
    })?;
    let commands = engine.commands.clone();
    let (owner, connection) = engine.into_parts();
    let host = Host::start(connection)?;
    let mut client = controller()?;
    client.requests = Requests::start(move |request| Ok(host.handle(request)))?;
    client.workspace.view = view;
    client.refresh_at = Some(Instant::now());
    client.page.health = Health::Starting;
    let harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, window: &mut Window| {
                window.poll(ui.ctx());
                window.render(ui);
            },
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    Ok((harness, commands, owner))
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
    let (mut harness, commands, owner) = connected(directory.path(), View::Statistics)?;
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

#[test]
fn future_journal_keeps_reports_and_privacy_available_without_enabling_queue_commands()
-> Result<(), Box<dyn std::error::Error>> {
    use crfty_core::DISPLAY_PAGE_SIZE;
    let directory = tempfile::tempdir()?;
    workload::seed_degraded_history_with_paths(directory.path())?;

    let (mut harness, commands, owner) = connected(directory.path(), View::Queue)?;
    wait_for(&mut harness, "Browse History")?;
    assert!(harness.query_by_label("Start queue").is_none());
    assert!(harness.query_by_label("Contribute").is_none());
    harness
        .get_by_role_and_label(egui::Role::Button, "Browse History")
        .click();
    let total = DISPLAY_PAGE_SIZE + 1;
    let first_page = format!("1–{DISPLAY_PAGE_SIZE} of {total} records");
    wait_for(&mut harness, &first_page)?;
    let client = &harness.state().controller;
    assert_eq!(client.page.health, Health::Degraded);
    assert!(!client.allows(&Request::Start));
    assert!(client.allows(&Request::Settings));
    assert!(
        commands
            .submit_session(crfty_core::SessionCommand::Start)
            .is_err()
    );

    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .click();
    wait_for(&mut harness, &format!("{total}–{total} of {total} records"))?;
    // A routine queue poll cannot reset this page or its server cursor.
    harness.state_mut().controller.refresh_at = Some(Instant::now());
    wait_for(&mut harness, &format!("{total}–{total} of {total} records"))?;
    let row = "Record 1 · Path unavailable, Converted";
    harness.get_by_role_and_label(egui::Role::Row, row).click();
    wait_for(&mut harness, "Source path unavailable")?;
    assert!(harness.query_by_label("Open source").is_none());
    // A host scrub invalidates the page even with a permanently unavailable queue.
    assert!(commands.scrub_history()?.observations_scrubbed > 0);
    wait_for(&mut harness, &first_page)?;

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num4);
    wait_for(&mut harness, "Imported V2 History")?;
    harness.get_by_label("Files converted");

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num5);
    let privacy = "Mask recognized file paths";
    wait_for(&mut harness, privacy)?;
    assert!(harness.get_by_label("mkv").accesskit_node().is_disabled());
    assert!(harness.query_by_label("Reset queue data…").is_none());
    assert!(harness.query_by_label("Scrub existing History…").is_none());
    harness.get_by_label(privacy).focus();
    harness.step();
    harness.key_press(egui::Key::Space);
    harness.run_steps(3);
    harness.get_by_label("Save changes").click();
    wait_for(&mut harness, "Server settings saved.")?;
    assert!(commands.read_settings()?.privacy.anonymize_logs);
    assert!(!harness.state().controller.allows(&Request::Start));
    drop(harness);
    owner.shutdown()?;
    workload::verify_degraded_history(directory.path())
}

use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use crfty_core::{
    ClaimId, DurableDelta, ExecutionSettings, ItemOutcome, MeasuredSizes, NativeObservation,
    ObservationId, ObservationPaths, Operation, QueueItemId, RemuxEvidence, RemuxMeasurement,
    RunId, ToolRevisions, UnixMillis,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    driver::DriverEvent,
    history_store::HistoryStore,
    tools::discovery::DiscoveryEnvironment,
};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use super::*;

const TIMEOUT: Duration = Duration::from_secs(3);

struct Fixture {
    view: HistoryView,
    engine: Option<EngineRuntime>,
    actions: Actions,
    changed: bool,
}

fn start_engine(directory: &Path) -> Result<EngineRuntime, Box<dyn std::error::Error>> {
    Ok(EngineRuntime::start(EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: ExecutionSettings::default(),
    })?)
}

/// Stays set from the moment a read starts until a mutation restarts the
/// view, so a frame cannot miss a read that started and finished inside it.
pub(crate) fn requested(view: &HistoryView) -> bool {
    view.requested
}

fn filtered_view(outcome: Option<HistoryOutcome>) -> HistoryView {
    let mut view = HistoryView::default();
    view.results.outcome = outcome;
    view
}

fn harness(engine: EngineRuntime, outcome: Option<HistoryOutcome>) -> Harness<'static, Fixture> {
    Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .build_ui_state(
            |ui, fixture: &mut Fixture| {
                fixture.view.poll(
                    ui.ctx(),
                    fixture.engine.as_ref().map(|engine| &engine.commands),
                    std::mem::take(&mut fixture.changed),
                    true,
                );
                fixture.view.show(ui, &mut fixture.actions, true);
            },
            Fixture {
                view: filtered_view(outcome),
                engine: Some(engine),
                actions: Actions::default(),
                changed: false,
            },
        )
}

fn wait_for_page(
    harness: &mut Harness<'_, Fixture>,
    ready: impl Fn(&results::Page<Entry, Cursor>) -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        harness.step();
        let view = &harness.state().view;
        if let Some(error) = view.results.error() {
            return Err(error.to_owned());
        }
        if view.results.page().is_some_and(&ready) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err("History did not show the expected page".to_owned())
}

fn wait_for_rows(harness: &mut Harness<'_, Fixture>, expected: &[u64]) -> Result<(), String> {
    wait_for_page(harness, |page| {
        page.matched == expected.len() as u64
            && page
                .entries
                .iter()
                .map(|entry| entry.seq)
                .eq(expected.iter().copied())
    })
}

pub(crate) fn observation(run: u64, finished_at: u64, outcome: ObservedOutcome) -> Observation {
    Observation::Native(Box::new(NativeObservation {
        remote: None,
        run_id: RunId(run),
        operation: Operation::Convert,
        throttled: false,
        source: None,
        revisions: ToolRevisions {
            ab_av1: "fixture".to_owned(),
            ffmpeg: "fixture".to_owned(),
            encoder: "fixture".to_owned(),
        },
        outcome,
        started_at: None,
        finished_at: Some(UnixMillis(finished_at)),
    }))
}

fn record(
    store: &mut HistoryStore,
    run: u64,
    finished_at: u64,
    path: Option<std::path::PathBuf>,
    outcome: ObservedOutcome,
) -> Result<(), Box<dyn std::error::Error>> {
    store.record(
        observation(run, finished_at, outcome),
        path.map(|source| ObservationPaths {
            source,
            output: None,
        }),
        false,
    )?;
    Ok(())
}

fn remuxed(input: u64) -> ObservedOutcome {
    ObservedOutcome::Remuxed {
        remux: RemuxEvidence {
            measurement: RemuxMeasurement::Live {
                sizes: MeasuredSizes {
                    input,
                    output: input / 2,
                },
            },
            output_content_key: None,
        },
    }
}

fn record_pages(directory: &Path, pathless_last: bool) -> Result<u64, Box<dyn std::error::Error>> {
    let last = u64::try_from(PAGE_SIZE)? + 1;
    let mut store = HistoryStore::open(directory)?;
    for run in 1..=last {
        record(
            &mut store,
            run,
            1,
            (run != last || !pathless_last).then(|| directory.join(format!("movie-{run:03}.mkv"))),
            ObservedOutcome::Stopped,
        )?;
    }
    Ok(last)
}

#[test]
fn detached_history_queries_cannot_cross_an_engine_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let last = record_pages(directory.path(), false)?;
    let engine = start_engine(directory.path())?;
    let client = engine.commands.clone();
    let page = |sender: &UserCommandSender| {
        sender.read_history(PageRequest {
            order: Order::Date,
            direction: Direction::Descending,
            outcomes: Some(BTreeSet::from([HistoryOutcome::Stopped])),
            search: None,
            after: None,
            limit: 1,
        })
    };
    let first = page(&client)?;
    assert_eq!(first.matched, last);
    assert_eq!(first.entries.len(), 1);
    assert!(first.next.is_some());
    engine.shutdown()?;

    let replacement = start_engine(directory.path())?;
    assert!(matches!(
        page(&client),
        Err(crfty_engine::history_store::HistoryReadError::EngineStopped)
    ));
    assert!(matches!(
        client.read_statistics(0),
        Err(crfty_engine::history_store::HistoryReadError::EngineStopped)
    ));
    assert_eq!(page(&replacement.commands)?.matched, last);
    assert_eq!(
        u64::from(replacement.commands.read_statistics(0)?.native.runs.stopped),
        last
    );
    replacement.shutdown()?;
    Ok(())
}

#[test]
fn desktop_pages_tied_rows_and_hides_actions_for_pathless_details()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let last = record_pages(directory.path(), true)?;
    let mut harness = harness(
        start_engine(directory.path())?,
        Some(HistoryOutcome::Stopped),
    );
    let first_page = |page: &results::Page<Entry, Cursor>| {
        page.entries.len() == PAGE_SIZE
            && page.matched == last
            && page
                .entries
                .iter()
                .map(|entry| entry.seq)
                .eq((2..=last).rev())
            && page
                .entries
                .first()
                .is_some_and(|entry| entry.observation.id() == ObservationId::Native(RunId(last)))
    };
    wait_for_page(&mut harness, first_page)?;
    harness.get_by_label(&format!("1–{PAGE_SIZE} of {last} records"));
    harness
        .get_by_role_and_label(
            egui::Role::Row,
            &format!("Record {last} · Path unavailable, Stopped"),
        )
        .click();
    harness.run();
    crate::ui::check_controls(
        &mut harness,
        &[
            "Source path unavailable",
            "Next page",
            "Previous page",
            "Import V2 History…",
            "Close details",
        ],
    );
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());

    let last_page = |page: &results::Page<Entry, Cursor>| {
        page.entries.len() == 1
            && page.matched == last
            && page.entries.first().is_some_and(|entry| entry.seq == 1)
    };
    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .click();
    wait_for_page(&mut harness, last_page)?;
    assert!(
        harness
            .get_by_role_and_label(egui::Role::Button, "Next page")
            .accesskit_node()
            .is_disabled()
    );
    assert!(harness.query_by_label("Source path unavailable").is_none());
    harness.get_by_label(&format!("{last}–{last} of {last} records"));

    harness
        .get_by_role_and_label(egui::Role::Button, "Previous page")
        .click();
    wait_for_page(&mut harness, first_page)?;
    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .click();
    wait_for_page(&mut harness, last_page)?;

    let engine = harness.state_mut().engine.take().ok_or("missing engine")?;
    engine.shutdown()?;
    let mut store = HistoryStore::open(directory.path())?;
    let newest = last + 1;
    record(&mut store, newest, 2, None, ObservedOutcome::Stopped)?;
    drop(store);
    harness.state_mut().engine = Some(start_engine(directory.path())?);

    let (sender, events) = mpsc::channel();
    sender.send(DriverEvent::Durable(DurableDelta::ItemFinished {
        stage: crfty_core::TerminalStage::Prepared,
        item_id: QueueItemId(newest),
        claim_id: ClaimId(newest),
        run_id: RunId(newest),
        outcome: ItemOutcome::Stopped,
        at: UnixMillis(2),
        phase_spans: Vec::new(),
        searches: Vec::new(),
    }))?;
    let mut model = crate::runtime::Model::default();
    model.drain_events(&events, &harness.ctx);
    harness.state_mut().changed = model.history_browse_changed;
    wait_for_page(&mut harness, |page| {
        page.matched == newest
            && page
                .entries
                .first()
                .is_some_and(|entry| entry.seq == newest)
    })?;
    harness.get_by_label(&format!("1–{PAGE_SIZE} of {newest} records"));
    Ok(())
}

#[test]
fn desktop_applies_sort_and_outcome_controls_and_searches_literal_file_names()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    for (run, name, outcome) in [
        (1, "prefix %_ Alley.mkv", remuxed(100)),
        (2, "zeta %_Alley.mkv", remuxed(200)),
        (3, "alpha.mkv", remuxed(120)),
        (4, "prefix %_ Stop.mkv", ObservedOutcome::Stopped),
    ] {
        record(
            &mut store,
            run,
            run,
            Some(directory.path().join(name)),
            outcome,
        )?;
    }
    drop(store);

    let mut harness = harness(start_engine(directory.path())?, None);
    wait_for_rows(&mut harness, &[3, 2, 1])?;
    harness
        .get_by_role_and_label(egui::Role::Row, "alpha.mkv, Remuxed")
        .click();
    harness.run();
    harness.get_by_label("Measured output 60 B");

    harness
        .get_by_role_and_label(egui::Role::ComboBox, "Sort")
        .click();
    harness.run();
    harness.get_by_label("File name").click();
    wait_for_rows(&mut harness, &[3, 1, 2])?;

    harness
        .get_by_role_and_label(egui::Role::ComboBox, "Sort")
        .click();
    harness.run();
    harness.get_by_label("Largest input first").click();
    wait_for_rows(&mut harness, &[2, 3, 1])?;

    harness
        .get_by_role_and_label(egui::Role::TextInput, "Search file names")
        .click();
    harness.event(egui::Event::Text(" %_ ".to_owned()));
    wait_for_rows(&mut harness, &[1])?;
    harness.get_by_role_and_label(egui::Role::Row, "prefix %_ Alley.mkv, Remuxed");

    harness
        .get_by_role_and_label(egui::Role::ComboBox, "Status")
        .click();
    harness.run();
    harness.get_by_label("Stopped").click();
    wait_for_rows(&mut harness, &[4])?;
    harness.get_by_role_and_label(egui::Role::Row, "prefix %_ Stop.mkv, Stopped");
    Ok(())
}

#[test]
fn desktop_restarts_a_continuation_read_at_a_new_revision() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let last = record_pages(directory.path(), false)?;
    let mut harness = harness(
        start_engine(directory.path())?,
        Some(HistoryOutcome::Stopped),
    );
    wait_for_page(&mut harness, |page| page.matched == last)?;
    let old_revision = harness
        .state()
        .view
        .results
        .page()
        .ok_or("missing first page")?
        .revision;
    let old_name = format!("movie-{last:03}.mkv");
    let old_path = directory.path().join(&old_name);
    harness
        .get_by_role_and_label(egui::Role::Row, &format!("{old_name}, Stopped"))
        .click();
    harness.run();
    harness.get_by_label(old_path.to_string_lossy().as_ref());

    let engine = harness.state_mut().engine.take().ok_or("missing engine")?;
    engine.shutdown()?;
    HistoryStore::open(directory.path())?.scrub()?;
    harness.state_mut().engine = Some(start_engine(directory.path())?);

    harness
        .get_by_role_and_label(egui::Role::Button, "Next page")
        .click();
    wait_for_page(&mut harness, |page| {
        page.revision > old_revision && page.entries.len() == PAGE_SIZE && page.matched == last
    })?;
    assert!(harness.state().view.results.cursor().is_none());
    assert!(
        harness
            .query_by_label(old_path.to_string_lossy().as_ref())
            .is_none()
    );
    harness.get_by_label(&format!("1–{PAGE_SIZE} of {last} records"));
    let page = harness
        .state()
        .view
        .results
        .page()
        .ok_or("missing refreshed page")?;
    assert!(page.entries.iter().all(|entry| entry.paths.is_none()));
    assert_eq!(
        page.entries
            .first()
            .map(|entry| (entry.seq, entry.observation.id())),
        Some((last, ObservationId::Native(RunId(last))))
    );

    harness
        .get_by_role_and_label(
            egui::Role::Row,
            &format!("Record {last} · Path unavailable, Stopped"),
        )
        .click();
    harness.run();
    harness.get_by_label("Source path unavailable");
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());
    Ok(())
}

#[test]
fn desktop_drops_a_pending_page_from_before_scrub_commit() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    let source = directory.path().join("before-scrub.mkv");
    record(
        &mut store,
        1,
        1,
        Some(source.clone()),
        ObservedOutcome::Stopped,
    )?;
    drop(store);
    let mut harness = harness(
        start_engine(directory.path())?,
        Some(HistoryOutcome::Stopped),
    );
    wait_for_rows(&mut harness, &[1])?;
    harness
        .get_by_role_and_label(egui::Role::Row, "before-scrub.mkv, Stopped")
        .click();
    harness.run();
    harness.get_by_label(source.to_string_lossy().as_ref());

    let context = harness.ctx.clone();
    let (release, wait) = mpsc::channel::<()>();
    let state = harness.state_mut();
    let engine = state.engine.as_ref().ok_or("missing engine")?;
    let old_page = engine.commands.read_history(PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: Some(BTreeSet::from([HistoryOutcome::Stopped])),
        search: None,
        after: None,
        limit: PAGE_SIZE,
    })?;
    assert!(old_page.entries.iter().any(|entry| entry.paths.is_some()));
    state.view.task = Some(Task::spawn(
        &context,
        "read pre-scrub History page",
        move || {
            wait.recv_timeout(TIMEOUT)
                .map_err(|error| error.to_string())?;
            Ok(old_page)
        },
    )?);

    assert_eq!(engine.commands.scrub_history()?.observations_scrubbed, 1);
    while !matches!(
        engine.events.recv_timeout(TIMEOUT)?,
        DriverEvent::HistoryChanged
    ) {}
    state.changed = true;
    harness.step();
    assert!(harness.state().view.results.page().is_none());
    assert!(
        harness
            .query_by_label(source.to_string_lossy().as_ref())
            .is_none()
    );

    release.send(())?;
    wait_for_rows(&mut harness, &[1])?;
    harness.get_by_label("Source path unavailable");
    assert!(
        harness
            .query_by_label(source.to_string_lossy().as_ref())
            .is_none()
    );
    assert!(harness.query_by_label("Open source").is_none());
    assert!(harness.query_by_label("Show source folder").is_none());
    Ok(())
}

#[test]
fn desktop_discards_a_pending_page_when_search_changes_and_refreshes_after_error()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    for run in 1..=2 {
        record(
            &mut store,
            run,
            run,
            Some(directory.path().join(format!("movie-{run:03}.mkv"))),
            ObservedOutcome::Stopped,
        )?;
    }
    drop(store);

    let mut harness = harness(
        start_engine(directory.path())?,
        Some(HistoryOutcome::Stopped),
    );
    wait_for_rows(&mut harness, &[2, 1])?;
    harness
        .get_by_role_and_label(egui::Role::Row, "movie-002.mkv, Stopped")
        .click();
    harness.run();
    let old_path = directory.path().join("movie-002.mkv");
    harness.get_by_label(old_path.to_string_lossy().as_ref());

    let commands = harness
        .state()
        .engine
        .as_ref()
        .ok_or("missing engine")?
        .commands
        .clone();
    let context = harness.ctx.clone();
    let (loaded, loaded_page) = mpsc::channel();
    let (release, wait) = mpsc::channel::<()>();
    let view = &mut harness.state_mut().view;
    view.restart();
    view.requested = true;
    view.task = Some(Task::spawn(
        &context,
        "read stale History page",
        move || {
            let page = commands
                .read_history(PageRequest {
                    order: Order::Date,
                    direction: Direction::Descending,
                    outcomes: Some(BTreeSet::from([HistoryOutcome::Stopped])),
                    search: Some("movie-002".to_owned()),
                    after: None,
                    limit: PAGE_SIZE,
                })
                .map_err(|error| error.to_string())?;
            loaded
                .send(page.matched)
                .map_err(|error| error.to_string())?;
            wait.recv_timeout(TIMEOUT)
                .map_err(|error| error.to_string())?;
            Ok(page)
        },
    )?);
    assert_eq!(loaded_page.recv_timeout(TIMEOUT)?, 1);
    harness
        .get_by_role_and_label(egui::Role::TextInput, "Search file names")
        .click();
    harness.event(egui::Event::Text("MOVIE-001".to_owned()));
    harness.step();
    let view = &harness.state().view;
    assert_eq!(view.results.search, "MOVIE-001");
    assert!(view.results.page().is_none());
    assert!(view.reading());
    assert_eq!(view.results.table.selection.cursor(), None);
    assert!(
        harness
            .query_by_label(old_path.to_string_lossy().as_ref())
            .is_none()
    );

    release.send(())?;
    wait_for_page(&mut harness, |page| page.matched == 1)?;
    harness.get_by_role_and_label(egui::Role::Row, "movie-001.mkv, Stopped");
    assert!(harness.query_by_label("movie-002.mkv, Stopped").is_none());
    assert!(
        harness
            .query_by_label(old_path.to_string_lossy().as_ref())
            .is_none()
    );

    let view = &mut harness.state_mut().view;
    view.results.fail("Could not read History".to_owned());
    harness.run();
    harness.get_by_label("Could not read History");
    harness
        .get_by_role_and_label(egui::Role::Button, "Refresh History")
        .click();
    harness.step();
    wait_for_rows(&mut harness, &[1])?;
    Ok(())
}

#[test]
fn inactive_history_starts_no_read_until_shown_even_after_a_mutation()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut store = HistoryStore::open(directory.path())?;
    record(&mut store, 1, 1, None, ObservedOutcome::Stopped)?;
    drop(store);
    let engine = start_engine(directory.path())?;
    let context = egui::Context::default();
    let mut view = filtered_view(Some(HistoryOutcome::Stopped));
    let idle = |view: &mut HistoryView, changed: bool| {
        for frame in 0..5 {
            view.poll(
                &context,
                Some(&engine.commands),
                changed && frame == 0,
                false,
            );
            assert!(!view.reading());
            assert!(!view.requested);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(view.results.page().is_none());
    };
    let shown = |view: &mut HistoryView| -> Result<(), String> {
        let deadline = Instant::now() + TIMEOUT;
        while Instant::now() < deadline {
            view.poll(&context, Some(&engine.commands), false, true);
            if let Some(error) = view.results.error() {
                return Err(error.to_owned());
            }
            if view.results.page().is_some_and(|page| page.matched == 1) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Err("History did not read its first page".to_owned())
    };

    idle(&mut view, false);
    shown(&mut view)?;
    assert!(!view.reading());

    idle(&mut view, true);
    shown(&mut view)?;
    Ok(())
}

#[test]
fn missing_dates_codecs_and_sizes_read_as_dashes_beside_sizes_with_units() {
    use crate::ui::cell_text;

    let mut undated = observation(1, 0, ObservedOutcome::Stopped);
    if let Observation::Native(native) = &mut undated {
        native.finished_at = None;
    }
    let mut view = HistoryView::default();
    assert!(view.results.receive(
        vec![
            Entry {
                seq: 2,
                observation: observation(2, 400 * 86_400_000, remuxed(2_000)),
                paths: None,
            },
            Entry {
                seq: 1,
                observation: undated,
                paths: None,
            },
        ],
        2,
        1,
        None,
    ));
    let mut actions = Actions::default();
    let harness = Harness::builder()
        .with_size(egui::vec2(900.0, 520.0))
        .build_ui_state(
            |ui, view: &mut HistoryView| view.show(ui, &mut actions, false),
            view,
        );
    let undated = "Record 1 · Path unavailable, Stopped";
    for column in ["Date", "Codec", "Input", "Output"] {
        assert_eq!(
            cell_text(&harness, undated, column).as_deref(),
            Some(MISSING),
            "{column}"
        );
    }
    let remuxed = "Record 2 · Path unavailable, Remuxed";
    assert_eq!(
        cell_text(&harness, remuxed, "Codec").as_deref(),
        Some(MISSING)
    );
    assert_eq!(
        cell_text(&harness, remuxed, "Input").as_deref(),
        Some("2.0 KB")
    );
    assert_eq!(
        cell_text(&harness, remuxed, "Output").as_deref(),
        Some("1.0 KB")
    );
    let dated = cell_text(&harness, remuxed, "Date").unwrap_or_default();
    assert!(
        dated.len() == 10 && dated.parse::<jiff::civil::Date>().is_ok(),
        "{dated}"
    );
}

#[test]
#[ignore = "measure first populated History frame in a release build"]
fn history_first_paint() -> Result<(), Box<dyn std::error::Error>> {
    use crfty_engine::history_store::workload::{
        BROWSE_MATCHES, Corpus, NATIVE, READ_TRIALS, TRANSLATED, report,
    };

    let directory = tempfile::tempdir()?;
    let corpus = Corpus::load()?;
    let mut store = HistoryStore::open(directory.path())?;
    store.seed_workload((0..NATIVE).map(|index| corpus.native(index)))?;
    let batch = (0..TRANSLATED)
        .map(|index| corpus.translated(index))
        .collect::<Result<Vec<_>, _>>()?;
    let imported = store
        .import(batch, true)
        .map_err(|error| format!("{error:?}"))?;
    assert_eq!(imported.inserted as u64, TRANSLATED);
    drop(store);

    let mut samples = Vec::with_capacity(READ_TRIALS);
    for _ in 0..READ_TRIALS {
        let engine = start_engine(directory.path())?;
        let start = Instant::now();
        let mut harness = harness(engine, None);
        wait_for_page(&mut harness, |page| {
            page.entries.len() == PAGE_SIZE && page.matched == BROWSE_MATCHES
        })?;
        samples.push(start.elapsed());
        harness.get_by_label(&format!("1–{PAGE_SIZE} of {BROWSE_MATCHES} records"));
        let page = harness
            .state()
            .view
            .results
            .page()
            .ok_or("missing History page")?;
        let label = Rows(&page.entries)
            .row_label(0)
            .ok_or("missing first row")?;
        harness.get_by_role_and_label(egui::Role::Row, &label);
    }
    report("History first paint", samples);
    Ok(())
}

#[test]
fn shortcut_focuses_search_and_reset_clears_filters() {
    let mut actions = Actions::default();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(900.0, 480.0))
        .build_ui_state(
            |ui, view: &mut HistoryView| view.show(ui, &mut actions, false),
            filtered_view(Some(HistoryOutcome::Failed)),
        );
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    harness.step();
    harness.event(egui::Event::Text("demo".to_owned()));
    harness.step();
    assert_eq!(harness.state().results.search, "demo");
    harness.get_by_label("Reset filters").click();
    harness.step();
    assert!(harness.state().results.search.is_empty());
    assert_eq!(harness.state().results.outcome, None);
}

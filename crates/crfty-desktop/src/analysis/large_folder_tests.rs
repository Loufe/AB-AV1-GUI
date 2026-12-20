use std::time::{Duration, Instant};

use crfty_core::{AnalysisDelta, AnalysisDisplayText};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};

use super::{
    tests::{analyzed, converted, file},
    *,
};
use crate::ui::Density;

const FILES: u64 = 50_000;
const PER_FOLDER: u64 = 500;

fn display(text: String) -> AnalysisDisplayText {
    AnalysisDisplayText { text, lossy: false }
}

fn stale(mut row: AnalysisRow) -> AnalysisRow {
    if let AnalysisRowEntry::File {
        scan: AnalysisFileScan::Scanned { status, .. },
    } = &mut row.entry
    {
        status.applicable = ApplicableLevel::Scanned {
            reuse: ReuseStanding::Inapplicable,
        };
    }
    row
}

fn library() -> AnalysisGeneration {
    let mut generation = AnalysisGeneration {
        id: AnalysisGenerationId(1),
        roots: vec![display("fixture/library".into())],
        activity: AnalysisActivity::Ready,
        rows: Default::default(),
    };
    let mut root = file(FILES + 1, "library");
    root.entry = AnalysisRowEntry::Folder { failure: None };
    root.display_path = display("fixture/library".into());
    generation.rows.insert(root.id, root);
    for folder in 0..FILES / PER_FOLDER {
        let mut parent = file(FILES + 2 + folder, &format!("season-{folder:03}"));
        parent.entry = AnalysisRowEntry::Folder { failure: None };
        parent.parent = Some(AnalysisRowId(FILES + 1));
        parent.display_path = display(format!("fixture/library/series/season-{folder:03}"));
        for i in 1..=PER_FOLDER {
            let id = folder * PER_FOLDER + i;
            let name = format!("Episode {i:03} – Synthetic long video title.mkv");
            let input = 90_000_000 + id * 120_000;
            let output = 40_000_000 + id * 85_000;
            let mut row = match i % 8 {
                0..=3 => file(id, &name),
                4 => stale(analyzed(id, &name, input, output)),
                5 => converted(id, Some(input), Some(output)),
                6 => analyzed(id, &name, input, output),
                _ => {
                    let mut row = file(id, &name);
                    row.entry = AnalysisRowEntry::File {
                        scan: AnalysisFileScan::Failed {
                            failure: AnalysisScanFailure::Missing,
                        },
                    };
                    row
                }
            };
            row.parent = Some(parent.id);
            row.display_name = display(name);
            row.display_path = display(format!(
                "{}/{}",
                parent.display_path.text, row.display_name.text
            ));
            generation.rows.insert(row.id, row);
        }
        generation.rows.insert(parent.id, parent);
    }
    generation
}

fn sample(label: &str, count: usize, mut step: impl FnMut()) {
    let mut times: Vec<_> = (0..count)
        .map(|_| {
            let now = Instant::now();
            step();
            now.elapsed()
        })
        .collect();
    times.sort_unstable();
    let med = times
        .get(times.len() / 2)
        .copied()
        .unwrap_or(Duration::ZERO);
    let max = times.last().copied().unwrap_or(Duration::ZERO);
    eprintln!("{label}: median {med:.2?}, max {max:.2?} ({count} samples)");
}

#[test]
fn large_nested_folder_keeps_keyboard_scope_and_virtual_rows_through_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let model = Model {
        read: crfty_engine::driver::read_model::ReadModel {
            analysis: crfty_core::AnalysisSnapshot {
                current: Some(library()),
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, (view, model): &mut (AnalysisView, Model)| {
                view.show(ui, model, &mut Actions::default());
            },
            (AnalysisView::default(), model),
        );
    sample("idle", 9, || harness.step());
    harness
        .get_by_role_and_label(egui::Role::Table, "Analysis files")
        .focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::End);
    sample("End", 1, || harness.step());
    harness.run_steps(4);
    let view = &harness.state().0;
    assert_eq!(view.table.selection.cursor(), Some(FILES));
    assert!(harness.query_all_by_role(egui::Role::Row).count() < 32);
    harness.get_by_role_and_label(
        egui::Role::Row,
        "fixture/library/series/season-099/Episode 500 – Synthetic long video title.mkv, Scanned · stale, —",
    );
    harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::PageUp);
    sample("Shift+PageUp at end", 1, || harness.step());
    harness.run_steps(4);
    assert!(harness.state().0.table.selection.len() > 1);

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    sample("Select all", 1, || harness.step());
    harness.run_steps(4);
    assert_eq!(harness.state().0.table.selection.len() as u64, FILES);
    harness.get_by_label("Analyze selected (50000)");
    sample("idle with every row selected", 9, || harness.step());

    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::F);
    harness.run_steps(3);
    harness.event(egui::Event::Text("season-071".to_owned()));
    sample("filter by nested folder with every row selected", 1, || {
        harness.step()
    });
    harness.run_steps(4);
    assert_eq!(harness.state().0.visible.len() as u64, PER_FOLDER);
    assert!(
        harness
            .query_all_by_value("50000 selected · 500 visible · 49500 selected hidden by filter")
            .next()
            .is_some()
    );

    harness.get_by_label("Clear filter").click();
    harness.run_steps(3);
    harness.get_by_label("Clear selection").click();
    harness.run_steps(4);
    harness
        .get_by_role_and_label(egui::Role::ComboBox, "Sort")
        .click();
    harness.run_steps(3);
    harness.get_by_label("Most space saved").click_accesskit();
    sample("sort by savings", 1, || harness.step());
    harness.run_steps(4);
    assert_eq!(
        harness.state().0.visible.first(),
        Some(&AnalysisRowId(49_994))
    );

    let table = harness.get_by_role_and_label(egui::Role::Table, "Analysis files");
    table.focus();
    harness.run_steps(3);
    harness.key_press(egui::Key::Home);
    harness.run_steps(4);
    assert_eq!(harness.state().0.table.selection.cursor(), Some(49_994));
    let table_id = harness.state().0.table_id.ok_or("missing Analysis table")?;
    let mut updated_rows = Vec::new();
    for id in 49_873..=50_000 {
        let row = harness
            .state()
            .1
            .read
            .analysis
            .current
            .as_ref()
            .and_then(|generation| generation.rows.get(&AnalysisRowId(id)))
            .ok_or("missing fixture row")?;
        let updated = stale(row.clone());
        updated_rows.push(updated);
    }
    let model = &mut harness.state_mut().1;
    crfty_core::fold_analysis(
        &mut model.read.analysis,
        &AnalysisDelta::RowsUpserted {
            generation: AnalysisGenerationId(1),
            rows: updated_rows,
        },
    );
    model.read.revisions.analysis += 1;
    sample("128-row refresh while sorted by savings", 1, || {
        harness.step()
    });
    harness.run_steps(4);
    assert_eq!(harness.state().0.table.selection.cursor(), Some(49_994));
    assert!(harness.ctx.memory(|memory| memory.has_focus(table_id)));
    let stale_label = "fixture/library/series/season-099/Episode 494 – Synthetic long video title.mkv, Scanned · stale, —";
    let row = harness.get_by_role_and_label(egui::Role::Row, stale_label);
    assert_eq!(
        row.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );
    for value in [
        "The earlier quality search cannot be reused for this file.",
        "Queue Analyze to get a current prediction.",
    ] {
        assert!(harness.query_all_by_value(value).next().is_some());
    }

    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        harness.ctx.set_theme(theme);
        for density in [Density::Standard, Density::Compact] {
            density.apply(&harness.ctx);
            for (width, height, scale) in [
                (780., 520., 1.),
                (1280., 720., 1.),
                (1920., 1080., 1.),
                (2560., 1080., 1.),
                (3840., 2160., 1.),
                (1920., 1080., 2.),
            ] {
                harness.set_size(egui::vec2(width, height));
                harness.set_pixels_per_point(scale);
                harness.run_steps(4);
                let table = harness.get_by_role_and_label(egui::Role::Table, "Analysis files");
                let row = harness.get_by_role_and_label(egui::Role::Row, stale_label);
                assert!(table.rect().contains(row.rect().center()));
                let action = harness.get_by_label("Analyze selected (1)");
                assert!(action.rect().right() <= width && action.rect().bottom() <= height);
                assert!(table.rect().width() > 450. && table.rect().height() > 100.);
                assert!(harness.query_all_by_role(egui::Role::Row).count() < 100);
                assert!(harness.ctx.memory(|memory| memory.has_focus(table_id)));
            }
        }
    }
    Ok(())
}

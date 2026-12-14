use std::cmp::Ordering;

use super::{Row, input_bytes, output_bytes, reduction, saved_bytes};
use crfty_core::{AnalysisRow, AnalysisRowEntry, AnalysisRowId};
use eframe::egui;
use fastframe_ui::{ColumnSort, TableSort};

pub(super) fn controls(
    ui: &mut egui::Ui,
    filter_id: egui::Id,
    filter: &mut String,
    sort: Option<&mut Option<TableSort>>,
) -> bool {
    let font = egui::TextStyle::Body.resolve(ui.style());
    let combo_width = 11. * font.size;
    let label_width = ui
        .painter()
        .layout_no_wrap("Sort".into(), font, ui.visuals().text_color())
        .size()
        .x;
    let gap = ui.spacing().item_spacing.x;
    let clear = crate::ui::tool_width(ui);
    // Reserve the clear button so typing never moves the filter or the sort menu.
    let width = crate::ui::filter_width(ui)
        + clear
        + gap
        + if sort.is_some() {
            label_width + combo_width + 2. * gap
        } else {
            0.
        };
    let (name, hint) = if sort.is_some() {
        ("Filter", "Filter files or folders")
    } else {
        ("Filter this page", "Filter this page")
    };
    if ui.available_size_before_wrap().x < width {
        ui.end_row();
    }
    ui.add_space((ui.available_size_before_wrap().x - width).max(0.));
    let mut changed = crate::ui::filter_field(ui, filter_id, filter, usize::MAX, name, hint);
    if filter.is_empty() {
        ui.add_space(clear + gap);
    }
    let Some(sort) = sort else {
        return changed;
    };
    let options = [
        ("file", "File name", "File name Z–A"),
        ("input", "Smallest input first", "Largest input first"),
        ("output", "Smallest output first", "Largest output first"),
        ("saved", "Least space saved", "Most space saved"),
        ("reduction", "Least reduction", "Most reduction"),
    ];
    let selected = sort
        .as_ref()
        .and_then(|value| {
            options
                .iter()
                .find(|(key, _, _)| *key == value.column)
                .map(|(_, up, down)| {
                    if value.sort == ColumnSort::Ascending {
                        *up
                    } else {
                        *down
                    }
                })
        })
        .unwrap_or("Discovery order");
    let label = ui.label("Sort");
    egui::ComboBox::from_id_salt("analysis-sort")
        .width(combo_width)
        .selected_text(selected)
        .show_ui(ui, |ui| {
            changed |= ui.selectable_value(sort, None, "Discovery order").changed();
            for (key, up, down) in options {
                for (direction, label) in
                    [(ColumnSort::Ascending, up), (ColumnSort::Descending, down)]
                {
                    changed |= ui
                        .selectable_value(
                            sort,
                            Some(TableSort {
                                column: key.to_owned(),
                                sort: direction,
                            }),
                            label,
                        )
                        .changed();
                }
            }
        })
        .response
        .labelled_by(label.id);
    changed
}

pub(super) fn visible_rows<'a>(
    rows: impl Iterator<Item = Row<'a>>,
    filter: &str,
    sort: Option<&TableSort>,
) -> Vec<AnalysisRowId> {
    let filter = filter.trim().to_lowercase();
    let rows = rows
        .filter(|row| {
            !matches!(
                row,
                Row::Local(AnalysisRow {
                    entry: AnalysisRowEntry::Folder { failure: None },
                    ..
                })
            )
        })
        .filter(|row| filter.is_empty() || row.path().text.to_lowercase().contains(&filter));
    let Some(sort) = sort else {
        return rows.map(|row| row.id()).collect();
    };
    let direction = sort.sort;
    match sort.column.as_str() {
        "file" => sorted(rows, |row| Some(row.name()), direction, Ord::cmp),
        "input" => sorted(rows, input_bytes, direction, Ord::cmp),
        "output" => sorted(rows, output_bytes, direction, Ord::cmp),
        "saved" => sorted(rows, saved_bytes, direction, Ord::cmp),
        "reduction" => sorted(rows, reduction, direction, f64::total_cmp),
        _ => rows.map(|row| row.id()).collect(),
    }
}

fn sorted<'a, T>(
    rows: impl Iterator<Item = Row<'a>>,
    sort_key: impl Fn(Row<'a>) -> Option<T>,
    direction: ColumnSort,
    cmp: impl Fn(&T, &T) -> Ordering,
) -> Vec<AnalysisRowId> {
    let mut keyed_rows: Vec<_> = rows.map(|row| (row.id(), sort_key(row))).collect();
    keyed_rows.sort_unstable_by(|(left_id, left), (right_id, right)| {
        compare(left.as_ref(), right.as_ref(), direction, &cmp).then_with(|| left_id.cmp(right_id))
    });
    keyed_rows.into_iter().map(|(id, _)| id).collect()
}

fn compare<T>(
    left: Option<&T>,
    right: Option<&T>,
    direction: ColumnSort,
    cmp: impl Fn(&T, &T) -> Ordering,
) -> Ordering {
    match (left, right) {
        (Some(a), Some(b)) if direction == ColumnSort::Descending => cmp(b, a),
        (Some(a), Some(b)) => cmp(a, b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Density;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn typing_keeps_sort_and_filter_aligned_at_minimum_width() {
        for density in [Density::Standard, Density::Compact] {
            let mut filter = String::new();
            let mut sort = Some(TableSort {
                column: "saved".into(),
                sort: ColumnSort::Descending,
            });
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780., 520.))
                .build_ui(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        crate::ui::section(ui, "Analysis", "Ready  ·  42 of 48 scanned");
                        controls(ui, egui::Id::unique("filter"), &mut filter, Some(&mut sort));
                    });
                });
            density.apply(&harness.ctx);
            harness.run_steps(3);
            let field = harness.get_by_role_and_label(egui::Role::TextInput, "Filter");
            let bounds = field.rect();
            field.click();
            harness.run_steps(2);
            harness.event(egui::Event::Text("clip".to_owned()));
            harness.run_steps(3);
            let clear = harness.get_by_label("Clear filter").rect();
            let sort = harness.get_by_label("Sort").rect();
            assert_eq!(
                bounds,
                harness
                    .get_by_role_and_label(egui::Role::TextInput, "Filter")
                    .rect()
            );
            assert!(
                bounds.right() <= clear.left() && clear.right() <= sort.left(),
                "{bounds:?} {clear:?} {sort:?}"
            );
            assert!(sort.right() <= 780. && sort.y_range().intersects(bounds.y_range()));
        }
    }
}

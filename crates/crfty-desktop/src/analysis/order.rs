use std::cmp::Ordering;

use super::{input_bytes, output_bytes, reduction, saved_bytes};
use crfty_core::{AnalysisGeneration, AnalysisRowEntry, AnalysisRowId};
use eframe::egui;
use fastframe_ui::{ColumnSort, TableSort};

pub(super) fn sort_menu(ui: &mut egui::Ui, sort: &mut Option<TableSort>) -> bool {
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
    let mut changed = false;
    let label = ui.label("Sort");
    egui::ComboBox::from_id_salt("analysis-sort")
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

pub(super) fn visible_rows(
    generation: &AnalysisGeneration,
    filter: &str,
    sort: Option<&TableSort>,
) -> Vec<AnalysisRowId> {
    let filter = filter.trim().to_lowercase();
    let mut rows: Vec<_> = generation
        .rows
        .values()
        .filter(|row| !matches!(row.entry, AnalysisRowEntry::Folder { failure: None }))
        .filter(|row| filter.is_empty() || row.display_path.text.to_lowercase().contains(&filter))
        .collect();
    if let Some(sort) = sort {
        rows.sort_by(|left, right| {
            let direction = sort.sort;
            let order = match sort.column.as_str() {
                "file" => compare(
                    Some(&left.display_name.text),
                    Some(&right.display_name.text),
                    direction,
                    Ord::cmp,
                ),
                "input" => compare(input_bytes(left), input_bytes(right), direction, Ord::cmp),
                "output" => compare(output_bytes(left), output_bytes(right), direction, Ord::cmp),
                "saved" => compare(saved_bytes(left), saved_bytes(right), direction, Ord::cmp),
                "reduction" => {
                    compare(reduction(left), reduction(right), direction, f64::total_cmp)
                }
                _ => Ordering::Equal,
            };
            order.then_with(|| left.id.cmp(&right.id))
        });
    }
    rows.into_iter().map(|row| row.id).collect()
}

fn compare<T>(
    left: Option<T>,
    right: Option<T>,
    direction: ColumnSort,
    cmp: impl Fn(&T, &T) -> Ordering,
) -> Ordering {
    match (left, right) {
        (Some(a), Some(b)) if direction == ColumnSort::Descending => cmp(&b, &a),
        (Some(a), Some(b)) => cmp(&a, &b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

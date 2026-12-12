use super::{metadata, output_bytes, reduction};
use crfty_core::{AnalysisGeneration, AnalysisRow, AnalysisRowEntry, AnalysisRowId};
use eframe::egui;
use fastframe_ui::{ColumnSort, TableSort};

pub(super) fn sort_menu(ui: &mut egui::Ui, sort: &mut Option<TableSort>) -> bool {
    let options = [
        ("file", "File name", "File name Z–A"),
        ("input", "Smallest input first", "Largest input first"),
        ("output", "Smallest output first", "Largest output first"),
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
        let value = |row: &AnalysisRow| -> Option<f64> {
            match sort.column.as_str() {
                "input" => metadata(row).map(|media| media.size_bytes as f64),
                "output" => output_bytes(row).map(|size| size as f64),
                "reduction" => reduction(row),
                _ => None,
            }
        };
        rows.sort_by(|left, right| {
            let ordered = |order: std::cmp::Ordering| {
                if sort.sort == ColumnSort::Descending {
                    order.reverse()
                } else {
                    order
                }
            };
            let order = if sort.column == "file" {
                ordered(left.display_name.text.cmp(&right.display_name.text))
            } else {
                match (value(left), value(right)) {
                    (Some(a), Some(b)) => ordered(a.total_cmp(&b)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                }
            };
            order.then_with(|| left.id.cmp(&right.id))
        });
    }
    rows.into_iter().map(|row| row.id).collect()
}

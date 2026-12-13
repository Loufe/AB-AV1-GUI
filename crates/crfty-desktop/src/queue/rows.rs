use super::pending;
use crate::{
    display::{operation, output, phase},
    ui::palette,
};
use crfty_core::{JobPhase, Operation, QueueItem};
use crfty_network::wire::{ActiveRow, QueueView, Status};
use eframe::egui;
use fastframe_ui::{Column, TableCell, TableDelegate, TableRows};

pub(crate) fn columns() -> [Column<'static>; 3] {
    [
        Column::new("file", "File").fill().min_width(160.0),
        Column::new("operation", "Operation").width(110.0),
        Column::new("status", "Status").width(168.0),
    ]
}

pub(crate) enum Rows<'a> {
    Local {
        queue: &'a [QueueItem],
        active: &'a [ActiveRow],
        revision: u64,
    },
    Remote(&'a QueueView),
}

struct Row<'a> {
    name: std::borrow::Cow<'a, str>,
    operation: Operation,
    status: Status,
    phase: Option<JobPhase>,
    local: Option<&'a QueueItem>,
}

impl Row<'_> {
    fn output(&self) -> Option<String> {
        let item = self.local?;
        (item.operation == Operation::Convert).then(|| output(&item.output_target))
    }

    fn label(&self) -> &'static str {
        match self.status {
            Status::Queued => "Pending",
            Status::Active => self.phase.map_or("Running", phase),
            Status::Analyzed => "Analyzed",
            Status::Converted => "Converted",
            Status::Remuxed => "Remuxed",
            Status::NotWorthwhile => "Not worthwhile",
            Status::Stopped => "Stopped",
            Status::Incomplete => "Interrupted",
            Status::Skipped => "Skipped",
            Status::Failed => "Failed",
        }
    }
}

impl Rows<'_> {
    fn row(&self, index: usize) -> Option<Row<'_>> {
        let (row, id, active) = match self {
            Self::Local { queue, active, .. } => {
                let item = queue.get(index)?;
                (
                    Row {
                        name: item
                            .input
                            .file_name()
                            .unwrap_or(item.input.as_os_str())
                            .to_string_lossy(),
                        operation: item.operation,
                        status: Status::from(&item.state),
                        phase: None,
                        local: Some(item),
                    },
                    item.id.0,
                    *active,
                )
            }
            Self::Remote(view) => {
                let item = view.rows.get(index)?;
                (
                    Row {
                        name: std::borrow::Cow::Borrowed(&item.name),
                        operation: item.operation,
                        status: item.status,
                        phase: None,
                        local: None,
                    },
                    item.id,
                    view.active.as_slice(),
                )
            }
        };
        let phase = active
            .iter()
            .find(|active| active.row.id == id)
            .map(|active| active.progress.phase);
        Some(Row { phase, ..row })
    }
}

impl TableDelegate for Rows<'_> {
    fn row_count(&self) -> usize {
        match self {
            Self::Local { queue, .. } => queue.len(),
            Self::Remote(view) => view.rows.len(),
        }
    }
    fn row_key(&self, row: usize) -> u64 {
        match self {
            Self::Local { queue, .. } => queue.get(row).map_or(0, |item| item.id.0),
            Self::Remote(view) => view.rows.get(row).map_or(0, |item| item.id),
        }
    }
    fn row_label(&self, row: usize) -> Option<String> {
        let item = self.row(row)?;
        let mut label = format!(
            "{}, {}, {}",
            item.name,
            operation(item.operation),
            item.label()
        );
        if let Some(output) = item.output() {
            label.push_str(", ");
            label.push_str(&output);
        }
        Some(label)
    }
    fn row_drag_payload(&mut self, _context: &egui::Context, rows: &TableRows) -> bool {
        let Self::Local { queue, .. } = self else {
            return true;
        };
        !rows
            .rows
            .iter()
            .all(|&row| queue.get(row).is_some_and(pending))
    }
    fn accepts_drop(&self, context: &egui::Context, row: usize) -> bool {
        let Self::Local {
            queue, revision, ..
        } = self
        else {
            return false;
        };
        queue
            .iter()
            .position(pending)
            .is_some_and(|first| row >= first)
            && egui::DragAndDrop::payload::<TableRows>(context)
                .is_some_and(|drag| drag.tag == *revision)
    }
    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(item) = self.row(cell.row) else {
            return;
        };
        match cell.key {
            "file" => {
                let response = cell.label(ui, item.name.into_owned());
                if let Some(local) = item.local {
                    response.on_hover_text(local.input.display().to_string());
                }
            }
            "operation" => {
                cell.label(ui, operation(item.operation));
            }
            "status" => {
                let colors = palette(ui);
                let label = egui::RichText::new(item.label());
                let styled = match item.status {
                    Status::Queued | Status::Skipped | Status::NotWorthwhile => {
                        label.color(colors.muted)
                    }
                    Status::Failed => label.strong().color(colors.danger),
                    Status::Stopped | Status::Incomplete => label.color(colors.warning),
                    Status::Active => label.strong().color(colors.active),
                    _ => label.color(colors.success),
                };
                cell.label(ui, styled);
            }
            "output" => {
                if let Some(output) = item.output() {
                    cell.label(ui, output);
                }
            }
            _ => {}
        }
    }
}

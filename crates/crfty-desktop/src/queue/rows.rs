use super::pending;
use crate::{
    display::{operation, outcome, outcome_color, output, phase},
    ui::palette,
};
use crfty_core::{
    DurableState, JobPhase, Operation, QueueItem, SessionState, item_actions,
    queue_projection::{ActiveRow, QueuePage, Status, queue_row},
};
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
        durable: &'a DurableState,
        session: &'a SessionState,
        active: &'a [ActiveRow],
        revision: u64,
    },
    Remote(&'a QueuePage),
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
        (item.parameters.operation == Operation::Convert)
            .then(|| output(&item.parameters.output_target))
    }

    fn label(&self) -> &'static str {
        match (self.status, self.phase) {
            (Status::Active, Some(active)) => phase(active),
            (status, _) => outcome(status),
        }
    }
}

impl Rows<'_> {
    fn row(&self, index: usize) -> Option<Row<'_>> {
        let (row, id, active) = match self {
            Self::Local {
                durable,
                session,
                active,
                ..
            } => {
                let item = durable.queue.get(index)?;
                let row = queue_row(durable, session, item);
                (
                    Row {
                        name: std::borrow::Cow::Owned(row.name),
                        operation: row.operation,
                        status: row.status,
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
            Self::Local { durable, .. } => durable.queue.len(),
            Self::Remote(view) => view.rows.len(),
        }
    }
    fn row_key(&self, row: usize) -> u64 {
        match self {
            Self::Local { durable, .. } => durable.queue.get(row).map_or(0, |item| item.id.0),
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
        let Self::Local {
            durable, session, ..
        } = self
        else {
            return true;
        };
        !rows.rows.iter().all(|&row| {
            durable
                .queue
                .get(row)
                .is_some_and(|item| item_actions(durable, session, item).reorder)
        })
    }
    fn accepts_drop(&self, context: &egui::Context, row: usize) -> bool {
        let Self::Local {
            durable, revision, ..
        } = self
        else {
            return false;
        };
        durable
            .queue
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
                let label = egui::RichText::new(item.label())
                    .color(outcome_color(item.status, &palette(ui)));
                let styled = match item.status {
                    Status::Active | Status::Failed => label.strong(),
                    Status::Queued
                    | Status::Analyzed
                    | Status::Converted
                    | Status::Remuxed
                    | Status::NotWorthwhile
                    | Status::Stopped
                    | Status::Incomplete
                    | Status::Skipped => label,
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

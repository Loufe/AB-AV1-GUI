use crate::ui::keys;
use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisIntent, ItemActions, ItemOutcome, JobParameters, Operation, OutputTarget,
    OverwriteDecision, QueueActions, QueueCommand, QueueItem, QueueItemId, QueueItemState,
    RetryAction, SessionCommand, SessionState,
    queue_projection::{ActiveRow, Activity, active_row, can_move_selection},
};
use crfty_engine::os_actions::{open_path, reveal_path};
use eframe::egui;
use fastframe_ui::{Column, Table, TableRows, TableState};

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::{
        intent_menu, operation, operation_menu, output, show_native_run_evidence, status,
        terminal_skip_reason,
    },
    runtime::{Model, accepted},
};

#[cfg(test)]
mod inspect_tests;
pub(crate) mod progress;
mod replacements;
pub(crate) mod rows;
mod toolbar;
use crate::ui::{landing, palette, secondary, table};
use toolbar::QueueCommandConfirmation;

const MIN_TABLE_HEIGHT: f32 = 100.0;
pub(crate) const DRAIN_LABEL: &str = "Stop after assigned jobs";
pub(crate) const DRAIN_STATUS: &str = "Finishing assigned jobs";
pub(crate) const DRAIN_HINT: &str = "Finish assigned jobs and leave unassigned files queued.";

pub(crate) struct QueueView {
    table: TableState,
    review: Option<TableState>,
    operation: Operation,
    intent: AnalysisIntent,
    edit: Option<Edit>,
    confirm: Option<QueueCommandConfirmation>,
    inspect: bool,
    table_id: Option<egui::Id>,
    reveal: Option<QueueItemId>,
}

impl Default for QueueView {
    fn default() -> Self {
        Self {
            table: TableState::default(),
            review: None,
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            edit: None,
            confirm: None,
            inspect: true,
            table_id: None,
            reveal: None,
        }
    }
}

/// Queue facts the status bar and Queue view read every frame, gathered
/// once per frame because the queue can hold tens of thousands of items.
pub(crate) struct QueueSummary {
    pub(crate) pending: usize,
    failed: usize,
    replacements: usize,
    pub(crate) active: Vec<ActiveRow>,
    /// Indices into this frame's queue, in queue order.
    selected: Vec<usize>,
    actions: QueueActions,
}

impl QueueView {
    pub(crate) fn summary(&self, model: &Model) -> QueueSummary {
        let durable = &model.read.snapshot.durable;
        let selection = &self.table.selection;
        let mut summary = QueueSummary {
            pending: 0,
            failed: 0,
            replacements: 0,
            active: Vec::new(),
            selected: Vec::new(),
            actions: crfty_core::queue_actions(durable, &model.read.session, &model.read.tools),
        };
        let now = Instant::now();
        for (index, item) in durable.queue.iter().enumerate() {
            match &item.state {
                QueueItemState::Queued => {
                    summary.pending += 1;
                    summary.replacements += usize::from(replaces_original(item));
                }
                QueueItemState::Finished(ItemOutcome::Failed(_)) => summary.failed += 1,
                _ => {}
            }
            summary.active.extend(active_row(
                durable,
                &model.read.session,
                &model.read.telemetry,
                item,
                now,
            ));
            if !selection.is_empty() && selection.contains(item.id.0) {
                summary.selected.push(index);
            }
        }
        summary
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        model: &Model,
        summary: &QueueSummary,
        actions: &mut Actions,
        start_requested: bool,
    ) {
        let queue = &model.read.snapshot.durable.queue;
        let control = model.writable() && actions.can_control();
        if queue.is_empty() && matches!(self.confirm, Some(QueueCommandConfirmation::Clear(_))) {
            self.confirm = None;
        }
        self.toolbar(ui, model, summary, actions, start_requested);
        self.confirm_action(ui, model, &summary.actions, actions);
        let active = summary.active.as_slice();
        if !active.is_empty() {
            progress::show(ui, active, "Local worker", None);
            session_totals(ui, model);
            if active
                .iter()
                .any(|row| matches!(row.progress.activity, Activity::Search { .. }))
            {
                ui.ctx().request_repaint_after(Duration::from_secs(1));
            }
        }
        if queue.is_empty() {
            self.table.selection.clear();
            self.edit = None;
            return;
        }

        let selected_rows: Vec<_> = summary
            .selected
            .iter()
            .filter_map(|&index| queue.get(index))
            .collect();
        if selected_rows.len() != self.table.selection.len() {
            let cursor = self
                .table
                .selection
                .cursor()
                .filter(|key| selected_rows.iter().any(|item| item.id.0 == *key));
            self.table.selection.set(
                cursor.into_iter().chain(
                    selected_rows
                        .iter()
                        .map(|item| item.id.0)
                        .filter(|key| Some(*key) != cursor),
                ),
            );
        }

        ui.horizontal_wrapped(|ui| {
            self.add_controls(ui, actions, model, false);
            if !selected_rows.is_empty() {
                ui.separator();
                ui.strong(format!("{} selected", selected_rows.len()));
                if selected_rows.len() == 1 {
                    ui.toggle_value(&mut self.inspect, "Details")
                        .on_hover_text("Show or hide the inspector  ·  Enter to open");
                }
                selection_controls(ui, actions, queue, &selected_rows, control, self.table_id);
            }
        });
        if let [item] = selected_rows.as_slice()
            && self.inspect
        {
            crate::ui::inspector::show(ui, "queue", 820., 5., |ui| {
                egui::ScrollArea::vertical()
                    .id_salt(("inspect", item.id.0))
                    .show(ui, |ui| {
                        self.details(ui, actions, model, item);
                    });
            });
        }

        let [file, operation, status] = rows::columns();
        let columns = [
            file,
            operation,
            status,
            Column::new("output", "Output")
                .width(178.0)
                .hide_below(680.0),
        ];
        let response = table(ui, Table::new(&mut self.table, &columns))
            .id_salt("queue-table")
            .accessibility_label("Conversion queue")
            .multi_select(true)
            .drag_rows(control)
            .drag_tag(model.queue_revision)
            .drop_between_rows(control)
            .max_height(ui.available_height().max(MIN_TABLE_HEIGHT))
            .show(
                ui,
                &mut rows::Rows::Local {
                    durable: &model.read.snapshot.durable,
                    session: &model.read.session,
                    active,
                    revision: model.queue_revision,
                },
            );
        self.table_id = Some(response.response.id);
        landing::finish(ui, View::Queue, &response.response);
        crate::ui::inspector::reveal_cursor(
            ui,
            &response,
            self.table.selection.cursor(),
            queue,
            |item| item.id.0,
        );
        if response.activated.is_some() {
            self.inspect = true;
        }

        egui::Popup::menu(&response.response)
            .open_memory(
                response
                    .secondary_clicked
                    .map(|_| egui::SetOpenCommand::Bool(true)),
            )
            .at_pointer_fixed()
            .show(|ui| {
                let selected: Vec<_> = queue
                    .iter()
                    .filter(|item| self.table.selection.contains(item.id.0))
                    .collect();
                if let [item] = selected.as_slice() {
                    if ui.button("Show details").clicked() {
                        self.inspect = true;
                        ui.close();
                    }
                    self.item_actions(ui, actions, model, item);
                    ui.separator();
                }
                selection_controls(ui, actions, queue, &selected, control, None);
            });

        if let Some(id) = self.reveal.take()
            && let Some(index) = queue.iter().position(|item| item.id == id)
        {
            self.table.selection.set([id.0]);
            self.inspect = true;
            response.scroll_to_row(ui, index, None);
            ui.ctx().request_repaint();
        }
        if let Some(gap) = response.dropped
            && let Some(drag) = egui::DragAndDrop::take_payload::<TableRows>(ui.ctx())
            && drag.tag == model.queue_revision
            && let Some(first_pending) = queue.iter().position(pending)
            && gap >= first_pending
        {
            let order = pending_order(queue);
            let moved = drag.keys.iter().copied().map(QueueItemId).collect();
            let destination = queue.iter().take(gap).filter(|item| pending(item)).count();
            move_items(ui, actions, &order, &moved, destination);
        }

        if let Some(edit) = self.edit.as_mut() {
            let allowed = queue
                .iter()
                .find(|item| item.id == edit.id && item.state.active_run_id().is_none())
                .map(|item| verdict(model, item));
            if allowed.is_none_or(|allowed| edit.show(ui, actions, model, allowed)) {
                self.edit = None;
            }
        }
    }

    fn add(&self, ui: &egui::Ui, actions: &mut Actions, model: &Model, add: Add) {
        let operation = self.operation;
        let intent = self.intent;
        let start = model.read.snapshot.settings.last_input_folder.clone();
        actions.files(ui.ctx(), View::Queue, "add paths", move |sender| {
            let paths = match add {
                Add::Dropped(paths) => paths,
                Add::Files | Add::Folders => {
                    let picker = file_dialog(start);
                    match add {
                        Add::Files => picker.set_title("Add video files").pick_files(),
                        Add::Folders => picker.set_title("Add video folders").pick_folders(),
                        Add::Dropped(_) => None,
                    }
                    .unwrap_or_default()
                }
            };
            if paths.is_empty() {
                return Ok(Completion::Done);
            }
            sender
                .queue_add_paths(paths, operation, intent)
                .map(Completion::queued)
        });
    }

    fn details(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        model: &Model,
        item: &QueueItem,
    ) {
        ui.strong(item.input.display().to_string());
        let state = &model.read.snapshot.durable;
        if matches!(
            item.state,
            QueueItemState::Finished(
                ItemOutcome::Analyzed | ItemOutcome::Converted(_) | ItemOutcome::Remuxed(_)
            )
        ) && let Some(observation) = item.last_run.and_then(|id| state.observe_run(id))
        {
            show_native_run_evidence(ui, &observation.outcome);
        }
        if item.parameters.operation == Operation::Convert {
            ui.label(format!(
                "Output · {}",
                crate::display::output(&item.parameters.output_target)
            ));
        }
        if let QueueItemState::Finished(ItemOutcome::Failed(failure)) = &item.state {
            status(ui, &failure.message, true);
            if !failure.diagnostic.as_str().is_empty() {
                ui.collapsing("Diagnostic details", |ui| {
                    ui.monospace(failure.diagnostic.as_str());
                });
            }
        }
        if let QueueItemState::Finished(ItemOutcome::Skipped { reason }) = &item.state {
            ui.label(terminal_skip_reason(reason));
        }
        let output = item.last_run.and_then(|id| state.outputs.get(&id));
        let retained = output.and_then(crfty_core::OutputTransaction::retained_path);
        if let Some(path) = retained {
            ui.label(format!("Retained output · {}", path.display()));
        }
        ui.horizontal_wrapped(|ui| {
            self.item_actions(ui, actions, model, item);
            let files = actions.can_use_files();
            ui.add_enabled_ui(files, |ui| {
                ui.menu_button(("Open", crate::ui::chevron()), |ui| {
                    if ui
                        .add_enabled(files, egui::Button::new("Open source"))
                        .clicked()
                    {
                        actions.open_path(ui.ctx(), View::Queue, item.input.clone(), open_path);
                    }
                    if ui
                        .add_enabled(files, egui::Button::new("Show source folder"))
                        .clicked()
                    {
                        actions.open_path(ui.ctx(), View::Queue, item.input.clone(), reveal_path);
                    }
                    let openable = retained.or_else(|| {
                        output
                            .filter(|output| output.promoted_identity().is_some())
                            .map(|output| output.final_path.as_path())
                    });
                    if let Some(path) = openable
                        && ui
                            .add_enabled(
                                files,
                                egui::Button::new(if retained.is_some() {
                                    "Open retained output"
                                } else {
                                    "Open output"
                                }),
                            )
                            .clicked()
                    {
                        actions.open_path(ui.ctx(), View::Queue, path.to_path_buf(), open_path);
                    }
                })
            });
        });
    }

    fn item_actions(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        model: &Model,
        item: &QueueItem,
    ) {
        let can_edit = model.writable() && actions.can_control();
        let allowed = verdict(model, item);
        if let Some(run_id) = item.state.active_run_id()
            && allowed.cancel
            && secondary(
                ui,
                can_edit,
                "Cancel this file…",
                "Interrupt this job. The queue can continue processing other files.",
            )
            .clicked()
        {
            self.confirm = Some(QueueCommandConfirmation::CancelRun(run_id));
        }
        if let RetryAction::AlreadyQueued { id, .. } = allowed.retry {
            if show_existing(ui, true) {
                self.reveal = Some(id);
            }
            return;
        }
        if allowed.retry == RetryAction::Available
            && secondary(
                ui,
                can_edit,
                "Retry",
                "Queue this item again with the same settings.",
            )
            .clicked()
        {
            queue_command(
                ui,
                actions,
                QueueCommand::Retry {
                    item_id: item.id,
                    patch: None,
                },
            );
        }
        if item.state.active_run_id().is_none()
            && secondary(
                ui,
                can_edit && (allowed.edit || allowed.edit_and_retry),
                if pending(item) {
                    "Edit item…"
                } else {
                    "Edit and retry…"
                },
                "Change operation, analysis or output settings when the queue is idle.",
            )
            .clicked()
        {
            self.edit = Some(Edit::new(item));
        }
    }
}

fn verdict(model: &Model, item: &QueueItem) -> ItemActions {
    crfty_core::item_actions(&model.read.snapshot.durable, &model.read.session, item)
}

pub(crate) fn show_existing(ui: &mut egui::Ui, enabled: bool) -> bool {
    ui.label("Already queued");
    secondary(
        ui,
        enabled,
        "Show existing job",
        "Select the job already queued for this file.",
    )
    .clicked()
}

fn selection_controls(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    queue: &[QueueItem],
    rows: &[&QueueItem],
    control: bool,
    table_id: Option<egui::Id>,
) {
    let focused = table_id.is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
    for (label, key, tip) in [
        ("Move up", keys::UP, "Move pending items up"),
        ("Move down", keys::DOWN, "Move pending items down"),
    ] {
        let movable = control && can_move_selection(queue, rows, key == keys::UP);
        let symbol = if key == keys::UP {
            fastframe_ui::Icon::ArrowUp
        } else {
            fastframe_ui::Icon::ArrowDown
        };
        let hint = keys::hint(ui, key, tip);
        let button = if table_id.is_some() {
            crate::ui::tool(ui, symbol, label, &hint, movable, false)
        } else {
            secondary(ui, movable, label, &hint)
        };
        if button.clicked() || (movable && focused && keys::pressed(ui, key)) {
            let selected: BTreeSet<_> = rows.iter().map(|item| item.id).collect();
            let order = pending_order(queue);
            let anchor = if key == keys::DOWN {
                order
                    .iter()
                    .rposition(|id| selected.contains(id))
                    .map(|index| index.saturating_add(2))
            } else {
                order
                    .iter()
                    .position(|id| selected.contains(id))
                    .map(|index| index.saturating_sub(1))
            };
            if let Some(anchor) = anchor {
                move_items(ui, actions, &order, &selected, anchor.min(order.len()));
            }
        }
    }
    let removable = control && crfty_core::can_remove_selection(rows);
    if secondary(
        ui,
        removable,
        "Remove selected",
        &keys::hint(
            ui,
            keys::REMOVE,
            "Remove inactive items from the queue only",
        ),
    )
    .clicked()
        || (removable && focused && keys::pressed(ui, keys::REMOVE))
    {
        queue_command(
            ui,
            actions,
            QueueCommand::RemoveMany {
                item_ids: rows.iter().map(|item| item.id).collect(),
            },
        );
    }
}

enum Add {
    Files,
    Folders,
    Dropped(Vec<PathBuf>),
}

fn session(ui: &egui::Ui, actions: &mut Actions, command: SessionCommand) {
    actions.command(ui.ctx(), View::Queue, "queue session", move |sender| {
        accepted(sender.submit_session(command))?;
        Ok(Completion::Done)
    });
}

fn queue_command(ui: &egui::Ui, actions: &mut Actions, command: QueueCommand) {
    actions.command(ui.ctx(), View::Queue, "queue command", move |sender| {
        accepted(sender.submit_queue(command))?;
        Ok(Completion::Done)
    });
}

pub(crate) fn pending(item: &QueueItem) -> bool {
    item.state == QueueItemState::Queued
}

fn replaces_original(item: &QueueItem) -> bool {
    pending(item)
        && item.parameters.operation == Operation::Convert
        && item.parameters.output_target == OutputTarget::Replace
}

fn pending_order(queue: &[QueueItem]) -> Vec<QueueItemId> {
    queue
        .iter()
        .filter(|item| pending(item))
        .map(|item| item.id)
        .collect()
}

fn move_items(
    ui: &egui::Ui,
    actions: &mut Actions,
    order: &[QueueItemId],
    selected: &BTreeSet<QueueItemId>,
    gap: usize,
) {
    if let Some(pending_order) = reordered(order, selected, gap) {
        queue_command(ui, actions, QueueCommand::ReorderPending { pending_order });
    }
}

fn reordered(
    order: &[QueueItemId],
    selected: &BTreeSet<QueueItemId>,
    gap: usize,
) -> Option<Vec<QueueItemId>> {
    if selected.is_empty() || gap > order.len() {
        return None;
    }
    let (moved, mut remaining): (Vec<_>, Vec<_>) =
        order.iter().copied().partition(|id| selected.contains(id));
    if moved.len() != selected.len() {
        return None;
    }
    let destination = order
        .iter()
        .take(gap)
        .filter(|id| !selected.contains(id))
        .count();
    remaining.splice(destination..destination, moved);
    (remaining != order).then_some(remaining)
}

fn session_totals(ui: &mut egui::Ui, model: &Model) {
    let totals = &model.read.aggregates.runs;
    ui.colored_label(
        palette(ui).muted,
        format!(
            "{} converted · {} remuxed · {} analyzed · {} failed · {} skipped",
            totals.converted, totals.remuxed, totals.analyzed, totals.failed, totals.skipped
        ),
    );
}

struct Edit {
    id: QueueItemId,
    parameters: JobParameters,
    retry: bool,
}

impl Edit {
    fn new(item: &QueueItem) -> Self {
        Self {
            id: item.id,
            parameters: item.parameters.clone(),
            retry: !pending(item),
        }
    }

    fn show(
        &mut self,
        ui: &egui::Ui,
        actions: &mut Actions,
        model: &Model,
        allowed: ItemActions,
    ) -> bool {
        let permitted = if self.retry {
            allowed.edit_and_retry
        } else {
            allowed.edit
        };
        egui::Modal::new(egui::Id::unique("queue-item-edit"))
            .show(ui.ctx(), |ui| {
                ui.heading("Queue item settings");
                operation_menu(ui, &mut self.parameters.operation);
                intent_menu(ui, &mut self.parameters.intent);
                if self.parameters.operation == Operation::Convert {
                    edit_target(
                        ui,
                        &mut self.parameters.output_target,
                        &model.read.snapshot.settings,
                    );
                    let choices = [
                        (OverwriteDecision::FollowSettings, "Use Settings"),
                        (OverwriteDecision::Allow, "Allow"),
                        (OverwriteDecision::Deny, "Prevent"),
                    ];
                    let selected = match self.parameters.overwrite {
                        OverwriteDecision::FollowSettings => "Use Settings",
                        OverwriteDecision::Allow => "Allow",
                        OverwriteDecision::Deny => "Prevent",
                    };
                    egui::ComboBox::new("overwrite-output", "Overwrite existing output")
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for (choice, label) in choices {
                                ui.selectable_value(&mut self.parameters.overwrite, choice, label);
                            }
                        });
                }
                let validation = self.parameters.validate();
                if let Err(error) = validation {
                    status(ui, error, true);
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            permitted
                                && validation.is_ok()
                                && model.writable()
                                && actions.can_control(),
                            egui::Button::new(if self.retry {
                                "Retry with settings"
                            } else {
                                "Apply"
                            }),
                        )
                        .clicked()
                    {
                        let patch = self.parameters.clone().into();
                        let command = if self.retry {
                            QueueCommand::Retry {
                                item_id: self.id,
                                patch: Some(patch),
                            }
                        } else {
                            QueueCommand::Edit {
                                item_id: self.id,
                                patch,
                            }
                        };
                        queue_command(ui, actions, command);
                        ui.close();
                    }
                });
            })
            .should_close()
    }
}

fn edit_target(ui: &mut egui::Ui, target: &mut OutputTarget, settings: &crfty_core::Settings) {
    egui::ComboBox::new("output-mode", "Output")
        .selected_text(output(target))
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(matches!(target, OutputTarget::Replace), "Replace original")
                .clicked()
            {
                *target = OutputTarget::Replace;
            }
            if ui
                .selectable_label(
                    matches!(target, OutputTarget::Suffix { .. }),
                    "Add a suffix",
                )
                .clicked()
                && !matches!(target, OutputTarget::Suffix { .. })
            {
                *target = OutputTarget::Suffix {
                    suffix: settings.output.suffix.clone(),
                };
            }
            if ui
                .selectable_label(
                    matches!(target, OutputTarget::SeparateFolder { .. }),
                    "Separate folder",
                )
                .clicked()
                && !matches!(target, OutputTarget::SeparateFolder { .. })
            {
                *target = OutputTarget::SeparateFolder {
                    directory: settings.output.separate_folder.clone().unwrap_or_default(),
                    source_root: None,
                };
            }
        });
    match target {
        OutputTarget::Suffix { suffix } => {
            ui.text_edit_singleline(suffix)
                .labelled_by(ui.label("Output suffix").id);
        }
        OutputTarget::SeparateFolder { directory, .. } => {
            let mut text = directory.to_string_lossy().into_owned();
            let label = ui.label("Output folder");
            if ui
                .text_edit_singleline(&mut text)
                .labelled_by(label.id)
                .changed()
            {
                *directory = PathBuf::from(text);
            }
        }
        OutputTarget::Replace => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resync_keeps_surviving_selection_and_dismisses_stale_clear_confirmation() {
        use egui_kittest::{Harness, kittest::Queryable};

        let mut model = Model::default();
        model.read.snapshot.durable.queue = [1, 2, 3]
            .map(|id| QueueItem {
                id: QueueItemId(id),
                last_run: None,
                input: PathBuf::from(format!("synthetic-{id}.mkv")),
                parameters: crfty_core::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
                state: QueueItemState::Queued,
            })
            .to_vec();
        let mut view = QueueView {
            confirm: Some(QueueCommandConfirmation::Clear(model.queue_revision)),
            ..QueueView::default()
        };
        view.table.selection.set([3, 2, 1]);
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 520.0))
            .build_ui_state(
                |ui, (view, model): &mut (QueueView, Model)| {
                    let summary = view.summary(model);
                    view.show(ui, model, &summary, &mut actions, false);
                },
                (view, model),
            );
        harness.get_by_label("Clear the queue?");
        let (_, model) = harness.state_mut();
        model
            .read
            .snapshot
            .durable
            .queue
            .retain(|item| item.id != QueueItemId(2));
        model.queue_revision += 1;
        harness.run();
        assert!(harness.query_by_label("Clear the queue?").is_none());
        let (view, _) = harness.state();
        assert_eq!(view.table.selection.cursor(), Some(3));
        assert!(view.table.selection.keys().eq([1, 3]));
    }

    #[test]
    fn queue_selection_controls_the_inspector_and_resets_when_empty() {
        use egui_kittest::{Harness, kittest::Queryable};

        let mut model = Model::default();
        model.read.snapshot.durable.queue = (1..=42)
            .map(|id| QueueItem {
                id: QueueItemId(id),
                last_run: None,
                input: PathBuf::from(format!("synthetic-{id}.mkv")),
                parameters: crfty_core::JobParameters {
                    operation: Operation::Analyze,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
                state: QueueItemState::Queued,
            })
            .collect();
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780.0, 520.0))
            .build_ui_state(
                |ui, (view, model): &mut (QueueView, Model)| {
                    let summary = view.summary(model);
                    view.show(ui, model, &summary, &mut actions, false);
                },
                (QueueView::default(), model),
            );
        assert!(harness.query_by_label("Remove selected").is_none());
        harness
            .get_by_role_and_label(egui::Role::Table, "Conversion queue")
            .focus();
        harness.run_steps(3);
        harness.key_press(egui::Key::End);
        harness.run_steps(4);
        let last = "synthetic-42.mkv, Analyze, Pending";
        harness.get_by_role_and_label(egui::Role::Row, last);
        for width in [1920., 1280., 780.] {
            harness.set_size(egui::vec2(width, 520.));
            harness.run_steps(3);
            let view = &harness.state().0;
            assert_eq!(view.table.selection.cursor(), Some(42));
            assert!(
                view.table_id
                    .is_some_and(|id| harness.ctx.memory(|memory| memory.has_focus(id)))
            );
            let row = harness.get_by_role_and_label(egui::Role::Row, last).rect();
            let edit = harness.get_by_label("Edit item…").rect();
            if width == 780. {
                assert!(row.bottom() <= edit.top());
            } else {
                assert!(row.right() <= edit.left());
            }
        }
        harness.get_by_label("Details").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("Edit item…").is_none());
        harness.get_by_label("Remove selected");
        harness.state_mut().1.read.snapshot.durable.queue.clear();
        harness.run_steps(3);
        assert!(harness.state().0.table.selection.is_empty());
        harness.get_by_label("Add files…");
    }

    #[test]
    fn search_progress_shows_elapsed_time_and_the_latest_completed_trial() {
        use crfty_core::{
            ClaimId, Crf, JobPhase, JobProgress, QualityScore, QualityTarget, RunId, SearchTrial,
            Telemetry,
        };
        use egui_kittest::{Harness, kittest::Queryable};

        let run_id = RunId(2);
        let item = QueueItem {
            id: QueueItemId(1),
            last_run: Some(run_id),
            input: PathBuf::from("synthetic.mkv"),
            parameters: crfty_core::JobParameters {
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            },
            state: QueueItemState::Running {
                claim_id: ClaimId(1),
                run_id,
            },
        };
        let mut model = Model::default();
        model.read.snapshot.durable.queue.push(item);
        let mut update = Telemetry {
            run_id,
            sequence: 1,
            phase: JobPhase::Analyzing,
            progress: JobProgress::Search {
                target: QualityTarget(95),
                started_at: std::time::Instant::now(),
                last_trial: None,
            },
            fps_centi: None,
            eta_ms: None,
        };
        model.read.telemetry.insert(run_id, update.clone());
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 400.0))
            .build_ui_state(
                |ui, model: &mut Model| {
                    let summary = QueueView::default().summary(model);
                    progress::show(ui, &summary.active, "Local worker", None);
                },
                model,
            );
        harness.get_by_label_contains("Searching for VMAF 95");
        harness.get_by_label_contains("elapsed");
        harness.get_by_label("Waiting for the first trial");

        if let JobProgress::Search { last_trial, .. } = &mut update.progress {
            *last_trial = Some(SearchTrial {
                completed: 3,
                crf: Crf(34_250),
                vmaf: QualityScore(9_420),
            });
        }
        harness.state_mut().read.telemetry.insert(run_id, update);
        harness.step();
        harness.get_by_label("3 trials complete · Last CRF 34.25 at VMAF 94.20");
        assert!(
            harness
                .query_by_label("Waiting for the first trial")
                .is_none()
        );
    }

    #[test]
    fn active_rows_keep_selection_and_pending_order_when_a_later_run_finishes()
    -> Result<(), Box<dyn std::error::Error>> {
        use crfty_core::{
            ClaimId, DurableDelta, EphemeralDelta, JobPhase, JobProgress, RunId, Telemetry,
        };
        use crfty_engine::driver::DriverEvent;
        use egui_kittest::{Harness, kittest::Queryable};
        use std::sync::mpsc;

        let [a, b, c, d] = [1, 2, 3, 4].map(QueueItemId);
        let [a_run, b_run] = [2, 4].map(RunId);
        let mut model = Model::default();
        model.read.snapshot.durable.queue = [
            (
                a,
                "first.mkv",
                QueueItemState::Running {
                    claim_id: ClaimId(1),
                    run_id: a_run,
                },
            ),
            (
                b,
                "second.mkv",
                QueueItemState::Running {
                    claim_id: ClaimId(3),
                    run_id: b_run,
                },
            ),
            (c, "third.mkv", QueueItemState::Queued),
            (d, "fourth.mkv", QueueItemState::Queued),
        ]
        .into_iter()
        .map(|(id, name, state)| QueueItem {
            id,
            last_run: state.active_run_id(),
            input: name.into(),
            parameters: crfty_core::JobParameters {
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            },
            state,
        })
        .collect();
        let (send, receive) = mpsc::channel();
        for (run_id, phase, fps) in [
            (a_run, JobPhase::Encoding, 2000),
            (b_run, JobPhase::Remuxing, 5000),
        ] {
            send.send(DriverEvent::Ephemeral(EphemeralDelta::Telemetry(
                Telemetry {
                    run_id,
                    sequence: 1,
                    phase,
                    progress: JobProgress::OutputPositionMs(100),
                    fps_centi: Some(fps),
                    eta_ms: None,
                },
            )))?;
        }
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780.0, 520.0))
            .build_ui_state(
                |ui, (view, model): &mut (QueueView, Model)| {
                    model.drain_events(&receive, ui.ctx());
                    let summary = view.summary(model);
                    view.show(ui, model, &summary, &mut actions, false);
                },
                (QueueView::default(), model),
            );
        harness.get_by_label("20.0 fps");
        harness.get_by_label("50.0 fps");
        harness
            .get_by_role_and_label(
                egui::Role::Row,
                "first.mkv, Convert, Encoding, Replace original",
            )
            .click();
        harness.run_steps(3);
        assert_eq!(harness.state().0.table.selection.cursor(), Some(a.0));

        send.send(DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared {
            run_id: b_run,
        }))?;
        send.send(DriverEvent::Durable(DurableDelta::ItemFinished {
            stage: crfty_core::TerminalStage::Prepared,
            item_id: b,
            claim_id: ClaimId(3),
            run_id: b_run,
            outcome: ItemOutcome::Incomplete,
            at: crfty_core::UnixMillis(2000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        }))?;
        harness.run_steps(3);
        assert_eq!(harness.state().0.table.selection.cursor(), Some(a.0));
        assert!(harness.query_by_label("50.0 fps").is_none());
        harness.get_by_label("20.0 fps");
        harness.get_by_role_and_label(
            egui::Role::Row,
            "second.mkv, Convert, Interrupted, Replace original",
        );

        let order = pending_order(&harness.state().1.read.snapshot.durable.queue);
        let pending_order = reordered(&order, &[d].into_iter().collect(), 0)
            .ok_or("pending move should produce a full permutation")?;
        assert_eq!(pending_order, [d, c]);
        send.send(DriverEvent::Durable(DurableDelta::QueueReordered {
            pending_order,
        }))?;
        harness.run_steps(3);
        assert_eq!(harness.state().0.table.selection.cursor(), Some(a.0));
        assert!(
            harness
                .state()
                .1
                .read
                .snapshot
                .durable
                .queue
                .iter()
                .map(|item| item.id)
                .eq([a, b, d, c])
        );
        Ok(())
    }

    #[test]
    fn summary_counts_the_queue_in_one_pass_and_keeps_selection_in_queue_order() {
        use crfty_core::{ClaimId, FailureFacts, FailureKind, RunId};

        let item = |id, operation, output_target, state: QueueItemState| QueueItem {
            id: QueueItemId(id),
            last_run: state.active_run_id(),
            input: PathBuf::from(format!("synthetic-{id}.mkv")),
            parameters: crfty_core::JobParameters {
                operation,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target,
                overwrite: OverwriteDecision::FollowSettings,
            },
            state,
        };
        let suffix = OutputTarget::Suffix {
            suffix: "-av1".into(),
        };
        let failed = || {
            QueueItemState::Finished(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::EncodeRun,
                "synthetic failure",
            )))
        };
        let mut model = Model::default();
        model.read.snapshot.durable.queue = vec![
            item(
                1,
                Operation::Convert,
                OutputTarget::Replace,
                QueueItemState::Running {
                    claim_id: ClaimId(1),
                    run_id: RunId(7),
                },
            ),
            item(
                2,
                Operation::Convert,
                OutputTarget::Replace,
                QueueItemState::Queued,
            ),
            item(
                3,
                Operation::Analyze,
                OutputTarget::Replace,
                QueueItemState::Queued,
            ),
            item(4, Operation::Convert, suffix, QueueItemState::Queued),
            item(5, Operation::Convert, OutputTarget::Replace, failed()),
            item(6, Operation::Convert, OutputTarget::Replace, failed()),
            item(
                7,
                Operation::Convert,
                OutputTarget::Replace,
                QueueItemState::Finished(ItemOutcome::Analyzed),
            ),
        ];
        let mut view = QueueView::default();
        view.table.selection.set([6, 2, 99]);

        let summary = view.summary(&model);
        assert_eq!(summary.pending, 3);
        assert_eq!(summary.failed, 2);
        assert_eq!(summary.replacements, 1);
        assert!(summary.active.iter().map(|row| row.run_id).eq([RunId(7)]));
        assert_eq!(summary.selected, [1, 5]);
    }

    #[test]
    fn reorder_moves_a_stable_block_and_rejects_stale_keys() {
        let order = [1, 2, 3, 4, 5].map(QueueItemId);
        let selected = [4, 2].map(QueueItemId).into_iter().collect();
        assert_eq!(
            reordered(&order, &selected, 5),
            Some([1, 3, 5, 2, 4].map(QueueItemId).to_vec())
        );
        assert_eq!(
            reordered(&order, &selected, 1),
            Some([1, 2, 4, 3, 5].map(QueueItemId).to_vec())
        );
        assert!(reordered(&order, &[QueueItemId(8)].into_iter().collect(), 2).is_none());
        assert!(reordered(&order, &[QueueItemId(2)].into_iter().collect(), 2).is_none());
    }
}

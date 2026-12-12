use crate::ui::keys;
use std::{collections::BTreeSet, path::PathBuf, time::Duration};

use crfty_core::{
    AnalysisIntent, CRF_FIXED_SCALE, ItemOutcome, JobProgress, Operation, OutputTarget,
    OverwriteDecision, QualityMetric, QueueCommand, QueueItem, QueueItemEdit, QueueItemId,
    QueueItemState, RunId, SessionCommand, SessionState,
};
use crfty_engine::os_actions::{open_path, reveal_path};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableRows, TableState};

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::{
        basename, duration, intent_menu, operation, operation_menu, output, phase,
        show_native_run_evidence, skip_reason, status,
    },
    runtime::{Model, accepted},
};

#[cfg(test)]
mod inspect_tests;
mod toolbar;
use crate::ui::{palette, secondary, table};
use toolbar::QueueCommandConfirmation;

const MIN_TABLE_HEIGHT: f32 = 100.0;

pub(crate) struct QueueView {
    table: TableState,
    operation: Operation,
    intent: AnalysisIntent,
    edit: Option<Edit>,
    confirm: Option<QueueCommandConfirmation>,
    inspect: bool,
    table_id: Option<egui::Id>,
}

impl Default for QueueView {
    fn default() -> Self {
        Self {
            table: TableState::default(),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            edit: None,
            confirm: None,
            inspect: true,
            table_id: None,
        }
    }
}

impl QueueView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        let queue = &model.snapshot.durable.queue;
        let control = model.writable() && actions.can_control();
        if queue.is_empty() && matches!(self.confirm, Some(QueueCommandConfirmation::Clear(_))) {
            self.confirm = None;
        }
        self.toolbar(ui, model, actions);
        self.confirm_action(ui, model, actions);
        if let Some(item) = queue.iter().find(|item| active_run(item).is_some()) {
            egui::Frame::group(ui.style())
                .fill(palette(ui).raised)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    progress(ui, model, item);
                });
        }
        if queue.is_empty() {
            self.table.selection.clear();
            self.edit = None;
            return;
        }

        let selected_rows: Vec<_> = queue
            .iter()
            .filter(|item| self.table.selection.contains(item.id.0))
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
                selection_actions(ui, actions, queue, &selected_rows, control, self.table_id);
            }
        });
        if let [item] = selected_rows.as_slice()
            && self.inspect
        {
            egui::Panel::bottom("queue-inspector")
                .resizable(true)
                .default_size(ui.spacing().interact_size.y * 4.)
                .min_size(76.0)
                .max_size((ui.available_height() - MIN_TABLE_HEIGHT).max(76.0))
                .frame(crate::ui::inspector(ui))
                .show(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt(("inspect", item.id.0))
                        .show(ui, |ui| {
                            self.details(ui, actions, model, item);
                        });
                });
        }

        let columns = [
            Column::new("file", "File").fill().min_width(160.0),
            Column::new("operation", "Operation").width(110.0),
            Column::new("status", "Status").width(168.0),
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
            .show(ui, &mut QueueRows { queue, model });
        self.table_id = Some(response.response.id);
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
                selection_actions(ui, actions, queue, &selected, control, None);
            });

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

        if let Some(edit) = self.edit.as_mut()
            && (!queue
                .iter()
                .any(|item| item.id == edit.id && active_run(item).is_none())
                || edit.show(ui, actions, model))
        {
            self.edit = None;
        }
    }

    fn add(&self, ui: &egui::Ui, actions: &mut Actions, model: &Model, add: Add) {
        let operation = self.operation;
        let intent = self.intent;
        let start = model.snapshot.settings.last_input_folder.clone();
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
                .map(Completion::Queued)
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
        let state = &model.snapshot.durable;
        let run = state
            .conversion_runs
            .values()
            .rev()
            .find(|run| run.spec.item_id == item.id);
        if matches!(
            item.state,
            QueueItemState::Finished(
                ItemOutcome::Analyzed | ItemOutcome::Converted(_) | ItemOutcome::Remuxed(_)
            )
        ) && let Some(observation) = run.and_then(|run| state.observe_run(run.spec.run_id))
        {
            show_native_run_evidence(ui, &observation.outcome);
        }
        if item.operation == Operation::Convert {
            ui.label(format!(
                "Output · {}",
                crate::display::output(&item.output_target)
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
            ui.label(skip_reason(reason));
        }
        let output = run.and_then(|run| state.outputs.get(&run.spec.run_id));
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
        if matches!(item.state, QueueItemState::Finished(_))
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
        if active_run(item).is_none()
            && secondary(
                ui,
                can_edit && model.session == SessionState::Idle,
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

fn selection_actions(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    queue: &[QueueItem],
    rows: &[&QueueItem],
    control: bool,
    table_id: Option<egui::Id>,
) {
    let focused = table_id.is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
    let movable = control && !rows.is_empty() && rows.iter().all(|item| pending(item));
    for (label, key, tip) in [
        ("Move up", keys::UP, "Move pending items up"),
        ("Move down", keys::DOWN, "Move pending items down"),
    ] {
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
    let removable =
        control && !rows.is_empty() && rows.iter().all(|item| active_run(item).is_none());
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

fn clearable(item: &QueueItem) -> bool {
    matches!(&item.state, QueueItemState::Finished(outcome) if !matches!(outcome, ItemOutcome::Failed(_)))
}

pub(crate) fn active_run(item: &QueueItem) -> Option<RunId> {
    match item.state {
        QueueItemState::Reserved { run_id, .. }
        | QueueItemState::Claimed { run_id, .. }
        | QueueItemState::Running { run_id, .. } => Some(run_id),
        _ => None,
    }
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

fn progress(ui: &mut egui::Ui, model: &Model, item: &QueueItem) {
    let telemetry = active_run(item).and_then(|run| model.telemetry.get(&run));
    ui.add(egui::Label::new(egui::RichText::new(basename(&item.input)).strong()).truncate());
    ui.horizontal_wrapped(|ui| {
        let Some(telemetry) = telemetry else {
            ui.spinner();
            ui.label("Preparing");
            return;
        };
        if let JobProgress::Search {
            target,
            started_at,
            last_trial,
        } = &telemetry.progress
        {
            ui.spinner();
            let elapsed = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            ui.label(format!(
                "Searching for VMAF {} · {} elapsed",
                target.0,
                duration(elapsed)
            ));
            if let Some(trial) = last_trial {
                let unit = if trial.completed == 1 {
                    "trial"
                } else {
                    "trials"
                };
                ui.label(format!(
                    "{} {unit} complete · Last CRF {:.2} at VMAF {:.2}",
                    trial.completed,
                    f64::from(trial.crf.0) / f64::from(CRF_FIXED_SCALE),
                    QualityMetric::Vmaf.normalize(trial.vmaf),
                ));
            } else {
                ui.label("Waiting for the first trial");
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
            return;
        }
        ui.colored_label(palette(ui).active, phase(telemetry.phase));
        let fraction = match telemetry.progress {
            JobProgress::OutputPositionMs(position) => model
                .snapshot
                .durable
                .conversion_runs
                .get(&telemetry.run_id)
                .and_then(|run| run.spec.source.as_ref())
                .filter(|media| media.facts.duration_ms > 0)
                .map(|media| position as f32 / media.facts.duration_ms as f32),
            _ => None,
        };
        if let Some(fraction) = fraction {
            let fraction = fraction.clamp(0.0, 1.0);
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width((ui.available_width() * 0.58).max(120.0))
                    .fill(palette(ui).active),
            );
            ui.strong(format!("{:.0}%", fraction * 100.0));
        } else {
            ui.spinner();
        }
        if let Some(fps) = telemetry.fps_centi {
            ui.label(format!("{:.1} fps", f64::from(fps) / 100.0));
        }
        if let Some(eta) = telemetry.eta_ms {
            ui.label(format!("{} remaining", duration(eta)));
        }
    });
    let totals = &model.aggregates;
    ui.colored_label(
        palette(ui).muted,
        format!(
            "{} converted · {} remuxed · {} analyzed · {} failed · {} skipped",
            totals.completed, totals.remuxed, totals.analyzed, totals.failed, totals.skipped
        ),
    );
}

struct QueueRows<'a> {
    queue: &'a [QueueItem],
    model: &'a Model,
}

impl QueueRows<'_> {
    fn state_label(&self, item: &QueueItem) -> &'static str {
        match &item.state {
            QueueItemState::Queued => "Pending",
            QueueItemState::Reserved { .. } | QueueItemState::Claimed { .. } => "Preparing",
            QueueItemState::Running { run_id, .. } => self
                .model
                .telemetry
                .get(run_id)
                .map_or("Running", |telemetry| phase(telemetry.phase)),
            QueueItemState::Finished(outcome) => match outcome {
                ItemOutcome::Analyzed => "Analyzed",
                ItemOutcome::Converted(_) => "Converted",
                ItemOutcome::Remuxed(_) => "Remuxed",
                ItemOutcome::NotWorthwhile { .. } => "Not worthwhile",
                ItemOutcome::Stopped => "Stopped",
                ItemOutcome::Incomplete => "Interrupted",
                ItemOutcome::Skipped { .. } => "Skipped",
                ItemOutcome::Failed(_) => "Failed",
            },
        }
    }
}

impl TableDelegate for QueueRows<'_> {
    fn row_count(&self) -> usize {
        self.queue.len()
    }

    fn row_key(&self, row: usize) -> u64 {
        self.queue.get(row).map_or(0, |item| item.id.0)
    }

    fn row_label(&self, row: usize) -> Option<String> {
        self.queue.get(row).map(|item| {
            format!(
                "{}, {}, {}",
                basename(&item.input),
                operation(item.operation),
                self.state_label(item)
            )
        })
    }

    fn row_drag_payload(&mut self, _context: &egui::Context, rows: &TableRows) -> bool {
        // Suppress the default payload when the selection cannot move.
        !rows
            .rows
            .iter()
            .all(|&row| self.queue.get(row).is_some_and(pending))
    }

    fn accepts_drop(&self, context: &egui::Context, row: usize) -> bool {
        self.queue
            .iter()
            .position(pending)
            .is_some_and(|first| row >= first)
            && egui::DragAndDrop::payload::<TableRows>(context)
                .is_some_and(|drag| drag.tag == self.model.queue_revision)
    }

    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(item) = self.queue.get(cell.row) else {
            return;
        };
        match cell.key {
            "file" => cell
                .label(ui, basename(&item.input))
                .on_hover_text(item.input.display().to_string()),
            "operation" => cell.label(ui, operation(item.operation)),
            "status" => {
                let colors = palette(ui);
                let label = egui::RichText::new(self.state_label(item));
                let styled = match &item.state {
                    QueueItemState::Queued => label.color(colors.muted),
                    QueueItemState::Finished(ItemOutcome::Failed(_)) => {
                        label.strong().color(colors.danger)
                    }
                    QueueItemState::Finished(ItemOutcome::Stopped | ItemOutcome::Incomplete) => {
                        label.color(colors.warning)
                    }
                    QueueItemState::Finished(
                        ItemOutcome::Skipped { .. } | ItemOutcome::NotWorthwhile { .. },
                    ) => label.color(colors.muted),
                    QueueItemState::Finished(_) => label.color(colors.success),
                    _ => label.strong().color(colors.active),
                };
                cell.label(ui, styled)
            }
            "output" if item.operation == Operation::Convert => {
                cell.label(ui, output(&item.output_target))
            }
            _ => return,
        };
    }
}

struct Edit {
    id: QueueItemId,
    operation: Operation,
    intent: AnalysisIntent,
    target: OutputTarget,
    overwrite: OverwriteDecision,
    retry: bool,
}

impl Edit {
    fn new(item: &QueueItem) -> Self {
        Self {
            id: item.id,
            operation: item.operation,
            intent: item.intent,
            target: item.output_target.clone(),
            overwrite: item.overwrite,
            retry: !pending(item),
        }
    }

    fn show(&mut self, ui: &egui::Ui, actions: &mut Actions, model: &Model) -> bool {
        egui::Modal::new(egui::Id::unique("queue-item-edit"))
            .show(ui.ctx(), |ui| {
                ui.heading("Queue item settings");
                operation_menu(ui, &mut self.operation);
                intent_menu(ui, &mut self.intent);
                if self.operation == Operation::Convert {
                    edit_target(ui, &mut self.target, &model.snapshot.settings);
                    let choices = [
                        (OverwriteDecision::FollowSettings, "Use Settings"),
                        (OverwriteDecision::Allow, "Allow"),
                        (OverwriteDecision::Deny, "Prevent"),
                    ];
                    let selected = match self.overwrite {
                        OverwriteDecision::FollowSettings => "Use Settings",
                        OverwriteDecision::Allow => "Allow",
                        OverwriteDecision::Deny => "Prevent",
                    };
                    egui::ComboBox::new("overwrite-output", "Overwrite existing output")
                        .selected_text(selected)
                        .show_ui(ui, |ui| {
                            for (choice, label) in choices {
                                ui.selectable_value(&mut self.overwrite, choice, label);
                            }
                        });
                }
                let validation = self.target.validate();
                if let Err(error) = validation {
                    status(ui, error, true);
                }
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            validation.is_ok() && model.writable() && actions.can_control(),
                            egui::Button::new(if self.retry {
                                "Retry with settings"
                            } else {
                                "Apply"
                            }),
                        )
                        .clicked()
                    {
                        let patch = QueueItemEdit {
                            operation: Some(self.operation),
                            intent: Some(self.intent),
                            output_target: Some(self.target.clone()),
                            overwrite: Some(self.overwrite),
                        };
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
        model.snapshot.durable.queue = [1, 2, 3]
            .map(|id| QueueItem {
                id: QueueItemId(id),
                input: PathBuf::from(format!("synthetic-{id}.mkv")),
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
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
                |ui, (view, model): &mut (QueueView, Model)| view.show(ui, model, &mut actions),
                (view, model),
            );
        harness.get_by_label("Clear the queue?");
        let (_, model) = harness.state_mut();
        model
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
        model.snapshot.durable.queue.push(QueueItem {
            id: QueueItemId(42),
            input: PathBuf::from("synthetic.mkv"),
            operation: Operation::Analyze,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Queued,
        });
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780.0, 520.0))
            .build_ui_state(
                |ui, (view, model): &mut (QueueView, Model)| view.show(ui, model, &mut actions),
                (QueueView::default(), model),
            );
        assert!(harness.query_by_label("Remove selected").is_none());
        harness
            .get_by_role_and_label(egui::Role::Row, "synthetic.mkv, Analyze, Pending")
            .click();
        harness.run_steps(3);
        harness.get_by_label("Edit item…");
        harness.get_by_label("Details").click();
        harness.run_steps(3);
        assert!(harness.query_by_label("Edit item…").is_none());
        harness.get_by_label("Remove selected");
        harness.state_mut().1.snapshot.durable.queue.clear();
        harness.run_steps(3);
        assert!(harness.state().0.table.selection.is_empty());
        harness.get_by_label("Add files…");
    }

    #[test]
    fn search_progress_shows_elapsed_time_and_the_latest_completed_trial() {
        use crfty_core::{
            ClaimId, Crf, JobPhase, QualityScore, QualityTarget, SearchTrial, Telemetry,
        };
        use egui_kittest::{Harness, kittest::Queryable};

        let run_id = RunId(2);
        let item = QueueItem {
            id: QueueItemId(1),
            input: PathBuf::from("synthetic.mkv"),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Running {
                claim_id: ClaimId(1),
                run_id,
            },
        };
        let mut model = Model::default();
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
        model.telemetry.insert(run_id, update.clone());
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 400.0))
            .build_ui_state(
                move |ui, model: &mut Model| progress(ui, model, &item),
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
        harness.state_mut().telemetry.insert(run_id, update);
        harness.step();
        harness.get_by_label("3 trials complete · Last CRF 34.25 at VMAF 94.20");
        assert!(
            harness
                .query_by_label("Waiting for the first trial")
                .is_none()
        );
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

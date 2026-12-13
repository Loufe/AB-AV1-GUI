use super::{Operation, OutputTarget, QueueItem, QueueView, palette, pending, table};
use eframe::egui;
use fastframe_ui::{Column, Table, TableCell, TableDelegate, TableState};

impl QueueView {
    pub(super) fn replacement_warning(&mut self, ui: &mut egui::Ui, queue: &[QueueItem]) {
        let replacements = queue.iter().filter(|item| {
            pending(item)
                && item.operation == Operation::Convert
                && item.output_target == OutputTarget::Replace
        });
        let warning = match replacements.clone().count() {
            0 => {
                self.review = None;
                return;
            }
            1 => "1 pending conversion replaces the original file.".to_owned(),
            count => format!("{count} pending conversions replace original files."),
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(palette(ui).warning, warning);
            let review = ui.link("Review files");
            let opening = review.clicked();
            if opening {
                self.review = Some(TableState::default());
            }
            if let Some(state) = &mut self.review
                && Replacements(replacements.collect()).show(ui, state, opening)
            {
                self.review = None;
                review.request_focus();
            }
        });
    }
}

struct Replacements<'a>(Vec<&'a QueueItem>);

impl Replacements<'_> {
    fn show(&mut self, parent: &egui::Ui, state: &mut TableState, opening: bool) -> bool {
        let size = parent.ctx().content_rect().size();
        egui::Modal::new(egui::Id::unique("queue-replacements"))
            .show(parent.ctx(), |ui| {
                let line = ui.text_style_height(&egui::TextStyle::Body);
                ui.set_width((size.x * 0.85).min(line * 44.));
                ui.heading("Pending replacements");
                ui.label("Successful conversions replace these originals.");
                // Fastframe consumes Escape even when there is no selection.
                if ui.memory(|memory| memory.top_modal_layer() == Some(ui.layer_id()))
                    && ui.input_mut(|input| {
                        input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                    })
                {
                    ui.close();
                }
                let columns = [
                    Column::new("file", "File").fill(),
                    Column::new("folder", "Folder").fill(),
                ];
                let files = table(ui, Table::new(state, &columns))
                    .id_salt("replacement-files")
                    .accessibility_label("Pending replacement files")
                    .max_height(size.y * 0.45)
                    .show(ui, self);
                if opening {
                    files.response.request_focus();
                }
                let selected = state.selection.cursor();
                egui::ScrollArea::vertical()
                    .id_salt(("replacement-path", selected))
                    .max_height(line * 2.)
                    .min_scrolled_height(line * 2.)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(item) = self.0.iter().find(|item| Some(item.id.0) == selected) {
                            ui.add(egui::Label::new(item.input.display().to_string()).wrap());
                        } else {
                            ui.colored_label(
                                palette(ui).muted,
                                "Select a file to see its full path.",
                            );
                        }
                    });
                if ui.button("Close").clicked() {
                    ui.close();
                }
            })
            .should_close()
    }
}

impl TableDelegate for Replacements<'_> {
    fn row_count(&self) -> usize {
        self.0.len()
    }

    fn row_key(&self, row: usize) -> u64 {
        self.0.get(row).map_or(0, |item| item.id.0)
    }

    fn row_label(&self, row: usize) -> Option<String> {
        Some(self.0.get(row)?.input.display().to_string())
    }

    fn cell(&mut self, ui: &mut egui::Ui, cell: &TableCell<'_>) {
        let Some(item) = self.0.get(cell.row) else {
            return;
        };
        let value = match cell.key {
            "file" => item.input.file_name(),
            "folder" => item.input.parent().map(std::path::Path::as_os_str),
            _ => None,
        };
        if let Some(value) = value {
            cell.label(ui, value.to_string_lossy().into_owned());
        }
    }
}

use std::path::PathBuf;

use crfty_core::{
    DefaultOutputMode, MediaTool, Settings, SettingsCommand, ToolAvailability, ToolVerification,
    VideoExtension,
};
use eframe::egui;

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::status,
    runtime::{Model, accepted},
    ui::{palette, primary, secondary},
};

const TOOL_GUIDE: &str = "https://github.com/Loufe/AB-AV1-GUI/blob/rewrite/README.md#media-tools";

const RELEASES_URL: &str = "https://github.com/Loufe/AB-AV1-GUI/releases";

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
enum Category {
    #[default]
    Files,
    Tools,
    Privacy,
    About,
}

#[derive(Default)]
pub(crate) struct SettingsView {
    category: Category,
    committed: Option<Settings>,
    draft: Settings,
    tool_edit: Option<ToolEdit>,
    confirm_scrub: bool,
}

struct ToolEdit {
    tool: MediaTool,
    path: Option<PathBuf>,
    finished: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PathField {
    AbAv1,
    Ffmpeg,
    Ffprobe,
    Input,
    Output,
    Logs,
}

impl PathField {
    fn label(self) -> &'static str {
        match self {
            Self::AbAv1 => "ab-av1 executable",
            Self::Ffmpeg => "FFmpeg executable",
            Self::Ffprobe => "ffprobe executable",
            Self::Input => "Starting folder",
            Self::Output => "Output folder",
            Self::Logs => "Log folder",
        }
    }

    fn access(self, settings: &mut Settings) -> &mut Option<PathBuf> {
        match self {
            Self::AbAv1 => &mut settings.tools.ab_av1,
            Self::Ffmpeg => &mut settings.tools.ffmpeg,
            Self::Ffprobe => &mut settings.tools.ffprobe,
            Self::Input => &mut settings.last_input_folder,
            Self::Output => &mut settings.output.separate_folder,
            Self::Logs => &mut settings.log_folder,
        }
    }

    fn media_tool(self) -> Option<MediaTool> {
        match self {
            Self::AbAv1 => Some(MediaTool::AbAv1),
            Self::Ffmpeg => Some(MediaTool::Ffmpeg),
            Self::Ffprobe => Some(MediaTool::Ffprobe),
            Self::Input | Self::Output | Self::Logs => None,
        }
    }
}

impl SettingsView {
    pub(crate) fn open_tools(&mut self) {
        self.category = Category::Tools;
    }

    pub(crate) fn choose_path(&mut self, field: PathField, path: Option<PathBuf>) {
        if let Some(path) = path {
            *field.access(&mut self.draft) = Some(path);
        }
    }

    pub(crate) fn finish_tool_edit(&mut self, context: &egui::Context, actions: &mut Actions) {
        if let Some(edit) = &mut self.tool_edit {
            edit.finished = true;
            self.submit_tool_edit(context, actions);
        }
    }

    pub(crate) fn submit_tool_edit(&mut self, context: &egui::Context, actions: &mut Actions) {
        if let Some(edit) = &self.tool_edit
            && edit.finished
            && actions.can_control()
        {
            let tool = edit.tool;
            let path = edit.path.clone();
            if actions.command(context, View::Settings, "update tool path", move |sender| {
                accepted(sender.submit_settings(SettingsCommand::SetToolPath { tool, path }))?;
                Ok(Completion::Done)
            }) {
                self.tool_edit = None;
            }
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        let settings = &model.snapshot.settings;
        if self.committed.is_none() && model.tools.blocking_summary().is_some() {
            self.category = Category::Tools;
        }
        if let Some(committed) = &mut self.committed {
            committed.tools.clone_from(&settings.tools);
            self.draft.tools.clone_from(&settings.tools);
        }
        if self.committed.as_ref() != Some(settings) {
            self.committed = Some(settings.clone());
            self.draft = settings.clone();
        }

        let writable = model.writable() && actions.can_control();
        if &self.draft != settings {
            egui::Panel::bottom("settings-actions").show(ui, |ui| {
                let validation = self.draft.validate();
                if let Err(reason) = validation {
                    status(ui, reason, true);
                }
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Unsaved changes");
                    if primary(
                        ui,
                        writable && validation.is_ok(),
                        "Save settings",
                        "Apply all edits across categories.",
                    )
                    .clicked()
                    {
                        let saved = self.draft.clone();
                        actions.command(ui.ctx(), View::Settings, "save settings", move |sender| {
                            accepted(sender.submit_settings(SettingsCommand::SetPreferences {
                                settings: saved,
                            }))?;
                            Ok(Completion::Message("Settings saved".to_owned()))
                        });
                    }
                    if secondary(
                        ui,
                        writable,
                        "Discard edits",
                        "Restore saved preferences in all categories.",
                    )
                    .clicked()
                    {
                        self.draft.clone_from(settings);
                    }
                });
            });
        }

        let previous = self.category;
        ui.horizontal_wrapped(|ui| {
            ui.heading("Settings");
            ui.separator();
            for (category, label) in [
                (Category::Files, "Files & output"),
                (Category::Tools, "Media tools"),
                (Category::Privacy, "Privacy & data"),
                (Category::About, "About"),
            ] {
                ui.selectable_value(&mut self.category, category, label);
            }
        });
        if previous == Category::Tools && self.category != Category::Tools {
            self.finish_tool_edit(ui.ctx(), actions);
        }
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt(("settings", self.category))
            .show(ui, |ui| match self.category {
                Category::Files => {
                    ui.add_enabled_ui(writable, |ui| {
                        input_and_output(ui, actions, &mut self.draft)
                    });
                }
                Category::Tools => self.tools(ui, model, actions, writable),
                Category::Privacy => {
                    ui.heading("Log files");
                    ui.add_enabled_ui(writable, |ui| {
                        let draft = &mut self.draft;
                        path_field(ui, actions, PathField::Logs, &mut draft.log_folder);
                        ui.checkbox(&mut draft.privacy.anonymize_logs, "Anonymize paths in logs")
                            .on_hover_text("Applies to future log messages after saving.");
                        ui.separator();
                        ui.strong("Existing logs");
                        ui.label(
                            "Scrubbing permanently replaces paths in existing application logs.",
                        );
                        if secondary(
                            ui,
                            actions.can_use_files(),
                            "Scrub existing logs…",
                            "Review the change before rewriting files.",
                        )
                        .clicked()
                        {
                            self.confirm_scrub = true;
                        }
                        ui.separator();
                        ui.strong("History");
                        ui.add_enabled(
                            false,
                            egui::Checkbox::new(
                                &mut draft.privacy.anonymize_history,
                                "Anonymize History (unavailable)",
                            ),
                        );
                        ui.label("Log privacy settings do not anonymize History records.");
                    });
                }
                Category::About => {
                    ui.heading(format!("CRFty {}", env!("CARGO_PKG_VERSION")));
                    ui.label("Quality-targeted AV1 analysis and conversion");
                    open_link(ui, actions, "View releases on GitHub", RELEASES_URL);
                }
            });

        if self.confirm_scrub {
            let response = egui::Modal::new(egui::Id::unique("scrub-logs")).show(ui.ctx(), |ui| {
                ui.heading("Anonymize paths in existing logs?");
                ui.label("This rewrites the application log files in place. You cannot undo it.");
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        ui.close();
                    }
                    if ui
                        .add_enabled(
                            actions.can_use_files(),
                            egui::Button::new(
                                egui::RichText::new("Scrub logs").color(palette(ui).danger),
                            ),
                        )
                        .clicked()
                    {
                        actions.files(ui.ctx(), View::Settings, "scrub logs", |_| {
                            let result = crfty_engine::logging::scrub_log_files()?;
                            Ok(Completion::Message(format!(
                                "{} examined · {} anonymized · {} failed",
                                result.total, result.modified, result.failed
                            )))
                        });
                        ui.close();
                    }
                });
            });
            if response.should_close() {
                self.confirm_scrub = false;
            }
        }
    }

    fn tools(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions, writable: bool) {
        let settings = &model.snapshot.settings;
        ui.heading("Executable locations");
        ui.label(
            "Tool paths save automatically when you leave a field. Leave it blank to use PATH.",
        );
        ui.colored_label(palette(ui).muted, "Environment overrides take precedence.");
        ui.add_enabled_ui(writable, |ui| {
            for (field, tool, saved) in [
                (PathField::AbAv1, MediaTool::AbAv1, &settings.tools.ab_av1),
                (PathField::Ffmpeg, MediaTool::Ffmpeg, &settings.tools.ffmpeg),
                (
                    PathField::Ffprobe,
                    MediaTool::Ffprobe,
                    &settings.tools.ffprobe,
                ),
            ] {
                let mut value = match &self.tool_edit {
                    Some(edit) if edit.tool == tool => edit.path.clone(),
                    _ => saved.clone(),
                };
                let response = path_field(ui, actions, field, &mut value);
                if response.changed() {
                    self.tool_edit = Some(ToolEdit {
                        tool,
                        path: value,
                        finished: false,
                    });
                }
                if response.lost_focus()
                    && self
                        .tool_edit
                        .as_ref()
                        .is_some_and(|edit| edit.tool == tool)
                {
                    self.finish_tool_edit(ui.ctx(), actions);
                }
            }
            if secondary(
                ui,
                true,
                "Recheck tool locations",
                "Search the configured paths and PATH again.",
            )
            .clicked()
            {
                if self.tool_edit.is_some() {
                    self.finish_tool_edit(ui.ctx(), actions);
                } else if actions.can_control() {
                    actions.recheck_tools(ui.ctx(), View::Settings);
                }
            }
        });
        tools_status(ui, &model.tools);
        open_link(ui, actions, "Media tool installation guide", TOOL_GUIDE);
    }
}

fn open_link(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    label: impl Into<egui::WidgetText>,
    url: &str,
) {
    if ui
        .add_enabled(actions.can_use_files(), egui::Link::new(label))
        .clicked()
    {
        let url = url.to_owned();
        actions.files(ui.ctx(), View::Settings, "open browser", move |_| {
            crfty_engine::os_actions::open_url(&url).map_err(|error| error.to_string())?;
            Ok(Completion::Done)
        });
    }
}

fn input_and_output(ui: &mut egui::Ui, actions: &mut Actions, draft: &mut Settings) {
    ui.heading("Input");
    path_field(ui, actions, PathField::Input, &mut draft.last_input_folder);
    ui.horizontal_wrapped(|ui| {
        ui.label("Scan extensions");
        for extension in [
            VideoExtension::Mp4,
            VideoExtension::Mkv,
            VideoExtension::Avi,
            VideoExtension::Wmv,
        ] {
            let mut enabled = draft.scan_extensions.contains(&extension);
            if ui
                .checkbox(&mut enabled, extension.as_extension())
                .changed()
            {
                if enabled {
                    draft.scan_extensions.insert(extension);
                } else {
                    draft.scan_extensions.remove(&extension);
                }
            }
        }
    });
    ui.separator();
    ui.heading("Output");
    egui::ComboBox::new("default-output", "Default output")
        .selected_text(mode(draft.output.default_mode))
        .show_ui(ui, |ui| {
            for value in [
                DefaultOutputMode::Replace,
                DefaultOutputMode::Suffix,
                DefaultOutputMode::SeparateFolder,
            ] {
                ui.selectable_value(&mut draft.output.default_mode, value, mode(value));
            }
        });
    match draft.output.default_mode {
        DefaultOutputMode::Replace => {
            ui.colored_label(
                palette(ui).warning,
                "Successful conversions replace the original file.",
            );
        }
        DefaultOutputMode::Suffix => {
            let label = ui.label("Output suffix");
            ui.text_edit_singleline(&mut draft.output.suffix)
                .labelled_by(label.id);
        }
        DefaultOutputMode::SeparateFolder => {
            path_field(
                ui,
                actions,
                PathField::Output,
                &mut draft.output.separate_folder,
            );
        }
    }
    ui.checkbox(
        &mut draft.output.overwrite_existing,
        "Overwrite existing output files",
    );
    ui.separator();
    ui.heading("Decoding");
    ui.checkbox(
        &mut draft.hardware_decode,
        "Use hardware decoding when available",
    );
}

fn tools_status(ui: &mut egui::Ui, availability: &ToolAvailability) {
    match availability {
        ToolAvailability::Missing { failures } => {
            if failures.is_empty() {
                ui.label("Waiting for tool discovery");
            }
            for failure in failures {
                status(ui, &failure.summary(), true);
            }
        }
        ToolAvailability::Located {
            tools,
            verification,
        } => {
            for (name, path) in [
                ("ab-av1", &tools.ab_av1.path),
                ("FFmpeg", &tools.ffmpeg.path),
                ("ffprobe", &tools.ffprobe.path),
            ] {
                ui.label(format!("{name} · {}", path.display()));
            }
            match verification {
                ToolVerification::Pending => {
                    ui.label("Capabilities are verified when the queue starts.");
                }
                ToolVerification::Verified { revisions, .. } => {
                    ui.label(format!(
                        "Verified · ab-av1 {} · FFmpeg {} · encoder {}",
                        revisions.ab_av1, revisions.ffmpeg, revisions.encoder
                    ));
                }
                ToolVerification::Failed(failure) => status(ui, &failure.summary(), true),
            }
        }
    }
}

fn mode(mode: DefaultOutputMode) -> &'static str {
    match mode {
        DefaultOutputMode::Replace => "Replace original",
        DefaultOutputMode::Suffix => "Add a suffix",
        DefaultOutputMode::SeparateFolder => "Separate folder",
    }
}

fn path_field(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    field: PathField,
    value: &mut Option<PathBuf>,
) -> egui::Response {
    ui.push_id(field, |ui| {
        ui.horizontal(|ui| {
            let mut text = value
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
            let label = ui.add_sized(
                [
                    ui.spacing().interact_size.y * 5.0,
                    ui.spacing().interact_size.y,
                ],
                egui::Label::new(field.label()).halign(egui::Align::LEFT),
            );
            let width = (ui.available_width() - ui.spacing().interact_size.y * 4.0)
                .max(ui.spacing().text_edit_width / 2.0);
            let response = ui
                .add(egui::TextEdit::singleline(&mut text).desired_width(width))
                .labelled_by(label.id);
            if response.changed() {
                *value = (!text.trim().is_empty()).then(|| PathBuf::from(text));
            }
            if secondary(
                ui,
                actions.can_use_files(),
                "Browse…",
                &format!("Browse for {}…", field.label()),
            )
            .labelled_by(label.id)
            .clicked()
            {
                let start = value.as_ref().and_then(|path| {
                    if field.media_tool().is_some() {
                        path.parent().map(std::path::Path::to_owned)
                    } else {
                        Some(path.clone())
                    }
                });
                actions.files(
                    ui.ctx(),
                    View::Settings,
                    "select a settings path",
                    move |sender| {
                        let dialog = file_dialog(start).set_title(field.label());
                        if let Some(tool) = field.media_tool() {
                            if let Some(path) = dialog.pick_file() {
                                accepted(sender.submit_settings(SettingsCommand::SetToolPath {
                                    tool,
                                    path: Some(path),
                                }))?;
                            }
                            Ok(Completion::Done)
                        } else {
                            Ok(Completion::Path(field, dialog.pick_folder()))
                        }
                    },
                );
            }
            response
        })
        .inner
    })
    .inner
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    #[test]
    fn switching_categories_preserves_pending_preferences() {
        let model = Model::default();
        let mut actions = Actions::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(900.0, 480.0))
            .build_ui_state(
                |ui, view: &mut SettingsView| view.show(ui, &model, &mut actions),
                SettingsView::default(),
            );
        assert_eq!(harness.state().category, Category::Tools);
        harness.get_by_label("Files & output").click();
        harness.run();
        let folder = std::env::temp_dir().join("fixture-input");
        harness
            .state_mut()
            .choose_path(PathField::Input, Some(folder.clone()));
        harness.get_by_label("Privacy & data").click();
        harness.run();
        harness.get_by_label("Unsaved changes");
        harness.get_by_label("Anonymize History (unavailable)");
        harness.get_by_label("Files & output").click();
        harness.run();
        assert_eq!(harness.state().category, Category::Files);
        assert_eq!(harness.state().draft.last_input_folder, Some(folder));
    }
}

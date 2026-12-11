use std::path::PathBuf;

use crfty_core::{
    DefaultOutputMode, MediaTool, Settings, SettingsCommand, ToolAvailability, ToolVerification,
    VideoExtension,
};
use crfty_engine::release::ReleaseCheck;
use eframe::egui;

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::status,
    runtime::{Model, accepted},
};

const TOOL_GUIDE: &str = "https://github.com/Loufe/AB-AV1-GUI/blob/rewrite/README.md#media-tools";

#[derive(Default)]
pub(crate) struct SettingsView {
    committed: Option<Settings>,
    draft: Settings,
    tool_edit: Option<ToolEdit>,
    confirm_scrub: bool,
    pub(crate) release: Option<ReleaseCheck>,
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
        if let Some(committed) = &mut self.committed {
            committed.tools.clone_from(&settings.tools);
            self.draft.tools.clone_from(&settings.tools);
        }
        if self.committed.as_ref() != Some(settings) {
            self.committed = Some(settings.clone());
            self.draft = settings.clone();
        }

        let writable = model.writable() && actions.can_control();
        egui::Panel::bottom("settings-actions").show(ui, |ui| {
            let draft = &mut self.draft;
            let validation = draft.validate();
            if let Err(reason) = validation {
                status(ui, reason, true);
            }
            ui.add_enabled_ui(writable, |ui| {
                ui.horizontal(|ui| {
                    let changed = draft != settings;
                    if ui
                        .add_enabled(
                            changed && validation.is_ok(),
                            egui::Button::new("Save settings"),
                        )
                        .clicked()
                    {
                        let saved = draft.clone();
                        actions.command(ui.ctx(), View::Settings, "save settings", move |sender| {
                            accepted(sender.submit_settings(SettingsCommand::SetPreferences {
                                settings: saved,
                            }))?;
                            Ok(Completion::Message("Settings saved".to_owned()))
                        });
                    }
                    if ui
                        .add_enabled(changed, egui::Button::new("Discard edits"))
                        .clicked()
                    {
                        *draft = settings.clone();
                    }
                });
            });
        });
        egui::ScrollArea::vertical().id_salt("settings").show(ui, |ui| {
            ui.heading("Media tools");
            ui.label("Choose an executable or enter its absolute path. Blank paths use PATH. Environment overrides take precedence.");
            ui.add_enabled_ui(writable, |ui| {
                for (field, tool, saved) in [
                    (PathField::AbAv1, MediaTool::AbAv1, &settings.tools.ab_av1),
                    (PathField::Ffmpeg, MediaTool::Ffmpeg, &settings.tools.ffmpeg),
                    (PathField::Ffprobe, MediaTool::Ffprobe, &settings.tools.ffprobe),
                ] {
                    let mut value = match &self.tool_edit {
                        Some(edit) if edit.tool == tool => edit.path.clone(),
                        _ => saved.clone(),
                    };
                    let response = path_field(ui, actions, field, &mut value);
                    if response.changed() {
                        self.tool_edit = Some(ToolEdit { tool, path: value, finished: false });
                    }
                    if response.lost_focus()
                        && self.tool_edit.as_ref().is_some_and(|edit| edit.tool == tool)
                    {
                        self.finish_tool_edit(ui.ctx(), actions);
                    }
                }
                if ui.button("Recheck tool locations").clicked() {
                    if self.tool_edit.is_some() {
                        self.finish_tool_edit(ui.ctx(), actions);
                    } else if actions.can_control() {
                        actions.recheck_tools(ui.ctx(), View::Settings);
                    }
                }
            });
            tools_status(ui, &model.tools);
            open_link(ui, actions, "Media tool installation guide", TOOL_GUIDE);
            ui.separator();

            ui.add_enabled_ui(writable, |ui| {
                let draft = &mut self.draft;
                input_and_output(ui, actions, draft);
                ui.separator();

                ui.heading("Privacy and maintenance");
                path_field(ui, actions, PathField::Logs, &mut draft.log_folder);
                ui.checkbox(&mut draft.privacy.anonymize_logs, "Anonymize paths in logs");
                ui.add_enabled(
                    false,
                    egui::Checkbox::new(
                        &mut draft.privacy.anonymize_history,
                        "Anonymize History (unavailable)",
                    ),
                );
                if ui
                    .add_enabled(actions.can_use_files(), egui::Button::new("Scrub existing logs…"))
                    .clicked()
                {
                    self.confirm_scrub = true;
                }
            });

            ui.separator();
            ui.heading("About");
            ui.label(format!("CRFty {}", env!("CARGO_PKG_VERSION")));
            if ui
                .add_enabled(actions.can_use_files(), egui::Button::new("Check for updates"))
                .clicked()
            {
                actions.files(ui.ctx(), View::Settings, "check for updates", |_| {
                    crfty_engine::release::check_latest_release(env!("CARGO_PKG_VERSION"))
                        .map(Completion::Release)
                });
            }
            if let Some(release) = &self.release {
                if release.update_available {
                    open_link(
                        ui,
                        actions,
                        format!("Open release {}", release.latest),
                        &release.html_url,
                    );
                } else {
                    ui.label(format!("Current release · {}", release.current));
                }
            }
        });

        if self.confirm_scrub {
            let response = egui::Modal::new(egui::Id::unique("scrub-logs")).show(ui.ctx(), |ui| {
                ui.heading("Anonymize paths in existing logs?");
                ui.label("This rewrites the application log files in place.");
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        ui.close();
                    }
                    if ui
                        .add_enabled(actions.can_use_files(), egui::Button::new("Scrub logs"))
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
    ui.heading("Input and output");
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
        DefaultOutputMode::Replace => {}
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
            let label = ui.label(field.label());
            let response = ui.text_edit_singleline(&mut text).labelled_by(label.id);
            if response.changed() {
                *value = (!text.trim().is_empty()).then(|| PathBuf::from(text));
            }
            if ui
                .add_enabled(
                    actions.can_use_files(),
                    egui::Button::new(format!("Browse for {}…", field.label())),
                )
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

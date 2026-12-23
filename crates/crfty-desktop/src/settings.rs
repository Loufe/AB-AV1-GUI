use std::path::PathBuf;

use crfty_core::{
    DefaultOutputMode, MediaTool, Settings, SettingsCommand, ToolAvailability, ToolVerification,
    VideoExtension,
};
use crfty_engine::driver::read_model::ReadHealth;
use eframe::egui;

use crate::{
    app::{Actions, Completion, View, file_dialog},
    display::status,
    runtime::{Model, accepted},
    ui::{landing, palette, primary, secondary},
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

#[derive(Clone, Copy)]
enum ScrubTarget {
    Logs,
    History,
}

#[derive(Default)]
pub(crate) struct SettingsView {
    category: Category,
    committed: Option<Settings>,
    draft: Settings,
    tool_edit: Option<ToolEdit>,
    confirm_scrub: Option<ScrubTarget>,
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

    pub(crate) fn restore_locked_edits(&mut self, model: &Model) {
        if matches!(model.read.health, ReadHealth::Degraded(_)) {
            self.tool_edit = None;
            let settings = &model.read.snapshot.settings;
            if self.draft != *settings {
                self.draft = Settings {
                    privacy: self.draft.privacy.clone(),
                    ..settings.clone()
                };
            }
        } else if !model.read.session.allows_execution_settings() {
            self.tool_edit = None;
            self.draft
                .restore_execution_settings(&model.read.snapshot.settings);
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
        self.sync_settings(model);
        self.restore_locked_edits(model);
        let writable = model.writable() && actions.can_control();
        let privacy_writable = writable
            || (matches!(model.read.health, ReadHealth::Degraded(_)) && actions.can_control());
        let execution_editable = model.read.session.allows_execution_settings();
        let settings = &model.read.snapshot.settings;
        if &self.draft != settings {
            self.pending_changes(ui, actions, model, privacy_writable);
        }
        let opening_scrub = self.confirm_scrub.is_none();
        self.categories(ui, actions);
        egui::ScrollArea::vertical()
            .id_salt(("settings", self.category))
            .show(ui, |ui| match self.category {
                Category::Files => {
                    if !execution_editable {
                        status(ui, SETTINGS_LOCKED, false);
                    }
                    ui.add_enabled_ui(writable, |ui| {
                        path_field(
                            ui,
                            actions,
                            PathField::Input,
                            &mut self.draft.last_input_folder,
                        );
                        ui.add_enabled_ui(execution_editable, |ui| {
                            input_and_output(ui, actions, &mut self.draft)
                        });
                    });
                }
                Category::Tools => {
                    if !execution_editable {
                        status(ui, SETTINGS_LOCKED, false);
                    }
                    self.tools(ui, model, actions, writable && execution_editable);
                }
                Category::Privacy => {
                    ui.add_enabled_ui(privacy_writable, |ui| self.privacy(ui, actions, writable));
                }
                Category::About => about(ui, actions),
            });

        if let Some(target) = self.confirm_scrub
            && target
                .show_confirmation(ui, actions, privacy_writable, opening_scrub)
                .should_close()
        {
            self.confirm_scrub = None;
        }
    }

    fn sync_settings(&mut self, model: &Model) {
        let settings = &model.read.snapshot.settings;
        if self.committed.is_none() && model.read.tools.blocks_media_work() {
            self.category = Category::Tools;
        }
        // Tool paths commit independently while edits in other categories stay pending.
        if let Some(committed) = &mut self.committed
            && committed.tools != settings.tools
        {
            committed.tools.clone_from(&settings.tools);
            self.draft.tools.clone_from(&settings.tools);
        }
        if self.committed.as_ref() != Some(settings) {
            self.committed = Some(settings.clone());
            self.draft = settings.clone();
        }
    }

    fn pending_changes(
        &mut self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        model: &Model,
        writable: bool,
    ) {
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
                    "Apply the pending changes.",
                )
                .clicked()
                {
                    let command = if model.writable() {
                        SettingsCommand::SetPreferences {
                            settings: self.draft.clone(),
                        }
                    } else {
                        SettingsCommand::SetPrivacy {
                            privacy: self.draft.privacy.clone(),
                        }
                    };
                    actions.command(ui.ctx(), View::Settings, "save settings", move |sender| {
                        accepted(sender.submit_settings(command))?;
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
                    self.draft.clone_from(&model.read.snapshot.settings);
                }
            });
        });
    }

    fn categories(&mut self, ui: &mut egui::Ui, actions: &mut Actions) {
        let previous = self.category;
        ui.horizontal_wrapped(|ui| {
            landing::heading(ui, View::Settings, "Settings");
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
    }

    fn privacy(&mut self, ui: &mut egui::Ui, actions: &mut Actions, folder_editable: bool) {
        let draft = &mut self.draft;
        ui.add_enabled_ui(folder_editable, |ui| {
            path_field(ui, actions, PathField::Logs, &mut draft.log_folder);
        });
        privacy_controls(ui, &mut draft.privacy);
        ui.separator();
        setting(ui, "Existing logs", |ui, _| {
            if secondary(
                ui,
                actions.can_use_files(),
                "Scrub existing logs…",
                "Review the change before rewriting files.",
            )
            .clicked()
            {
                self.confirm_scrub = Some(ScrubTarget::Logs);
            }
            ui.colored_label(
                palette(ui).muted,
                "Applies to CRFty logs in the active log folder.",
            );
        });
        setting(ui, "Existing History", |ui, _| {
            if secondary(
                ui,
                actions.can_use_files(),
                "Scrub existing History…",
                "Review permanently removing paths from History.",
            )
            .clicked()
            {
                self.confirm_scrub = Some(ScrubTarget::History);
            }
        });
    }

    fn tools(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions, writable: bool) {
        let settings = &model.read.snapshot.settings;
        ui.colored_label(
            palette(ui).muted,
            "Paths save when you leave each field. Environment overrides take priority.",
        );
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
        });
        setting(ui, "Discovery", |ui, _| {
            if secondary(
                ui,
                writable,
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
            open_link(ui, actions, "Installation guide", TOOL_GUIDE);
        });
        ui.separator();
        tools_status(ui, &model.read.tools);
    }
}

pub(crate) const SETTINGS_LOCKED: &str = "Processing settings are locked until the queue is idle.";

impl ScrubTarget {
    fn show_confirmation(
        self,
        ui: &mut egui::Ui,
        actions: &mut Actions,
        writable: bool,
        opening: bool,
    ) -> egui::ModalResponse<()> {
        let (title, detail, action) = match self {
            ScrubTarget::Logs => (
                "Mask recognized paths in existing logs?",
                "This rewrites CRFty logs in the active log folder. Unrecognized paths can remain. You cannot undo the rewrite.",
                "Scrub logs",
            ),
            ScrubTarget::History => (
                "Remove paths from existing History?",
                "This permanently removes source and output paths from History records and keeps the results. Paths in the queue, run records and backups remain unchanged.",
                "Scrub History",
            ),
        };
        egui::Modal::new(egui::Id::unique("confirm-scrub")).show(ui.ctx(), |ui| {
            ui.set_max_width(460.0);
            ui.heading(title);
            ui.label(detail);
            ui.horizontal(|ui| {
                let cancel = ui.button("Cancel");
                if opening {
                    cancel.request_focus();
                }
                if cancel.clicked() {
                    ui.close();
                }
                if ui
                    .add_enabled(
                        writable && actions.can_use_files(),
                        egui::Button::new(egui::RichText::new(action).color(palette(ui).danger)),
                    )
                    .clicked()
                {
                    self.submit(ui.ctx(), actions);
                    ui.close();
                }
            });
        })
    }

    fn submit(self, context: &egui::Context, actions: &mut Actions) {
        match self {
            ScrubTarget::Logs => {
                actions.files(context, View::Settings, "scrub logs", |_| {
                    let result = crfty_engine::logging::scrub_log_files()?;
                    Ok(Completion::Message(format!(
                        "{} examined · {} rewritten · {} failed",
                        result.total, result.modified, result.failed
                    )))
                });
            }
            ScrubTarget::History => actions.scrub_history(context),
        }
    }
}

fn about(ui: &mut egui::Ui, actions: &mut Actions) {
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("CRFty {}", env!("CARGO_PKG_VERSION")));
        ui.separator();
        open_link(ui, actions, "GitHub releases", RELEASES_URL);
    });
    ui.colored_label(
        palette(ui).muted,
        "Quality-targeted AV1 analysis and conversion",
    );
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

pub(crate) fn privacy_controls(ui: &mut egui::Ui, privacy: &mut crfty_core::PrivacySettings) {
    setting(ui, "New logs", |ui, _| {
        ui.vertical(|ui| {
            ui.checkbox(&mut privacy.anonymize_logs, "Mask recognized file paths");
            ui.colored_label(
                palette(ui).muted,
                "Applies after saving. Unrecognized paths can remain in logs.",
            );
        });
    });
    setting(ui, "History", |ui, _| {
        ui.vertical(|ui| {
            ui.checkbox(
                &mut privacy.anonymize_history,
                "Omit file paths from new History entries and imports",
            );
            ui.colored_label(palette(ui).muted, "Applies to future entries after saving.");
        });
    });
}

pub(crate) fn extension_controls(
    ui: &mut egui::Ui,
    extensions: &mut std::collections::BTreeSet<VideoExtension>,
) {
    setting(ui, "Scan extensions", |ui, _| {
        for extension in [
            VideoExtension::Mp4,
            VideoExtension::Mkv,
            VideoExtension::Avi,
            VideoExtension::Wmv,
        ] {
            let mut enabled = extensions.contains(&extension);
            if ui
                .checkbox(&mut enabled, extension.as_extension())
                .changed()
            {
                if enabled {
                    extensions.insert(extension);
                } else {
                    extensions.remove(&extension);
                }
            }
        }
    });
}

pub(crate) fn decoding_control(ui: &mut egui::Ui, hardware: &mut bool) {
    setting(ui, "Decoding", |ui, _| {
        ui.checkbox(hardware, "Use hardware decoding when available");
    });
}

pub(crate) fn background_analysis_control(
    ui: &mut egui::Ui,
    cap: &mut Option<std::num::NonZeroU16>,
) {
    setting(ui, "Analyze jobs", |ui, _| {
        ui.horizontal_wrapped(|ui| {
            let mut enabled = cap.is_some();
            if ui
                .checkbox(&mut enabled, "Limit CPUs and run at low priority")
                .changed()
            {
                *cap = enabled.then_some(std::num::NonZeroU16::MIN);
            }
            if let Some(limit) = cap {
                ui.separator();
                let label = ui.label("Logical CPU limit");
                let mut count = limit.get();
                if ui
                    .add(egui::DragValue::new(&mut count).range(1..=u16::MAX))
                    .labelled_by(label.id)
                    .changed()
                    && let Some(value) = std::num::NonZeroU16::new(count)
                {
                    *limit = value;
                }
            }
        });
    });
}

fn input_and_output(ui: &mut egui::Ui, actions: &mut Actions, draft: &mut Settings) {
    extension_controls(ui, &mut draft.scan_extensions);
    ui.separator();
    setting(ui, "Default output", |ui, label| {
        egui::ComboBox::from_id_salt("default-output")
            .selected_text(mode(draft.output.default_mode))
            .show_ui(ui, |ui| {
                for value in [
                    DefaultOutputMode::Replace,
                    DefaultOutputMode::Suffix,
                    DefaultOutputMode::SeparateFolder,
                ] {
                    ui.selectable_value(&mut draft.output.default_mode, value, mode(value));
                }
            })
            .response
            .labelled_by(label);
        match draft.output.default_mode {
            DefaultOutputMode::Replace => {
                ui.colored_label(
                    palette(ui).warning,
                    "Successful conversions replace the original file.",
                );
            }
            DefaultOutputMode::Suffix => {
                let label = ui.colored_label(palette(ui).muted, "Suffix");
                ui.add(
                    egui::TextEdit::singleline(&mut draft.output.suffix)
                        .desired_width(ui.spacing().text_edit_width / 2.0),
                )
                .labelled_by(label.id);
            }
            DefaultOutputMode::SeparateFolder => {}
        }
    });
    if draft.output.default_mode == DefaultOutputMode::SeparateFolder {
        path_field(
            ui,
            actions,
            PathField::Output,
            &mut draft.output.separate_folder,
        );
    }
    setting(ui, "File conflicts", |ui, _| {
        ui.checkbox(
            &mut draft.output.overwrite_existing,
            "Overwrite existing output files",
        );
    });
    ui.separator();
    decoding_control(ui, &mut draft.hardware_decode);
    background_analysis_control(ui, &mut draft.background_analysis_cores);
}

fn tools_status(ui: &mut egui::Ui, availability: &ToolAvailability) {
    match availability {
        ToolAvailability::Discovering { .. } => {
            ui.label("Checking media tool locations…");
        }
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
                setting(ui, name, |ui, _| {
                    ui.add(egui::Label::new(path.display().to_string()).wrap());
                });
            }
            match verification {
                ToolVerification::Pending => {
                    setting(ui, "Capabilities", |ui, _| {
                        ui.colored_label(palette(ui).muted, "Checked when the queue starts.");
                    });
                }
                ToolVerification::Verified { revisions, .. } => {
                    setting(ui, "Verified", |ui, _| {
                        ui.colored_label(
                            palette(ui).success,
                            format!(
                                "ab-av1 {} · FFmpeg {} · encoder {}",
                                revisions.ab_av1, revisions.ffmpeg, revisions.encoder
                            ),
                        );
                    });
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

fn setting<R>(
    ui: &mut egui::Ui,
    name: &str,
    controls: impl FnOnce(&mut egui::Ui, egui::Id) -> R,
) -> R {
    ui.horizontal(|ui| {
        let label = ui.colored_label(palette(ui).muted, name);
        ui.add_space((ui.spacing().interact_size.y * 6.0 - label.rect.width()).max(0.));
        controls(ui, label.id)
    })
    .inner
}

fn path_field(
    ui: &mut egui::Ui,
    actions: &mut Actions,
    field: PathField,
    value: &mut Option<PathBuf>,
) -> egui::Response {
    ui.push_id(field, |ui| {
        setting(ui, field.label(), |ui, label| {
            let mut text = value
                .as_ref()
                .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
            let width = (ui.available_width() - ui.spacing().interact_size.y * 2.0)
                .max(ui.spacing().text_edit_width / 2.0);
            let mut input = egui::TextEdit::singleline(&mut text).desired_width(width);
            if field.media_tool().is_some() {
                input = input.hint_text("Search PATH");
            }
            let response = ui.add(input).labelled_by(label);
            if response.changed() {
                *value = (!text.trim().is_empty()).then(|| PathBuf::from(text));
            }
            let browse = format!("Browse for {}…", field.label());
            if crate::ui::tool(
                ui,
                fastframe_ui::Icon::Folder,
                &browse,
                &format!("Choose {}…", field.label()),
                actions.can_use_files(),
                false,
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
    })
    .inner
}

#[cfg(test)]
mod tests {
    use egui_kittest::{Harness, kittest::Queryable};

    use super::*;

    #[test]
    fn file_controls_align_at_minimum_width() {
        use crate::ui::Density;

        for density in [Density::Standard, Density::Compact] {
            let mut actions = Actions::default();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780., 520.))
                .build_ui_state(
                    |ui, draft: &mut Settings| {
                        path_field(
                            ui,
                            &mut actions,
                            PathField::Input,
                            &mut draft.last_input_folder,
                        );
                        input_and_output(ui, &mut actions, draft);
                    },
                    Settings::default(),
                );
            density.apply(&harness.ctx);
            harness.run_steps(3);
            let input = harness
                .get_by_role_and_label(egui::Role::TextInput, "Starting folder")
                .rect();
            let browse = harness.get_by_label("Browse for Starting folder…").rect();
            assert!(input.right() < browse.left() && browse.right() <= 780.);
            for label in [
                "mp4",
                "Overwrite existing output files",
                "Use hardware decoding when available",
            ] {
                let check = harness.get_by_label(label).rect();
                assert!(
                    (input.left() - check.left()).abs() <= 1.,
                    "{input:?} vs {check:?}"
                );
            }
        }
    }

    #[test]
    fn background_analysis_has_an_explicit_opt_in_and_nonzero_limit() {
        for density in [crate::ui::Density::Compact, crate::ui::Density::Standard] {
            for theme in [egui::Theme::Dark, egui::Theme::Light] {
                let mut harness = Harness::builder()
                    .with_size(egui::vec2(780., 520.))
                    .build_ui_state(background_analysis_control, None);
                harness.ctx.set_theme(theme);
                density.apply(&harness.ctx);
                harness.run_steps(3);
                assert!(harness.query_by_label("Logical CPU limit").is_none());
                harness
                    .get_by_label("Limit CPUs and run at low priority")
                    .click();
                harness.run();
                assert_eq!(*harness.state(), std::num::NonZeroU16::new(1));
                let field =
                    harness.get_by_role_and_label(egui::Role::SpinButton, "Logical CPU limit");
                assert!(field.rect().right() <= 780.);
                harness
                    .get_by_label("Limit CPUs and run at low priority")
                    .click();
                harness.run();
                assert_eq!(*harness.state(), None);
            }
        }
    }

    #[test]
    fn tool_path_updates_preserve_unsaved_preferences() {
        let mut model = Model::default();
        let mut view = SettingsView::default();
        view.sync_settings(&model);
        let folder = PathBuf::from("fixture-input");
        view.choose_path(PathField::Input, Some(folder.clone()));
        model.read.snapshot.settings.tools.ffprobe = Some(PathBuf::from("fixture-ffprobe"));
        view.sync_settings(&model);
        assert_eq!(view.draft.tools, model.read.snapshot.settings.tools);
        assert_eq!(view.draft.last_input_folder, Some(folder));
        assert_eq!(view.committed.as_ref(), Some(&model.read.snapshot.settings));
    }

    #[test]
    fn active_queue_discards_processing_edits_and_keeps_privacy_edits() {
        let mut model = Model::default();
        let mut view = SettingsView::default();
        view.sync_settings(&model);
        view.draft.output.suffix = "_unsigned".to_owned();
        view.draft.privacy.anonymize_history = true;
        view.tool_edit = Some(ToolEdit {
            tool: MediaTool::Ffmpeg,
            path: Some("fixture-ffmpeg".into()),
            finished: true,
        });

        model.read.session = crfty_core::SessionState::Running;
        view.restore_locked_edits(&model);
        assert!(view.tool_edit.is_none());
        assert_eq!(view.draft.output, model.read.snapshot.settings.output);
        assert!(view.draft.privacy.anonymize_history);
    }

    #[test]
    fn degraded_settings_keep_only_privacy_edits() {
        let mut model = Model::default();
        let mut view = SettingsView::default();
        view.sync_settings(&model);
        view.draft.output.suffix = "_pending".to_owned();
        view.draft.privacy.anonymize_logs = true;
        view.tool_edit = Some(ToolEdit {
            tool: MediaTool::Ffprobe,
            path: Some("fixture-ffprobe".into()),
            finished: true,
        });
        model.read.health = ReadHealth::Degraded("unavailable journal".to_owned());
        view.choose_path(PathField::Logs, Some("fixture-logs".into()));
        view.restore_locked_edits(&model);
        let mut expected = model.read.snapshot.settings;
        expected.privacy.anonymize_logs = true;
        assert_eq!(view.draft, expected);
        assert!(view.tool_edit.is_none());
    }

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
        crate::ui::check_controls(
            &mut harness,
            &[
                "Unsaved changes",
                "Save settings",
                "Discard edits",
                "Privacy & data",
            ],
        );
        harness.get_by_label("Omit file paths from new History entries and imports");
        harness.get_by_label("Files & output").click();
        harness.run();
        assert_eq!(harness.state().category, Category::Files);
        assert_eq!(harness.state().draft.last_input_folder, Some(folder));
    }
}

use eframe::egui::{self, KeyboardShortcut, RichText, Ui};
use fastframe_ui::Icon;

use crfty_engine::driver::read_model::ReadHealth;

use super::{Desktop, SessionState, View};
use crate::{
    display, queue,
    ui::{Density, keys, landing, palette, theme},
};

const NAV: [(View, KeyboardShortcut); 5] = [
    (View::Queue, keys::QUEUE),
    (View::Analysis, keys::ANALYSIS),
    (View::History, keys::HISTORY),
    (View::Statistics, keys::STATISTICS),
    (View::Settings, keys::SETTINGS),
];

impl Desktop {
    fn navigate(&mut self, ctx: &egui::Context, view: View) {
        if self.view == View::Settings && view != View::Settings {
            self.settings.finish_tool_edit(ctx, &mut self.actions);
        }
        self.view = view;
    }

    pub(super) fn chrome(&mut self, ui: &mut Ui, summary: &queue::QueueSummary) {
        if let Some(view) = navigation_shortcut(ui, self.view) {
            self.navigate(ui.ctx(), view);
        }
        if keys::pressed(ui, keys::HELP) {
            self.help_open = !self.help_open;
        }
        let p = palette(ui);
        let frame = egui::Frame::NONE
            .fill(p.surface)
            .inner_margin(egui::Margin::symmetric(
                Density::current(ui.ctx()).margin(),
                4,
            ));
        egui::Panel::top("navigation").frame(frame).show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.set_height(ui.spacing().interact_size.y);
                let (logo, _) =
                    ui.allocate_exact_size(egui::Vec2::splat(24.), egui::Sense::hover());
                let center = logo.center();
                let arc = (0..=32)
                    .map(|i| {
                        let angle = std::f32::consts::FRAC_PI_4 * (1. + 6. * i as f32 / 32.);
                        center + egui::Vec2::angled(angle) * 9.5
                    })
                    .collect();
                ui.painter()
                    .add(egui::Shape::line(arc, egui::Stroke::new(3., p.accent)));
                ui.painter().add(egui::Shape::convex_polygon(
                    vec![
                        center + egui::vec2(-1., -5.),
                        center + egui::vec2(8., 0.),
                        center + egui::vec2(-1., 5.),
                    ],
                    p.text,
                    egui::Stroke::NONE,
                ));
                ui.label(RichText::new("CRFty").strong().size(theme::WORDMARK_SIZE));
                ui.add_space(8.);
                if let Some(view) = navigation_buttons(ui, self.view) {
                    self.navigate(ui.ctx(), view);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let help = keys::hint(ui, keys::HELP, "Help and shortcuts");
                    if crate::ui::tool(ui, Icon::Info, "Help", &help, true, self.help_open)
                        .clicked()
                    {
                        self.help_open = !self.help_open;
                    }
                    theme_button(ui);
                    let count = self.model.notices.len();
                    let notices = format!("Notices ({count})");
                    let bell = crate::ui::tool(
                        ui,
                        Icon::Bell,
                        &notices,
                        "Recent notices and warnings",
                        true,
                        self.notices_open,
                    );
                    if count > 0 {
                        ui.painter().circle_filled(
                            bell.rect.right_top() + egui::vec2(-5., 5.),
                            3.,
                            p.accent,
                        );
                    }
                    if bell.clicked() {
                        self.notices_open = !self.notices_open;
                    }
                });
            });
        });
        egui::Panel::bottom("session")
            .frame(frame.inner_margin(egui::Margin::symmetric(
                Density::current(ui.ctx()).margin(),
                1,
            )))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let tools_missing = self.model.read.tools.blocks_media_work();
                    let (color, status) = match self.model.read.health {
                        ReadHealth::Ready if self.model.read.session != SessionState::Idle => {
                            (p.active, "Running")
                        }
                        ReadHealth::Ready if tools_missing => (p.warning, "Tool setup required"),
                        ReadHealth::Ready => (p.success, "Ready"),
                        ReadHealth::Starting => (p.muted, "Starting"),
                        ReadHealth::Reconnecting => (p.warning, "Reconnecting"),
                        ReadHealth::Fatal(_) | ReadHealth::Degraded(_) => (p.danger, "Unavailable"),
                    };
                    ui.add(Icon::Circle.size(theme::STATUS_ICON_SIZE).color(color));
                    ui.colored_label(color, status);
                    if self.model.read.session != SessionState::Idle {
                        let active = summary.active.len();
                        let first = summary.active.first().map(|row| row.run_id);
                        let mut label = match (&self.model.read.session, active) {
                            (SessionState::StopAfterCurrent, _) => queue::DRAIN_STATUS.to_owned(),
                            (SessionState::ForceStopping, _) => "Stopping".to_owned(),
                            (_, 2..) => format!("{active} active jobs"),
                            _ => "Preparing".to_owned(),
                        };
                        if active == 1
                            && let Some(data) =
                                first.and_then(|id| self.model.read.telemetry.get(&id))
                        {
                            if self.model.read.session == SessionState::Running {
                                label = display::phase(data.phase).to_owned();
                            }
                            if let Some(eta) = data.eta_ms {
                                label.push_str(&format!("  ·  ETA {}", display::duration(eta)));
                            }
                        }
                        if ui
                            .link(label)
                            .on_hover_text("Show queue progress")
                            .clicked()
                        {
                            self.navigate(ui.ctx(), View::Queue);
                        }
                    } else if tools_missing
                        && matches!(self.model.read.health, ReadHealth::Ready)
                        && ui.link("Configure tools").clicked()
                    {
                        self.navigate(ui.ctx(), View::Settings);
                        self.settings.open_tools();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .link(format!("Queue  ·  {} pending", summary.pending))
                            .clicked()
                        {
                            self.navigate(ui.ctx(), View::Queue);
                        }
                    });
                });
            });
        if self.help_open {
            egui::Window::new("CRFty help")
                .open(&mut self.help_open)
                .default_width(420.)
                .vscroll(true)
                .max_height((ui.ctx().content_rect().height() - 96.).max(160.))
                .show(ui.ctx(), |ui| {
                    ui.strong("Preview before converting");
                    ui.label("Choose folders in Analysis. Scan reads metadata.");
                    ui.label("Queue an analysis to predict output size, or queue a conversion to encode. Start work in Queue.");
                    ui.separator();
                    egui::Grid::new("shortcuts").min_row_height(18.).show(ui, |ui| {
                        for (view, shortcut) in NAV {
                            ui.monospace(ui.ctx().format_shortcut(&shortcut));
                            ui.label(view.label());
                            ui.end_row();
                        }
                        for (binding, action) in [
                            (keys::FILES, "Add files in Queue"),
                            (keys::FOLDERS, "Add folders in Queue"),
                            (keys::START, "Start queue"),
                            (keys::UP, "Move pending selection up"),
                            (keys::DOWN, "Move pending selection down"),
                            (keys::REMOVE, "Remove queue selection"),
                            (keys::FIND, "Find in Analysis or History"),
                            (keys::HELP, "Toggle help"),
                            (keys::QUIT, "Quit"),
                        ] {
                            ui.monospace(ui.ctx().format_shortcut(&binding));
                            ui.label(action);
                            ui.end_row();
                        }
                    });
                    #[cfg(debug_assertions)]
                    if ui.button("Component gallery").clicked() { self.gallery_open = true; }
                });
        }
        #[cfg(debug_assertions)]
        if self.gallery_open {
            egui::Window::new("Component gallery")
                .open(&mut self.gallery_open)
                .show(ui.ctx(), |ui| {
                    crate::ui::gallery(ui, &mut self.gallery_table)
                });
        }
    }
}

/// The shortcut of the current view keeps the focus the user placed there.
pub(crate) fn navigation_shortcut(ui: &Ui, current: View) -> Option<View> {
    let (view, _) = NAV
        .into_iter()
        .find(|(_, shortcut)| keys::pressed(ui, *shortcut))?;
    if view != current || ui.memory(|memory| memory.focused().is_none()) {
        landing::begin(ui, view);
    }
    Some(view)
}

pub(crate) fn navigation_buttons(ui: &mut Ui, current: View) -> Option<View> {
    let p = palette(ui);
    let mut next = None;
    for (view, shortcut) in NAV {
        let selected = current == view;
        let label = RichText::new(view.label()).color(if selected { p.accent } else { p.text });
        let button = ui
            .add(
                egui::Button::new(label)
                    .selected(selected)
                    .frame_when_inactive(false),
            )
            .on_hover_text(keys::hint(ui, shortcut, view.label()));
        if selected {
            ui.painter().hline(
                button.rect.x_range(),
                button.rect.bottom() + 2.,
                (2., p.accent),
            );
        }
        if button.clicked() {
            next = Some(view);
        }
    }
    next
}

pub(crate) fn theme_button(ui: &mut Ui) {
    let theme = crate::ui::tool(ui, Icon::Palette, "Theme", "Theme and density", true, false);
    egui::Popup::menu(&theme).show(appearance);
}

fn appearance(ui: &mut Ui) {
    ui.strong("Appearance");
    for (label, theme) in [("Light", egui::Theme::Light), ("Dark", egui::Theme::Dark)] {
        if ui
            .selectable_label(ui.ctx().theme() == theme, label)
            .clicked()
        {
            ui.ctx().set_theme(theme);
        }
    }
    ui.separator();
    ui.strong("Density");
    for (label, density) in [
        ("Standard", Density::Standard),
        ("Compact", Density::Compact),
    ] {
        if ui
            .selectable_label(Density::current(ui.ctx()) == density, label)
            .clicked()
        {
            density.apply(ui.ctx());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    #[test]
    fn blocked_start_shortcut_does_not_activate_focused_navigation() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, desktop: &mut Desktop| desktop.render(ui),
                Desktop::default(),
            );
        harness
            .get_by_role_and_label(egui::Role::Button, "Settings")
            .focus();
        harness.run_steps(3);
        harness.key_down_modifiers(keys::START.modifiers, keys::START.logical_key);
        harness.run_steps(2);
        harness.key_press_modifiers(keys::START.modifiers, keys::START.logical_key);
        harness.run_steps(3);
        assert!(harness.state().view == View::Queue);
        harness.key_press(egui::Key::Enter);
        harness.run_steps(3);
        assert!(harness.state().view == View::Settings);
    }

    #[test]
    fn navigation_fits_minimum_window_and_shortcuts_reach_every_view() {
        for density in [Density::Standard, Density::Compact] {
            for theme in [egui::Theme::Dark, egui::Theme::Light] {
                let mut harness = Harness::builder()
                    .with_size(egui::vec2(780., 520.))
                    .build_ui_state(
                        |ui, desktop: &mut Desktop| desktop.render(ui),
                        Desktop::default(),
                    );
                harness.ctx.set_theme(theme);
                density.apply(&harness.ctx);
                harness.run_steps(3);
                let mut edge = 0.;
                for (view, shortcut) in NAV {
                    let button = harness.get_by_role_and_label(egui::Role::Button, view.label());
                    let rect = button.rect();
                    assert!(rect.left() >= edge);
                    edge = rect.right();
                    harness.key_press_modifiers(shortcut.modifiers, shortcut.logical_key);
                    harness.run_steps(2);
                    assert!(harness.state().view == view);
                    for (candidate, _) in NAV {
                        let button =
                            harness.get_by_role_and_label(egui::Role::Button, candidate.label());
                        assert_eq!(
                            button.accesskit_node().toggled(),
                            Some((candidate == view).into())
                        );
                    }
                }
                let notices = harness.get_by_label("Notices (0)").rect();
                assert!(edge <= notices.left(), "{edge} vs {notices:?}");
                assert!(harness.get_by_label("Help").rect().right() <= 780.);
                harness.get_by_label("Theme").click();
                harness.run_steps(3);
                harness.get_by_label("Compact").click();
                harness.run_steps(3);
                assert!(Density::current(&harness.ctx) == Density::Compact);
                harness.ctx.set_os(egui::os::OperatingSystem::Mac);
                harness.key_press(egui::Key::F1);
                harness.run_steps(2);
                assert!(harness.state().help_open);
                for (_, shortcut) in NAV {
                    let label = harness.ctx.format_shortcut(&shortcut);
                    harness.get_by_label(label.as_str());
                }
            }
        }
    }
}

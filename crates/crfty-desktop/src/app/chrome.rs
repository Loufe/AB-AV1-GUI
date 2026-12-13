use crate::ui::keys;
use eframe::egui::{self, Key, Modifiers, RichText, Ui};
use fastframe_ui::Icon;

use super::{Desktop, Health, SessionState, View};
use crate::{
    display, queue,
    ui::{Density, palette},
};

const NAV: [(View, Key, &str); 5] = [
    (View::Queue, Key::Num1, "Ctrl+1"),
    (View::Analysis, Key::Num2, "Ctrl+2"),
    (View::History, Key::Num3, "Ctrl+3"),
    (View::Statistics, Key::Num4, "Ctrl+4"),
    (View::Settings, Key::Num5, "Ctrl+5"),
];

impl Desktop {
    fn navigate(&mut self, ctx: &egui::Context, view: View) {
        if self.view == View::Settings && view != View::Settings {
            self.settings.finish_tool_edit(ctx, &mut self.actions);
        }
        self.view = view;
    }

    pub(super) fn chrome(&mut self, ui: &mut Ui) {
        for (view, key, _) in NAV {
            if keys::pressed(ui, egui::KeyboardShortcut::new(Modifiers::COMMAND, key)) {
                self.navigate(ui.ctx(), view);
            }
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
                ui.label(RichText::new("CRFty").strong().size(18.));
                ui.add_space(8.);
                for (view, _, shortcut) in NAV {
                    let selected = self.view == view;
                    let label =
                        RichText::new(view.label()).color(if selected { p.accent } else { p.text });
                    let button = ui
                        .add(egui::Button::new(label).frame_when_inactive(false))
                        .on_hover_text(format!("{}  ·  {shortcut}", view.label()));
                    if selected {
                        ui.painter().hline(
                            button.rect.x_range(),
                            button.rect.bottom() + 2.,
                            (2., p.accent),
                        );
                    }
                    if button.clicked() {
                        self.navigate(ui.ctx(), view);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let help = keys::hint(ui, keys::HELP, "Help and shortcuts");
                    if crate::ui::tool(ui, Icon::Info, "Help", &help, true, self.help_open)
                        .clicked()
                    {
                        self.help_open = !self.help_open;
                    }
                    let theme = crate::ui::tool(
                        ui,
                        Icon::Palette,
                        "Theme",
                        "Theme and density",
                        true,
                        false,
                    );
                    egui::Popup::menu(&theme).show(appearance);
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
                    let pending = self
                        .model
                        .snapshot
                        .durable
                        .queue
                        .iter()
                        .filter(|i| queue::pending(i))
                        .count();
                    let tools_missing = self.model.tools.blocking_summary().is_some();
                    let (color, status) = match self.model.health {
                        Health::Ready if self.model.session != SessionState::Idle => {
                            (p.active, "Running")
                        }
                        Health::Ready if tools_missing => (p.warning, "Tool setup required"),
                        Health::Ready => (p.success, "Ready"),
                        Health::Starting => (p.muted, "Starting"),
                        Health::Reconnecting => (p.warning, "Reconnecting"),
                        Health::Fatal(_) | Health::Degraded(_) => (p.danger, "Unavailable"),
                    };
                    ui.add(Icon::Circle.size(12.).color(color));
                    ui.colored_label(color, status);
                    if self.model.session != SessionState::Idle {
                        let mut runs = self.model.snapshot.durable.active_run_ids();
                        let first = runs.next();
                        let active = usize::from(first.is_some()) + runs.count();
                        let mut label = match (&self.model.session, active) {
                            (SessionState::StopAfterCurrent, 2..) => {
                                format!("Finishing {active} jobs")
                            }
                            (SessionState::StopAfterCurrent, _) => {
                                "Finishing current file".to_owned()
                            }
                            (SessionState::ForceStopping, _) => "Stopping".to_owned(),
                            (_, 2..) => format!("{active} active jobs"),
                            _ => "Preparing".to_owned(),
                        };
                        if active == 1
                            && let Some(data) = first.and_then(|id| self.model.telemetry.get(&id))
                        {
                            if self.model.session == SessionState::Running {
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
                        && matches!(self.model.health, Health::Ready)
                        && ui.link("Configure tools").clicked()
                    {
                        self.navigate(ui.ctx(), View::Settings);
                        self.settings.open_tools();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.link(format!("Queue  ·  {pending} pending")).clicked() {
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
                        for (view, _, shortcut) in NAV {
                            ui.monospace(shortcut);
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
                .show(ui.ctx(), crate::ui::gallery);
        }
    }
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
    use egui_kittest::{Harness, kittest::Queryable};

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
                for (view, key, _) in NAV {
                    let button = harness.get_by_role_and_label(egui::Role::Button, view.label());
                    let rect = button.rect();
                    assert!(rect.left() >= edge);
                    edge = rect.right();
                    harness.key_press_modifiers(Modifiers::COMMAND, key);
                    harness.run_steps(2);
                    assert!(harness.state().view == view);
                }
                let notices = harness.get_by_label("Notices (0)").rect();
                assert!(edge <= notices.left(), "{edge} vs {notices:?}");
                assert!(harness.get_by_label("Help").rect().right() <= 780.);
                harness.get_by_label("Theme").click();
                harness.run_steps(3);
                harness.get_by_label("Compact").click();
                harness.run_steps(3);
                assert!(Density::current(&harness.ctx) == Density::Compact);
                harness.key_press(Key::F1);
                harness.run_steps(2);
                assert!(harness.state().help_open);
            }
        }
    }
}

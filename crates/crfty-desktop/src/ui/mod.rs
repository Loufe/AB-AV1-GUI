use eframe::egui::{self, Key, Modifiers};
mod theme;

use eframe::egui::{Button, Response, RichText, Ui};
use fastframe_ui::Table;
pub(crate) use theme::{Density, palette};

pub(crate) fn primary(ui: &mut Ui, enabled: bool, label: impl Into<String>, tip: &str) -> Response {
    let button =
        Button::new(RichText::new(label.into()).strong().color(theme::ON_BRAND)).fill(theme::BRAND);
    ui.add_enabled(enabled, button)
        .on_hover_text(tip)
        .on_disabled_hover_text(tip)
}

pub(crate) fn secondary(
    ui: &mut Ui,
    enabled: bool,
    label: impl Into<String>,
    tip: &str,
) -> Response {
    ui.add_enabled(enabled, Button::new(label.into()))
        .on_hover_text(tip)
        .on_disabled_hover_text(tip)
}

pub(crate) fn section(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.heading(title);
    if !subtitle.is_empty() {
        ui.colored_label(palette(ui).muted, subtitle);
    }
    ui.add_space(ui.spacing().item_spacing.y);
}

pub(crate) fn table<'a>(ui: &Ui, table: Table<'a>) -> Table<'a> {
    let height = Density::current(ui.ctx()).row_height();
    table.row_height(height).header_height(height).stripe(true)
}

#[cfg(debug_assertions)]
pub(crate) fn gallery(ui: &mut Ui) {
    let p = palette(ui);
    section(
        ui,
        "Actions",
        "Use Theme to compare both palettes and densities.",
    );
    ui.horizontal(|ui| {
        primary(ui, true, "Start queue", "Primary action");
        secondary(ui, true, "Add files…", "Secondary action");
        secondary(ui, false, "Retry", "Select a failed job to retry");
    });
    for (color, label) in [
        (p.muted, "Pending"),
        (p.active, "Encoding"),
        (p.success, "Completed"),
        (p.warning, "Stale"),
        (p.danger, "Failed"),
    ] {
        ui.colored_label(color, label);
    }
    ui.add(
        eframe::egui::ProgressBar::new(0.62)
            .fill(p.active)
            .show_percentage(),
    );
}
pub(crate) fn shortcut(ui: &egui::Ui, modifiers: Modifiers, key: Key) -> bool {
    ui.memory(|memory| memory.top_modal_layer().is_none())
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.input_mut(|input| {
            let Some(index) = input.events.iter().position(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: pressed,
                        pressed: true,
                        repeat: false,
                        modifiers: held,
                        ..
                    } if *pressed == key && held.matches_exact(modifiers)
                )
            }) else {
                return false;
            };
            input.events.remove(index);
            true
        })
}

pub(crate) fn icon(icon: fastframe_ui::Icon) -> egui::Atom<'static> {
    egui::Atom::paint(egui::Vec2::splat(16.), move |ui, args| {
        icon.paint(ui.painter(), args.rect, args.fallback_text_color);
    })
}

pub(crate) fn chevron() -> egui::Atom<'static> {
    icon(fastframe_ui::Icon::ChevronDown)
}

pub(crate) fn empty(ui: &mut Ui, symbol: fastframe_ui::Icon, title: &str, detail: &str) {
    let p = palette(ui);
    ui.add_space((ui.available_height() * 0.5 - 96.).max(0.));
    ui.vertical_centered(|ui| {
        ui.add(symbol.size(44.).color(p.accent));
        ui.add_space(ui.spacing().item_spacing.y);
        ui.heading(title);
        ui.colored_label(p.muted, detail);
        ui.add_space(ui.spacing().item_spacing.y);
    });
}

pub(crate) fn inspector(ui: &Ui) -> egui::Frame {
    egui::Frame::group(ui.style())
        .fill(palette(ui).surface)
        .outer_margin(egui::Margin {
            top: 8,
            ..Default::default()
        })
}

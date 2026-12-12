pub(crate) mod keys;
mod theme;

use eframe::egui::{self, Button, Response, RichText, Ui};
use fastframe_ui::Table;
pub(crate) use theme::{Density, metric_size, palette, report_style};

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

pub(crate) fn filter_field(
    ui: &mut Ui,
    id: egui::Id,
    text: &mut String,
    name: &str,
    hint: &str,
) -> bool {
    let find = keys::pressed(ui, keys::FIND);
    let response = ui
        .add(
            egui::TextEdit::singleline(text)
                .id(id)
                .desired_width(ui.spacing().interact_size.y * 8.5)
                .hint_text(keys::hint(ui, keys::FIND, hint)),
        )
        .accessible_name(name)
        .on_hover_text(keys::hint(ui, keys::FIND, hint));
    if find {
        response.request_focus();
    }
    if !text.is_empty()
        && tool(
            ui,
            fastframe_ui::Icon::X,
            "Clear filter",
            "Show all names",
            true,
            false,
        )
        .clicked()
    {
        text.clear();
        response.request_focus();
        return true;
    }
    response.changed()
}

pub(crate) fn section(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.heading(title);
    ui.colored_label(palette(ui).muted, subtitle);
}

pub(crate) fn table<'a>(ui: &Ui, table: Table<'a>) -> Table<'a> {
    let height = Density::current(ui.ctx()).row_height();
    table.row_height(height).header_height(height).stripe(true)
}

#[cfg(debug_assertions)]
pub(crate) fn gallery(ui: &mut Ui) {
    let p = palette(ui);
    ui.horizontal_wrapped(|ui| {
        section(
            ui,
            "Actions",
            "Use Theme to compare palettes and densities.",
        )
    });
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
pub(crate) fn icon(icon: fastframe_ui::Icon) -> egui::Atom<'static> {
    egui::Atom::paint(egui::Vec2::splat(16.), move |ui, args| {
        icon.paint(ui.painter(), args.rect, args.fallback_text_color);
    })
}

pub(crate) fn tool(
    ui: &mut Ui,
    symbol: fastframe_ui::Icon,
    name: &str,
    tip: &str,
    enabled: bool,
    selected: bool,
) -> Response {
    let side = ui.spacing().interact_size.y;
    let button = Button::new(icon(symbol))
        .min_size(egui::Vec2::splat(side))
        .frame_when_inactive(false)
        .selected(selected);
    let response = ui.add_enabled(enabled, button).accessible_name(name);
    if response.has_focus() && !response.hovered() && !egui::Popup::is_any_open(ui.ctx()) {
        response.show_tooltip_text(tip);
    }
    response.on_hover_text(tip).on_disabled_hover_text(tip)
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
            top: 4,
            ..Default::default()
        })
}

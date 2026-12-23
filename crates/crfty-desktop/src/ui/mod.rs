pub(crate) mod controls;
pub(crate) mod inspector;
pub(crate) mod keys;
pub(crate) mod landing;
pub(crate) mod pager;
pub(crate) mod theme;

use eframe::egui::{self, Button, Response, RichText, Ui};
use fastframe_ui::Table;
pub(crate) use theme::{Density, Palette, palette};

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

pub(crate) fn filter_width(ui: &Ui) -> f32 {
    ui.spacing().interact_size.y * 8.5
}

pub(crate) fn filter_field(
    ui: &mut Ui,
    id: egui::Id,
    text: &mut String,
    char_limit: usize,
    name: &str,
    hint: &str,
) -> bool {
    let find = keys::pressed(ui, keys::FIND);
    let response = ui
        .add(
            egui::TextEdit::singleline(text)
                .id(id)
                .char_limit(char_limit)
                .desired_width(filter_width(ui))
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
pub(crate) fn gallery(ui: &mut Ui, state: &mut fastframe_ui::TableState) {
    let p = palette(ui);
    ui.horizontal_wrapped(|ui| {
        section(
            ui,
            "Actions",
            "Use Theme to compare palettes and densities.",
        )
    });
    ui.horizontal_wrapped(|ui| {
        primary(ui, true, "Start queue", "Primary action");
        secondary(ui, true, "Add files…", "Secondary action");
        secondary(ui, false, "Retry", "Select a failed job to retry");
        controls::SplitButton {
            label: "Scan selected (2)",
            tip: "Scan selected files",
            primary: true,
            enabled: true,
            main_enabled: true,
            menu_label: "Scan options",
            menu_tip: "Choose scope",
        }
        .show(ui, |menu| {
            menu.item("Scan all (12)");
        });
    });
    let mut rows = GalleryRows([
        (p.muted, "Pending"),
        (p.active, "Encoding"),
        (p.success, "Completed"),
        (p.warning, "Stale"),
        (p.danger, "Failed"),
    ]);
    let columns = [fastframe_ui::Column::new("status", "Job status").fill()];
    table(ui, Table::new(state, &columns))
        .id_salt("gallery-status")
        .accessibility_label("Sample job states")
        .max_height(Density::current(ui.ctx()).row_height() * 6. + 2.)
        .show(ui, &mut rows);
    ui.add(
        eframe::egui::ProgressBar::new(0.62)
            .fill(p.active)
            .show_percentage(),
    );
}

#[cfg(debug_assertions)]
struct GalleryRows([(egui::Color32, &'static str); 5]);

#[cfg(debug_assertions)]
impl fastframe_ui::TableDelegate for GalleryRows {
    fn row_count(&self) -> usize {
        self.0.len()
    }
    fn row_key(&self, row: usize) -> u64 {
        row as u64
    }
    fn row_label(&self, row: usize) -> Option<String> {
        self.0.get(row).map(|(_, label)| (*label).to_owned())
    }
    fn cell(&mut self, ui: &mut Ui, cell: &fastframe_ui::TableCell<'_>) {
        if let Some((color, label)) = self.0.get(cell.row) {
            cell.label(ui, RichText::new(*label).color(*color));
        }
    }
}

pub(crate) fn icon(icon: fastframe_ui::Icon) -> egui::Atom<'static> {
    egui::Atom::paint(egui::Vec2::splat(theme::ICON_SIZE), move |ui, args| {
        icon.paint(ui.painter(), args.rect, args.fallback_text_color);
    })
}

pub(crate) fn tool_width(ui: &Ui) -> f32 {
    ui.spacing()
        .interact_size
        .y
        .max(theme::ICON_SIZE + 2. * ui.spacing().button_padding.x)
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
        ui.add(symbol.size(theme::EMPTY_ICON_SIZE).color(p.accent));
        ui.add_space(ui.spacing().item_spacing.y);
        ui.heading(title);
        ui.colored_label(p.muted, detail);
        ui.add_space(ui.spacing().item_spacing.y);
    });
}

#[cfg(test)]
pub(crate) fn preview_sizes() -> impl Iterator<Item = (f32, f32, f32)> {
    let sizes = [
        (780., 520., 1.),
        (1280., 720., 1.),
        (1920., 1080., 1.),
        (3440., 1440., 1.),
        (3840., 2160., 1.),
        (1920., 1080., 2.),
    ];
    sizes.into_iter().chain(sizes.into_iter().rev())
}

#[cfg(test)]
pub(crate) fn check_controls<T>(harness: &mut egui_kittest::Harness<'_, T>, labels: &[&str]) {
    use egui_kittest::kittest::Queryable;
    for theme in [egui::Theme::Light, egui::Theme::Dark] {
        harness.ctx.set_theme(theme);
        for density in [crate::ui::Density::Compact, crate::ui::Density::Standard] {
            density.apply(&harness.ctx);
            for (width, height, scale) in preview_sizes() {
                harness
                    .set_pixels_per_point(scale)
                    .set_size(egui::vec2(width, height));
                harness.run_steps(2);
                for &label in labels {
                    let rect = harness.get_by_label(label).rect();
                    assert!(
                        rect.left() >= 0.
                            && rect.right() <= width
                            && rect.top() >= 0.
                            && rect.bottom() <= height,
                        "{label} {rect:?}"
                    );
                }
            }
        }
    }
}

/// The text a screen reader finds in a table cell. Cells are labels laid out
/// under the row and column header nodes rather than their children, so the
/// cell is the label whose centre lies in both.
#[cfg(test)]
pub(crate) fn cell_text<T>(
    harness: &egui_kittest::Harness<'_, T>,
    row: &str,
    column: &str,
) -> Option<String> {
    use egui_kittest::kittest::{NodeT, Queryable};
    let row = harness.get_by_role_and_label(egui::Role::Row, row).rect();
    let column = harness
        .get_by_role_and_label(egui::Role::ColumnHeader, column)
        .rect();
    harness
        .query_all_by_role(egui::Role::Label)
        .find(|node| {
            let centre = node.rect().center();
            row.y_range().contains(centre.y) && column.x_range().contains(centre.x)
        })
        .and_then(|node| node.accesskit_node().value().map(|value| value.to_string()))
}

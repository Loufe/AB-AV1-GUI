//! Where keyboard focus goes when a shortcut changes the view.
//!
//! A landing puts focus on the view's heading, and a table with rows takes it
//! from there. The heading holding focus is the whole record of an unfinished
//! landing, so focusing anything else or leaving the view ends it.

use eframe::egui::{self, Response, RichText, Sense, Ui, WidgetAtom, WidgetInfo};

use super::palette;
use crate::app::View;

fn heading_id(view: View) -> egui::Id {
    egui::Id::unique(("view-heading", view))
}

fn heading_focused(ui: &Ui, view: View) -> bool {
    ui.memory(|memory| memory.has_focus(heading_id(view)))
}

/// Call before rendering `view`, which must show its [`heading`].
pub(crate) fn begin(ui: &Ui, view: View) {
    ui.memory_mut(|memory| memory.request_focus(heading_id(view)));
}

/// The heading is out of the Tab order unless a landing left focus on it. Its
/// ID is fixed because messages above it can appear while it holds focus.
pub(crate) fn heading(ui: &mut Ui, view: View, title: &str) {
    let mut text = RichText::new(title).heading();
    let mut sense = Sense::hover();
    if heading_focused(ui, view) {
        text = text.underline();
        sense = Sense::focusable_noninteractive();
    }
    WidgetAtom::new(text)
        .id(heading_id(view))
        .sense(sense)
        .selectable(true)
        .show(ui)
        .widget_info(|| WidgetInfo::labeled(egui::Role::Label, ui.is_enabled(), title));
}

pub(crate) fn section(ui: &mut Ui, view: View, title: &str, subtitle: &str) {
    heading(ui, view, title);
    ui.colored_label(palette(ui).muted, subtitle);
}

/// Call after rendering a table that has rows.
pub(crate) fn finish(ui: &Ui, view: View, table: &Response) {
    if heading_focused(ui, view) {
        table.request_focus();
        // The table claims the arrow keys on the next frame. Rows can arrive
        // without input, so nothing else is certain to draw one.
        ui.ctx().request_repaint();
    }
}

/// The role and name a screen reader reports for the focused control. Text
/// labels carry their name as a value.
#[cfg(test)]
pub(crate) fn focused<T>(harness: &egui_kittest::Harness<'_, T>) -> Option<(egui::Role, String)> {
    use egui_kittest::kittest::{NodeT, Queryable};
    let node = harness.query_by(|node| node.is_focused())?;
    let node = node.accesskit_node();
    let name = node.label().or_else(|| node.value())?;
    Some((node.role(), name.to_string()))
}

#[cfg(test)]
pub(crate) fn shortcut<T>(harness: &mut egui_kittest::Harness<'_, T>, key: egui::Key) {
    harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
    harness.run_steps(3);
}

#[cfg(test)]
pub(crate) fn assert_focused<T>(
    harness: &egui_kittest::Harness<'_, T>,
    role: egui::Role,
    name: &str,
) {
    assert_eq!(focused(harness), Some((role, name.to_owned())));
}

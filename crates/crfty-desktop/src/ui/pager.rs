//! Offset pages and opaque History cursors share controls. Only the data
//! source knows whether there is a continuation and how to request it.

use std::ops::Range;

use crfty_core::DISPLAY_PAGE_SIZE;
use eframe::egui;
use fastframe_ui::Icon;

use super::{palette, tool};

pub(crate) enum Step {
    Previous,
    Next,
}

pub(crate) fn show(
    ui: &mut egui::Ui,
    ready: bool,
    rows: Range<u64>,
    total: u64,
    has_next: bool,
    suffix: &str,
) -> Option<Step> {
    let Range { start: offset, end } = rows;
    let mut step = None;
    if tool(
        ui,
        Icon::ChevronLeft,
        "Previous page",
        "Show the previous page",
        ready && offset > 0,
        false,
    )
    .clicked()
    {
        step = Some(Step::Previous);
    }
    if tool(
        ui,
        Icon::ChevronRight,
        "Next page",
        "Show the next page",
        ready && has_next,
        false,
    )
    .clicked()
    {
        step = Some(Step::Next);
    }
    let start = offset.saturating_add(1).min(end);
    ui.colored_label(
        palette(ui).muted,
        format!("{start}–{end} of {total}{suffix}"),
    );
    step
}

pub(crate) fn offset(ui: &mut egui::Ui, offset: u64, total: u64, ready: bool) -> Option<u64> {
    if offset == 0 && total <= DISPLAY_PAGE_SIZE {
        return None;
    }
    let end = offset.saturating_add(DISPLAY_PAGE_SIZE).min(total);
    match show(ui, ready, offset..end, total, end < total, "")? {
        Step::Previous => Some(offset.saturating_sub(DISPLAY_PAGE_SIZE)),
        Step::Next => Some(end),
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
    fn offset_pages_respect_readiness_and_the_last_short_page() {
        let total = DISPLAY_PAGE_SIZE + 1;
        let mut harness = Harness::builder().build_ui_state(
            |ui, (start, ready): &mut (u64, bool)| {
                ui.horizontal(|ui| {
                    if let Some(next) = offset(ui, *start, total, *ready) {
                        *start = next;
                    }
                });
            },
            (0, false),
        );
        let role = egui::Role::Button;
        assert!(
            harness
                .get_by_role_and_label(role, "Next page")
                .accesskit_node()
                .is_disabled()
        );
        harness.state_mut().1 = true;
        harness.run();
        assert!(
            harness
                .get_by_role_and_label(role, "Previous page")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_role_and_label(role, "Next page").click();
        harness.run();
        assert_eq!(harness.state().0, DISPLAY_PAGE_SIZE);
        harness.get_by_label(&format!("{total}–{total} of {total}"));
        assert!(
            harness
                .get_by_role_and_label(role, "Next page")
                .accesskit_node()
                .is_disabled()
        );
        harness.get_by_role_and_label(role, "Previous page").click();
        harness.run();
        assert_eq!(harness.state().0, 0);
    }
}

use eframe::egui::{self, Panel, Ui, UiBuilder};

use super::palette;

/// Fastframe scrolls on a key press, before the inspector can shrink the
/// table. A live update can also move a focused row without a key press.
pub(crate) fn reveal_cursor<R>(
    ui: &Ui,
    table: &fastframe_ui::TableResponse,
    cursor: Option<u64>,
    rows: &[R],
    key: impl Fn(&R) -> u64,
) {
    let Some(cursor) = cursor.filter(|_| table.response.has_focus()) else {
        return;
    };
    let id = table.response.id.with("inspector-cursor");
    let height = table.response.rect.height();
    let previous = ui.data(|data| data.get_temp::<(usize, f32)>(id));
    let index = previous
        .map(|(index, _)| index)
        .filter(|&index| rows.get(index).map(&key) == Some(cursor))
        .or_else(|| rows.iter().position(|row| key(row) == cursor));
    if let Some(index) = index
        && previous != Some((index, height))
    {
        ui.data_mut(|data| data.insert_temp(id, (index, height)));
        if !table.selection_changed {
            table.scroll_to_row(ui, index, None);
        }
    }
}

pub(crate) fn show(
    ui: &mut Ui,
    name: &'static str,
    table_width: f32,
    default_rows: f32,
    contents: impl FnOnce(&mut Ui),
) {
    let available = ui.available_size();
    let em = egui::TextStyle::Body.resolve(ui.style()).size;
    let min_width = 24. * em;
    let room = available.x - table_width;
    let gap = ui.spacing().item_spacing.y.round() as i8;
    let (panel, margin) = if room >= min_width {
        (
            Panel::right((name, "right"))
                .default_size((available.x * 0.3).min(36. * em))
                .size_range(min_width..=room),
            egui::Margin {
                left: gap,
                ..Default::default()
            },
        )
    } else {
        let row = ui.spacing().interact_size.y;
        let max_height = available.y * 0.5;
        (
            Panel::bottom((name, "bottom"))
                .default_size(default_rows * row)
                .size_range((row * 2.).min(max_height)..=max_height),
            egui::Margin {
                top: gap,
                ..Default::default()
            },
        )
    };
    let frame = egui::Frame::group(ui.style())
        .fill(palette(ui).surface)
        .outer_margin(margin);
    // Panel dimensions are independent. Focus, scroll and edits belong to the same contents.
    let scope = ui.make_persistent_id(("inspector", name));
    panel.resizable(true).frame(frame).show(ui, |ui| {
        ui.take_available_space();
        ui.scope_builder(UiBuilder::new().scope_id(scope), contents);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn moving_details_preserves_focus_and_keeps_the_table_usable() {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, state: &mut (egui::Vec2, egui::Id)| {
                    show(ui, "test", 900., 4., |ui| {
                        state.1 = ui.button("Open source").id;
                    });
                    state.0 = ui.available_size();
                },
                (egui::Vec2::ZERO, egui::Id::NULL),
            );
        harness.get_by_label("Open source").focus();
        harness.run_steps(3);
        let (narrow, focus) = *harness.state();
        assert!(narrow.x > 700. && narrow.y < 450.);
        for width in [1920., 1280., 780.] {
            harness.set_size(egui::vec2(width, 520.));
            harness.run_steps(3);
            let (remaining, id) = *harness.state();
            assert_eq!(focus, id);
            assert!(harness.ctx.memory(|memory| memory.has_focus(focus)));
            if width == 780. {
                assert_eq!(remaining, narrow);
            } else {
                assert!(remaining.x >= 900. && remaining.x <= width - 300.);
                assert!(remaining.y > narrow.y);
            }
        }
    }
}

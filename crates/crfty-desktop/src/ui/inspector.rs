use eframe::egui::{self, Panel, Ui, UiBuilder};

use super::palette;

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

use eframe::egui::{self, Ui};
use fastframe_ui::{Button, DropdownButton, Menu, MenuUi, Size};

pub(crate) struct SplitButton<'a> {
    pub label: &'a str,
    pub tip: &'a str,
    pub primary: bool,
    pub enabled: bool,
    pub main_enabled: bool,
    pub menu_label: &'a str,
    pub menu_tip: &'a str,
}

impl SplitButton<'_> {
    /// Returns true only for the default action. Menu choices are handled in `options`.
    pub(crate) fn show(self, ui: &mut Ui, options: impl FnOnce(&mut MenuUi<'_>)) -> bool {
        // Reserve the label and square caret together so wrapping and right-aligned
        // toolbars place the same left-to-right control as a unit.
        let controls = fastframe_ui::tokens(ui.ctx()).shape.controls;
        let size = Size::Medium;
        let height = controls.heights[size];
        let label = egui::WidgetText::from(self.label).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontId::proportional(controls.text_sizes[size]),
        );
        let width = (label.size().x + 2.0 * controls.paddings[size]).ceil() + height;
        let button = if self.primary {
            Button::primary(label)
        } else {
            Button::new(label)
        };
        let menu_id = ui.make_persistent_id(self.menu_label);
        let split = DropdownButton::split(button.size(size).disabled(!self.main_enabled))
            .menu(Menu::new().id(menu_id))
            .menu_label(self.menu_label)
            .disabled(!self.enabled);
        let shown = ui
            .allocate_ui_with_layout(
                egui::vec2(width, height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    split.show(ui, |menu| {
                        if self.enabled {
                            options(menu);
                        } else {
                            menu.close();
                        }
                    })
                },
            )
            .inner;
        let clicked = shown.clicked();
        shown
            .response
            .on_hover_text(self.tip)
            .on_disabled_hover_text(self.tip);
        if shown.caret.has_focus() && !shown.caret.hovered() && !egui::Popup::is_any_open(ui.ctx())
        {
            shown.caret.show_tooltip_text(self.menu_tip);
        }
        shown
            .caret
            .on_hover_text(self.menu_tip)
            .on_disabled_hover_text(self.menu_tip);
        clicked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Density;
    use egui_kittest::{Harness, kittest::Queryable};

    #[test]
    fn split_actions_wrap_together_and_keep_the_caret_on_the_right() {
        for right_aligned in [false, true] {
            let mut harness = Harness::builder()
                .with_size(egui::vec2(300., 150.))
                .build_ui(|ui| {
                    let layout = if right_aligned {
                        egui::Layout::right_to_left(egui::Align::Center)
                    } else {
                        egui::Layout::left_to_right(egui::Align::Center).with_main_wrap(true)
                    };
                    ui.with_layout(layout, |ui| {
                        if !right_aligned {
                            ui.add_space(240.);
                        }
                        SplitButton {
                            label: "Finishing jobs",
                            tip: "Finish assigned jobs",
                            primary: false,
                            enabled: true,
                            main_enabled: false,
                            menu_label: "Stop options",
                            menu_tip: "Interrupt active jobs",
                        }
                        .show(ui, |menu| {
                            menu.item("Force stop…");
                        });
                    });
                });
            for density in [Density::Standard, Density::Compact] {
                density.apply(&harness.ctx);
                harness.run_steps(3);
                let main = harness.get_by_label("Finishing jobs").rect();
                let caret = harness.get_by_label("Stop options").rect();
                assert_eq!(main.right(), caret.left());
                assert_eq!(main.y_range(), caret.y_range());
                assert!(main.left() >= 0. && caret.right() <= 300.);
                if right_aligned {
                    assert!(caret.right() > 270.);
                } else {
                    assert!(main.left() < 30.);
                }
            }
            harness.get_by_label("Stop options").focus();
            harness.run_steps(3);
            harness.key_press(egui::Key::ArrowDown);
            harness.run_steps(4);
            harness.get_by_label("Force stop…");
            harness.key_press(egui::Key::Escape);
            harness.run_steps(3);
            assert!(harness.query_by_label("Force stop…").is_none());
        }
    }
}

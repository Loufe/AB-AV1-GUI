use eframe::egui::{self, Key, KeyboardShortcut as Binding, Modifiers};

pub(crate) const QUEUE: Binding = Binding::new(Modifiers::COMMAND, Key::Num1);
pub(crate) const ANALYSIS: Binding = Binding::new(Modifiers::COMMAND, Key::Num2);
pub(crate) const HISTORY: Binding = Binding::new(Modifiers::COMMAND, Key::Num3);
pub(crate) const STATISTICS: Binding = Binding::new(Modifiers::COMMAND, Key::Num4);
pub(crate) const SETTINGS: Binding = Binding::new(Modifiers::COMMAND, Key::Num5);
pub(crate) const FILES: Binding = Binding::new(Modifiers::COMMAND, Key::O);
pub(crate) const FOLDERS: Binding = Binding::new(Modifiers::COMMAND.plus(Modifiers::SHIFT), Key::O);
pub(crate) const START: Binding = Binding::new(Modifiers::COMMAND, Key::Enter);
pub(crate) const UP: Binding = Binding::new(Modifiers::ALT, Key::ArrowUp);
pub(crate) const DOWN: Binding = Binding::new(Modifiers::ALT, Key::ArrowDown);
pub(crate) const REMOVE: Binding = Binding::new(Modifiers::NONE, Key::Delete);
pub(crate) const FIND: Binding = Binding::new(Modifiers::COMMAND, Key::F);
pub(crate) const HELP: Binding = Binding::new(Modifiers::NONE, Key::F1);
pub(crate) const QUIT: Binding = Binding::new(Modifiers::COMMAND, Key::Q);

pub(crate) fn hint(ui: &egui::Ui, binding: Binding, description: &str) -> String {
    format!("{description}  ·  {}", ui.ctx().format_shortcut(&binding))
}
pub(crate) fn pressed(ui: &egui::Ui, binding: Binding) -> bool {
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
                    } if *pressed == binding.logical_key && held.matches_exact(binding.modifiers)
                )
            }) else {
                return false;
            };
            input.events.remove(index);
            true
        })
}

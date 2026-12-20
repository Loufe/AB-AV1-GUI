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

fn shortcuts_available(ui: &egui::Ui) -> bool {
    ui.memory(|memory| memory.top_modal_layer().is_none()) && !egui::Popup::is_any_open(ui.ctx())
}

pub(crate) fn pressed(ui: &egui::Ui, binding: Binding) -> bool {
    shortcuts_available(ui) && take_press(ui, binding)
}

/// egui activates a focused button on Enter regardless of modifiers. Reserve
/// the queue shortcut before rendering any widgets, even when Start is blocked.
pub(crate) fn start_requested(ui: &egui::Ui) -> bool {
    take_press(ui, START) && shortcuts_available(ui)
}

fn take_press(ui: &egui::Ui, binding: Binding) -> bool {
    ui.input_mut(|input| {
        let mut pressed = false;
        input.events.retain(|event| {
            if let egui::Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } = event
                && *key == binding.logical_key
                && modifiers.matches_exact(binding.modifiers)
            {
                pressed |= !repeat;
                return false;
            }
            true
        });
        pressed
    })
}

#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod app;
mod display;
mod history;
mod queue;
mod runtime;
mod settings;
mod statistics;
mod ui;

use eframe::egui;

const APP_ID: &str = "io.github.loufe.crfty";

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("CRFty")
        .with_app_id(APP_ID)
        .with_inner_size([1190.0, 760.0])
        .with_min_inner_size([780.0, 520.0])
        .with_drag_and_drop(true);
    match eframe::icon_data::from_png_bytes(include_bytes!("../icons/icon.png")) {
        Ok(icon) => viewport = viewport.with_icon(icon),
        Err(error) => eprintln!("Failed to load the application icon: {error}"),
    }
    eframe::run_native(
        "CRFty",
        eframe::NativeOptions {
            viewport,
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        },
        Box::new(|creation| Ok(Box::new(app::Desktop::new(&creation.egui_ctx)))),
    )
}

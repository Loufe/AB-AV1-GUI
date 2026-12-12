#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod app;
mod display;
#[cfg(target_os = "linux")]
mod headless;
mod history;
mod queue;
mod runtime;
mod settings;
mod startup;
mod statistics;
mod ui;

use eframe::egui;

const APP_ID: &str = "io.github.loufe.crfty";

fn desktop() -> eframe::Result {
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

#[derive(Debug, PartialEq, Eq)]
enum LaunchMode {
    Desktop,
    #[cfg(target_os = "linux")]
    Headless,
}

fn launch_mode(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<LaunchMode, &'static str> {
    match (args.next(), args.next()) {
        (None, _) => Ok(LaunchMode::Desktop),
        #[cfg(target_os = "linux")]
        (Some(flag), None) if flag == "--headless" => Ok(LaunchMode::Headless),
        #[cfg(target_os = "linux")]
        _ => Err("Usage: crfty [--headless]"),
        #[cfg(not(target_os = "linux"))]
        _ => Err("Usage: crfty"),
    }
}

fn main() -> std::process::ExitCode {
    let result = match launch_mode(std::env::args_os().skip(1)) {
        Ok(LaunchMode::Desktop) => desktop()
            .map(|()| std::process::ExitCode::SUCCESS)
            .map_err(|error| error.to_string()),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::Headless) => headless::run(),
        Err(usage) => Err(usage.to_owned()),
    };
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("CRFty: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_no_arguments_selects_the_desktop() {
        assert_eq!(launch_mode(std::iter::empty()), Ok(LaunchMode::Desktop));
        assert!(launch_mode(["--unknown".into()].into_iter()).is_err());
        assert!(launch_mode(["--headless".into(), "--headless".into()].into_iter()).is_err());
    }

    #[test]
    fn headless_is_linux_only() {
        let mode = launch_mode(["--headless".into()].into_iter());
        #[cfg(target_os = "linux")]
        assert_eq!(mode, Ok(LaunchMode::Headless));
        #[cfg(not(target_os = "linux"))]
        assert!(mode.is_err());
    }
}

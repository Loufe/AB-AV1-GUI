#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod app;
mod display;
mod history;
mod queue;
mod remote;
mod runtime;
mod settings;
mod statistics;
mod ui;

use crfty_engine::startup::{APP_ID, app_cache_dir};
use eframe::egui;

fn desktop(
    controller: Option<(remote::Controller, String, bool)>,
) -> Result<std::process::ExitCode, String> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("CRFty")
        .with_app_id(APP_ID)
        .with_inner_size([1190.0, 760.0])
        .with_min_inner_size([780.0, 520.0])
        .with_drag_and_drop(controller.is_none());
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
        Box::new(move |creation| match controller {
            Some((controller, name, contribute)) => Ok(Box::new(remote::Window::new(
                &creation.egui_ctx,
                controller,
                name,
                contribute,
            ))),
            None => Ok(Box::new(app::Desktop::new(&creation.egui_ctx))),
        }),
    )
    .map(|()| std::process::ExitCode::SUCCESS)
    .map_err(|error| error.to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum LaunchMode {
    Desktop,
    Connect { name: String, contribute: bool },
}

fn launch_mode(
    mut args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<LaunchMode, &'static str> {
    let profile = |name: std::ffi::OsString| {
        name.into_string()
            .ok()
            .filter(|name| !name.is_empty() && !name.starts_with('-'))
            .ok_or("Expected a connection name")
    };
    match (args.next(), args.next(), args.next(), args.next()) {
        (None, None, None, None) => Ok(LaunchMode::Desktop),
        (Some(flag), Some(name), option, None)
            if flag == "--connect"
                && option
                    .as_deref()
                    .is_none_or(|value| value == "--contribute") =>
        {
            profile(name).map(|name| LaunchMode::Connect {
                name,
                contribute: option.is_some(),
            })
        }
        _ => Err("Usage: crfty [--connect PROFILE [--contribute]]"),
    }
}

fn main() -> std::process::ExitCode {
    let result = match launch_mode(std::env::args_os().skip(1)) {
        Ok(LaunchMode::Desktop) => desktop(None),
        Ok(LaunchMode::Connect { name, contribute }) => {
            init_controller_logging();
            remote::Controller::connect(&name)
                .inspect_err(|error| tracing::warn!(%error, "Controller connection failed"))
                .and_then(|client| desktop(Some((client, name, contribute))))
        }
        Err(usage) => Err(usage.to_owned()),
    };
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("CRFty: {error}");
            #[cfg(all(windows, not(debug_assertions)))]
            rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("CRFty could not start")
                .set_description(error)
                .show();
            std::process::ExitCode::FAILURE
        }
    }
}

fn init_controller_logging() {
    if let Some(path) = std::env::var_os("CRFTY_CONTROLLER_LOG_DIR") {
        let directory = std::path::PathBuf::from(path);
        if directory.is_absolute() {
            crfty_engine::logging::init_masked(&directory);
            return;
        }
        eprintln!("CRFTY_CONTROLLER_LOG_DIR must be absolute. Using the default log directory.");
    }
    if let Some(cache) = app_cache_dir() {
        crfty_engine::logging::init_masked(&cache.join("controller").join("logs"));
    } else {
        eprintln!("No user cache directory for controller logs.");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_no_arguments_selects_the_desktop() {
        assert_eq!(launch_mode(std::iter::empty()), Ok(LaunchMode::Desktop));
        assert!(launch_mode(["--unknown".into()].into_iter()).is_err());
    }

    #[test]
    fn remote_modes_require_exact_arguments() {
        let parse = |args: &[&str]| launch_mode(args.iter().map(std::ffi::OsString::from));
        assert_eq!(
            parse(&["--connect", "home"]),
            Ok(LaunchMode::Connect {
                name: "home".into(),
                contribute: false,
            })
        );
        assert_eq!(
            parse(&["--connect", "home", "--contribute"]),
            Ok(LaunchMode::Connect {
                name: "home".into(),
                contribute: true,
            })
        );
        for args in [
            &["--connect"][..],
            &["--connect", ""],
            &["--connect", "--serve"],
            &["--serve"],
            &["--headless"],
            &["--confirm-worker-stopped", "5"],
            &["--connect", "home", "--serve"],
            &["--contribute"],
            &["--connect", "--contribute"],
            &["--worker", "home"],
            &["--connect", "home", "--contribute", "--serve"],
            &["--connect", "home", "--contribute", "--contribute"],
        ] {
            assert!(parse(args).is_err());
        }
    }
}

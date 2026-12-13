#![forbid(unsafe_code)]
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analysis;
mod app;
mod display;
#[cfg(target_os = "linux")]
mod headless;
mod history;
mod queue;
mod remote;
mod runtime;
mod settings;
mod startup;
mod statistics;
mod ui;

use eframe::egui;

const APP_ID: &str = "io.github.loufe.crfty";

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
    Connect {
        name: String,
        contribute: bool,
    },
    Worker(String),
    #[cfg(target_os = "linux")]
    Serve,
    #[cfg(target_os = "linux")]
    Headless,
    #[cfg(target_os = "linux")]
    ConfirmStopped(crfty_core::RunId),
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
        #[cfg(target_os = "linux")]
        (Some(flag), None, None, None) if flag == "--serve" => Ok(LaunchMode::Serve),
        (Some(flag), Some(name), None, None) if flag == "--worker" => {
            profile(name).map(LaunchMode::Worker)
        }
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
        #[cfg(target_os = "linux")]
        (Some(flag), None, None, None) if flag == "--headless" => Ok(LaunchMode::Headless),
        #[cfg(target_os = "linux")]
        (Some(flag), Some(run), None, None) if flag == "--confirm-worker-stopped" => run
            .to_str()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|id| *id > 0)
            .map(|id| LaunchMode::ConfirmStopped(crfty_core::RunId(id)))
            .ok_or("Expected a positive run ID"),
        #[cfg(target_os = "linux")]
        _ => Err(
            "Usage: crfty [--headless | --serve | --worker PROFILE | --connect PROFILE [--contribute] | --confirm-worker-stopped RUN]",
        ),
        #[cfg(not(target_os = "linux"))]
        _ => Err("Usage: crfty [--worker PROFILE | --connect PROFILE [--contribute]]"),
    }
}

fn main() -> std::process::ExitCode {
    let result = match launch_mode(std::env::args_os().skip(1)) {
        Ok(LaunchMode::Desktop) => desktop(None),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::Headless) => headless::run(),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::Serve) => headless::serve(),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::ConfirmStopped(run)) => headless::confirm_stopped(run),
        Ok(LaunchMode::Worker(name)) => {
            return match startup::worker(&name) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!(%error, "Worker stopped");
                    eprintln!("CRFty worker: {error}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
        Ok(LaunchMode::Connect { name, contribute }) => {
            startup::init_controller_logging();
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
        assert_eq!(
            parse(&["--worker", "home"]),
            Ok(LaunchMode::Worker("home".into()))
        );
        for args in [
            &["--worker"][..],
            &["--worker", "--connect"],
            &["--worker", "home", "--serve"],
            &["--connect"][..],
            &["--connect", ""],
            &["--connect", "--serve"],
            &["--serve", "home"],
            &["--serve", "--headless"],
            &["--connect", "home", "--serve"],
            &["--contribute"],
            &["--connect", "--contribute"],
            &["--worker", "home", "--contribute"],
            &["--connect", "home", "--contribute", "--serve"],
            &["--connect", "home", "--contribute", "--contribute"],
        ] {
            assert!(parse(args).is_err());
        }
        #[cfg(target_os = "linux")]
        {
            assert_eq!(parse(&["--serve"]), Ok(LaunchMode::Serve));
            assert!(parse(&["--confirm-worker-stopped", "0"]).is_err());
            assert_eq!(
                parse(&["--confirm-worker-stopped", "5"]),
                Ok(LaunchMode::ConfirmStopped(crfty_core::RunId(5)))
            );
        }
        #[cfg(not(target_os = "linux"))]
        assert!(parse(&["--serve"]).is_err());
    }
}

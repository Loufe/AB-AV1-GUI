#![forbid(unsafe_code)]

use std::{ffi::OsString, process::ExitCode};

#[cfg(target_os = "linux")]
mod headless;
mod worker;

#[derive(Debug, PartialEq, Eq)]
enum LaunchMode {
    Worker(String),
    ResetJournal,
    #[cfg(target_os = "linux")]
    Serve,
    #[cfg(target_os = "linux")]
    Headless,
    #[cfg(target_os = "linux")]
    ConfirmStopped(crfty_core::RunId),
}

fn launch_mode(mut args: impl Iterator<Item = OsString>) -> Result<LaunchMode, &'static str> {
    match (args.next(), args.next(), args.next()) {
        (Some(flag), None, None) if flag == "--reset-journal" => Ok(LaunchMode::ResetJournal),
        (Some(flag), Some(name), None) if flag == "--worker" => name
            .into_string()
            .ok()
            .filter(|name| !name.is_empty() && !name.starts_with('-'))
            .map(LaunchMode::Worker)
            .ok_or("Expected a connection name"),
        #[cfg(target_os = "linux")]
        (Some(flag), None, None) if flag == "--serve" => Ok(LaunchMode::Serve),
        #[cfg(target_os = "linux")]
        (Some(flag), None, None) if flag == "--headless" => Ok(LaunchMode::Headless),
        #[cfg(target_os = "linux")]
        (Some(flag), Some(run), None) if flag == "--confirm-worker-stopped" => run
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|id| *id > 0)
            .map(|id| LaunchMode::ConfirmStopped(crfty_core::RunId(id)))
            .ok_or("Expected a positive run ID"),
        #[cfg(target_os = "linux")]
        _ => Err(
            "Usage: crfty-cli --reset-journal | --headless | --serve | --worker PROFILE | --confirm-worker-stopped RUN",
        ),
        #[cfg(not(target_os = "linux"))]
        _ => Err("Usage: crfty-cli --reset-journal | --worker PROFILE"),
    }
}

fn confirm_reset(reason: &str) -> Result<bool, String> {
    eprintln!("{reason}");
    eprintln!(
        "Stop all workers first. Reset permanently discards the queue, saved analyses, verdicts and recovery references."
    );
    eprintln!(
        "History and media stay unchanged. Staged files may remain on disk and completed outputs may be missing from History."
    );
    eprintln!("Type RESET to discard queue data. Any other input cancels.");
    let mut reply = String::new();
    std::io::stdin()
        .read_line(&mut reply)
        .map_err(|error| format!("Could not read confirmation: {error}"))?;
    Ok(reply.trim_end_matches(['\r', '\n']) == "RESET")
}

fn main() -> ExitCode {
    let result = match launch_mode(std::env::args_os().skip(1)) {
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::Headless) => headless::run(),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::Serve) => headless::serve(),
        #[cfg(target_os = "linux")]
        Ok(LaunchMode::ConfirmStopped(run)) => headless::confirm_stopped(run),
        Ok(LaunchMode::ResetJournal) => {
            crfty_engine::startup::reset_unavailable_journal(confirm_reset).map(|()| {
                eprintln!("Queue data reset. Start CRFty to use the queue.");
                ExitCode::SUCCESS
            })
        }
        Ok(LaunchMode::Worker(name)) => worker::run(&name)
            .inspect_err(|error| tracing::error!(%error, "Worker stopped"))
            .map(|()| ExitCode::SUCCESS),
        Err(usage) => Err(usage.to_owned()),
    };
    match result {
        Ok(status) => status,
        Err(error) => {
            eprintln!("CRFty: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<LaunchMode, &'static str> {
        launch_mode(args.iter().map(OsString::from))
    }

    #[test]
    fn reset_is_an_exclusive_mode() {
        assert_eq!(parse(&["--reset-journal"]), Ok(LaunchMode::ResetJournal));
        assert!(parse(&["--reset-journal", "--serve"]).is_err());
        assert!(parse(&["--reset-journal", "RESET"]).is_err());
    }

    #[test]
    fn worker_requires_exact_arguments() {
        assert_eq!(
            parse(&["--worker", "home"]),
            Ok(LaunchMode::Worker("home".into()))
        );
        for args in [
            &[][..],
            &["--worker"],
            &["--worker", ""],
            &["--worker", "--connect"],
            &["--worker", "home", "--serve"],
            &["--worker", "home", "--contribute"],
            &["--connect", "home"],
        ] {
            assert!(parse(args).is_err());
        }
    }

    #[test]
    fn local_engine_modes_are_linux_only() {
        let headless = parse(&["--headless"]);
        let serve = parse(&["--serve"]);
        let confirm = parse(&["--confirm-worker-stopped", "5"]);
        #[cfg(target_os = "linux")]
        {
            assert_eq!(headless, Ok(LaunchMode::Headless));
            assert_eq!(serve, Ok(LaunchMode::Serve));
            assert_eq!(
                confirm,
                Ok(LaunchMode::ConfirmStopped(crfty_core::RunId(5)))
            );
            assert!(parse(&["--confirm-worker-stopped", "0"]).is_err());
            assert!(parse(&["--serve", "--headless"]).is_err());
        }
        #[cfg(not(target_os = "linux"))]
        assert!(headless.is_err() && serve.is_err() && confirm.is_err());
    }
}

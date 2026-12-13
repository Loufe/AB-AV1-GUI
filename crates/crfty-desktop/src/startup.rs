#[cfg(target_os = "linux")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize},
};
use std::{ffi::OsStr, path::PathBuf};

use crfty_core::ExecutionSettings;
use crfty_engine::{
    coordinator::{
        EngineConfig, EngineOptions, EngineRuntime, LocalSlots, SleepPolicy, ToolsConfig,
    },
    job::CancellationSource,
    tools::discovery::DiscoveryEnvironment,
};
use crfty_network::{Client, Profile, WorkerLifecycle};

pub(crate) fn start_engine(
    sleep: SleepPolicy,
    options: EngineOptions,
    wake: impl Fn() + Send + 'static,
) -> Result<EngineRuntime, String> {
    let options = EngineOptions {
        local_slots: local_slots(std::env::var_os("CRFTY_LOCAL_SLOTS").as_deref())?,
        ..options
    };
    let data_dir = match std::env::var_os("CRFTY_DATA_DIR") {
        Some(path) => PathBuf::from(path),
        None => directories::BaseDirs::new()
            .ok_or("No application data directory")?
            .data_dir()
            .join(crate::APP_ID),
    };
    if !data_dir.is_absolute() {
        return Err("The CRFTY_DATA_DIR override must be an absolute path".to_owned());
    }
    std::fs::create_dir_all(&data_dir)
        .map_err(|error| format!("Could not create application data directory: {error}"))?;
    let log_dir = data_dir.join("logs");
    EngineRuntime::start_with_options(
        EngineConfig {
            config_path: data_dir.join("config.json"),
            data_dir,
            tools: ToolsConfig::Discover(DiscoveryEnvironment::from_process()),
            execution: ExecutionSettings::default(),
        },
        Some(&log_dir),
        sleep,
        options,
        wake,
    )
    .map_err(|error| error.to_string())
}

fn local_slots(value: Option<&OsStr>) -> Result<LocalSlots, &'static str> {
    match value {
        None => Ok(LocalSlots::One),
        Some(value) if value == "1" => Ok(LocalSlots::One),
        Some(value) if value == "2" => Ok(LocalSlots::Two),
        Some(_) => Err("CRFTY_LOCAL_SLOTS must be 1 or 2"),
    }
}

pub(crate) fn init_controller_logging() {
    if let Some(path) = std::env::var_os("CRFTY_CONTROLLER_LOG_DIR") {
        let directory = PathBuf::from(path);
        if directory.is_absolute() {
            crfty_engine::logging::init_masked(&directory);
            return;
        }
        eprintln!("CRFTY_CONTROLLER_LOG_DIR must be absolute. Using the default log directory.");
    }
    if let Some(base) = directories::BaseDirs::new() {
        let directory = base
            .cache_dir()
            .join(crate::APP_ID)
            .join("controller")
            .join("logs");
        crfty_engine::logging::init_masked(&directory);
    } else {
        eprintln!("No user cache directory for controller logs.");
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn service_options(
    libraries: crfty_engine::libraries::Libraries,
) -> Result<(Arc<AtomicUsize>, EngineOptions), String> {
    use signal_hook::consts::{SIGINT, SIGTERM};

    let flag = Arc::new(AtomicUsize::new(0));
    let recovery = Arc::new(AtomicBool::new(false));
    for (signal, status) in [(SIGINT, 130), (SIGTERM, 143)] {
        signal_hook::flag::register(signal, Arc::clone(&recovery))
            .map_err(|error| format!("Could not register recovery cancellation: {error}"))?;
        signal_hook::flag::register_usize(signal, Arc::clone(&flag), status)
            .map_err(|error| format!("Could not register shutdown signal: {error}"))?;
    }
    Ok((
        flag,
        EngineOptions {
            libraries,
            recovery: crfty_engine::job::CancellationSource::from_flag(recovery),
            ..EngineOptions::default()
        },
    ))
}

fn worker_cache() -> Result<PathBuf, String> {
    directories::BaseDirs::new()
        .map(|base| base.cache_dir().join(crate::APP_ID).join("worker"))
        .ok_or_else(|| "No user cache directory".into())
}

pub(crate) fn run_contribution(
    name: &str,
    controller: Option<&Client>,
    lifecycle: WorkerLifecycle,
) -> Result<(), String> {
    let profile = Profile::load_worker(name)
        .map_err(|error| format!("Check the matching profile in the workers folder. {error}"))?;
    if controller.is_some_and(|client| !client.accepts_worker(&profile)) {
        return Err("Use the controller’s local tunnel port and a separate worker token.".into());
    }
    let scratch = match std::env::var_os("CRFTY_WORKER_SCRATCH") {
        Some(path) => PathBuf::from(path),
        None => {
            let base = worker_cache()?;
            std::fs::create_dir_all(&base).map_err(|_| "Cannot create worker cache")?;
            base
        }
    };
    crfty_network::run_worker(profile, &scratch, lifecycle)
}

pub(crate) fn worker(name: &str) -> Result<(), String> {
    crfty_engine::logging::init_masked(&worker_cache()?.join("logs"));
    #[cfg(target_os = "linux")]
    let stop = {
        use signal_hook::consts::{SIGINT, SIGTERM};
        let flag = Arc::new(AtomicBool::new(false));
        for signal in [SIGINT, SIGTERM] {
            signal_hook::flag::register(signal, flag.clone())
                .map_err(|_| "Cannot install worker shutdown handler")?;
        }
        CancellationSource::from_flag(flag)
    };
    #[cfg(not(target_os = "linux"))]
    let stop = CancellationSource::new();
    run_contribution(name, None, WorkerLifecycle::with_stop(stop))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_slots_default_to_one_and_require_an_exact_opt_in_for_two() {
        assert!(matches!(local_slots(None), Ok(LocalSlots::One)));
        assert!(matches!(
            local_slots(Some("1".as_ref())),
            Ok(LocalSlots::One)
        ));
        assert!(matches!(
            local_slots(Some("2".as_ref())),
            Ok(LocalSlots::Two)
        ));
        for value in ["", "0", "3", "two", "02", " 2", "2 "] {
            assert_eq!(
                local_slots(Some(value.as_ref())).err(),
                Some("CRFTY_LOCAL_SLOTS must be 1 or 2")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_slots_reject_non_unicode_values() {
        use std::os::unix::ffi::OsStrExt;

        assert!(local_slots(Some(OsStr::from_bytes(b"\xff"))).is_err());
    }
}

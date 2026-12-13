use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize},
};

use crfty_core::ExecutionSettings;
use crfty_engine::{
    coordinator::{EngineConfig, EngineOptions, EngineRuntime, SleepPolicy, ToolsConfig},
    tools::discovery::DiscoveryEnvironment,
};

pub(crate) fn start_engine(
    sleep: SleepPolicy,
    options: EngineOptions,
    wake: impl Fn() + Send + 'static,
) -> Result<EngineRuntime, String> {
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
        },
    ))
}

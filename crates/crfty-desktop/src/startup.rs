use std::path::PathBuf;

use crfty_core::ExecutionSettings;
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, SleepPolicy, ToolsConfig},
    tools::discovery::DiscoveryEnvironment,
};

pub(crate) fn start_engine(
    sleep: SleepPolicy,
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
        wake,
    )
    .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
pub(crate) fn shutdown_flag() -> Result<std::sync::Arc<std::sync::atomic::AtomicBool>, String> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use std::sync::{Arc, atomic::AtomicBool};

    let flag = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&flag))
            .map_err(|error| format!("Could not register shutdown signal: {error}"))?;
    }
    Ok(flag)
}

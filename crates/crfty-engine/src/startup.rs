//! Resolve the installed application's environment before starting a local engine.

use std::{ffi::OsStr, path::PathBuf};

use crate::{
    coordinator::{
        EngineConfig, EngineOptions, EngineRuntime, LocalSlots, SleepPolicy, ToolsConfig,
    },
    tools::discovery::DiscoveryEnvironment,
};
use crfty_core::ExecutionSettings;

pub const APP_ID: &str = "io.github.loufe.crfty";

pub fn app_cache_dir() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|base| base.cache_dir().join(APP_ID))
}

pub fn start_engine(
    sleep: SleepPolicy,
    options: EngineOptions,
    wake: impl Fn() + Send + 'static,
) -> Result<EngineRuntime, String> {
    let options = EngineOptions {
        local_slots: local_slots(std::env::var_os("CRFTY_LOCAL_SLOTS").as_deref())?,
        ..options
    };
    let data_dir = data_directory()?;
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

fn data_directory() -> Result<PathBuf, String> {
    let data_dir = match std::env::var_os("CRFTY_DATA_DIR") {
        Some(path) => PathBuf::from(path),
        None => directories::BaseDirs::new()
            .ok_or("No application data directory")?
            .data_dir()
            .join(APP_ID),
    };
    if !data_dir.is_absolute() {
        return Err("The CRFTY_DATA_DIR override must be an absolute path".to_owned());
    }
    Ok(data_dir)
}

/// Offline local maintenance. Hold the directory lock across confirmation,
/// without starting workers, probing tools or attempting output recovery.
pub fn reset_unavailable_journal(
    confirm: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<(), String> {
    crate::history_store::HistoryStore::reset_offline(&data_directory()?, confirm)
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

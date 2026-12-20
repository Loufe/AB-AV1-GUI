#![cfg(feature = "contract-test-fixture")]
//! The logging subscriber lives for the whole process. Keep this contract
//! in its own test binary so no other engine can own or reconfigure it.

use std::{fs, path::Path};

use crfty_core::{ExecutionSettings, PrivacySettings, SettingsCommand};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, SleepPolicy, ToolsConfig},
    history_store::workload,
    logging::scrub_log_files,
};

#[test]
fn degraded_startup_allows_log_scrub_and_live_masking_without_reset()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let data = directory.path();
    workload::seed_degraded_history(data)?;
    let logs = data.join("logs");
    let engine = EngineRuntime::start_with_options(
        EngineConfig {
            data_dir: data.to_owned(),
            config_path: data.join("config.json"),
            tools: ToolsConfig::Discover(Default::default()),
            execution: ExecutionSettings::default(),
        },
        Some(&logs),
        SleepPolicy::Allow,
        Default::default(),
        || {},
    )?;
    let active = fs::read_dir(&logs)?
        .next()
        .ok_or("missing active log")??
        .path();
    let path = Path::new("/synthetic-root/Example Folder/movie.mkv");
    tracing::info!(?path, "before masking");
    assert!(fs::read_to_string(&active)?.contains("Example Folder"));

    let scrub = scrub_log_files()?;
    assert_eq!(scrub.modified, 1);
    assert_eq!(scrub.failed, 0);
    engine
        .commands
        .submit_settings(SettingsCommand::SetPrivacy {
            privacy: PrivacySettings {
                anonymize_logs: true,
                anonymize_history: false,
            },
        })?;
    tracing::info!(?path, "after masking");
    let text = fs::read_to_string(active)?;
    for marker in ["before masking", "after masking"] {
        let line = text
            .lines()
            .find(|line| line.contains(marker))
            .ok_or("missing log message")?;
        assert!(line.contains("file_") && !line.contains("movie.mkv"));
    }
    assert!(!text.contains("Example Folder"));
    engine.shutdown()?;
    workload::verify_degraded_history(data)
}

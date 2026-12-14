//! Exercise the installed command-line entry point with isolated application data.

use std::{error::Error, process::Command};

#[test]
fn invalid_modes_fail_before_opening_a_queue() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("unused data");
    for args in [
        &[][..],
        &["--connect", "home"],
        &["--worker"],
        &["--serve", "--headless"],
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_crfty-cli"))
            .args(args)
            .env("CRFTY_DATA_DIR", &data)
            .env("CRFTY_PROFILE_DIR", directory.path())
            .output()?;
        assert!(!result.status.success(), "{args:?}");
        assert!(!data.exists(), "{args:?}");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn empty_queue_reopens_without_a_display_or_media_tools() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let data = directory.path().join("queue data");
    for _ in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_crfty-cli"))
            .arg("--headless")
            .env_clear()
            .env("PATH", directory.path())
            .env("CRFTY_DATA_DIR", &data)
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(data.join("history.db").is_file());
        assert!(!data.join("crfty.sentinel").exists());
    }
    Ok(())
}

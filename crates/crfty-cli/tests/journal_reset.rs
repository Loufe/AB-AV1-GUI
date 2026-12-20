use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use crfty_engine::history_store::{HistoryStore, OperationalState, workload};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn reset(directory: &Path, reply: &[u8]) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_crfty-cli"))
        .arg("--reset-journal")
        .env("CRFTY_DATA_DIR", directory)
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(reply)?;
    Ok(child.wait_with_output()?)
}

#[test]
fn offline_reset_requires_exclusive_access_and_explicit_consent() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path();
    assert!(!reset(path, b"")?.status.success());
    assert!(!path.join("history.db").exists());
    workload::seed_degraded_history(path)?;

    let writer = HistoryStore::open(path)?;
    assert!(!reset(path, b"")?.status.success());
    drop(writer);
    for reply in [b"".as_slice(), b"yes\n", b"reset\n"] {
        let output = reset(path, reply)?;
        assert!(!output.status.success());
        let warning = String::from_utf8(output.stderr)?;
        assert!(warning.contains("newer") && warning.contains("Type RESET"));
        workload::verify_degraded_history(path)?;
    }
    let output = reset(path, b"RESET\r\n")?;
    assert!(output.status.success(), "{output:?}");
    assert!(matches!(
        HistoryStore::open(path)?.operations()?,
        OperationalState::Ready(_)
    ));
    let refused = reset(path, b"")?;
    assert!(!refused.status.success());
    assert!(String::from_utf8(refused.stderr)?.contains("readable journal"));
    Ok(())
}

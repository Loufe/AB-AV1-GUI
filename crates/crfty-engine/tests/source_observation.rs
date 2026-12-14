//! Real-filesystem contract for source observations: file ID, size, and
//! modification time come from one object, Unix change time is recorded as
//! assessment evidence, and undetectable mutation classes are asserted as
//! the documented limits of ADR-019 rather than as detections.
#![forbid(unsafe_code)]

use std::{
    fs::{self, File, FileTimes, OpenOptions},
    io,
    time::{Duration, UNIX_EPOCH},
};

use crfty_engine::media::source_observation;

fn set_old_modified_time(file: &File) -> io::Result<()> {
    file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(86_400)))
}

#[test]
fn same_size_write_changes_the_observed_source() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source.mkv");
    fs::write(&path, b"before")?;
    set_old_modified_time(&OpenOptions::new().write(true).open(&path)?)?;
    let before = source_observation(&path)?;

    fs::write(&path, b"after!")?;
    let after = source_observation(&path)?;

    assert_eq!(before.destructive.size, after.destructive.size);
    assert_eq!(before.destructive.file_id, after.destructive.file_id);
    assert_ne!(
        before.destructive.modified_ns,
        after.destructive.modified_ns
    );
    Ok(())
}

#[test]
fn restored_modification_time_hides_a_same_size_write_from_destructive_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source.mkv");
    fs::write(&path, b"before")?;
    set_old_modified_time(&OpenOptions::new().write(true).open(&path)?)?;
    let before = source_observation(&path)?;
    #[cfg(unix)]
    wait_for_change_time_tick(directory.path(), &before)?;

    fs::write(&path, b"after!")?;
    set_old_modified_time(&OpenOptions::new().write(true).open(&path)?)?;
    let after = source_observation(&path)?;

    assert_eq!(before.destructive, after.destructive);
    #[cfg(unix)]
    {
        assert!(before.changed_ns.is_some(), "Unix change time is required");
        assert_ne!(before.changed_ns, after.changed_ns);
    }
    #[cfg(windows)]
    {
        assert_eq!(before.changed_ns, None);
        assert_eq!(before, after);
    }
    Ok(())
}

/// Coarse kernel clocks can stamp consecutive operations with one change
/// time; wait until a fresh write lands on a later tick than `before`.
#[cfg(unix)]
fn wait_for_change_time_tick(
    directory: &std::path::Path,
    before: &crfty_engine::media::SourceObservation,
) -> Result<(), Box<dyn std::error::Error>> {
    let clock = directory.join("clock.probe");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        fs::write(&clock, b"tick")?;
        let probe = source_observation(&clock)?;
        if probe.changed_ns > before.changed_ns {
            return Ok(());
        }
        assert!(
            std::time::Instant::now() < deadline,
            "change time never advanced"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn replacement_and_restoration_return_the_original_destructive_identity()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source.mkv");
    let parked = directory.path().join("parked.mkv");
    let replacement = directory.path().join("replacement.mkv");
    fs::write(&path, b"original")?;
    fs::write(&replacement, b"new file")?;
    let before = source_observation(&path)?;

    fs::rename(&path, &parked)?;
    fs::rename(&replacement, &path)?;
    let during = source_observation(&path)?;
    assert_ne!(before.destructive.file_id, during.destructive.file_id);

    fs::rename(&path, &replacement)?;
    fs::rename(&parked, &path)?;
    let restored = source_observation(&path)?;

    // Destructive identity can miss a temporary replacement when the original
    // object returns with the same ID, size, and modification time.
    assert_eq!(before.destructive, restored.destructive);
    Ok(())
}

#[test]
fn hardlink_write_is_visible_from_the_original_path() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source.mkv");
    let link = directory.path().join("linked.mkv");
    fs::write(&path, b"before")?;
    set_old_modified_time(&OpenOptions::new().write(true).open(&path)?)?;
    fs::hard_link(&path, &link)?;
    let before = source_observation(&path)?;

    fs::write(&link, b"after!")?;
    let after = source_observation(&path)?;

    assert_eq!(before.destructive.file_id, after.destructive.file_id);
    assert_eq!(before.destructive.size, after.destructive.size);
    assert_ne!(
        before.destructive.modified_ns,
        after.destructive.modified_ns
    );
    Ok(())
}

#[test]
fn lexical_path_alias_observes_the_same_file() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source.mkv");
    let child = directory.path().join("child");
    fs::create_dir(&child)?;
    fs::write(&path, b"source")?;
    let alias = child.join("..").join("source.mkv");

    let direct = source_observation(&path)?;
    let through_alias = source_observation(&alias)?;

    assert_eq!(direct, through_alias);
    Ok(())
}

#[test]
fn missing_source_reports_inspection_failure() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let missing = directory.path().join("missing.mkv");

    let Err(error) = source_observation(&missing) else {
        return Err("missing source must fail inspection".into());
    };

    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    Ok(())
}

#[cfg(unix)]
#[test]
fn unreadable_file_remains_observable_on_unix() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("output.mkv");
    fs::write(&path, b"output")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;

    let observation = source_observation(&path)?;

    assert_eq!(observation.destructive.size, 6);
    Ok(())
}

#[cfg(unix)]
#[test]
fn fifo_observation_returns_without_a_writer() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("pipe.mkv");
    let status = std::process::Command::new("mkfifo").arg(&path).status()?;
    assert!(status.success(), "mkfifo failed");

    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(source_observation(&path).map(|_| ()));
    });

    receiver.recv_timeout(Duration::from_secs(5))??;
    Ok(())
}

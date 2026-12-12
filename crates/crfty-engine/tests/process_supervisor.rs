#![forbid(unsafe_code)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crfty_engine::job::{Cancellation, CancellationSource};
use crfty_engine::process_supervisor::{
    ProcessFailureStage, ProcessLimits, ProcessReport, ProcessTerminal, run,
};

const LARGE_STREAM_BYTES: usize = 2 * 1024 * 1024;
const STDOUT_LIMIT: usize = 257;
const STDERR_LIMIT: usize = 263;

#[test]
fn large_streams_are_drained_concurrently_and_retained_deterministically() {
    let report = supervised(
        |command| {
            command
                .arg("emit")
                .arg(LARGE_STREAM_BYTES.to_string())
                .arg(LARGE_STREAM_BYTES.to_string())
                .arg("0");
        },
        &CancellationSource::new().token(),
        limits(Some(Duration::from_secs(10))),
    );

    assert!(
        matches!(report.terminal, ProcessTerminal::Success(_)),
        "unexpected terminal: {:?}",
        report.terminal
    );
    assert_eq!(report.stdout.total_bytes(), LARGE_STREAM_BYTES);
    assert_eq!(report.stderr_tail.total_bytes(), LARGE_STREAM_BYTES);
    assert_eq!(
        report.stdout.as_bytes(),
        expected_pattern(0, STDOUT_LIMIT, b'a')
    );
    assert_eq!(
        report.stderr_tail.as_bytes(),
        expected_pattern(LARGE_STREAM_BYTES - STDERR_LIMIT, STDERR_LIMIT, b'A')
    );
    assert!(report.stdout.was_truncated());
    assert!(report.stderr_tail.was_truncated());
}

#[test]
fn reports_tool_failure_and_preserves_its_diagnostic_tail() {
    let report = supervised(
        |command| {
            command.arg("emit").arg("8").arg("1024").arg("7");
        },
        &CancellationSource::new().token(),
        limits(Some(Duration::from_secs(5))),
    );

    assert!(
        matches!(report.terminal, ProcessTerminal::ToolFailed(_)),
        "unexpected terminal: {:?}",
        report.terminal
    );
    assert_eq!(report.stdout.as_bytes(), expected_pattern(0, 8, b'a'));
    assert_eq!(report.stderr_tail.as_bytes().len(), STDERR_LIMIT);
}

#[test]
fn reports_spawn_failure_without_panicking() {
    let missing = env::temp_dir().join(format!(
        "crfty-missing-process-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let report = bounded(move || {
        run(
            &mut Command::new(missing),
            &CancellationSource::new().token(),
            limits(Some(Duration::from_secs(1))),
        )
    });

    assert!(matches!(
        report.terminal,
        ProcessTerminal::SpawnFailed(ref failure)
            if failure.stage == ProcessFailureStage::Spawn
    ));
}

#[test]
fn timeout_terminates_the_process_group() {
    let report = supervised(
        |command| {
            command.arg("sleep");
        },
        &CancellationSource::new().token(),
        limits(Some(Duration::from_millis(100))),
    );

    assert_eq!(report.terminal, ProcessTerminal::TimedOut);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn natural_leader_exit_cleans_a_descendant_that_kept_its_pipes() {
    let directory = test_directory("orphan-kept-pipes");
    fs::create_dir_all(&directory).expect("create process supervisor test directory");
    let heartbeat = directory.join("heartbeat");
    let report = supervised(
        |command| {
            command.arg("orphan-heartbeat").arg(&heartbeat);
        },
        &CancellationSource::new().token(),
        limits(Some(Duration::from_secs(5))),
    );

    assert!(
        matches!(report.terminal, ProcessTerminal::Success(_)),
        "unexpected terminal: {:?}",
        report.terminal
    );
    let stopped_value = fs::read(&heartbeat).expect("read heartbeat after leader exit");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::read(&heartbeat).expect("read stopped inherited-pipe heartbeat"),
        stopped_value
    );
    fs::remove_dir_all(directory).expect("remove process supervisor test directory");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn natural_leader_exit_cleans_a_descendant_that_closed_its_pipes() {
    let directory = test_directory("orphan-closed-pipes");
    fs::create_dir_all(&directory).expect("create process supervisor test directory");
    let heartbeat = directory.join("heartbeat");
    let report = supervised(
        |command| {
            command.arg("orphan-closed-pipes").arg(&heartbeat);
        },
        &CancellationSource::new().token(),
        limits(Some(Duration::from_secs(5))),
    );

    assert!(
        matches!(report.terminal, ProcessTerminal::Success(_)),
        "unexpected terminal: {:?}",
        report.terminal
    );
    let stopped_value = fs::read(&heartbeat).expect("read heartbeat after leader exit");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::read(&heartbeat).expect("read stopped detached heartbeat"),
        stopped_value
    );
    fs::remove_dir_all(directory).expect("remove process supervisor test directory");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn cancellation_terminates_the_native_process_tree_and_joins_readers() {
    let directory = test_directory("cancel-tree");
    fs::create_dir_all(&directory).expect("create process supervisor test directory");
    let heartbeat = directory.join("heartbeat");
    let cancellation = CancellationSource::new();
    let worker_cancellation = cancellation.clone();
    let worker_heartbeat = heartbeat.clone();
    let worker = thread::spawn(move || {
        supervised(
            |command| {
                command.arg("spawn-heartbeat").arg(worker_heartbeat);
            },
            &worker_cancellation.token(),
            limits(Some(Duration::from_secs(10))),
        )
    });

    wait_for_file(&heartbeat);
    cancellation.cancel();
    let report = worker.join().expect("join process supervisor caller");
    assert_eq!(report.terminal, ProcessTerminal::Cancelled);
    let stopped_value = fs::read(&heartbeat).expect("read heartbeat after cancellation");
    thread::sleep(Duration::from_millis(200));
    assert_eq!(
        fs::read(&heartbeat).expect("read stopped heartbeat"),
        stopped_value
    );
    fs::remove_dir_all(directory).expect("remove process supervisor test directory");
}

#[cfg(windows)]
#[test]
fn application_exit_terminates_its_running_job_tree() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let heartbeat = directory.path().join("exit-heartbeat");
    let child_marker = heartbeat.clone();
    let status = bounded(move || {
        Command::new(fixture())
            .arg("exit-with-running-tree")
            .arg(child_marker)
            .status()
    })?;
    assert!(status.success());
    // Closing a Job requests termination asynchronously. Allow the request to
    // finish before checking that the descendant's heartbeat remains stopped.
    thread::sleep(Duration::from_millis(200));
    let stopped_value = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(&heartbeat)?, stopped_value);
    Ok(())
}

#[cfg(windows)]
#[test]
fn cancellation_settles_a_nested_job_tree() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let heartbeat = directory.path().join("nested-heartbeat");
    let cancellation = CancellationSource::new();
    let worker_cancellation = cancellation.clone();
    let worker_heartbeat = heartbeat.clone();
    let worker = thread::spawn(move || {
        supervised(
            |command| {
                command.arg("nested-job-heartbeat").arg(worker_heartbeat);
            },
            &worker_cancellation.token(),
            limits(Some(Duration::from_secs(10))),
        )
    });
    wait_for_file(&heartbeat);
    cancellation.cancel();
    let report = worker.join().map_err(|_| "nested Job worker panicked")?;
    assert_eq!(report.terminal, ProcessTerminal::Cancelled);
    let stopped_value = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(&heartbeat)?, stopped_value);
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn cancellation_before_spawn_has_no_side_effect() {
    let directory = test_directory("pre-cancel");
    fs::create_dir_all(&directory).expect("create process supervisor test directory");
    let heartbeat = directory.join("heartbeat");
    let cancellation = CancellationSource::new();
    cancellation.cancel();
    let report = supervised(
        |command| {
            command.arg("spawn-heartbeat").arg(&heartbeat);
        },
        &cancellation.token(),
        limits(Some(Duration::from_secs(1))),
    );

    assert_eq!(report.terminal, ProcessTerminal::Cancelled);
    assert!(!heartbeat.exists());
    fs::remove_dir_all(directory).expect("remove process supervisor test directory");
}

#[test]
fn cancellation_remains_responsive_under_dual_pipe_pressure()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let marker = directory.path().join("drained");
    let child_marker = marker.clone();
    let source = CancellationSource::new();
    let token = source.token();
    let (finished, settled) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        finished.send(run(
            Command::new(fixture())
                .arg("flood")
                .arg(child_marker)
                .arg(LARGE_STREAM_BYTES.to_string()),
            &token,
            limits(Some(Duration::from_secs(10))),
        ))
    });
    wait_for_file(&marker);
    let started = Instant::now();
    source.cancel();
    let report = settled.recv_timeout(Duration::from_secs(3))?;
    let settled_after = started.elapsed();
    worker
        .join()
        .map_err(|_| "pipe pressure supervisor panicked")??;
    assert_eq!(report.terminal, ProcessTerminal::Cancelled);
    assert!(report.stdout.total_bytes() >= LARGE_STREAM_BYTES);
    assert!(report.stderr_tail.total_bytes() >= LARGE_STREAM_BYTES);
    assert_eq!(report.stdout.as_bytes().len(), STDOUT_LIMIT);
    assert_eq!(report.stderr_tail.as_bytes().len(), STDERR_LIMIT);
    eprintln!(
        "cancel to settled under pressure: {settled_after:?}, drained stdout={} B stderr={} B",
        report.stdout.total_bytes(),
        report.stderr_tail.total_bytes()
    );
    assert!(settled_after < Duration::from_secs(1));
    Ok(())
}

#[cfg(unix)]
#[test]
fn descendant_in_a_new_session_can_hold_pipes_open_after_group_cancellation()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let heartbeat = directory.path().join("heartbeat");
    let release = directory.path().join("release");
    let child_marker = heartbeat.clone();
    let child_release = release.clone();
    let source = CancellationSource::new();
    let token = source.token();
    let (finished, settled) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        finished.send(run(
            Command::new(fixture())
                .arg("spawn-session-escape")
                .arg(child_marker)
                .arg(child_release),
            &token,
            limits(Some(Duration::from_secs(10))),
        ))
    });
    wait_for_file(&heartbeat);
    source.cancel();
    assert!(matches!(
        settled.recv_timeout(Duration::from_millis(200)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let before = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(100));
    assert_ne!(fs::read(&heartbeat)?, before);
    fs::write(release, b"done")?;
    assert_eq!(
        settled.recv_timeout(Duration::from_secs(3))?.terminal,
        ProcessTerminal::Cancelled
    );
    worker
        .join()
        .map_err(|_| "session escape supervisor panicked")??;
    Ok(())
}

fn supervised(
    configure: impl FnOnce(&mut Command),
    cancellation: &Cancellation,
    limits: ProcessLimits,
) -> ProcessReport {
    let mut command = Command::new(fixture());
    configure(&mut command);
    let cancellation = cancellation.clone();
    bounded(move || run(&mut command, &cancellation, limits))
}

#[expect(
    clippy::expect_used,
    reason = "a process fixture must settle inside its outer deadline"
)]
fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (finished, settled) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || finished.send(work()));
    let result = settled
        .recv_timeout(Duration::from_secs(15))
        .expect("process fixture did not settle");
    worker
        .join()
        .expect("process fixture panicked")
        .expect("fixture receiver disconnected");
    result
}

fn limits(timeout: Option<Duration>) -> ProcessLimits {
    ProcessLimits::new(timeout, STDOUT_LIMIT, STDERR_LIMIT)
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_crfty-process-fixture"))
}

fn expected_pattern(offset: usize, count: usize, base: u8) -> Vec<u8> {
    (offset..offset + count)
        .map(|position| base + u8::try_from(position % 26).unwrap_or_default())
        .collect()
}

fn wait_for_file(path: &Path) {
    for _attempt in 0..500 {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("fixture did not create {}", path.display());
}

fn test_directory(label: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "crfty-process-{label}-{}-{}",
        std::process::id(),
        unique_suffix()
    ))
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn unique_suffix() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos()
}

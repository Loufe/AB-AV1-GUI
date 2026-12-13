use super::*;
use ::windows::{Win32::Foundation::ERROR_INVALID_HANDLE, core::HRESULT};
use process_wrap::tokio::CommandWrapper;
use std::{
    env, fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{self, Stdio},
    thread,
    time::{Duration, Instant},
};

const FIXTURE_DIRECTORY: &str = "CRFTY_WINDOWS_SPAWN_DIRECTORY";
const FAILED_SPAWN_FIXTURE: &str = "process::windows::tests::failed_spawn_fixture";
const TREE_FIXTURE: &str = "process::windows::tests::tree_fixture";
const LEAF_FIXTURE: &str = "process::windows::tests::leaf_fixture";
const READY_TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn core_limit_selects_the_lowest_available_cpu_bits() -> Result<(), Box<dyn std::error::Error>> {
    let available = 0b1010_1000;
    let two = NonZeroU16::new(2).ok_or("invalid test limit")?;
    assert_eq!(limit_affinity(available, NonZeroU16::MIN), 0b0000_1000);
    assert_eq!(limit_affinity(available, two), 0b0010_1000);
    assert_eq!(limit_affinity(available, NonZeroU16::MAX), available);
    Ok(())
}

#[derive(Debug)]
struct FailAfterAssignment(PathBuf);

impl CommandWrapper for FailAfterAssignment {
    fn wrap_child(
        &mut self,
        _child: Box<dyn ChildWrapper>,
        _core: &CommandWrap,
    ) -> io::Result<Box<dyn ChildWrapper>> {
        wait_for_file(&self.0)?;
        Err(io::Error::from_raw_os_error(5))
    }
}

#[test]
fn failed_setup_reaps_children_and_releases_handles() -> Result<(), Box<dyn std::error::Error>> {
    let output = helper(FAILED_SPAWN_FIXTURE)?
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
#[ignore = "subprocess helper isolates the handle count from other tests"]
fn failed_spawn_fixture() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize process-wide state (including the temporary directory RNG)
    // before measuring per-spawn resources.
    failed_setup(false)?;
    let baseline = handle_count()?;
    for _ in 0..3 {
        failed_setup(false)?;
    }
    assert_eq!(
        handle_count()?,
        baseline,
        "handles after rejected assignment"
    );
    for _ in 0..3 {
        failed_setup(true)?;
    }
    assert_eq!(
        handle_count()?,
        baseline,
        "handles after post-assignment failure"
    );
    Ok(())
}

fn failed_setup(assigned: bool) -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let ready = directory.path().join("ready");
    let mut command = helper(TREE_FIXTURE)?;
    command
        .env(FIXTURE_DIRECTORY, directory.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut wrapped = command_wrap(TokioCommand::from(command), false);
    if assigned {
        wrapped.wrap(FailAfterAssignment(ready.clone()));
    }
    let invalid_job_handle = if assigned {
        None
    } else {
        // A live file handle reaches AssignProcessToJobObject, after the Job
        // and completion port have been opened, without risking a stale handle.
        Some(fs::File::create(directory.path().join("file"))?.into())
    };
    let cleanup = CleanupNotes::default();
    let mut pid = None;
    let result = wrapped.spawn_with_child(|command| {
        let child = command.as_std_mut().spawn()?;
        pid = Some(child.id());
        let mut native = NativeChild::new(child, cleanup.clone());
        native.job_handle = invalid_job_handle;
        Ok(Box::new(native))
    });
    let error = cleanup
        .finish(result)
        .err()
        .ok_or("setup unexpectedly succeeded")?;
    assert_process_exited(pid.ok_or("native child did not spawn")?)?;
    if !assigned {
        assert_eq!(
            error.raw_os_error(),
            Some(HRESULT::from_win32(ERROR_INVALID_HANDLE.0).0),
            "{error}"
        );
        assert!(!ready.exists(), "the rejected child ran its fixture");
        return Ok(());
    }

    assert_eq!(error.raw_os_error(), Some(5), "{error}");
    let descendant = fs::read_to_string(ready)?.parse::<u32>()?;
    assert_process_exited(descendant)?;
    let heartbeat = directory.path().join("heartbeat");
    let stopped = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(heartbeat)?, stopped);
    Ok(())
}

#[test]
fn cleanup_failure_preserves_the_initiating_error_and_every_step()
-> Result<(), Box<dyn std::error::Error>> {
    let cleanup = CleanupNotes::default();
    cleanup.record("terminate child", &io::Error::other("termination failed"));
    cleanup.record("reap child", &io::Error::other("reap failed"));
    let primary = io::Error::from_raw_os_error(5);
    let kind = primary.kind();
    let error = cleanup
        .finish::<()>(Err(primary))
        .err()
        .ok_or("missing setup failure")?;
    assert!(spawn_cleanup_failed(&error));
    let failure = error
        .get_ref()
        .and_then(|error| error.downcast_ref::<SpawnFailure>())
        .ok_or("missing cleanup context")?;
    assert_eq!(error.kind(), kind);
    let source = std::error::Error::source(failure)
        .and_then(|source| source.downcast_ref::<io::Error>())
        .ok_or("missing initiating error")?;
    assert_eq!(source.raw_os_error(), Some(5));
    assert_eq!(
        failure.notes,
        [
            "terminate child: termination failed",
            "reap child: reap failed",
        ]
    );
    for note in &failure.notes {
        assert!(error.to_string().contains(note));
    }
    Ok(())
}

fn helper(name: &str) -> io::Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["--exact", name, "--ignored", "--nocapture"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

fn wait_for_file(path: &Path) -> io::Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    while !path.exists() {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "fixture not ready"));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn assert_process_exited(pid: u32) -> io::Result<()> {
    powershell(&format!(
        "$child = Get-Process | Where-Object Id -eq {pid}; \
         if ($child -and -not $child.WaitForExit(5000)) {{ throw 'Child survived failed setup' }}; exit 0"
    ))?;
    Ok(())
}

fn handle_count() -> Result<u32, Box<dyn std::error::Error>> {
    Ok(powershell(&format!(
        "(Get-Process -Id {} -ErrorAction Stop).HandleCount",
        process::id()
    ))?
    .trim()
    .parse()?)
}

fn powershell(script: &str) -> io::Result<String> {
    let output = Command::new("powershell.exe")
        .creation_flags(::windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
        .args(["-NoProfile", "-NonInteractive", "-Command"])
        .arg(format!("$ErrorActionPreference = 'Stop'; {script}"))
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(io::Error::other(format!("{script}: {output:?}")))
    }
}

#[test]
#[ignore = "subprocess helper"]
fn tree_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let directory =
        PathBuf::from(env::var_os(FIXTURE_DIRECTORY).ok_or("fixture directory missing")?);
    let mut child = helper(LEAF_FIXTURE)?.spawn()?;
    wait_for_file(&directory.join("heartbeat"))?;
    fs::write(directory.join("ready-staging"), child.id().to_string())?;
    fs::rename(directory.join("ready-staging"), directory.join("ready"))?;
    child.wait()?;
    Ok(())
}

#[test]
#[ignore = "subprocess helper"]
fn leaf_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let directory =
        PathBuf::from(env::var_os(FIXTURE_DIRECTORY).ok_or("fixture directory missing")?);
    let mut counter = 0_u64;
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        fs::write(directory.join("heartbeat"), counter.to_string())?;
        counter = counter.wrapping_add(1);
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
fn settlement_observes_the_entire_job_with_detached_pipes() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let mut command = helper(TREE_FIXTURE)?;
    command.env(FIXTURE_DIRECTORY, directory.path());
    let mut child = WindowsChild::spawn(&mut command, None)?;
    wait_for_file(&directory.path().join("ready"))?;
    let before = child.accounting.query_basic_and_io_accounting_info()?;
    child.start_kill()?;
    let status = child.wait()?;
    assert!(!status.success());
    assert!(before.active_processes >= 2);
    assert_eq!(
        child
            .accounting
            .query_basic_and_io_accounting_info()?
            .active_processes,
        0
    );
    Ok(())
}

#[test]
fn settlement_preserves_an_already_exited_leaders_status() -> Result<(), Box<dyn std::error::Error>>
{
    let mut command = Command::new(env::current_exe()?);
    command.arg("--list").stdout(Stdio::null());
    let mut child = super::super::ContainedChild::spawn(&mut command, None)?;
    let deadline = Instant::now() + READY_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err("test child did not exit".into());
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert!(status.success());
    assert_eq!(child.terminate_group_and_wait()?, status);
    Ok(())
}

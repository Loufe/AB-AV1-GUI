#![forbid(unsafe_code)]
#![cfg(all(feature = "contract-test-fixture", any(windows, target_os = "linux")))]

use std::{
    error::Error,
    fs,
    num::NonZeroU16,
    path::{Path, PathBuf},
    process::{self, Command},
    thread,
    time::{Duration, Instant},
};

use crfty_engine::{
    job::CancellationSource,
    process_supervisor::{ProcessLimits, ProcessReport, ProcessTerminal, run},
};

#[derive(Debug, PartialEq, Eq)]
struct Scheduling {
    cpus: Vec<usize>,
    below_normal: bool,
}

#[cfg(target_os = "linux")]
#[test]
fn background_launch_preserves_supervisor_thread_scheduling() -> Result<(), Box<dyn Error>> {
    use rustix::{process::getpriority_process, thread::sched_getaffinity};

    let before = (sched_getaffinity(None)?, getpriority_process(None)?);
    let report = run(
        Command::new(env!("CARGO_BIN_EXE_crfty-process-fixture")).args(["emit", "0", "0", "0"]),
        &CancellationSource::new().token(),
        ProcessLimits::new(Some(Duration::from_secs(5)), 1024, 1024)
            .with_core_limit(Some(NonZeroU16::MIN)),
    );
    assert!(
        matches!(report.terminal, ProcessTerminal::Success(_)),
        "{report:?}"
    );
    assert_eq!(
        (sched_getaffinity(None)?, getpriority_process(None)?),
        before
    );
    Ok(())
}

#[test]
fn concurrent_background_trees_share_one_cpu_and_stop_on_cancellation() -> Result<(), Box<dyn Error>>
{
    let directory = tempfile::tempdir()?;
    let source = CancellationSource::new();
    let fixture = env!("CARGO_BIN_EXE_crfty-process-fixture");
    let alias = directory.path().join(if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    });
    fs::copy(env!("CARGO_BIN_EXE_crfty-media-relay"), &alias)?;
    let mut relay = Command::new(alias);
    relay.env("CRFTY_RELAY_FFMPEG", fixture);
    let (first, first_report, first_heartbeat) =
        launch_tree(Command::new(fixture), directory.path(), "first", &source);
    let (second, second_report, second_heartbeat) =
        launch_tree(relay, directory.path(), "second", &source);
    let observed = observe_trees(
        [first_report, second_report],
        [&first_heartbeat, &second_heartbeat],
    );
    source.cancel();
    for worker in [first, second] {
        let report = worker.join().map_err(|_| "supervisor panicked")?;
        assert_eq!(report.terminal, ProcessTerminal::Cancelled, "{report:?}");
    }
    let observed = observed?;
    let [supervisor, leader_a, child_a, leader_b, child_b] = observed.as_slice() else {
        return Err("missing scheduling observation".into());
    };
    let expected = Scheduling {
        cpus: supervisor.cpus.iter().copied().take(1).collect(),
        below_normal: true,
    };
    assert_eq!(expected.cpus.len(), 1);
    for actual in [leader_a, child_a, leader_b, child_b] {
        assert_eq!(actual, &expected);
    }
    let first_stopped = fs::read(&first_heartbeat)?;
    let second_stopped = fs::read(&second_heartbeat)?;
    thread::sleep(Duration::from_millis(100));
    assert_eq!(fs::read(&first_heartbeat)?, first_stopped);
    assert_eq!(fs::read(&second_heartbeat)?, second_stopped);
    Ok(())
}

fn launch_tree(
    mut command: Command,
    directory: &Path,
    label: &str,
    source: &CancellationSource,
) -> (thread::JoinHandle<ProcessReport>, PathBuf, PathBuf) {
    let heartbeat = directory.join(format!("{label}.heartbeat"));
    let report = directory.join(format!("{label}.pids"));
    let token = source.token();
    command
        .arg("spawn-reported-heartbeat")
        .arg(&heartbeat)
        .arg(&report);
    let worker = thread::spawn(move || {
        run(
            &mut command,
            &token,
            ProcessLimits::new(Some(Duration::from_secs(10)), 1024, 1024)
                .with_core_limit(Some(NonZeroU16::MIN)),
        )
    });
    (worker, report, heartbeat)
}

fn observe_trees(
    reports: [PathBuf; 2],
    heartbeats: [&Path; 2],
) -> Result<Vec<Scheduling>, Box<dyn Error>> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !(reports.iter().all(|path| path.is_file())
        && heartbeats.iter().all(|path| path.is_file()))
    {
        if Instant::now() >= deadline {
            return Err("both background trees did not start before the deadline".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    let mut pids = vec![process::id()];
    for path in reports {
        for pid in fs::read_to_string(path)?.split_whitespace() {
            pids.push(pid.parse()?);
        }
    }
    read_scheduling(&pids)
}

#[cfg(target_os = "linux")]
fn read_scheduling(pids: &[u32]) -> Result<Vec<Scheduling>, Box<dyn Error>> {
    use rustix::{
        process::{Pid, getpriority_process},
        thread::{CpuSet, sched_getaffinity},
    };

    pids.iter()
        .map(|&pid| {
            let pid = Pid::from_raw(i32::try_from(pid)?).ok_or("zero process ID")?;
            let affinity = sched_getaffinity(Some(pid))?;
            Ok(Scheduling {
                cpus: (0..CpuSet::MAX_CPU)
                    .filter(|&cpu| affinity.is_set(cpu))
                    .collect(),
                below_normal: getpriority_process(Some(pid))? >= 5,
            })
        })
        .collect()
}

#[cfg(windows)]
fn read_scheduling(pids: &[u32]) -> Result<Vec<Scheduling>, Box<dyn Error>> {
    let windows = std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?;
    let powershell = PathBuf::from(windows).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let ids = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let script = format!(
        "$ErrorActionPreference = 'Stop'; @({ids}) | ForEach-Object {{ \
         $proc = [System.Diagnostics.Process]::GetProcessById($_); \
         Write-Output ('{{0:X}} {{1}}' -f $proc.ProcessorAffinity.ToInt64(), $proc.PriorityClass) }}"
    );
    let output = Command::new(powershell)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    std::str::from_utf8(&output.stdout)?
        .lines()
        .map(|line| {
            let (mask, priority) = line
                .split_once(' ')
                .ok_or("invalid scheduling observation")?;
            let bits = usize::from_str_radix(mask, 16)?;
            Ok(Scheduling {
                cpus: (0..usize::BITS as usize)
                    .filter(|&cpu| bits & (1 << cpu) != 0)
                    .collect(),
                below_normal: priority == "BelowNormal",
            })
        })
        .collect()
}

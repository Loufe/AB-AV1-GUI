#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]
use crfty_engine::job::CancellationSource;
use crfty_engine::process_supervisor::{ProcessLimits, ProcessTerminal, run};
use std::{fs, path::Path, process::Command, time::Duration};

#[test]
fn relay_preserves_tool_output_and_exit_status() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let mut relay = ffmpeg_relay(
        directory.path(),
        Path::new(env!("CARGO_BIN_EXE_crfty-contract-fixture")),
    )?;
    let report = run(
        relay.arg("--relay-exit"),
        &CancellationSource::new().token(),
        ProcessLimits::new(Some(Duration::from_secs(10)), 1024, 1024),
    );
    assert!(
        matches!(report.terminal, ProcessTerminal::ToolFailed(status) if status.code() == Some(37)),
        "{:?}",
        report.terminal
    );
    assert_eq!(report.stdout.as_bytes(), b"relay stdout\n");
    assert_eq!(report.stderr_tail.as_bytes(), b"relay stderr\n");
    Ok(())
}

fn ffmpeg_relay(directory: &Path, target: &Path) -> std::io::Result<Command> {
    let alias = directory.join(if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    });
    fs::copy(env!("CARGO_BIN_EXE_crfty-media-relay"), &alias)?;
    let mut command = Command::new(alias);
    command.env("CRFTY_RELAY_FFMPEG", target);
    Ok(command)
}

#[cfg(windows)]
#[test]
fn supervisor_and_relay_hide_console_windows() -> Result<(), Box<dyn std::error::Error>> {
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::Threading::CREATE_NEW_CONSOLE;

    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "console_window_fixture",
            "--ignored",
            "--nocapture",
        ])
        .creation_flags(CREATE_NEW_CONSOLE.0)
        .output()?;
    assert!(
        result.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}

#[cfg(windows)]
#[test]
#[ignore = "subprocess helper starts with a console window for the positive control"]
fn console_window_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let script = directory.path().join("console.ps1");
    fs::write(
        &script,
        r#"
$ErrorActionPreference = 'Stop'
Add-Type -Name ConsoleProbe -Namespace Crfty -MemberDefinition @'
[DllImport("kernel32.dll")]
public static extern IntPtr GetConsoleWindow();
'@
if ([Crfty.ConsoleProbe]::GetConsoleWindow() -eq [IntPtr]::Zero) {
    'hidden'
} else {
    'attached'
}
"#,
    )?;
    let powershell =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let mut direct = Command::new(&powershell);
    let mut relay = ffmpeg_relay(directory.path(), &powershell)?;
    for command in [&mut direct, &mut relay] {
        command
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
            ])
            .arg(&script);
    }

    // A child started normally inherits the fixture's console. Running the
    // relay the same way exposes a missing creation flag on its media target.
    for (command, expected) in [(&mut direct, "attached"), (&mut relay, "hidden")] {
        let result = command.output()?;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), expected);
    }
    for command in [&mut direct, &mut relay] {
        let report = run(
            command,
            &CancellationSource::new().token(),
            ProcessLimits::new(Some(Duration::from_secs(30)), 1024, 4096),
        );
        assert!(
            matches!(report.terminal, ProcessTerminal::Success(_)),
            "{report:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(report.stdout.as_bytes()).trim(),
            "hidden"
        );
    }
    Ok(())
}

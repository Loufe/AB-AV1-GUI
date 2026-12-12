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

    const PROBE: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -Name ConsoleProbe -Namespace Crfty -MemberDefinition @'
[DllImport("kernel32.dll")]
public static extern IntPtr GetConsoleWindow();
'@
[Crfty.ConsoleProbe]::GetConsoleWindow() -eq [IntPtr]::Zero
"#;
    let directory = tempfile::tempdir()?;
    let powershell =
        std::path::PathBuf::from(std::env::var_os("SystemRoot").ok_or("SystemRoot missing")?)
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let probe = |mut command: Command| {
        command.args(["-NoProfile", "-NonInteractive", "-Command", PROBE]);
        command
    };

    // Check the probe can see a console even when stdout is redirected.
    let control = probe(Command::new(&powershell))
        .creation_flags(CREATE_NEW_CONSOLE.0)
        .output()?;
    assert!(control.status.success(), "{control:?}");
    assert_eq!(String::from_utf8_lossy(&control.stdout).trim(), "False");

    for command in [
        Command::new(&powershell),
        ffmpeg_relay(directory.path(), &powershell)?,
    ] {
        let report = run(
            &mut probe(command),
            &CancellationSource::new().token(),
            ProcessLimits::new(Some(Duration::from_secs(30)), 1024, 4096),
        );
        assert!(
            matches!(report.terminal, ProcessTerminal::Success(_)),
            "{report:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(report.stdout.as_bytes()).trim(),
            "True"
        );
    }
    Ok(())
}

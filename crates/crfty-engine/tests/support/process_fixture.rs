#![forbid(unsafe_code)]

use std::{
    env,
    error::Error,
    fs,
    io::{self, Write},
    path::Path,
    process::{self, Command},
    thread,
    time::Duration,
};

const CHUNK_BYTES: usize = 4 * 1024;
const FIXTURE_LIFETIME: Duration = Duration::from_secs(10);

fn main() {
    if let Err(error) = dispatch() {
        eprintln!("{error}");
        process::exit(1);
    }
}

fn dispatch() -> Result<(), Box<dyn Error>> {
    let mut arguments = env::args_os();
    let _executable = arguments.next();
    match arguments
        .next()
        .and_then(|argument| argument.into_string().ok())
    {
        Some(command) if command == "emit" => {
            let stdout_bytes = parse_usize(arguments.next(), "stdout byte count")?;
            let stderr_bytes = parse_usize(arguments.next(), "stderr byte count")?;
            let exit_code = parse_i32(arguments.next(), "exit code")?;
            emit(stdout_bytes, stderr_bytes)?;
            process::exit(exit_code);
        }
        Some(command) if command == "flood" => {
            let marker = arguments.next().ok_or("pressure marker is missing")?;
            let batch = parse_usize(arguments.next(), "bytes per pipe")?;
            emit(batch, batch)?;
            fs::write(marker, b"drained")?;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                emit(batch, batch)?;
            }
            Ok(())
        }
        #[cfg(unix)]
        Some(command) if command == "spawn-session-escape" => {
            use process_wrap::std::{CommandWrap, ProcessSession};

            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let release = arguments.next().ok_or("release path is missing")?;
            let mut command = Command::new(env::current_exe()?);
            command.arg("bounded-heartbeat").arg(marker).arg(release);
            let mut child = CommandWrap::from(command).wrap(ProcessSession).spawn()?;
            child.wait()?;
            Ok(())
        }
        #[cfg(unix)]
        Some(command) if command == "bounded-heartbeat" => {
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let release = arguments.next().ok_or("release path is missing")?;
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut counter = 0_u64;
            while !Path::new(&release).exists() && std::time::Instant::now() < deadline {
                fs::write(&marker, counter.to_string())?;
                counter += 1;
                thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        }
        Some(command) if command == "sleep" => {
            thread::sleep(FIXTURE_LIFETIME);
            Ok(())
        }
        Some(command) if command == "spawn-heartbeat" => {
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let _child = Command::new(env::current_exe()?)
                .arg("heartbeat")
                .arg(marker)
                .spawn()?;
            thread::sleep(FIXTURE_LIFETIME);
            Ok(())
        }
        #[cfg(windows)]
        Some(command) if command == "exit-with-running-tree" => {
            use crfty_engine::job::CancellationSource;
            use crfty_engine::process_supervisor::{ProcessLimits, run};
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let child_marker = marker.clone();
            let executable = env::current_exe()?;
            let _worker = thread::spawn(move || {
                run(
                    Command::new(executable)
                        .arg("spawn-heartbeat")
                        .arg(child_marker),
                    &CancellationSource::new().token(),
                    ProcessLimits::new(Some(Duration::from_secs(30)), CHUNK_BYTES, CHUNK_BYTES),
                )
            });
            wait_for_file(Path::new(&marker))?;
            process::exit(0);
        }
        #[cfg(windows)]
        Some(command) if command == "nested-job-heartbeat" => {
            use process_wrap::std::{CommandWrap, JobObject};
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let mut command = Command::new(env::current_exe()?);
            command.arg("spawn-heartbeat").arg(&marker);
            let _child = CommandWrap::from(command).wrap(JobObject).spawn()?;
            wait_for_file(Path::new(&marker))?;
            thread::sleep(FIXTURE_LIFETIME);
            Ok(())
        }
        Some(command) if command == "orphan-heartbeat" => {
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let _child = Command::new(env::current_exe()?)
                .arg("heartbeat")
                .arg(&marker)
                .spawn()?;
            wait_for_file(Path::new(&marker))
        }
        Some(command) if command == "orphan-closed-pipes" => {
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            let _child = Command::new(env::current_exe()?)
                .arg("heartbeat")
                .arg(&marker)
                .stdin(process::Stdio::null())
                .stdout(process::Stdio::null())
                .stderr(process::Stdio::null())
                .spawn()?;
            wait_for_file(Path::new(&marker))?;
            Ok(())
        }
        Some(command) if command == "heartbeat" => {
            let marker = arguments.next().ok_or("heartbeat path is missing")?;
            heartbeat(Path::new(&marker))
        }
        _ => Err("unknown process fixture command".into()),
    }
}

fn parse_usize(value: Option<std::ffi::OsString>, label: &str) -> Result<usize, Box<dyn Error>> {
    value
        .and_then(|value| value.into_string().ok())
        .ok_or_else(|| format!("{label} is missing"))?
        .parse()
        .map_err(Into::into)
}

fn parse_i32(value: Option<std::ffi::OsString>, label: &str) -> Result<i32, Box<dyn Error>> {
    value
        .and_then(|value| value.into_string().ok())
        .ok_or_else(|| format!("{label} is missing"))?
        .parse()
        .map_err(Into::into)
}

fn emit(stdout_bytes: usize, stderr_bytes: usize) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    let mut stdout_offset = 0_usize;
    let mut stderr_offset = 0_usize;
    while stdout_offset < stdout_bytes || stderr_offset < stderr_bytes {
        let stdout_count = (stdout_bytes - stdout_offset).min(CHUNK_BYTES);
        if stdout_count > 0 {
            write_pattern(&mut stdout, stdout_offset, stdout_count, b'a')?;
            stdout.flush()?;
            stdout_offset += stdout_count;
        }
        let stderr_count = (stderr_bytes - stderr_offset).min(CHUNK_BYTES);
        if stderr_count > 0 {
            write_pattern(&mut stderr, stderr_offset, stderr_count, b'A')?;
            stderr.flush()?;
            stderr_offset += stderr_count;
        }
    }
    Ok(())
}

fn write_pattern(writer: &mut impl Write, offset: usize, count: usize, base: u8) -> io::Result<()> {
    let bytes: Vec<u8> = (offset..offset + count)
        .map(|position| base + u8::try_from(position % 26).unwrap_or_default())
        .collect();
    writer.write_all(&bytes)
}

fn heartbeat(path: &Path) -> Result<(), Box<dyn Error>> {
    let mut counter = 0_u64;
    let deadline = std::time::Instant::now() + FIXTURE_LIFETIME;
    while std::time::Instant::now() < deadline {
        fs::write(path, counter.to_string())?;
        counter = counter.wrapping_add(1);
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

fn wait_for_file(path: &Path) -> Result<(), Box<dyn Error>> {
    for _attempt in 0..500 {
        if path.exists() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Err(format!("heartbeat fixture did not create {}", path.display()).into())
}

//! Check CLI startup, queue restart and worker exchanges with a synthetic coordinator.
//! The test server has no library or output publication authority.

use std::{
    env, fs,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};

use blake2::{Blake2b512, Digest};
use crfty_core::{AnalysisProfile, ClaimId, ExecutionSlotId, QualityTarget, RunId};
use crfty_engine::worker::{Operation, Outcome, Request, Response, Session, Settlement, Step};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const SLOT: ExecutionSlotId = ExecutionSlotId::FIRST_REMOTE;

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("Could not stop test worker: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("Could not reap test worker: {error}");
        }
    }
}

struct Exchange {
    stream: TcpStream,
    path: String,
    body: Vec<u8>,
    assignment: Option<Value>,
    media: Option<Value>,
}

impl Exchange {
    fn read(mut stream: TcpStream, token: &str) -> Result<Self> {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut reader = BufReader::new(&mut stream);
        let mut lines = reader.by_ref().lines();
        let path = lines
            .next()
            .ok_or("missing request")??
            .split_whitespace()
            .nth(1)
            .ok_or("missing path")?
            .to_owned();
        let mut size = 0;
        let mut authorized = false;
        let mut assignment = None;
        let mut media = None;
        for line in lines {
            let line = line?;
            if line.is_empty() {
                break;
            }
            let (name, value) = line.split_once(": ").ok_or("invalid header")?;
            match name.to_ascii_lowercase().as_str() {
                "content-length" => size = value.parse::<usize>()?,
                "authorization" => authorized = value == format!("Bearer {token}"),
                "crfty-assignment" => assignment = Some(serde_json::from_str(value)?),
                "crfty-media" => media = Some(serde_json::from_str(value)?),
                _ => {}
            }
        }
        assert!(authorized && size < 16 * 1024 * 1024);
        let mut body = vec![0; size];
        reader.read_exact(&mut body)?;
        Ok(Self {
            stream,
            path,
            body,
            assignment,
            media,
        })
    }

    fn reply(mut self, response: Response) -> Result<()> {
        let body = serde_json::to_vec(&response)?;
        write!(
            self.stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )?;
        self.stream.write_all(&body)?;
        Ok(())
    }
}

fn metadata(bytes: &[u8]) -> Value {
    json!({"extension":"mkv","bytes":bytes.len(),"blake2b":format!("{:x}",Blake2b512::digest(bytes))})
}

fn worker_profile(root: &Path, port: u16, token: &str) -> Result<()> {
    let config = root.join("workers/home.json");
    fs::create_dir(root.join("workers"))?;
    fs::write(&config, json!({"port":port,"token":token}).to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn worker_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_crfty-cli"));
    command
        .args(["--worker", "home"])
        .env_remove("DISPLAY")
        .env("CRFTY_PROFILE_DIR", root)
        .env("CRFTY_WORKER_SCRATCH", root)
        .env("XDG_CACHE_HOME", root)
        .env("LOCALAPPDATA", root);
    command
}

#[cfg(target_os = "linux")]
#[test]
fn empty_queue_reopens_without_a_display_or_media_tools() -> Result<()> {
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

#[test]
fn incompatible_launch_modes_fail_before_opening_scratch_or_logs() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    worker_profile(root, 1, &"ab".repeat(32))?;
    for args in [
        &[][..],
        &["--connect", "home"],
        &["--worker"],
        &["--serve", "--headless"],
        &["--worker", "home", "--contribute"],
        &["--connect", "home", "--contribute", "--serve"],
        &["--contribute"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_crfty-cli"))
            .args(args)
            .env("CRFTY_PROFILE_DIR", root)
            .env("CRFTY_DATA_DIR", root.join("data"))
            .env("CRFTY_CONTROLLER_LOG_DIR", root.join("controller-logs"))
            .env("CRFTY_WORKER_SCRATCH", root.join("scratch"))
            .env("XDG_CACHE_HOME", root)
            .env("LOCALAPPDATA", root)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8(output.stderr)?.contains("Usage: crfty-cli"));
        assert_eq!(fs::read_dir(root)?.count(), 1);
    }
    Ok(())
}

#[test]
fn headless_launch_cannot_take_another_workers_scratch() -> Result<()> {
    use crfty_engine::ab_av1::Scratch;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    worker_profile(root, 1, &"ab".repeat(32))?;
    let scratch = Scratch::open(root)?;
    let output = worker_command(root).output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("scratch"));
    assert!(!error.contains(root.to_string_lossy().as_ref()));
    assert!(Scratch::open(root).is_err());
    drop(scratch);
    Scratch::open(root)?;
    Ok(())
}

#[test]
fn worker_with_missing_tools_releases_scratch_and_reports_the_required_tools() -> Result<()> {
    use crfty_engine::ab_av1::Scratch;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    worker_profile(root, 1, &"ab".repeat(32))?;
    let absent = root.join("missing-tool");
    let output = worker_command(root)
        .env("CRFTY_AB_AV1", &absent)
        .env("CRFTY_FFMPEG", &absent)
        .env("CRFTY_FFPROBE", &absent)
        .output()?;
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr)?;
    assert!(error.contains("ab-av1, FFmpeg and ffprobe"));
    assert!(!error.contains(root.to_string_lossy().as_ref()));
    Scratch::open(root)?;
    Ok(())
}

#[test]
#[ignore = "requires the native media toolchain"]
fn headless_search_retry_encode_and_expiry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let input = root.join("source.mkv");
    let output = root.join("received.mkv");
    let data = root.join("forbidden");
    fs::write(&data, b"no queue database")?;
    let status = Command::new(env::var("CRFTY_FFMPEG")?)
        .args([
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=24:duration=3",
            "-c:v",
            "ffv1",
        ])
        .arg(&input)
        .status()?;
    assert!(status.success());
    let video = fs::read(&input)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let token = "ac".repeat(32);
    worker_profile(root, listener.local_addr()?.port(), &token)?;
    let mut worker = Worker(worker_command(root).env("CRFTY_DATA_DIR", &data).spawn()?);
    let session: Session = serde_json::from_value(json!(vec![1u8; 32]))?;
    let mut profile = AnalysisProfile {
        preset: 12,
        samples: Some(1),
        sample_duration_ms: 1000,
        max_encoded_percent_basis_points: 50_000,
        ..AnalysisProfile::production()
    };
    let mut step = Step {
        slot: SLOT,
        claim: ClaimId(1),
        run: RunId(1),
        number: 1,
    };
    let mut operation = Operation::Search {
        target: QualityTarget(100),
    };
    let mut downloads = 0;
    let mut held = None;
    let mut received = false;
    let mut retry = None;
    let mut waiting = None;
    let mut expired = false;
    let mut admitted = None;
    let started = Instant::now();
    loop {
        if let Some(status) = worker.0.try_wait()? {
            assert!(
                expired && !status.success(),
                "worker exited before expiry: {status}"
            );
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(180),
            "worker timed out at {step:?}"
        );
        let (stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        stream.set_nonblocking(false)?;
        let mut exchange = Exchange::read(stream, &token)?;
        if exchange.path != "/worker/v1" {
            assert_eq!(
                exchange.assignment,
                Some(json!({"session":session,"step":step}))
            );
            match exchange.path.as_str() {
                "/worker/v1/input" => {
                    downloads += 1;
                    assert_eq!(step.number, 1);
                    write!(
                        exchange.stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\ncrfty-media: {}\r\nConnection: close\r\n\r\n",
                        video.len(),
                        metadata(&video)
                    )?;
                    if downloads == 1 {
                        held = Some(exchange.stream);
                    } else {
                        exchange.stream.write_all(&video)?;
                    }
                }
                "/worker/v1/candidate" => {
                    assert!(!received && step.number == 3 && downloads == 1);
                    let receipt = metadata(&exchange.body);
                    assert_eq!(exchange.media, Some(receipt.clone()));
                    fs::write(&output, &exchange.body)?;
                    // Lose the upload receipt after accepting all bytes.
                    received = true;
                }
                _ => return Err("unexpected endpoint".into()),
            }
            continue;
        }
        let reply = match serde_json::from_slice::<Request>(&exchange.body)? {
            Request::Register { capabilities, .. } => {
                profile.revisions.ab_av1 = format!("blake2b:{}", capabilities.ab_av1_digest);
                profile.revisions.ffmpeg = format!("blake2b:{}", capabilities.ffmpeg_digest);
                profile.revisions.encoder = profile.revisions.ffmpeg.clone();
                Response::Registered {
                    session,
                    slot: SLOT,
                    lease_seconds: 30,
                }
            }
            Request::Renew { session: id } if id == session => {
                if let Some(mut stream) = held.take() {
                    stream.write_all(&video)?;
                }
                Response::Accepted
            }
            Request::Ready { session: id, after } if id == session => {
                assert_eq!(after, (step.run == RunId(2)).then_some(RunId(1)));
                admitted = Some(step.run);
                Response::Accepted
            }
            Request::Poll { session: id } if id == session => {
                if admitted != Some(step.run) {
                    Response::Idle
                } else if let Some(previous) = waiting.take() {
                    Response::Waiting { previous }
                } else if downloads == 2 {
                    expired = true;
                    Response::Rejected
                } else {
                    Response::Attempt {
                        step,
                        operation,
                        profile: profile.clone(),
                    }
                }
            }
            Request::Settlement {
                session: id,
                step: candidate,
            } if id == session && received => {
                assert_eq!(candidate, step);
                assert_eq!(step.number, 3);
                step = Step {
                    slot: SLOT,
                    claim: ClaimId(2),
                    run: RunId(2),
                    number: 1,
                };
                Response::Settlement(Settlement::Accepted)
            }
            Request::Report {
                session: id,
                report,
            } if id == session => {
                assert_eq!(report.step, step);
                assert_eq!(step.run, RunId(1));
                match (step.number, report.outcome) {
                    (1, Outcome::NoMatch { .. }) => {
                        // Lose the first reply. The retry must carry the exact
                        // settled report, including the original elapsed time.
                        let Some(original) = retry.take() else {
                            retry = Some(report);
                            continue;
                        };
                        assert_eq!(original, report);
                        waiting = Some(step);
                        step.number += 1;
                        operation = Operation::Search {
                            target: QualityTarget(80),
                        };
                    }
                    (2, Outcome::Searched(measurement)) => {
                        step.number += 1;
                        operation = Operation::Encode {
                            crf: measurement.crf,
                        };
                    }
                    _ => return Err(format!("unexpected report {report:?}").into()),
                }
                Response::Accepted
            }
            _ => return Err("wrong session".into()),
        };
        exchange.reply(reply)?;
    }
    assert!(received && downloads == 2 && held.is_none());
    assert_eq!(fs::read(data)?, b"no queue database");
    let check = Command::new(env::var("CRFTY_FFPROBE")?)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "csv=p=0",
        ])
        .arg(output)
        .output()?;
    assert!(check.status.success());
    assert_eq!(String::from_utf8(check.stdout)?.trim(), "av1");
    Ok(())
}

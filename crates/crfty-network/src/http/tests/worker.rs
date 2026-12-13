use super::{CLIENT_DEADLINE, Stream, TestResult, listen, local_server, runtime};
use crate::{Profile, wire};
use crfty_core::{
    AnalysisIntent, Command, ContentKey, Crf, DecodeMode, DestructiveIdentity, FileSystemId,
    FileTimeNs, LocatedTool, LocatedTools, MediaContainer, MediaObservation,
    Operation as QueueOperation, OutputTarget, OverwriteDecision, PathBinding, PathHash,
    QualityTarget, QueueAddRequest, QueueCommand, Reply, SessionCommand, SystemCommand,
    TimestampReliability, ToolAvailability, ToolRevisions, ToolSource, ToolVerification,
    VideoCodec, VideoMeta, WorkerCommand,
};
use crfty_engine::{
    driver::DriverHandle,
    job::CancellationSource,
    worker::{Capabilities, Operation, Outcome, Report, Request, Response, WorkerPool},
};
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn post(port: u16, path: &str, token: &str, body: &str) -> Result<String> {
    let mut stream = Stream::connect((std::net::Ipv4Addr::LOCALHOST, port))?;
    stream.set_read_timeout(Some(CLIENT_DEADLINE))?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

fn observed() -> MediaObservation {
    MediaObservation {
        changed_ns: None,
        path_hash: PathHash("synthetic".into()),
        binding: PathBinding {
            identity: DestructiveIdentity {
                file_id: FileSystemId::Unix {
                    device: 1,
                    inode: 10,
                },
                size: 10_000,
                modified_ns: Some(FileTimeNs(1)),
            },
            content_key: ContentKey("synthetic".into()),
        },
        metadata: VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 10_000,
            audio: Vec::new(),
            subtitle_count: 0,
        },
    }
}

fn local_tools() -> ToolAvailability {
    let tool = LocatedTool {
        path: "server-tools".into(),
        source: ToolSource::SearchPath,
    };
    ToolAvailability::Located {
        tools: LocatedTools {
            ab_av1: tool.clone(),
            ffmpeg: tool.clone(),
            ffprobe: tool,
        },
        verification: ToolVerification::Verified {
            revisions: ToolRevisions {
                ab_av1: "server".into(),
                ffmpeg: "server".into(),
                encoder: "server".into(),
            },
            hardware_decoders: Default::default(),
        },
    }
}

fn register(nonce: u8) -> Request {
    Request::Register {
        nonce: [nonce; 32],
        capabilities: Capabilities {
            platform: crfty_core::WorkerPlatform {
                os: crfty_core::WorkerOs::Windows,
                architecture: crfty_core::WorkerArchitecture::X86_64,
            },
            ab_av1_digest: "a".repeat(128),
            ffmpeg_digest: "f".repeat(128),
            hardware_decoders: Default::default(),
        },
    }
}

#[test]
fn loopback_worker_can_only_report_the_authorized_step_once() -> TestResult {
    let (listener, port) = local_server()?;
    let controller = "a".repeat(64);
    let worker = "b".repeat(64);
    let profile = |token: &str| {
        Profile::new(port, controller.clone())?.with_worker(Profile::new(port, token.into())?)
    };
    assert!(profile(&controller).is_err());
    let mut profile = profile(&worker)?;
    let seconds = Arc::new(AtomicU64::new(0));
    let now = Instant::now();
    let clock = seconds.clone();
    let pool =
        WorkerPool::with_clock(move || now + Duration::from_secs(clock.load(Ordering::Relaxed)));
    profile
        .workers
        .as_mut()
        .ok_or("missing worker configuration")?
        .1 = pool.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    let server = thread::spawn(move || {
        runtime()?.block_on(async {
            let listener =
                tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
            listen(
                listener,
                profile,
                || stopped.load(Ordering::Relaxed),
                |_| wire::Response::Accepted,
            )
            .await
        })
    });
    let call = |request| -> Result<Response> {
        let response = post(
            port,
            "/worker/v1",
            &worker,
            &serde_json::to_string(&request)?,
        )?;
        let (_, body) = response.split_once("\r\n\r\n").ok_or("invalid HTTP")?;
        Ok(serde_json::from_str(body)?)
    };
    assert!(post(port, "/worker/v1", &controller, "{}")?.starts_with("HTTP/1.1 401"));
    assert!(post(port, "/controller/v1", &worker, r#""start""#)?.starts_with("HTTP/1.1 401"));
    let mut injected = serde_json::to_value(register(1))?;
    let fields = injected
        .get_mut("register")
        .and_then(|v| v.as_object_mut())
        .ok_or("missing registration")?;
    fields.insert("command".into(), "run".into());
    assert!(post(port, "/worker/v1", &worker, &injected.to_string())?.starts_with("HTTP/1.1 400"));
    let Response::Registered {
        session,
        slot,
        lease_seconds,
    } = call(register(1))?
    else {
        return Err("registration failed".into());
    };
    assert!(
        matches!(call(register(1))?,Response::Registered { session: other, .. } if other == session)
    );
    let mut changed = register(1);
    if let Request::Register { capabilities, .. } = &mut changed {
        capabilities.ffmpeg_digest = "c".repeat(128);
    }
    assert!(call(changed)? == Response::Rejected);
    let mut owner = pool.reserve().ok_or("registration missing")?;
    assert!(pool.reserve().is_none());
    let directory = tempfile::tempdir()?;
    let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
    let sender = &driver.commands;
    let add = QueueAddRequest {
        input: directory.path().join("hidden-input.mkv"),
        path_hash: None,
        identity: None,
        timestamp_reliability: TimestampReliability::Unknown,
        operation: QueueOperation::Convert,
        intent: AnalysisIntent::Refresh,
        output_target: OutputTarget::SeparateFolder {
            directory: directory.path().join("output"),
            source_root: None,
        },
        overwrite: OverwriteDecision::FollowSettings,
    };
    sender.submit(Command::Queue(QueueCommand::AddMany {
        requests: vec![add],
    }))?;
    sender.submit(Command::System(SystemCommand::ToolsDiscovered {
        availability: local_tools(),
    }))?;
    sender.submit(Command::Session(SessionCommand::Start))?;
    let Reply::Reserved(Some(reserved)) =
        sender.submit(Command::Worker(WorkerCommand::ReserveNext))?
    else {
        return Err("reservation failed".into());
    };
    let cancel = CancellationSource::new();
    let prepared = owner.prepare(sender, &reserved, Box::new(observed()), cancel.token())?;
    let Reply::Claimed(Some(claim)) = prepared else {
        return Err(format!("no assignment {prepared:?}").into());
    };
    assert_eq!(claim.spec.slot, slot);
    assert_eq!(
        claim.spec.execution.profile.ffmpeg_revision,
        format!("blake2b:{}", "f".repeat(128))
    );
    assert!(call(Request::Poll { session })? == Response::Idle);
    let operation = Operation::Search {
        target: QualityTarget(95),
    };
    let step = owner.authorize(operation, DecodeMode::Software)?;
    let assignment = call(Request::Poll { session })?;
    assert!(matches!(&assignment, Response::Attempt { step: id, .. } if *id == step));
    assert!(!serde_json::to_string(&assignment)?.contains("hidden-input"));
    assert!(call(Request::Poll { session })? == assignment);
    let Response::Registered { session: other, .. } = call(register(2))? else {
        return Err("second registration failed".into());
    };
    post(
        port,
        "/controller/v1",
        &controller,
        r#"{"view":{"offset":0}}"#,
    )?;
    assert!(call(Request::Poll { session })? == assignment);
    let report = Report {
        step,
        outcome: Outcome::NoMatch,
        elapsed_ms: 30,
    };
    assert!(
        call(Request::Report {
            session: other,
            report
        })? == Response::Rejected
    );
    assert!(
        call(Request::Report {
            session,
            report: Report {
                outcome: Outcome::Encoded { bytes: 10 },
                ..report
            }
        })? == Response::Rejected
    );
    for stale in [
        crfty_engine::worker::Step { number: 0, ..step },
        crfty_engine::worker::Step {
            claim: crfty_core::ClaimId(0),
            ..step
        },
        crfty_engine::worker::Step {
            run: crfty_core::RunId(0),
            ..step
        },
        crfty_engine::worker::Step {
            slot: crfty_core::ExecutionSlotId::LOCAL,
            ..step
        },
    ] {
        assert!(
            call(Request::Report {
                session,
                report: Report {
                    step: stale,
                    ..report
                }
            })? == Response::Rejected
        );
    }
    assert!(call(Request::Report { session, report })? == Response::Accepted);
    assert_eq!(owner.take_report()?, Some(report));
    let retry = owner.authorize(
        Operation::Search {
            target: QualityTarget(94),
        },
        DecodeMode::Software,
    )?;
    assert_ne!(retry, step);
    assert!(call(Request::Report { session, report })? == Response::Accepted);
    assert!(owner.take_report()?.is_none());
    assert!(
        call(Request::Report {
            session,
            report: Report {
                elapsed_ms: 1,
                ..report
            }
        })? == Response::Rejected
    );
    seconds.store(lease_seconds - 1, Ordering::Relaxed);
    assert!(call(Request::Renew { session })? == Response::Accepted);
    seconds.store(lease_seconds, Ordering::Relaxed);
    assert!(call(Request::Poll { session: other })? == Response::Rejected);
    cancel.cancel();
    assert!(call(Request::Poll { session })? == Response::Cancel { step: retry });
    assert!(
        call(Request::Report {
            session,
            report: Report {
                step: retry,
                ..report
            }
        })? == Response::Rejected
    );
    let cancelled = Report {
        step: retry,
        outcome: Outcome::Cancelled,
        ..report
    };
    assert!(
        call(Request::Report {
            session,
            report: cancelled
        })? == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(cancelled));
    assert!(
        owner
            .authorize(Operation::Encode { crf: Crf(30000) }, DecodeMode::Software)
            .is_err()
    );
    assert_eq!(owner.settle()?, Reply::Accepted);
    assert!(WorkerPool::default().handle(Request::Poll { session }) == Response::Rejected);
    seconds.store(2 * lease_seconds, Ordering::Relaxed);
    assert!(
        call(Request::Report {
            session,
            report: cancelled
        })? == Response::Rejected
    );
    stop.store(true, Ordering::Relaxed);
    server.join().map_err(|_| "listener panic")??;
    driver.shutdown()?;
    Ok(())
}

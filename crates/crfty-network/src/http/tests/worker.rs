use super::{CLIENT_DEADLINE, Stream, TestResult, listen, local_server, runtime};
use crate::{Profile, wire};
use crfty_core::{
    AnalysisAttempt, AnalysisIntent, ClaimedJob, Command, ContentKey, Crf, DecodeMode,
    DestructiveIdentity, FailureFacts, FailureKind, FileSystemId, FileTimeNs, HardwareDecoder,
    ItemOutcome, LocatedTool, LocatedTools, MediaContainer, MediaObservation,
    Operation as QueueOperation, OutputTarget, OverwriteDecision, PathBinding, PathHash,
    QualityScore, QualityTarget, QueueAddRequest, QueueCommand, Reply, SessionCommand,
    SourceAssessment, SystemCommand, TimestampReliability, ToolAvailability, ToolRevisions,
    ToolSource, ToolVerification, UnixMillis, VideoCodec, VideoMeta, WorkerCommand,
};
use crfty_engine::{
    driver::DriverHandle,
    job::CancellationSource,
    worker::{
        Capabilities, Operation, Outcome, RemoteSlot, Report, Request, Response, Shutdown,
        WorkerPool,
    },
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
        observed_at: crfty_core::UnixMillis(10),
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

fn test_pool() -> (WorkerPool, Arc<AtomicU64>) {
    let seconds = Arc::new(AtomicU64::new(0));
    let clock = seconds.clone();
    let now = Instant::now();
    let pool =
        WorkerPool::with_clock(move || now + Duration::from_secs(clock.load(Ordering::Relaxed)));
    (pool, seconds)
}

fn add_conversion(driver: &DriverHandle, directory: &tempfile::TempDir) -> TestResult {
    let add = QueueAddRequest {
        input: directory.path().join("hidden-input.mkv"),
        path_hash: None,
        identity: None,
        timestamp_reliability: TimestampReliability::Unknown,
        operation: QueueOperation::Convert,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: OutputTarget::SeparateFolder {
            directory: directory.path().join("output"),
            source_root: None,
        },
        overwrite: OverwriteDecision::FollowSettings,
    };
    let reply = driver
        .commands
        .submit(Command::Queue(QueueCommand::AddMany {
            requests: vec![add],
        }))?;
    assert!(matches!(reply, Reply::QueueAdded(summary) if summary.added == 1));
    Ok(())
}

fn prepare(
    driver: &DriverHandle,
    owner: &mut RemoteSlot,
    cancel: &CancellationSource,
) -> Result<Box<ClaimedJob>> {
    let reserved = reserve_conversion(driver)?;
    let prepared = owner.prepare(
        &driver.commands,
        &reserved,
        Box::new(observed()),
        cancel.clone(),
    )?;
    let Reply::Claimed(Some(claim)) = prepared else {
        return Err(format!("no assignment {prepared:?}").into());
    };
    Ok(claim)
}

fn reserve_conversion(driver: &DriverHandle) -> Result<Box<crfty_core::ReservedJob>> {
    let sender = &driver.commands;
    sender.submit(Command::System(SystemCommand::ToolsDiscovered {
        availability: local_tools(),
    }))?;
    sender.submit(Command::Session(SessionCommand::Start))?;
    let Reply::Reserved(Some(reserved)) =
        sender.submit(Command::Worker(WorkerCommand::ReserveNext))?
    else {
        return Err("reservation failed".into());
    };
    Ok(reserved)
}

#[test]
fn draining_a_reserved_slot_does_not_admit_or_cancel_the_queue_reservation() -> TestResult {
    let pool = WorkerPool::default();
    let Response::Registered { session, .. } = pool.handle(register(1)) else {
        return Err("registration failed".into());
    };
    assert!(
        pool.handle(Request::Ready {
            session,
            after: None
        }) == Response::Accepted
    );
    let mut owner = pool.reserve().ok_or("worker did not accept readiness")?;
    let directory = tempfile::tempdir()?;
    let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
    add_conversion(&driver, &directory)?;
    let reserved = reserve_conversion(&driver)?;
    assert!(
        pool.handle(Request::Shutdown {
            session,
            action: Shutdown::Drain
        }) == Response::Accepted
    );
    assert!(pool.handle(Request::Poll { session }) == Response::Closing);
    let cancel = CancellationSource::new();
    assert_eq!(
        owner.prepare(
            &driver.commands,
            &reserved,
            Box::new(observed()),
            cancel.clone()
        )?,
        Reply::RequiresLocal
    );
    assert!(!cancel.token().is_cancelled());
    drop(owner);
    assert!(pool.handle(Request::Poll { session }) == Response::Closed);
    assert!(pool.reserve().is_none());

    let Response::Registered { session: next, .. } = pool.handle(register(2)) else {
        return Err("registration failed".into());
    };
    assert!(
        pool.handle(Request::Ready {
            session: next,
            after: None
        }) == Response::Accepted
    );
    let mut next_owner = pool
        .reserve()
        .ok_or("second worker did not accept readiness")?;
    assert!(
        matches!(next_owner.prepare(&driver.commands, &reserved, Box::new(observed()), cancel)?, Reply::Claimed(Some(job)) if job.spec.run_id == reserved.run_id)
    );
    driver.shutdown()?;
    Ok(())
}

#[test]
fn stopping_closes_admission_before_revoking_an_unpolled_attempt() -> TestResult {
    let pool = WorkerPool::default();
    let Response::Registered { session, .. } = pool.handle(register(1)) else {
        return Err("registration failed".into());
    };
    assert!(
        pool.handle(Request::Ready {
            session,
            after: None
        }) == Response::Accepted
    );
    let mut owner = pool.reserve().ok_or("worker did not accept readiness")?;
    let directory = tempfile::tempdir()?;
    let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
    add_conversion(&driver, &directory)?;
    let cancel = CancellationSource::new();
    prepare(&driver, &mut owner, &cancel)?;
    let target = QualityTarget(95);
    let step = owner.authorize(Operation::Search { target }, DecodeMode::Software)?;
    assert!(
        pool.handle(Request::Shutdown {
            session,
            action: Shutdown::Stop
        }) == Response::Accepted
    );
    assert!(cancel.token().is_cancelled());
    assert!(pool.reserve().is_none());
    assert!(pool.handle(Request::Poll { session }) == Response::Cancel { step });
    let report = Report {
        step,
        elapsed_ms: 0,
        outcome: Outcome::Cancelled,
    };
    assert!(pool.handle(Request::Report { session, report }) == Response::Accepted);
    assert_eq!(owner.take_report()?, Some(report));
    assert!(pool.handle(Request::Poll { session }) != Response::Closed);
    assert_eq!(owner.settle()?, Reply::Accepted);
    assert!(pool.handle(Request::Poll { session }) == Response::Closed);
    assert!(
        pool.handle(Request::Ready {
            session,
            after: Some(step.run)
        }) == Response::Rejected
    );
    assert!(pool.reserve().is_none());
    driver.shutdown()?;
    Ok(())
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
    let (pool, seconds) = test_pool();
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
    for endpoint in ["/worker/v1/input", "/worker/v1/candidate"] {
        assert!(post(port, endpoint, &controller, "")?.starts_with("HTTP/1.1 401"));
        assert!(post(port, endpoint, &worker, "")?.starts_with("HTTP/1.1 400"));
    }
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
    assert!(pool.reserve().is_none());
    assert!(
        call(Request::Ready {
            session,
            after: None
        })? == Response::Accepted
    );
    let mut owner = pool.reserve().ok_or("registration missing")?;
    assert!(pool.reserve().is_none());
    let directory = tempfile::tempdir()?;
    let driver = DriverHandle::start(directory.path(), directory.path().join("config.json"))?;
    add_conversion(&driver, &directory)?;
    let cancel = CancellationSource::new();
    let claim = prepare(&driver, &mut owner, &cancel)?;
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
    assert!(
        call(Request::Ready {
            session,
            after: None
        })? == Response::Accepted
    );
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
        outcome: Outcome::NoMatch { last: None },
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
    assert!(pool.reserve().is_none());
    assert!(
        call(Request::Ready {
            session,
            after: Some(step.run)
        })? == Response::Accepted
    );
    assert!(pool.reserve().is_some());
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

fn interrupt(driver: DriverHandle, claim: &ClaimedJob) -> TestResult {
    let spec = &claim.spec;
    assert_eq!(
        driver
            .commands
            .submit(Command::Worker(WorkerCommand::Terminal {
                item_id: spec.item_id,
                claim_id: spec.claim_id,
                run_id: spec.run_id,
                outcome: ItemOutcome::Failed(FailureFacts::new(
                    FailureKind::EncodeStart,
                    "interrupted"
                )),
                at: UnixMillis(2_000_000_000_000),
                phase_spans: Vec::new(),
                final_telemetry: None,
            }))?,
        Reply::Accepted
    );
    driver.shutdown()?;
    Ok(())
}

#[test]
fn settled_search_survives_expiry_and_restart_only_for_the_measured_profile() -> TestResult {
    let directory = tempfile::tempdir()?;
    let start = || DriverHandle::start(directory.path(), directory.path().join("config.json"));
    let driver = start()?;
    add_conversion(&driver, &directory)?;
    let (pool, seconds) = test_pool();
    let mut request = register(1);
    if let Request::Register { capabilities, .. } = &mut request {
        capabilities
            .hardware_decoders
            .insert(HardwareDecoder::H264Cuvid);
    }
    let Response::Registered {
        session,
        lease_seconds,
        ..
    } = pool.handle(request)
    else {
        return Err("registration failed".into());
    };
    assert!(
        pool.handle(Request::Ready {
            session,
            after: None
        }) == Response::Accepted
    );
    let mut owner = pool.reserve().ok_or("registration missing")?;
    let claim = prepare(&driver, &mut owner, &CancellationSource::new())?;
    assert_eq!(
        claim.spec.execution.profile.decode_mode,
        DecodeMode::Hardware(HardwareDecoder::H264Cuvid)
    );
    let crf = Crf(30_000);
    let encode = Operation::Encode { crf };
    let software = DecodeMode::Software;
    assert!(owner.authorize(encode, software).is_err());
    let search = |target| Operation::Search {
        target: QualityTarget(target),
    };
    let first = Report {
        step: owner.authorize(search(95), software)?,
        outcome: Outcome::NoMatch { last: None },
        elapsed_ms: 100,
    };
    assert!(
        pool.handle(Request::Report {
            session,
            report: first
        }) == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(first));
    let success = Report {
        step: owner.authorize(search(94), software)?,
        outcome: Outcome::Searched(crfty_core::SearchMeasurement {
            crf,
            score: QualityScore(9_540),
            predicted_size: 6_000,
            predicted_percent_basis_points: 6_000,
            predicted_duration_ms: 90_000,
            background_cores: None,
            from_cache: true,
        }),
        elapsed_ms: 100,
    };
    assert!(
        pool.handle(Request::Report {
            session,
            report: success
        }) == Response::Accepted
    );
    seconds.store(lease_seconds, Ordering::Relaxed);
    assert!(
        pool.handle(Request::Report {
            session,
            report: success
        }) == Response::Rejected
    );
    assert_eq!(owner.take_report()?, Some(success));
    let failed = AnalysisAttempt {
        target: QualityTarget(95),
        last_measurement: None,
    };
    assert_eq!(
        owner.record_analysis(SourceAssessment::Matched, vec![failed.clone()])?,
        Reply::Accepted
    );
    assert!(matches!(
        owner.record_analysis(SourceAssessment::Matched, vec![])?,
        Reply::Rejected { .. }
    ));
    assert_eq!(owner.authorize(encode, software), Err("worker expired"));
    assert_eq!(owner.settle()?, Reply::Accepted);
    interrupt(driver, &claim)?;

    for same_tools in [false, true] {
        let driver = start()?;
        assert_eq!(
            driver.commands.submit(Command::Queue(QueueCommand::Retry {
                item_id: claim.spec.item_id,
                patch: None
            }))?,
            Reply::Accepted
        );
        let pool = WorkerPool::default();
        let mut request = register(2);
        if !same_tools && let Request::Register { capabilities, .. } = &mut request {
            capabilities.ffmpeg_digest = "c".repeat(128);
        }
        let Response::Registered { session, .. } = pool.handle(request) else {
            return Err("registration failed".into());
        };
        assert!(
            pool.handle(Request::Ready {
                session,
                after: None
            }) == Response::Accepted
        );
        let mut owner = pool.reserve().ok_or("registration missing")?;
        let retry = prepare(&driver, &mut owner, &CancellationSource::new())?;
        let selected = retry.spec.action.selected_analysis();
        if same_tools {
            let found = selected.ok_or("settled search missing after restart")?;
            assert_eq!(found.profile, retry.spec.execution.profile);
            assert_eq!(found.profile.decode_mode, software);
            assert_eq!(found.successful_target, QualityTarget(94));
            assert_eq!(found.failed_attempts, std::slice::from_ref(&failed));
            assert_eq!(found.measurement.crf, crf);
            assert!(found.measurement.from_cache);
            assert!(owner.authorize(search(95), software).is_err());
            assert!(
                owner
                    .authorize(Operation::Encode { crf: Crf(1) }, software)
                    .is_err()
            );
            // A reusable measurement alone cannot authorize an encode.
            // Only the output ledger can supply a verified stage.
            assert!(owner.authorize(encode, software).is_err());
        } else {
            assert!(selected.is_none());
            let report = Report {
                step: owner.authorize(search(95), software)?,
                ..success
            };
            assert!(pool.handle(Request::Report { session, report }) == Response::Accepted);
            assert_eq!(owner.take_report()?, Some(report));
            assert!(owner.authorize(encode, software).is_err());
            assert!(matches!(
                owner.record_analysis(SourceAssessment::IdentityDiffers, vec![])?,
                Reply::Rejected { .. }
            ));
            assert!(owner.authorize(encode, software).is_err());
        }
        assert_eq!(owner.settle()?, Reply::Accepted);
        interrupt(driver, &retry)?;
    }
    Ok(())
}

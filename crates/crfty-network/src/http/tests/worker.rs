use super::{
    super::{
        MAX_WORKER_REQUEST_BYTES, WORKER_PATH, decode, encode, error_response,
        worker::retry_request,
    },
    CLIENT_DEADLINE, Stream, TestResult, listen, local_server, runtime,
};
use crate::{Client, Profile, RequestError, WorkerError, wire};
use crfty_core::{
    AnalysisAttempt, AnalysisIntent, ClaimedJob, ContentKey, Crf, DecodeMode, DestructiveIdentity,
    FailureFacts, FailureKind, FileSystemId, FileTimeNs, HardwareDecoder, ItemOutcome, LocatedTool,
    LocatedTools, MAX_SEARCH_TRIALS, MediaContainer, MediaObservation, Operation as QueueOperation,
    OutputTarget, OverwriteDecision, PathBinding, PathHash, Preparation, QualityScore,
    QualityTarget, QueueAddRequest, QueueCommand, SearchMeasurement, SessionCommand, SystemCommand,
    TimestampReliability, ToolAvailability, ToolRevisions, ToolSource, ToolVerification,
    UnixMillis, VMAF_SCORE_FIXED_SCALE, VideoCodec, VideoMeta, WorkerCommand,
};
use crfty_engine::{
    driver::{CommandError, DriverHandle},
    job::CancellationSource,
    worker::{Capabilities, Outcome, RemoteSlot, Report, Request, Response, Shutdown, WorkerPool},
};
use hyper::{StatusCode, service::service_fn};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::time::timeout;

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

#[test]
fn worker_retries_unavailable_but_returns_authorization_failure() -> TestResult {
    let (listener, port) = local_server()?;
    let profile = Profile::new(port, "bf".repeat(32))?;
    let client = Client::new(Profile::new(port, "bf".repeat(32))?)?;
    let server = thread::spawn(move || -> io::Result<()> {
        runtime().map_err(io::Error::other)?.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            for status in [
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::OK,
                StatusCode::UNAUTHORIZED,
            ] {
                let (socket, _) = timeout(CLIENT_DEADLINE, listener.accept())
                    .await
                    .map_err(io::Error::other)??;
                let authorization = &profile.authorization;
                let service = service_fn(move |request| async move {
                    assert!(matches!(
                        decode::<Request>(request, authorization, WORKER_PATH).await,
                        Ok(Request::Register { nonce, .. }) if nonce == [1; 32]
                    ));
                    let reply = if status == StatusCode::OK {
                        encode(&Response::Rejected).unwrap_or_else(error_response)
                    } else {
                        error_response(status)
                    };
                    Ok::<_, Infallible>(reply)
                });
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(TokioIo::new(socket), service)
                    .await
                    .map_err(io::Error::other)?;
            }
            Ok(())
        })
    });
    let result = retry_request(&client, &register(1));
    let refused = retry_request(&client, &register(1));
    server.join().map_err(|_| "test server panicked")??;
    assert!(matches!(result, Ok(Response::Rejected)));
    assert_eq!(
        refused.err(),
        Some(WorkerError::Request(RequestError::Unauthorized)),
    );
    Ok(())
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
            revisions: crfty_core::ToolRevisions {
                ab_av1: format!("blake2b:{}", "a".repeat(128)),
                ffmpeg: format!("blake2b:{}", "f".repeat(128)),
                encoder: format!("probe:{}", "e".repeat(32)),
            },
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
        parameters: crfty_core::JobParameters {
            operation: QueueOperation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::SeparateFolder {
                directory: directory.path().join("output"),
                source_root: None,
            },
            overwrite: OverwriteDecision::FollowSettings,
        },
    };
    assert_eq!(driver.commands.add_to_queue(vec![add])?.added, 1);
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
    let Preparation::Claimed(claim) = prepared else {
        return Err(format!("no assignment {prepared:?}").into());
    };
    Ok(claim)
}

fn reserve_conversion(driver: &DriverHandle) -> Result<Box<crfty_core::ReservedJob>> {
    let sender = &driver.commands;
    sender.submit_system(SystemCommand::ToolsDiscovered {
        availability: local_tools(),
    })?;
    sender.submit_session(SessionCommand::Start)?;
    let Some(reserved) = sender.reserve_next(Default::default())? else {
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
        Preparation::WorkerUnavailable
    );
    assert!(!cancel.is_cancelled());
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
        matches!(next_owner.prepare(&driver.commands, &reserved, Box::new(observed()), cancel)?, Preparation::Claimed(job) if job.spec.run_id == reserved.run_id)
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
    let step = owner.authorize_search(target, DecodeMode::Software)?;
    assert!(
        pool.handle(Request::Shutdown {
            session,
            action: Shutdown::Stop
        }) == Response::Accepted
    );
    assert!(cancel.is_cancelled());
    assert!(pool.reserve().is_none());
    assert!(pool.handle(Request::Poll { session }) == Response::Cancel { step });
    let report = Report {
        step,
        elapsed_ms: 0,
        outcome: Outcome::Cancelled,
        trials: Vec::new(),
    };
    assert!(
        pool.handle(Request::Report {
            session,
            report: report.clone()
        }) == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(report.clone()));
    assert!(pool.handle(Request::Poll { session }) != Response::Closed);
    owner.settle()?;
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
    let server = thread::spawn(move || -> io::Result<()> {
        runtime().map_err(io::Error::other)?.block_on(async {
            let listener = tokio::net::TcpListener::from_std(listener)?;
            listen(
                listener,
                profile,
                || stopped.load(Ordering::Relaxed),
                |_| wire::Response::Accepted,
            )
            .await
            .map_err(io::Error::other)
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
    let mut invalid = register(3);
    if let Request::Register { capabilities, .. } = &mut invalid {
        capabilities.revisions.encoder = "/private/encoder".into();
    }
    assert!(call(invalid)? == Response::Rejected);
    let mut changed = register(1);
    if let Request::Register { capabilities, .. } = &mut changed {
        capabilities.revisions.ffmpeg = format!("blake2b:{}", "c".repeat(128));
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
        claim.spec.execution.profile.revisions.ffmpeg,
        format!("blake2b:{}", "f".repeat(128))
    );
    assert!(call(Request::Poll { session })? == Response::Idle);
    let step = owner.authorize_search(QualityTarget(95), DecodeMode::Software)?;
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
    let widest = SearchMeasurement {
        crf: Crf(70_000),
        score: QualityScore(100 * VMAF_SCORE_FIXED_SCALE),
        predicted_size: u64::MAX,
        predicted_percent_basis_points: u32::MAX,
        predicted_duration_ms: u64::MAX,
        background_cores: None,
        from_cache: false,
    };
    let report = Report {
        step,
        outcome: Outcome::NoMatch,
        elapsed_ms: u64::MAX,
        trials: vec![Some(widest); MAX_SEARCH_TRIALS],
    };
    let mut oversized = report.clone();
    oversized.trials.push(None);
    assert!(
        call(Request::Report {
            session,
            report: oversized
        })? == Response::Rejected
    );
    assert!(
        post(
            port,
            "/worker/v1",
            &worker,
            &" ".repeat(MAX_WORKER_REQUEST_BYTES + 1)
        )?
        .starts_with("HTTP/1.1 413")
    );
    assert!(
        call(Request::Report {
            session: other,
            report: report.clone()
        })? == Response::Rejected
    );
    assert!(
        call(Request::Report {
            session,
            report: Report {
                outcome: Outcome::Encoded { bytes: 10 },
                ..report.clone()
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
                    ..report.clone()
                }
            })? == Response::Rejected
        );
    }
    assert!(
        call(Request::Report {
            session,
            report: report.clone()
        })? == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(report.clone()));
    let retry = owner.authorize_search(QualityTarget(94), DecodeMode::Software)?;
    assert_ne!(retry, step);
    assert!(
        call(Request::Report {
            session,
            report: report.clone()
        })? == Response::Accepted
    );
    assert!(owner.take_report()?.is_none());
    assert!(
        call(Request::Report {
            session,
            report: Report {
                elapsed_ms: 1,
                ..report.clone()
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
                ..report.clone()
            }
        })? == Response::Rejected
    );
    let cancelled = Report {
        step: retry,
        outcome: Outcome::Cancelled,
        ..report.clone()
    };
    assert!(
        call(Request::Report {
            session,
            report: cancelled.clone()
        })? == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(cancelled.clone()));
    assert!(
        owner
            .authorize_search(QualityTarget(94), DecodeMode::Software)
            .is_err()
    );
    owner.settle()?;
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
            report: cancelled.clone()
        })? == Response::Rejected
    );
    stop.store(true, Ordering::Relaxed);
    server.join().map_err(|_| "listener panic")??;
    driver.shutdown()?;
    Ok(())
}

fn interrupt(driver: DriverHandle, claim: &ClaimedJob) -> TestResult {
    let spec = &claim.spec;
    driver.commands.submit_worker(WorkerCommand::Terminal {
        item_id: spec.item_id,
        claim_id: spec.claim_id,
        run_id: spec.run_id,
        outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::EncodeStart, "interrupted")),
        at: UnixMillis(2_000_000_000_000),
        phase_spans: Vec::new(),
        searches: Vec::new(),
        final_telemetry: None,
    })?;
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
    let software = DecodeMode::Software;
    let first = Report {
        step: owner.authorize_search(QualityTarget(95), software)?,
        outcome: Outcome::NoMatch,
        elapsed_ms: 100,
        trials: Vec::new(),
    };
    assert!(
        pool.handle(Request::Report {
            session,
            report: first.clone()
        }) == Response::Accepted
    );
    assert_eq!(owner.take_report()?, Some(first));
    let success = Report {
        step: owner.authorize_search(QualityTarget(94), software)?,
        outcome: Outcome::Searched(SearchMeasurement {
            crf,
            score: QualityScore(9_540),
            predicted_size: 6_000,
            predicted_percent_basis_points: 6_000,
            predicted_duration_ms: 90_000,
            background_cores: None,
            from_cache: true,
        }),
        elapsed_ms: 100,
        trials: Vec::new(),
    };
    assert!(
        pool.handle(Request::Report {
            session,
            report: success.clone()
        }) == Response::Accepted
    );
    seconds.store(lease_seconds, Ordering::Relaxed);
    assert!(
        pool.handle(Request::Report {
            session,
            report: success.clone()
        }) == Response::Rejected
    );
    assert_eq!(owner.take_report()?, Some(success.clone()));
    let failed = AnalysisAttempt {
        target: QualityTarget(95),
        last_measurement: None,
    };
    owner.record_analysis(vec![failed.clone()])?;
    assert!(matches!(
        owner.record_analysis(vec![]),
        Err(CommandError::Rejected { .. })
    ));
    assert_eq!(
        owner.authorize_search(QualityTarget(95), software),
        Err("worker expired")
    );
    owner.settle()?;
    interrupt(driver, &claim)?;

    for change in ["ab-av1", "ffmpeg", "encoder", "none"] {
        let driver = start()?;
        driver.commands.submit_queue(QueueCommand::Retry {
            item_id: claim.spec.item_id,
            patch: None,
        })?;
        let pool = WorkerPool::default();
        let mut request = register(2);
        let Request::Register { capabilities, .. } = &mut request else {
            return Err("expected registration".into());
        };
        let revisions = &mut capabilities.revisions;
        match change {
            "ab-av1" => revisions.ab_av1 = format!("blake2b:{}", "c".repeat(128)),
            "ffmpeg" => revisions.ffmpeg = format!("blake2b:{}", "c".repeat(128)),
            "encoder" => revisions.encoder = format!("probe:{}", "c".repeat(32)),
            _ => {}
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
        if change == "none" {
            let found = selected.ok_or("settled search missing after restart")?;
            assert_eq!(found.profile, retry.spec.execution.profile);
            assert_eq!(found.profile.decode_mode, software);
            assert_eq!(found.successful_target, QualityTarget(94));
            assert_eq!(found.failed_attempts, std::slice::from_ref(&failed));
            assert_eq!(found.measurement.crf, crf);
            assert!(found.measurement.from_cache);
            assert!(owner.authorize_search(QualityTarget(95), software).is_err());
        } else {
            assert!(selected.is_none());
            let report = Report {
                step: owner.authorize_search(QualityTarget(95), software)?,
                ..success.clone()
            };
            assert!(
                pool.handle(Request::Report {
                    session,
                    report: report.clone()
                }) == Response::Accepted
            );
            assert_eq!(owner.take_report()?, Some(report.clone()));
            assert!(owner.authorize_search(QualityTarget(95), software).is_err());
        }
        owner.settle()?;
        interrupt(driver, &retry)?;
    }
    Ok(())
}

use super::*;
use crfty_core::{
    AnalysisIntent, ContentKey, DestructiveIdentity, EphemeralDelta, ExecutionSlotId, FileSystemId,
    FileTimeNs, ItemOutcome, JobPhase, JobProgress, JobSpec, LocatedTool, MediaContainer,
    MediaObservation, Operation, OutputTarget, OverwriteDecision, PathBinding, PathHash,
    QueueAddRequest, QueueItemState, RunId, Telemetry, TimestampReliability, ToolSource,
    UnixMillis, VideoCodec, VideoMeta, WorkerCommand,
};
use std::time::Duration;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;
const CAPACITY: usize = 16;
const EVENT_TIMEOUT: Duration = Duration::from_secs(5);

// Use the production driver and stream with the test supplying assignments.
fn start_driver(path: &Path) -> TestResult<(EngineOwner, EngineConnection, mpsc::Receiver<()>)> {
    let mut driver = DriverHandle::start(path, path.join("config.json"))?;
    let events = driver.take_events().ok_or("missing driver events")?;
    let lock = Arc::clone(&driver.lock);
    let inner = driver.commands.clone();
    let analysis = crate::analysis::AnalysisRuntime::start(inner.clone(), Arc::default())?;
    let (sender, receiver) = mpsc::sync_channel(CAPACITY);
    let reconnect = Arc::new(Mutex::new(None));
    let pending = Arc::clone(&reconnect);
    let (wake, wakes) = mpsc::channel();
    let forwarder = thread::Builder::new().spawn(move || {
        forward_events(events, sender, &pending, || {
            let _ = wake.send(());
        })
    })?;
    let owner = EngineOwner {
        workers: RuntimeWorkers {
            driver: Some(driver),
            supervisor: None,
            event_forwarder: Some(forwarder),
            analysis: Some(Arc::clone(&analysis)),
            runtimes: Vec::new(),
            recovery: crate::job::CancellationSource::default(),
        },
        lock: Arc::clone(&lock),
    };
    let connection = EngineConnection {
        commands: UserCommandSender {
            directory: path.to_path_buf(),
            lock: Arc::downgrade(&lock),
            inner,
            analysis,
        },
        events: receiver,
        reconnect,
    };
    Ok((owner, connection, wakes))
}

fn start_session(commands: &CommandSender) -> TestResult<()> {
    let requests = ["a.mkv", "b.mkv"].map(|name| QueueAddRequest {
        input: name.into(),
        path_hash: None,
        identity: None,
        timestamp_reliability: TimestampReliability::Unknown,
        operation: Operation::Analyze,
        intent: AnalysisIntent::Refresh,
        output_target: OutputTarget::Replace,
        overwrite: OverwriteDecision::FollowSettings,
    });
    assert!(matches!(
        commands.submit(Command::Queue(QueueCommand::AddMany {
            requests: requests.into(),
        }))?,
        Reply::QueueAdded(summary) if summary.added == 2
    ));
    let tool = |path: &str| LocatedTool {
        source: ToolSource::SearchPath,
        path: path.into(),
    };
    assert_eq!(
        commands.submit(Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Located {
                tools: LocatedTools {
                    ab_av1: tool("fixture-ab-av1"),
                    ffmpeg: tool("fixture-ffmpeg"),
                    ffprobe: tool("fixture-ffprobe"),
                },
                verification: ToolVerification::Verified {
                    revisions: ToolRevisions {
                        ab_av1: "fixture".to_owned(),
                        ffmpeg: "fixture".to_owned(),
                        encoder: "fixture".to_owned(),
                    },
                    hardware_decoders: BTreeSet::new(),
                },
            },
        }))?,
        Reply::Accepted
    );
    assert_eq!(
        commands.submit(Command::Session(SessionCommand::Start))?,
        Reply::Accepted
    );
    Ok(())
}

fn start_run(commands: &CommandSender, slot: ExecutionSlotId) -> TestResult<JobSpec> {
    let Reply::Reserved(Some(job)) =
        commands.submit(Command::Worker(WorkerCommand::ReserveNext))?
    else {
        return Err("expected a reservation".into());
    };
    let id = job.item_id.0;
    let observation = MediaObservation {
        observed_at: crfty_core::UnixMillis(10),
        changed_ns: None,
        path_hash: PathHash(format!("path-{id}")),
        binding: PathBinding {
            identity: DestructiveIdentity {
                file_id: FileSystemId::Unix {
                    device: 1,
                    inode: id,
                },
                size: 1000,
                modified_ns: Some(FileTimeNs(1)),
            },
            content_key: ContentKey(format!("content-{id}")),
        },
        metadata: VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 1000,
            size_bytes: 1000,
            audio: Vec::new(),
            subtitle_count: 0,
        },
    };
    let Reply::Claimed(Some(claim)) =
        commands.submit(Command::Worker(WorkerCommand::PrepareReserved {
            slot,
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            observation: Some(Box::new(observation)),
        }))?
    else {
        return Err("expected a prepared job".into());
    };
    assert_eq!(
        commands.submit(Command::Worker(WorkerCommand::Started {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(1000),
        }))?,
        Reply::Accepted
    );
    Ok(claim.spec)
}

fn sample(run_id: RunId, sequence: u64) -> Telemetry {
    Telemetry {
        run_id,
        sequence,
        phase: JobPhase::Analyzing,
        progress: JobProgress::Phase,
        fps_centi: None,
        eta_ms: None,
    }
}

fn finish(commands: &CommandSender, job: &JobSpec) -> TestResult<()> {
    assert_eq!(
        commands.submit(Command::Worker(WorkerCommand::Terminal {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }))?,
        Reply::Accepted
    );
    Ok(())
}

#[test]
fn reconnect_restores_each_active_run_after_overflow() -> TestResult<()> {
    let directory = tempfile::tempdir()?;
    let (owner, mut connection, wakes) = start_driver(directory.path())?;
    let commands = connection.commands.inner.clone();
    start_session(&commands)?;
    let a = start_run(&commands, ExecutionSlotId::LOCAL)?;
    let b = start_run(&commands, ExecutionSlotId(1))?;
    let pairs = CAPACITY as u64;
    for sequence in 1..=pairs {
        commands.publish_telemetry(sample(a.run_id, sequence));
        commands.committed_settings()?;
        commands.publish_telemetry(sample(b.run_id, sequence));
        commands.committed_settings()?;
    }
    // Each send attempt wakes the desktop. Wait for the full-buffer attempt
    // before draining, or the forwarder can refill the channel as we read.
    for _ in 0..=CAPACITY {
        wakes.recv_timeout(EVENT_TIMEOUT)?;
    }
    for _ in 0..CAPACITY {
        connection.events.recv_timeout(EVENT_TIMEOUT)?;
    }
    assert_eq!(
        connection.events.recv_timeout(EVENT_TIMEOUT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );

    assert!(connection.reconnect_events()?);
    let DriverEvent::ViewSnapshot(view) = connection.events.recv_timeout(EVENT_TIMEOUT)? else {
        return Err("expected a fresh snapshot after overflow".into());
    };
    let a_latest = sample(a.run_id, pairs);
    let b_latest = sample(b.run_id, pairs);
    assert_eq!(
        view.telemetry,
        [(a.run_id, a_latest.clone()), (b.run_id, b_latest)].into()
    );

    finish(&commands, &b)?;
    commands.publish_telemetry(sample(b.run_id, pairs + 1));
    commands.publish_telemetry(sample(a.run_id, pairs - 1));
    assert!(commands.request_view_snapshot()?);
    let mut cleared = Vec::new();
    let view = loop {
        match connection.events.recv_timeout(EVENT_TIMEOUT)? {
            DriverEvent::ViewSnapshot(view) => break view,
            DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared { run_id }) => {
                cleared.push(run_id);
            }
            DriverEvent::Ephemeral(EphemeralDelta::Telemetry(_)) => {
                return Err("stale telemetry was published".into());
            }
            _ => {}
        }
    };
    assert_eq!(cleared, [b.run_id]);
    assert_eq!(view.telemetry, [(a.run_id, a_latest)].into());
    assert!(view.app.durable.queue.iter().any(|item| {
        item.id == b.item_id && item.state == QueueItemState::Finished(ItemOutcome::Incomplete)
    }));

    finish(&commands, &a)?;
    assert_eq!(
        commands.submit(Command::Worker(WorkerCommand::Finished))?,
        Reply::Accepted
    );
    owner.shutdown()?;
    Ok(())
}

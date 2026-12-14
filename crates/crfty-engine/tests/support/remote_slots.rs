use std::{
    io::{self, Read},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use blake2::{Blake2b512, Digest};
use crfty_core::{
    Crf, ExecutionSlotId, FailureFacts, FailureKind, JobPhase, JobProgress, OutputDelta,
    QualityScore, SearchMeasurement, WorkerArchitecture, WorkerOs, WorkerPlatform,
};
use crfty_engine::worker::{
    Capabilities, Outcome, Report, Request, Response, Session, Settlement, Shutdown, Step,
    WorkerPool,
};
use crfty_engine::{
    ab_av1::{AbAv1Runtime, Scratch},
    tools::MediaTools,
    worker::executor,
};

use super::*;

struct Peer {
    pool: WorkerPool,
    session: Session,
    slot: ExecutionSlotId,
}

impl Peer {
    fn register(pool: WorkerPool) -> TestResult<Self> {
        let Response::Registered { session, slot, .. } = pool.handle(Request::Register {
            nonce: [1; 32],
            capabilities: Capabilities {
                platform: WorkerPlatform {
                    os: WorkerOs::Linux,
                    architecture: WorkerArchitecture::X86_64,
                },
                ab_av1_digest: "a".repeat(128),
                ffmpeg_digest: "b".repeat(128),
                hardware_decoders: Default::default(),
            },
        }) else {
            return Err("worker registration failed".into());
        };
        assert!(
            pool.handle(Request::Ready {
                session,
                after: None
            }) == Response::Accepted
        );
        Ok(Self {
            pool,
            session,
            slot,
        })
    }

    fn poll(&self) -> Response {
        self.pool.handle(Request::Poll {
            session: self.session,
        })
    }

    fn report(&self, step: Step, outcome: Outcome) -> Response {
        self.pool.handle(Request::Report {
            session: self.session,
            report: Report {
                step,
                elapsed_ms: 42,
                outcome,
            },
        })
    }

    fn step(&self, run: RunId, search: bool) -> TestResult<Step> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            let Response::Attempt {
                step, operation, ..
            } = self.poll()
            else {
                if Instant::now() >= deadline {
                    return Err("no worker attempt arrived".into());
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            };
            let searching = matches!(operation, crfty_engine::worker::Operation::Search { .. });
            if searching == search {
                assert_eq!(step.run, run);
                assert_eq!(step.slot, self.slot);
                return Ok(step);
            }
            return Err("worker received an unexpected operation".into());
        }
    }

    fn settle_search(&self, step: Step, expected: &[u8]) -> TestResult<()> {
        let input = self.pool.open_input(self.session, step)?;
        assert_eq!(input.bytes, expected.len() as u64);
        let mut bytes = Vec::new();
        input.file.take(input.bytes).read_to_end(&mut bytes)?;
        assert_eq!(bytes, expected);
        assert!(
            self.report(
                step,
                Outcome::Searched(SearchMeasurement {
                    crf: Crf(30_000),
                    score: QualityScore(9_800),
                    predicted_size: 4096,
                    predicted_percent_basis_points: 5000,
                    predicted_duration_ms: 1000,
                    background_cores: None,
                    from_cache: false,
                })
            ) == Response::Accepted
        );
        Ok(())
    }

    fn drive_to_encode(&self, trace: &mut Trace, job: &JobSpec, bytes: &[u8]) -> TestResult<Step> {
        let search = self.step(job.run_id, true)?;
        self.settle_search(search, bytes)?;
        let encode = self.step(job.run_id, false)?;
        assert_eq!(encode.number, search.number + 1);
        assert!(self.pool.open_input(self.session, search).is_err());
        trace.until("journaled stage", |event| {
            matches!(event,
            DriverEvent::Durable(DurableDelta::Output(OutputDelta::StagingCreated { run_id, .. }))
                if run_id == job.run_id
        ).then_some(())
        })?;
        Ok(encode)
    }
}

fn separate(directory: PathBuf) -> OutputTarget {
    OutputTarget::SeparateFolder {
        directory,
        source_root: None,
    }
}

fn digest(bytes: &[u8]) -> [u8; 64] {
    Blake2b512::digest(bytes).into()
}

#[test]
fn draining_worker_finishes_its_unpolled_file_and_settles_the_candidate_once() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-original.mkv", 13)?;
    let b = media(fixture.path(), "slot-held-b_converted.mp4", 21)?;
    let dir = fixture.path().join("output");
    let peer = Peer::register(WorkerPool::default())?;
    let mut trace = Trace::start_with(
        fixture.path(),
        EngineOptions {
            workers: peer.pool.clone(),
            ..Default::default()
        },
    )?;

    trace.add(&[(&a, Operation::Convert)])?;
    trace.command(SessionCommand::Start)?;
    let local = trace.prepared(&a)?;
    assert_eq!(local.slot, ExecutionSlotId::LOCAL);
    wait_for_file(&a.with_extension("search-started"));
    assert!(peer.poll() == Response::Idle);

    trace.add_with_target(&[(&b, Operation::Convert)], separate(dir.clone()))?;
    let job = trace.prepared(&b)?;
    assert_eq!(job.slot, peer.slot);
    assert!(
        peer.pool.handle(Request::Shutdown {
            session: peer.session,
            action: Shutdown::Drain
        }) == Response::Accepted
    );
    let remote_machine = tempfile::tempdir()?;
    let tools = MediaTools {
        ab_av1: support::install_contract_tool(remote_machine.path(), "ab-av1")?,
        ffmpeg: support::install_contract_tool(remote_machine.path(), "ffmpeg")?,
        ffprobe: support::install_contract_tool(remote_machine.path(), "ffprobe")?,
    };
    let worker = AbAv1Runtime::start()?;
    let cancellation = CancellationSource::new().token();
    let search = peer.step(job.run_id, true)?;
    let mut input = peer.pool.open_input(peer.session, search)?;
    let scratch = Scratch::open(remote_machine.path())?;
    let workspace = scratch.create(input.extension, input.bytes)?;
    io::copy(
        &mut input.file,
        &mut fs::File::options().write(true).open(workspace.input())?,
    )?;
    assert_eq!(fs::read(workspace.input())?, [21; 8192]);
    let Response::Attempt {
        operation, profile, ..
    } = peer.poll()
    else {
        return Err("worker did not retain its search".into());
    };
    let outcome = executor::execute(
        &worker,
        &tools,
        &workspace,
        operation,
        &profile,
        &cancellation,
        |_| {},
    )?;
    assert!(matches!(outcome, Outcome::Searched(_)));
    assert!(peer.report(search, outcome) == Response::Accepted);
    let step = peer.step(job.run_id, false)?;
    assert_eq!(
        (step.run, step.slot, step.number),
        (search.run, search.slot, search.number + 1)
    );
    let Response::Attempt {
        operation, profile, ..
    } = peer.poll()
    else {
        return Err("worker did not retain its encode".into());
    };
    let outcome = executor::execute(
        &worker,
        &tools,
        &workspace,
        operation,
        &profile,
        &cancellation,
        |_| {},
    )?;
    assert_eq!(outcome, Outcome::Encoded { bytes: 4096 });
    let expected = fs::read(workspace.candidate())?;
    trace.until("journaled stage", |event| {
        matches!(event,
            DriverEvent::Durable(DurableDelta::Output(OutputDelta::StagingCreated { run_id, .. }))
                if run_id == job.run_id
        )
        .then_some(())
    })?;
    let transaction = trace
        .state
        .outputs
        .get(&job.run_id)
        .ok_or("no staged transaction")?;
    assert_eq!(fs::metadata(&transaction.staging)?.len(), 0);
    assert!(!transaction.final_path.exists());
    assert!(peer.report(step, Outcome::Encoded { bytes: 4096 }) == Response::Rejected);
    let mut upload = peer
        .pool
        .begin_upload(peer.session, step, 4096, digest(&expected))?;
    assert!(
        peer.pool
            .begin_upload(peer.session, step, 4096, digest(&expected))
            .is_err()
    );
    upload.write_chunk(&expected)?;
    upload.accept()?;
    assert!(matches!(
        trace.finished(job.run_id)?,
        ItemOutcome::Converted(_)
    ));
    assert_eq!(fs::read(dir.join("slot-held-b_converted.mkv"))?, expected);
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while peer.pool.settlement(peer.session, step) == Settlement::Pending {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    workspace.close()?;
    worker.shutdown()?;
    for _ in 0..2 {
        assert_eq!(
            peer.pool.settlement(peer.session, step),
            Settlement::Accepted
        );
        assert!(
            peer.pool
                .begin_upload(peer.session, step, 4096, digest(&expected))
                .is_err()
        );
    }
    trace.assert_running(&local);
    assert!(!b.with_extension("search-started").exists());
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while peer.poll() != Response::Closed {
        if Instant::now() >= deadline {
            return Err("drained worker did not close after settlement".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        peer.pool.handle(Request::Ready {
            session: peer.session,
            after: Some(job.run_id)
        }) == Response::Rejected
    );
    assert!(peer.pool.reserve().is_none());
    fs::write(a.with_extension("search-release"), b"continue")?;
    assert!(matches!(
        trace.finished(local.run_id)?,
        ItemOutcome::Converted(_)
    ));
    trace.idle()?;
    let page = trace
        .engine
        .history_reader()
        .browse(crfty_engine::history_store::PageRequest {
            order: crfty_engine::history_store::Order::Date,
            direction: crfty_engine::history_store::Direction::Descending,
            outcomes: None,
            search: None,
            after: None,
            limit: 10,
        })?;
    assert_eq!((page.revision, page.matched), (2, 2));
    assert_eq!(fs::read(&b)?, [21; 8192]);
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn cancel_settles_large_stalled_upload_even_while_heartbeats_and_other_work_continue()
-> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-original.mkv", 35)?;
    let b = media(fixture.path(), "b.mp4", 54)?;
    let c = media(fixture.path(), "c.mp4", 91)?;
    let clock = Arc::new(AtomicU64::new(0));
    let boot = Instant::now();
    let peer = Peer::register(WorkerPool::with_clock({
        let clock = Arc::clone(&clock);
        move || boot + Duration::from_secs(clock.load(Ordering::Relaxed))
    }))?;
    let mut trace = Trace::start_with(
        fixture.path(),
        EngineOptions {
            workers: peer.pool.clone(),
            ..Default::default()
        },
    )?;
    trace.add(&[(&a, Operation::Analyze)])?;
    trace.add_with_target(
        &[(&b, Operation::Convert)],
        separate(fixture.path().join("output")),
    )?;
    trace.command(SessionCommand::Start)?;
    let local = trace.prepared(&a)?;
    let job = trace.prepared(&b)?;
    let step = peer.drive_to_encode(&mut trace, &job, &[54; 8192])?;
    let total_bytes = 2 * 1024 * 1024 * 1024;
    let mut upload = peer
        .pool
        .begin_upload(peer.session, step, total_bytes, [0; 64])?;
    upload.write_chunk(b"partial")?;
    trace.until("candidate transfer byte counts", |event| {
        matches!(event,
            DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update))
                if update.run_id == job.run_id && update.phase == JobPhase::Receiving
                && update.progress == JobProgress::Transfer { received_bytes: 7, total_bytes }
        )
        .then_some(())
    })?;
    for seconds in [7, 14, 21, 28] {
        clock.store(seconds, Ordering::Relaxed);
        assert!(
            peer.pool.handle(Request::Renew {
                session: peer.session
            }) == Response::Accepted
        );
        assert!(upload.is_authorized());
    }
    trace.command(SessionCommand::CancelRun { run_id: job.run_id })?;
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while upload.is_authorized() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        upload.write_chunk(b"late").map_err(|error| error.kind()),
        Err(io::ErrorKind::PermissionDenied)
    );
    assert!(peer.report(step, Outcome::Cancelled) == Response::Accepted);
    let transaction = trace
        .state
        .outputs
        .get(&job.run_id)
        .ok_or("no staged transaction")?;
    let staging = transaction.staging.clone();
    assert_eq!(fs::metadata(&staging)?.len(), 7);
    trace.add(&[(&c, Operation::Analyze)])?;
    fs::write(a.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
    let unrelated = trace.prepared(&c)?;
    assert_eq!(trace.finished(unrelated.run_id)?, ItemOutcome::Analyzed);
    trace.assert_running(&job);
    drop(upload);
    assert_eq!(trace.finished(job.run_id)?, ItemOutcome::Stopped);
    assert!(!staging.exists());
    assert!(trace.state.remote_holds.is_empty());
    assert_eq!(
        peer.pool.settlement(peer.session, step),
        Settlement::Rejected
    );
    trace.idle()?;
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn accepted_candidate_survives_a_source_change_and_an_expired_lease() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-original.mkv", 1)?;
    let b = media(fixture.path(), "b.mp4", 2)?;
    let clock = Arc::new(AtomicU64::new(0));
    let boot = Instant::now();
    let peer = Peer::register(WorkerPool::with_clock({
        let clock = Arc::clone(&clock);
        move || boot + Duration::from_secs(clock.load(Ordering::Relaxed))
    }))?;
    let mut trace = Trace::start_with(
        fixture.path(),
        EngineOptions {
            workers: peer.pool.clone(),
            ..Default::default()
        },
    )?;
    trace.add(&[(&a, Operation::Analyze)])?;
    trace.add_with_target(
        &[(&b, Operation::Convert)],
        separate(fixture.path().join("output")),
    )?;
    trace.command(SessionCommand::Start)?;
    let local = trace.prepared(&a)?;
    let job = trace.prepared(&b)?;
    let step = peer.drive_to_encode(&mut trace, &job, &[2; 8192])?;
    let bytes = [0; 4096];
    let mut upload = peer
        .pool
        .begin_upload(peer.session, step, 4096, digest(&bytes))?;
    upload.write_chunk(&bytes)?;
    fs::write(&b, b"replacement source contents")?;
    upload.accept()?;
    clock.store(31, Ordering::Relaxed);
    assert_eq!(
        peer.pool.settlement(peer.session, step),
        Settlement::Unknown
    );
    let outcome = trace.finished(job.run_id)?;
    assert!(
        matches!(
            outcome,
            ItemOutcome::Failed(FailureFacts {
                kind: FailureKind::SourceConflict {
                    assessment: crfty_core::SourceAssessment::PropertiesChanged
                },
                ..
            })
        ),
        "{outcome:?}"
    );
    let transaction = trace
        .state
        .outputs
        .get(&job.run_id)
        .ok_or("no retained transaction")?;
    assert!(matches!(
        transaction.state,
        crfty_core::OutputState::Retained { .. }
    ));
    assert_eq!(fs::read(&transaction.staging)?, bytes);
    assert!(!transaction.final_path.exists());
    assert_eq!(fs::read(&b)?, b"replacement source contents");
    assert!(trace.state.remote_holds.is_empty());
    fs::write(a.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn incomplete_candidates_never_reach_publication() -> TestResult<()> {
    let _gate = support::lock_engine();
    for (name, detail) in [
        ("remote-short-output.mp4", "output duration"),
        ("remote-missing-stream.mp4", "output stream"),
    ] {
        let fixture = tempfile::tempdir()?;
        let held = media(fixture.path(), "slot-held-original.mkv", 1)?;
        let source = media(fixture.path(), name, 8)?;
        let peer = Peer::register(WorkerPool::default())?;
        let mut trace = Trace::start_with(
            fixture.path(),
            EngineOptions {
                workers: peer.pool.clone(),
                ..Default::default()
            },
        )?;
        trace.add(&[(&held, Operation::Analyze)])?;
        trace.add_with_target(
            &[(&source, Operation::Convert)],
            separate(fixture.path().join("output")),
        )?;
        trace.command(SessionCommand::Start)?;
        let local = trace.prepared(&held)?;
        let job = trace.prepared(&source)?;
        assert_eq!(job.slot, peer.slot);
        let step = peer
            .drive_to_encode(&mut trace, &job, &[8; 8192])
            .map_err(|error| format!("{name}: {error}"))?;
        let bytes = [42; 4096];
        let mut upload = peer
            .pool
            .begin_upload(peer.session, step, 4096, digest(&bytes))?;
        upload.write_chunk(&bytes)?;
        upload.accept()?;
        let ItemOutcome::Failed(failure) = trace.finished(job.run_id)? else {
            return Err("incomplete candidate did not fail verification".into());
        };
        assert_eq!(failure.kind, FailureKind::OutputPromote);
        assert!(failure.message.contains(detail), "{failure:?}");
        let transaction = trace
            .state
            .outputs
            .get(&job.run_id)
            .ok_or("missing transaction")?;
        assert_eq!(transaction.state, crfty_core::OutputState::Abandoned);
        assert!(!transaction.staging.exists());
        assert!(!transaction.final_path.exists());
        assert_eq!(fs::read(source)?, [8; 8192]);
        fs::write(held.with_extension("search-release"), b"continue")?;
        assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
        trace.idle()?;
        trace.engine.shutdown()?;
    }
    Ok(())
}

#[test]
fn wrong_digest_and_stalled_transfer_revoke_the_exact_candidate() -> TestResult<()> {
    let _gate = support::lock_engine();
    for stall in [false, true] {
        let fixture = tempfile::tempdir()?;
        let a = media(fixture.path(), "slot-held-original.mkv", 13)?;
        let b = media(fixture.path(), "b.mp4", 21)?;
        let clock = Arc::new(AtomicU64::new(0));
        let boot = Instant::now();
        let peer = Peer::register(WorkerPool::with_clock({
            let clock = Arc::clone(&clock);
            move || boot + Duration::from_secs(clock.load(Ordering::Relaxed))
        }))?;
        let mut trace = Trace::start_with(
            fixture.path(),
            EngineOptions {
                workers: peer.pool.clone(),
                ..Default::default()
            },
        )?;
        trace.add(&[(&a, Operation::Analyze)])?;
        trace.add_with_target(
            &[(&b, Operation::Convert)],
            separate(fixture.path().join("output")),
        )?;
        trace.command(SessionCommand::Start)?;
        let local = trace.prepared(&a)?;
        let job = trace.prepared(&b)?;
        let step = peer.drive_to_encode(&mut trace, &job, &[21; 8192])?;
        let bytes = [0_u8; 4096];
        let mut upload =
            peer.pool
                .begin_upload(peer.session, step, bytes.len() as u64, digest(b"different"))?;
        if stall {
            upload.write_chunk(b"partial")?;
            for seconds in [10, 20, 29] {
                clock.store(seconds, Ordering::Relaxed);
                assert!(
                    peer.pool.handle(Request::Renew {
                        session: peer.session
                    }) == Response::Accepted
                );
            }
            clock.store(31, Ordering::Relaxed);
            assert!(
                peer.pool.handle(Request::Renew {
                    session: peer.session
                }) == (Response::Cancel { step })
            );
            assert!(!upload.is_authorized());
            drop(upload);
        } else {
            upload.write_chunk(&bytes)?;
            assert_eq!(
                upload.accept().map_err(|error| error.kind()),
                Err(io::ErrorKind::InvalidData)
            );
        }
        assert_eq!(
            peer.pool.settlement(peer.session, step),
            Settlement::Rejected
        );
        assert!(peer.report(step, Outcome::Cancelled) == Response::Accepted);
        assert!(matches!(
            trace.finished(job.run_id)?,
            ItemOutcome::Failed(_)
        ));
        let transaction = trace
            .state
            .outputs
            .get(&job.run_id)
            .ok_or("missing abandoned upload")?;
        assert!(matches!(
            transaction.state,
            crfty_core::OutputState::Abandoned
        ));
        assert!(!transaction.staging.exists());
        assert!(!transaction.final_path.exists());
        assert!(
            peer.pool
                .begin_upload(peer.session, step, bytes.len() as u64, digest(&bytes))
                .is_err()
        );
        fs::write(a.with_extension("search-release"), b"continue")?;
        assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
        trace.idle()?;
        trace.engine.shutdown()?;
    }
    Ok(())
}

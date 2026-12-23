use std::{
    io::{self, Read},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use blake2::{Blake2b512, Digest};
use crfty_core::{
    AnalysisAttempt, AttemptTerminal, AttemptTrials, Crf, DEFAULT_VMAF_TARGET, DecodeMode,
    ExecutionSlotId, FailureFacts, FailureKind, HardwareDecoder, JobPhase, JobProgress,
    MIN_VMAF_FALLBACK_TARGET, Observation, ObservationId, ObservedOutcome, OutputDelta,
    QualityScore, QualityTarget, SearchMeasurement, VMAF_FALLBACK_STEP, WorkerArchitecture,
    WorkerOs, WorkerPlatform,
};
use crfty_engine::worker::{
    Capabilities, Operation as WorkerOperation, Outcome, Report, Request, Response, Session,
    Settlement, Shutdown, Step, WorkerPool,
};
use crfty_engine::{
    ab_av1::{AbAv1Runtime, Scratch},
    history_store::HistoryStore,
    tools::MediaTools,
    worker::executor::{self, Settled},
};

use super::*;

#[path = "search_trials.rs"]
mod search_trials;

struct Peer {
    pool: WorkerPool,
    session: Session,
    slot: ExecutionSlotId,
}

impl Peer {
    fn register(pool: WorkerPool) -> TestResult<Self> {
        Self::register_with(
            pool,
            Capabilities {
                platform: WorkerPlatform {
                    os: WorkerOs::Linux,
                    architecture: WorkerArchitecture::X86_64,
                },
                revisions: crfty_core::ToolRevisions {
                    ab_av1: format!("blake2b:{}", "a".repeat(128)),
                    ffmpeg: format!("blake2b:{}", "b".repeat(128)),
                    encoder: format!("probe:{}", "e".repeat(32)),
                },
                hardware_decoders: Default::default(),
            },
        )
    }

    fn register_with(pool: WorkerPool, capabilities: Capabilities) -> TestResult<Self> {
        let Response::Registered { session, slot, .. } = pool.handle(Request::Register {
            nonce: [1; 32],
            capabilities,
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

    fn report(&self, step: Step, settled: impl Into<Settled>) -> Response {
        let Settled { outcome, trials } = settled.into();
        self.pool.handle(Request::Report {
            session: self.session,
            report: Report {
                step,
                elapsed_ms: 42,
                outcome,
                trials,
            },
        })
    }

    fn attempt(
        &self,
        expected: RunId,
    ) -> TestResult<(Step, WorkerOperation, crfty_core::AnalysisProfile)> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            if let Response::Attempt {
                step,
                operation,
                profile,
            } = self.poll()
            {
                assert_eq!(step.run, expected);
                assert_eq!(step.slot, self.slot);
                return Ok((step, operation, profile));
            }
            if Instant::now() >= deadline {
                return Err("no worker attempt arrived".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn step(&self, run: RunId, search: bool) -> TestResult<Step> {
        let (step, operation, _) = self.attempt(run)?;
        assert_eq!(matches!(operation, WorkerOperation::Search { .. }), search);
        Ok(step)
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
fn worker_bypasses_local_only_inputs_and_drain_keeps_pending_priority() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let dir = fixture.path();
    let first = media(dir, "first.mkv", 1)?;
    let analyze = media(dir, "analyze.mkv", 2)?;
    let unsupported = media(dir, "unsupported.webm", 3)?;
    let already_av1 = media(dir, "av1.mkv", 6)?;
    let unobserved = media(dir, "unobserved.mkv", 4)?;
    let remote = media(dir, "remote.mkv", 5)?;
    for input in [&first, &analyze] {
        scenario::set(
            input,
            &MediaScenario {
                probe: Probe::Count,
                search: Search::WaitForRelease,
                ..MediaScenario::default()
            },
        )?;
    }
    scenario::set(
        &already_av1,
        &MediaScenario {
            probe: Probe::Av1,
            ..MediaScenario::default()
        },
    )?;
    scenario::set(
        &unobserved,
        &MediaScenario {
            probe: Probe::Reject,
            ..MediaScenario::default()
        },
    )?;
    let peer = Peer::register(WorkerPool::default())?;
    let mut trace = Trace::start_with(
        dir,
        EngineOptions {
            workers: peer.pool.clone(),
            ..Default::default()
        },
    )?;
    let target = separate(dir.join("output"));
    trace.add_with_target(
        &[
            (&first, Operation::Analyze),
            (&analyze, Operation::Analyze),
            (&unsupported, Operation::Convert),
            (&already_av1, Operation::Convert),
            (&unobserved, Operation::Convert),
        ],
        target.clone(),
    )?;
    trace.command(SessionCommand::Start)?;
    let local = trace.prepared(&first)?;
    wait_for_file(&first.with_extension("search-started"));
    trace.until("unobserved source release", |event| {
        matches!(
            event,
            DriverEvent::Durable(DurableDelta::ReservationReleased {
                item_id: QueueItemId(5),
                ..
            })
        )
        .then_some(())
    })?;
    trace.add_with_target(&[(&remote, Operation::Convert)], target)?;
    let job = trace.prepared(&remote)?;
    let step = peer.step(job.run_id, true)?;
    assert!(!analyze.with_extension("probes").exists());
    assert_eq!(job.run_id, RunId(8));
    trace.assert_running(&local);
    fs::write(first.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
    let next = trace.prepared(&analyze)?;
    assert_eq!(next.slot, local.slot);
    wait_for_file(&analyze.with_extension("search-started"));
    trace.assert_running(&job);
    trace.command(SessionCommand::StopAfterCurrent)?;
    assert!(peer.report(step, Outcome::InvalidMeasurement) == Response::Accepted);
    assert!(matches!(
        trace.finished(job.run_id)?,
        ItemOutcome::Failed(_)
    ));
    fs::write(analyze.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(next.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    let pending: Vec<_> = trace
        .state
        .queue
        .iter()
        .filter(|item| item.state == QueueItemState::Queued)
        .map(|item| &item.input)
        .collect();
    assert_eq!(pending, [&unsupported, &already_av1, &unobserved]);
    assert!(trace.state.remote_holds.is_empty());
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn draining_worker_finishes_its_unpolled_file_and_settles_the_candidate_once() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-original.mkv", 13)?;
    scenario::set(
        &a,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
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
    support::wait::file(&a.with_extension("search-started"), EVENT_TIMEOUT)?;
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
    let settled = executor::execute(
        &worker,
        &tools,
        &workspace,
        operation,
        &profile,
        &cancellation,
        |_| {},
    )?;
    assert!(matches!(settled.outcome, Outcome::Searched(_)));
    assert!(peer.report(search, settled) == Response::Accepted);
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
    assert_eq!(outcome, Outcome::Encoded { bytes: 4096 }.into());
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
    scenario::set(
        &a,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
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
    scenario::set(
        &a,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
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
    let bytes = ENCODED_MEDIA;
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
    for (name, detail, source_probe, output_probe) in [
        (
            "remote-short-output.mp4",
            "output duration",
            Probe::Pass,
            Probe::ShortAv1,
        ),
        (
            "remote-missing-stream.mp4",
            "output stream",
            Probe::ExtraAudio,
            Probe::Av1,
        ),
    ] {
        let fixture = tempfile::tempdir()?;
        let held = media(fixture.path(), "slot-held-original.mkv", 1)?;
        scenario::set(
            &held,
            &MediaScenario {
                search: Search::WaitForRelease,
                ..MediaScenario::default()
            },
        )?;
        let source = media(fixture.path(), name, 8)?;
        scenario::set(
            &source,
            &MediaScenario {
                probe: source_probe,
                ..MediaScenario::default()
            },
        )?;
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
        let transaction = trace
            .state
            .outputs
            .get(&job.run_id)
            .ok_or("missing transaction")?;
        scenario::set(
            &transaction.staging,
            &MediaScenario {
                probe: output_probe,
                ..MediaScenario::default()
            },
        )?;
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
        scenario::set(
            &a,
            &MediaScenario {
                search: Search::WaitForRelease,
                ..MediaScenario::default()
            },
        )?;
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
        let bytes = ENCODED_MEDIA;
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

#[test]
fn remote_quality_ladder_restarts_in_software_and_records_not_worthwhile() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let local_input = media(fixture.path(), "local.mkv", 1)?;
    scenario::set(
        &local_input,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
    let remote_input = media(fixture.path(), "remote.mkv", 2)?;
    let destination = fixture.path().join("output");
    let remote_machine = tempfile::tempdir()?;
    let tools = MediaTools {
        ab_av1: support::install_contract_tool(remote_machine.path(), "ab-av1")?,
        ffmpeg: support::install_contract_tool(remote_machine.path(), "ffmpeg")?,
        ffprobe: support::install_contract_tool(remote_machine.path(), "ffprobe")?,
    };
    let cancellation = CancellationSource::new().token();
    let peer = Peer::register_with(
        WorkerPool::default(),
        executor::capabilities(&tools, &cancellation)?,
    )?;
    let mut trace = Trace::start_with(
        fixture.path(),
        EngineOptions {
            workers: peer.pool.clone(),
            ..Default::default()
        },
    )?;
    trace.add(&[(&local_input, Operation::Analyze)])?;
    trace.command(SessionCommand::Start)?;
    let local = trace.prepared(&local_input)?;
    support::wait::file(&local_input.with_extension("search-started"), EVENT_TIMEOUT)?;
    trace.add_with_target(
        &[(&remote_input, Operation::Convert)],
        separate(destination.clone()),
    )?;
    let job = trace.prepared(&remote_input)?;
    assert_eq!(local.slot, ExecutionSlotId::LOCAL);
    assert_eq!(job.slot, peer.slot);

    let runtime = AbAv1Runtime::start()?;
    let scratch = Scratch::open(remote_machine.path())?;
    let (first, _, _) = peer.attempt(job.run_id)?;
    let mut input = peer.pool.open_input(peer.session, first)?;
    let workspace = scratch.create(input.extension, input.bytes)?;
    io::copy(
        &mut input.file,
        &mut fs::File::options().write(true).open(workspace.input())?,
    )?;
    assert_eq!(fs::read(workspace.input())?, [2; 8192]);
    scenario::set(
        workspace.input(),
        &MediaScenario {
            search: Search::ExhaustRemoteLadder,
            ..MediaScenario::default()
        },
    )?;

    let start = DEFAULT_VMAF_TARGET.0;
    let floor = MIN_VMAF_FALLBACK_TARGET.0;
    let hardware = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);
    let expected = [(start, hardware), (start - VMAF_FALLBACK_STEP, hardware)]
        .into_iter()
        .chain(
            (floor..=start)
                .rev()
                .step_by(usize::from(VMAF_FALLBACK_STEP))
                .map(|target| (target, DecodeMode::Software)),
        );
    let mut previous: Option<Step> = None;
    let mut software_attempts = Vec::new();
    let mut searches = Vec::new();
    for (target, decode_mode) in expected {
        let (step, operation, profile) = peer.attempt(job.run_id)?;
        let target = QualityTarget(target);
        assert_eq!(operation, WorkerOperation::Search { target });
        assert_eq!(profile.decode_mode, decode_mode);
        assert_eq!(step.claim, job.claim_id);
        if let Some(earlier) = previous {
            assert_eq!(step.number, earlier.number + 1);
            assert!(peer.pool.open_input(peer.session, earlier).is_err());
        }
        let settled = executor::execute(
            &runtime,
            &tools,
            &workspace,
            operation,
            &profile,
            &cancellation,
            |_| {},
        )?;
        let last = settled.trials.last().copied().flatten();
        let terminal = match (decode_mode, settled.outcome) {
            (DecodeMode::Hardware(_), Outcome::NoMatch) if target == DEFAULT_VMAF_TARGET => {
                assert_eq!(last.map(|last| last.score), Some(QualityScore(8_000)));
                AttemptTerminal::NoSuitableCrf
            }
            (DecodeMode::Hardware(_), Outcome::Failed) if target != DEFAULT_VMAF_TARGET => {
                AttemptTerminal::NoTerminal
            }
            (DecodeMode::Software, Outcome::NoMatch) => {
                assert_eq!(
                    last.map(|last| last.score),
                    Some(QualityScore(u16::from(target.0 - 1) * 100))
                );
                software_attempts.push(AnalysisAttempt {
                    target,
                    last_measurement: last,
                });
                AttemptTerminal::NoSuitableCrf
            }
            _ => {
                return Err(
                    format!("unexpected remote search outcome at {target:?}: {settled:?}").into(),
                );
            }
        };
        searches.push(AttemptTrials {
            target,
            decode: decode_mode,
            trials: settled.trials.clone(),
            terminal,
        });
        assert!(peer.report(step, settled) == Response::Accepted);
        previous = Some(step);
    }
    let ItemOutcome::NotWorthwhile { attempts } = trace.finished(job.run_id)? else {
        return Err("remote search did not record a not-worthwhile result".into());
    };
    assert_eq!(attempts, software_attempts);
    assert!(!trace.state.outputs.contains_key(&job.run_id));
    assert!(fs::read_dir(destination)?.next().is_none());
    assert!(trace.state.remote_holds.is_empty());
    fs::write(local_input.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    trace.engine.shutdown()?;
    workspace.close()?;
    runtime.shutdown()?;

    let mut store = HistoryStore::open(fixture.path())?;
    let entry = store
        .detail(&ObservationId::Native(job.run_id))?
        .ok_or("missing remote observation")?;
    let Observation::Native(observed) = entry.observation else {
        return Err("remote search produced no native history".into());
    };
    assert_eq!(observed.remote.map(|remote| remote.slot), Some(peer.slot));
    assert!(matches!(observed.outcome, ObservedOutcome::NotWorthwhile {
        fallback,
        attempts: recorded,
        ..
    } if fallback == job.execution.fallback && recorded == attempts));
    let recorded = store
        .trials(&ObservationId::Native(job.run_id))?
        .ok_or("the remote run left no trials")?;
    assert_eq!(recorded.attempts, searches);
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum StopAt {
    Search,
    Encode,
    PartialUpload,
    AcceptedUpload,
    NoAcknowledgement,
}

impl StopAt {
    fn stop(
        self,
        peer: &Peer,
        trace: &mut Trace,
        job: &JobSpec,
        clock: &AtomicU64,
    ) -> TestResult<bool> {
        let step = match self {
            StopAt::Search | StopAt::NoAcknowledgement => peer.step(job.run_id, true)?,
            StopAt::Encode | StopAt::PartialUpload | StopAt::AcceptedUpload => {
                peer.drive_to_encode(trace, job, &[2; 8192])?
            }
        };
        let partial = if self == StopAt::PartialUpload {
            let mut upload = peer.pool.begin_upload(peer.session, step, 4096, [0; 64])?;
            upload.write_chunk(b"partial")?;
            Some(upload)
        } else {
            None
        };
        if self == StopAt::AcceptedUpload {
            let mut upload = peer.pool.begin_upload(
                peer.session,
                step,
                ENCODED_MEDIA.len() as u64,
                digest(&ENCODED_MEDIA),
            )?;
            upload.write_chunk(&ENCODED_MEDIA)?;
            upload.accept()?;
        }
        assert!(
            peer.pool.handle(Request::Shutdown {
                session: peer.session,
                action: Shutdown::Stop,
            }) == Response::Accepted
        );
        Ok(match self {
            StopAt::NoAcknowledgement => {
                clock.store(31, Ordering::Relaxed);
                assert_eq!(trace.finished(job.run_id)?, ItemOutcome::Incomplete);
                assert_eq!(trace.state.remote_holds, [job.run_id].into());
                assert!(peer.report(step, Outcome::Cancelled) == Response::Rejected);
                false
            }
            StopAt::AcceptedUpload => {
                assert!(matches!(
                    trace.finished(job.run_id)?,
                    ItemOutcome::Converted(_)
                ));
                assert!(trace.state.remote_holds.is_empty());
                false
            }
            StopAt::Search | StopAt::Encode | StopAt::PartialUpload => {
                assert!(peer.poll() == Response::Cancel { step });
                assert!(peer.report(step, Outcome::Cancelled) == Response::Accepted);
                if let Some(upload) = partial {
                    // The acknowledged report outlives the session while the
                    // upload writer still owns staging.
                    clock.store(31, Ordering::Relaxed);
                    assert!(peer.poll() == Response::Rejected);
                    drop(upload);
                }
                assert_eq!(trace.finished(job.run_id)?, ItemOutcome::Stopped);
                assert_eq!(trace.item_state(job.item_id), Some(&QueueItemState::Queued));
                assert!(trace.state.remote_holds.is_empty());
                if self != StopAt::Search {
                    let output = trace
                        .state
                        .outputs
                        .get(&job.run_id)
                        .ok_or("missing output")?;
                    assert_eq!(output.state, crfty_core::OutputState::Abandoned);
                    assert!(!output.staging.exists());
                }
                true
            }
        })
    }
}

#[test]
fn contributor_stop_requeues_only_settled_unfinished_work() -> TestResult<()> {
    let _gate = support::lock_engine();
    for at in [
        StopAt::Search,
        StopAt::Encode,
        StopAt::PartialUpload,
        StopAt::AcceptedUpload,
        StopAt::NoAcknowledgement,
    ] {
        let fixture = tempfile::tempdir()?;
        let held = media(fixture.path(), "held.mkv", 1)?;
        scenario::set(
            &held,
            &MediaScenario {
                search: Search::WaitForRelease,
                ..MediaScenario::default()
            },
        )?;
        let input = media(fixture.path(), "remote.mp4", 2)?;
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
        trace.add(&[(&held, Operation::Analyze)])?;
        trace.add_with_target(
            &[(&input, Operation::Convert)],
            separate(fixture.path().join("output")),
        )?;
        trace.command(SessionCommand::Start)?;
        let local = trace.prepared(&held)?;
        let job = trace.prepared(&input)?;
        assert_eq!(job.slot, peer.slot);
        let retry = at.stop(&peer, &mut trace, &job, &clock)?;
        trace.assert_running(&local);
        fs::write(held.with_extension("search-release"), b"continue")?;
        assert_eq!(trace.finished(local.run_id)?, ItemOutcome::Analyzed);
        if retry {
            let next = trace.prepared(&input)?;
            assert_eq!(next.slot, ExecutionSlotId::LOCAL);
            assert_eq!(next.item_id, job.item_id);
            assert_ne!(next.claim_id, job.claim_id);
            assert_ne!(next.run_id, job.run_id);
            assert!(matches!(
                trace.finished(next.run_id)?,
                ItemOutcome::Converted(_)
            ));
        }
        trace.idle()?;
        assert_eq!(trace.state.conversion_runs.len(), if retry { 3 } else { 2 });
        trace.engine.shutdown()?;
        if retry {
            let mut store = HistoryStore::open(fixture.path())?;
            let stopped = store
                .detail(&ObservationId::Native(job.run_id))?
                .ok_or("missing contributor History")?;
            let Observation::Native(record) = stopped.observation else {
                return Err("missing native observation".into());
            };
            assert_eq!(record.outcome, ObservedOutcome::Stopped);
            assert_eq!(record.remote.map(|remote| remote.slot), Some(peer.slot));
        }
    }
    Ok(())
}

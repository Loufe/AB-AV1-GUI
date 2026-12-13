use std::sync::mpsc::RecvTimeoutError;

use crfty_core::{
    DurableState, JobSpec, QueueAddSummary, QueueItemId, QueueItemState, ReservedJob, RunId,
    SkipReason, TimestampReliability, fold,
};
use crfty_engine::coordinator::{EngineOptions, LocalSlots, SleepPolicy};

use super::*;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

const DISPATCH_QUIET_WINDOW: Duration = Duration::from_millis(500);

#[test]
fn cancelling_one_run_frees_its_slot_while_the_other_run_finishes() -> TestResult<()> {
    let _gate = ENGINE_TEST_GATE.lock()?;
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "cancel-search-a.mkv", 1)?;
    let b = media(fixture.path(), "slot-held-b.mkv", 2)?;
    let c = media(fixture.path(), "c.mkv", 3)?;
    let mut trace = Trace::start(fixture.path())?;
    trace.add(&[
        (&a, Operation::Analyze),
        (&b, Operation::Convert),
        (&c, Operation::Analyze),
    ])?;
    trace.command(SessionCommand::Start)?;

    let heartbeat = a.with_extension("heartbeat");
    wait_for_file(&heartbeat);
    wait_for_file(&b.with_extension("search-started"));
    let a_run = trace.prepared(&a)?;
    let b_run = trace.prepared(&b)?;
    assert_ne!(a_run.slot, b_run.slot);
    assert_eq!(trace.state.conversion_runs.len(), 2);

    trace.command(SessionCommand::CancelRun {
        run_id: a_run.run_id,
    })?;
    let c_run = trace.prepared(&c)?;
    assert_eq!(c_run.slot, a_run.slot);
    assert_eq!(
        trace.item_state(a_run.item_id),
        Some(&QueueItemState::Finished(ItemOutcome::Stopped))
    );
    assert_heartbeat_stopped(&heartbeat);
    assert_eq!(trace.finished(c_run.run_id)?, ItemOutcome::Analyzed);
    trace.assert_running(&b_run);

    fs::write(b.with_extension("search-release"), b"continue")?;
    let b_outcome = trace.finished(b_run.run_id)?;
    assert!(
        matches!(b_outcome, ItemOutcome::Converted(_)),
        "{b_outcome:?}"
    );
    trace.idle()?;
    assert_eq!(
        fs::read(b.with_file_name("slot-held-b_converted.mkv"))?,
        vec![0_u8; 4096]
    );
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn drain_releases_a_hung_unassigned_probe_and_finishes_the_assigned_run() -> TestResult<()> {
    let _gate = ENGINE_TEST_GATE.lock()?;
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-a.mkv", 1)?;
    let b = media(fixture.path(), "hang-claim-b.mkv", 2)?;
    let c = media(fixture.path(), "c.mkv", 3)?;
    let mut trace = Trace::start(fixture.path())?;
    trace.add(&[
        (&a, Operation::Analyze),
        (&b, Operation::Analyze),
        (&c, Operation::Analyze),
    ])?;
    trace.command(SessionCommand::Start)?;

    wait_for_file(&a.with_extension("search-started"));
    let heartbeat = b.with_extension("heartbeat");
    wait_for_file(&heartbeat);
    let a_run = trace.prepared(&a)?;
    let reservation = trace.reserved(&b)?;
    trace.command(SessionCommand::StopAfterCurrent)?;
    trace.until("unassigned reservation release", |event| {
        matches!(event,
            DriverEvent::Durable(DurableDelta::ReservationReleased { item_id, claim_id, run_id })
                if (item_id, claim_id, run_id) == (reservation.item_id, reservation.claim_id, reservation.run_id)
        )
        .then_some(())
    })?;
    assert_heartbeat_stopped(&heartbeat);
    trace.assert_running(&a_run);

    fs::write(a.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(a_run.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    assert_eq!(trace.state.conversion_runs.len(), 1);
    let pending: Vec<_> = trace
        .state
        .queue
        .iter()
        .filter(|item| item.state == QueueItemState::Queued)
        .map(|item| item.input.as_path())
        .collect();
    assert_eq!(pending, [b.as_path(), c.as_path()]);
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn duplicate_content_is_probed_again_and_uses_the_settled_verdict() -> TestResult<()> {
    let _gate = ENGINE_TEST_GATE.lock()?;
    let fixture = tempfile::tempdir()?;
    let original = media(fixture.path(), "slot-held-original.mkv", 1)?;
    let duplicate = media(fixture.path(), "slot-duplicate.mkv", 1)?;
    let mut trace = Trace::start(fixture.path())?;
    trace.add(&[
        (&original, Operation::Convert),
        (&duplicate, Operation::Convert),
    ])?;
    trace.command(SessionCommand::Start)?;

    wait_for_file(&original.with_extension("search-started"));
    let probes = duplicate.with_extension("probes");
    wait_for_file(&probes);
    let original_run = trace.prepared(&original)?;
    let duplicate_reservation = trace.reserved(&duplicate)?;
    let waiting = QueueItemState::Reserved {
        claim_id: duplicate_reservation.claim_id,
        run_id: duplicate_reservation.run_id,
    };
    let deadline = Instant::now() + DISPATCH_QUIET_WINDOW;
    while let Some(event) = trace.poll(deadline)? {
        assert!(!is_idle(&event));
        assert_eq!(
            trace.item_state(duplicate_reservation.item_id),
            Some(&waiting)
        );
    }
    assert_eq!(fs::read(&probes)?, b".");

    fs::write(original.with_extension("search-release"), b"continue")?;
    let original_outcome = trace.finished(original_run.run_id)?;
    assert!(
        matches!(original_outcome, ItemOutcome::Converted(_)),
        "{original_outcome:?}"
    );
    let duplicate_run = trace.prepared(&duplicate)?;
    assert_eq!(duplicate_run.run_id, duplicate_reservation.run_id);
    assert_eq!(fs::read(probes)?, b"..");
    assert_eq!(
        trace.finished(duplicate_run.run_id)?,
        ItemOutcome::Skipped {
            reason: SkipReason::ProbableDuplicate {
                source_run: original_run.run_id
            },
        }
    );
    trace.idle()?;
    assert!(
        !duplicate
            .with_file_name("slot-duplicate_converted.mkv")
            .exists()
    );
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn adding_work_wakes_the_idle_slot_during_an_active_run() -> TestResult<()> {
    let _gate = ENGINE_TEST_GATE.lock()?;
    let fixture = tempfile::tempdir()?;
    let b = media(fixture.path(), "slot-held-b.mkv", 1)?;
    let c = media(fixture.path(), "c.mkv", 2)?;
    let mut trace = Trace::start(fixture.path())?;
    trace.add(&[(&b, Operation::Analyze)])?;
    trace.command(SessionCommand::Start)?;

    wait_for_file(&b.with_extension("search-started"));
    let b_run = trace.prepared(&b)?;
    let deadline = Instant::now() + DISPATCH_QUIET_WINDOW;
    while let Some(event) = trace.poll(deadline)? {
        assert!(!is_idle(&event));
    }
    trace.assert_running(&b_run);

    trace.add(&[(&c, Operation::Analyze)])?;
    let c_run = trace.prepared(&c)?;
    assert_ne!(b_run.slot, c_run.slot);
    assert_eq!(trace.finished(c_run.run_id)?, ItemOutcome::Analyzed);
    trace.assert_running(&b_run);

    fs::write(b.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(b_run.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    trace.engine.shutdown()?;
    Ok(())
}

fn media(directory: &Path, name: &str, seed: u8) -> TestResult<PathBuf> {
    let input = directory.join(name);
    fs::write(&input, [seed; 8192])?;
    Ok(input)
}

struct Trace {
    engine: EngineRuntime,
    state: DurableState,
}

impl Trace {
    fn start(directory: &Path) -> TestResult<Self> {
        let ffprobe = copy_as_tool(directory, "ffprobe");
        let ffmpeg = copy_as_tool(directory, "ffmpeg");
        let engine = EngineRuntime::start_with_options(
            config(directory, ffmpeg, ffprobe),
            None,
            SleepPolicy::Allow,
            EngineOptions {
                local_slots: LocalSlots::Two,
                ..EngineOptions::default()
            },
            || {},
        )?;
        let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(EVENT_TIMEOUT)? else {
            return Err("missing startup snapshot".into());
        };
        Ok(Self {
            engine,
            state: snapshot.durable,
        })
    }

    fn add(&self, files: &[(&Path, Operation)]) -> TestResult<()> {
        let requests = files
            .iter()
            .map(|(input, operation)| QueueAddRequest {
                input: input.to_path_buf(),
                path_hash: None,
                identity: None,
                timestamp_reliability: TimestampReliability::Unknown,
                operation: *operation,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Suffix {
                    suffix: "_converted".to_owned(),
                },
                overwrite: OverwriteDecision::FollowSettings,
            })
            .collect();
        assert_eq!(
            self.engine
                .commands
                .submit_queue(QueueCommand::AddMany { requests })?,
            Reply::QueueAdded(QueueAddSummary {
                added: u32::try_from(files.len())?,
                skipped: Vec::new(),
            })
        );
        Ok(())
    }

    fn command(&self, command: SessionCommand) -> TestResult<()> {
        assert_eq!(
            self.engine.commands.submit_session(command)?,
            Reply::Accepted
        );
        Ok(())
    }

    fn poll(&mut self, deadline: Instant) -> TestResult<Option<DriverEvent>> {
        let event = match self
            .engine
            .events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        match &event {
            DriverEvent::Durable(delta) => fold(&mut self.state, delta),
            DriverEvent::Fatal { message }
            | DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed { message }) => {
                return Err(message.clone().into());
            }
            _ => {}
        }
        Ok(Some(event))
    }

    fn until<T>(
        &mut self,
        label: &str,
        mut select: impl FnMut(DriverEvent) -> Option<T>,
    ) -> TestResult<T> {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while let Some(event) = self.poll(deadline)? {
            let idle = is_idle(&event);
            if let Some(value) = select(event) {
                return Ok(value);
            }
            if idle {
                return Err(format!("session went idle before {label}").into());
            }
        }
        Err(format!("engine never reported {label}").into())
    }

    fn item_state(&self, id: QueueItemId) -> Option<&QueueItemState> {
        self.state
            .queue
            .iter()
            .find(|item| item.id == id)
            .map(|item| &item.state)
    }

    fn assert_running(&self, spec: &JobSpec) {
        assert_eq!(
            self.item_state(spec.item_id),
            Some(&QueueItemState::Running {
                claim_id: spec.claim_id,
                run_id: spec.run_id,
            })
        );
    }

    fn reserved(&mut self, input: &Path) -> TestResult<Box<ReservedJob>> {
        self.until("reservation", |event| match event {
            DriverEvent::Durable(DurableDelta::ItemReserved { job }) if job.input == input => {
                Some(job)
            }
            _ => None,
        })
    }

    fn prepared(&mut self, input: &Path) -> TestResult<Box<JobSpec>> {
        self.until("assignment", |event| match event {
            DriverEvent::Durable(DurableDelta::ItemPrepared { spec }) if spec.input == input => {
                Some(spec)
            }
            _ => None,
        })
    }

    fn finished(&mut self, expected: RunId) -> TestResult<ItemOutcome> {
        self.until("terminal outcome", |event| match event {
            DriverEvent::Durable(DurableDelta::ItemFinished {
                run_id, outcome, ..
            }) if run_id == expected => Some(outcome),
            _ => None,
        })
    }

    fn idle(&mut self) -> TestResult<()> {
        self.until("idle session", |event| is_idle(&event).then_some(()))
    }
}

fn is_idle(event: &DriverEvent) -> bool {
    matches!(
        event,
        DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(SessionState::Idle))
    )
}

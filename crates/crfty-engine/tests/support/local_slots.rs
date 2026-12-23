use std::sync::mpsc::RecvTimeoutError;

use crfty_core::{
    AnalysisIntent, DurableState, HardwareDecoder, JobSpec, OverwriteDecision, PolicySkipReason,
    QueueAddSummary, QueueItemId, QueueItemState, ReservedJob, RunId, TerminalSkipReason, fold,
};
use crfty_engine::coordinator::{EngineOptions, LocalSlots, SleepPolicy};

use super::*;
use scenario::{ENCODED_MEDIA, Search};

#[path = "remote_slots.rs"]
mod remote_slots;

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

const DISPATCH_QUIET_WINDOW: Duration = Duration::from_millis(500);

#[cfg(target_os = "linux")]
#[test]
fn unavailable_library_input_fails_one_row_and_continues_dispatch() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let input = fixture.path().join("source");
    let output = fixture.path().join("output");
    fs::create_dir(&input)?;
    fs::create_dir(&output)?;
    let missing = media(&input, "removed.mkv", 1)?;
    let next = media(&input, "next.mkv", 2)?;
    let libraries = crfty_engine::libraries::Libraries::restricted(
        [("source".into(), input)].into(),
        [("output".into(), output)].into(),
    )?;
    let mut trace = Trace::start_with(
        fixture.path(),
        EngineOptions {
            libraries,
            ..Default::default()
        },
    )?;
    trace.add(&[(&missing, Operation::Analyze), (&next, Operation::Analyze)])?;
    fs::remove_file(missing)?;
    trace.command(SessionCommand::Start)?;
    trace.idle()?;
    assert!(matches!(
        trace.item_state(QueueItemId(1)),
        Some(QueueItemState::Finished(ItemOutcome::Failed(facts)))
            if facts.kind == crfty_core::FailureKind::LibraryAccess
    ));
    assert_eq!(
        trace.item_state(QueueItemId(2)),
        Some(&QueueItemState::Finished(ItemOutcome::Analyzed))
    );
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn cancelling_one_run_frees_its_slot_while_the_other_run_finishes() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "cancel-search-a.mkv", 1)?;
    scenario::set(
        &a,
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    let b = media(fixture.path(), "slot-held-b.mkv", 2)?;
    scenario::set(
        &b,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
    let c = media(fixture.path(), "c.mkv", 3)?;
    let mut trace = Trace::start(fixture.path())?;
    let cap = trace.background_analysis()?;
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
    assert_eq!(a_run.background_cores, cap);
    assert_eq!(b_run.background_cores, None);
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
        ENCODED_MEDIA
    );
    let observations = crfty_core::observations(&trace.state);
    assert_eq!(observations.len(), 3);
    for observation in observations {
        assert_eq!(
            observation.throttled,
            observation.operation == Operation::Analyze
        );
    }
    trace.engine.shutdown()?;
    Ok(())
}

#[test]
fn shutdown_settles_background_search_and_preserves_its_provenance() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let input = media(fixture.path(), "cancel-search-shutdown.mkv", 1)?;
    scenario::set(
        &input,
        &MediaScenario {
            search: Search::Hang,
            ..MediaScenario::default()
        },
    )?;
    let mut trace = Trace::start(fixture.path())?;
    let cap = trace.background_analysis()?;
    trace.add(&[(&input, Operation::Analyze)])?;
    trace.command(SessionCommand::Start)?;
    let heartbeat = input.with_extension("heartbeat");
    wait_for_file(&heartbeat);
    let job = trace.prepared(&input)?;
    assert_eq!(job.background_cores, cap);
    trace.engine.shutdown()?;
    assert_heartbeat_stopped(&heartbeat);
    let recovered = Trace::start(fixture.path())?;
    assert_eq!(
        recovered.item_state(job.item_id),
        Some(&QueueItemState::Finished(ItemOutcome::Stopped))
    );
    let observations = crfty_core::observations(&recovered.state);
    let [observation] = observations.as_slice() else {
        return Err("expected one recovered observation".into());
    };
    assert!(observation.throttled);
    recovered.engine.shutdown()?;
    Ok(())
}

#[test]
fn drain_releases_a_hung_unassigned_probe_and_finishes_the_assigned_run() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "slot-held-a.mkv", 1)?;
    scenario::set(
        &a,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
    let b = media(fixture.path(), "hang-claim-b.mkv", 2)?;
    scenario::set(
        &b,
        &MediaScenario {
            probe: Probe::Hang,
            ..MediaScenario::default()
        },
    )?;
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
fn duplicate_yields_to_later_adds_and_retries_only_when_its_owner_settles() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let original = media(fixture.path(), "slot-held-original.mkv", 1)?;
    scenario::set(
        &original,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
    let duplicate = media(fixture.path(), "slot-duplicate.mkv", 1)?;
    scenario::set(
        &duplicate,
        &MediaScenario {
            probe: Probe::Count,
            ..MediaScenario::default()
        },
    )?;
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
    trace.until("duplicate release", |event| {
        matches!(event,
            DriverEvent::Durable(DurableDelta::ReservationReleased { run_id, .. })
                if run_id == duplicate_reservation.run_id
        )
        .then_some(())
    })?;
    let quick = media(fixture.path(), "quick.mkv", 2)?;
    let unrelated = media(fixture.path(), "unrelated.mkv", 3)?;
    scenario::set(
        &unrelated,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
    trace.add(&[
        (&quick, Operation::Analyze),
        (&unrelated, Operation::Analyze),
    ])?;
    let quick_run = trace.prepared(&quick)?;
    assert_eq!(trace.finished(quick_run.run_id)?, ItemOutcome::Analyzed);
    let unrelated_run = trace.prepared(&unrelated)?;
    wait_for_file(&unrelated.with_extension("search-started"));
    trace.assert_running(&original_run);
    let deadline = Instant::now() + DISPATCH_QUIET_WINDOW;
    while let Some(event) = trace.poll(deadline)? {
        assert!(!is_idle(&event));
        assert_eq!(
            trace.item_state(duplicate_reservation.item_id),
            Some(&QueueItemState::Queued)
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
    assert!(duplicate_run.run_id > unrelated_run.run_id);
    trace.assert_running(&unrelated_run);
    assert_eq!(fs::read(probes)?, b"..");
    assert_eq!(
        trace.finished(duplicate_run.run_id)?,
        ItemOutcome::Skipped {
            reason: TerminalSkipReason::Policy(PolicySkipReason::ProbableDuplicate {
                source_run: original_run.run_id
            }),
        }
    );
    fs::write(unrelated.with_extension("search-release"), b"continue")?;
    assert_eq!(trace.finished(unrelated_run.run_id)?, ItemOutcome::Analyzed);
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
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let b = media(fixture.path(), "slot-held-b.mkv", 1)?;
    scenario::set(
        &b,
        &MediaScenario {
            search: Search::WaitForRelease,
            ..MediaScenario::default()
        },
    )?;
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
    support::fixtures::write_distinct_media(&input, seed)?;
    Ok(input)
}

struct Trace {
    engine: EngineRuntime,
    state: DurableState,
}

impl Trace {
    fn background_analysis(&self) -> TestResult<Option<std::num::NonZeroU16>> {
        let cap = std::num::NonZeroU16::new(1);
        self.engine
            .commands
            .submit_settings(crfty_core::SettingsCommand::SetPreferences {
                settings: crfty_core::Settings {
                    background_analysis_cores: cap,
                    ..Default::default()
                },
            })?;
        Ok(cap)
    }

    fn start(directory: &Path) -> TestResult<Self> {
        Self::start_with(
            directory,
            EngineOptions {
                local_slots: LocalSlots::Two,
                ..EngineOptions::default()
            },
        )
    }

    fn start_with(directory: &Path, options: EngineOptions) -> TestResult<Self> {
        Self::start_decoding(directory, options, [])
    }

    fn start_decoding(
        directory: &Path,
        options: EngineOptions,
        decoders: impl IntoIterator<Item = HardwareDecoder>,
    ) -> TestResult<Self> {
        let ffprobe = support::install_contract_tool(directory, "ffprobe")?;
        let ffmpeg = support::install_contract_tool(directory, "ffmpeg")?;
        let mut config = support::probe_config(directory, ffmpeg, ffprobe, "probe-test");
        if let ToolsConfig::Fixed(tools) = &mut config.tools {
            tools.hardware_decoders.extend(decoders);
        }
        let engine =
            EngineRuntime::start_with_options(config, None, SleepPolicy::Allow, options, || {})?;
        let DriverEvent::Snapshot(snapshot) = engine.events.recv_timeout(EVENT_TIMEOUT)? else {
            return Err("missing startup snapshot".into());
        };
        Ok(Self {
            engine,
            state: snapshot.durable,
        })
    }

    fn add(&self, files: &[(&Path, Operation)]) -> TestResult<()> {
        self.add_with_target(
            files,
            OutputTarget::Suffix {
                suffix: "_converted".to_owned(),
            },
        )
    }

    fn add_with_target(
        &self,
        files: &[(&Path, Operation)],
        target: OutputTarget,
    ) -> TestResult<()> {
        let requests = files
            .iter()
            .map(|(input, operation)| {
                support::fixtures::queue_request(
                    input.to_path_buf(),
                    *operation,
                    AnalysisIntent::ReuseIfFresh,
                    target.clone(),
                    OverwriteDecision::FollowSettings,
                )
            })
            .collect();
        assert_eq!(
            self.engine.commands.queue_add_requests(requests)?,
            QueueAddSummary {
                added: u32::try_from(files.len())?,
                skipped: Vec::new(),
            }
        );
        Ok(())
    }

    fn command(&self, command: SessionCommand) -> TestResult<()> {
        self.engine.commands.submit_session(command)?;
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
            DriverEvent::Durable(DurableDelta::ItemPrepared { spec, .. })
                if spec.input == input =>
            {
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

fn interrupt_remote_encode(directory: &Path, input: &Path) -> TestResult<RunId> {
    use crfty_core::{ExecutionSlotId, ToolAvailability, ToolVerification};
    use crfty_engine::driver::DriverHandle;
    use support::journal::{self, Placement};

    let ffprobe = support::install_contract_tool(directory, "ffprobe")?;
    let observed =
        MediaInspector::new(ffprobe.clone()).observe(input, &CancellationSource::new().token())?;
    let config = support::probe_config(
        directory,
        support::install_contract_tool(directory, "ffmpeg")?,
        ffprobe,
        "probe-test",
    );
    let ToolsConfig::Fixed(tools) = config.tools else {
        return Err("missing fixture tools".into());
    };
    let driver = DriverHandle::start(directory, config.config_path)?;
    let submit = |command| Ok(driver.commands.submit(command)?);
    let availability = ToolAvailability::Located {
        tools: tools.tools,
        verification: ToolVerification::Verified {
            revisions: tools.revisions.clone(),
            hardware_decoders: tools.hardware_decoders.clone(),
        },
    };
    let request = support::fixtures::queue_request(
        input.to_owned(),
        Operation::Convert,
        AnalysisIntent::Refresh,
        OutputTarget::SeparateFolder {
            directory: directory.join("converted"),
            source_root: None,
        },
        OverwriteDecision::Deny,
    );
    journal::begin_session(submit, vec![request], availability)?;
    let job = journal::start_run(
        submit,
        Placement::Remote {
            slot: ExecutionSlotId::FIRST_REMOTE,
            platform: crfty_core::WorkerPlatform {
                os: crfty_core::WorkerOs::Windows,
                architecture: crfty_core::WorkerArchitecture::X86_64,
            },
            observation: Box::new(observed),
            revisions: tools.revisions,
            hardware_decoders: tools.hardware_decoders,
        },
    )?;
    driver.shutdown()?;
    Ok(job.run_id)
}

#[test]
fn restart_blocks_remote_retry_and_hard_link_while_an_unrelated_local_job_runs() -> TestResult<()> {
    use crfty_core::{FailureFacts, FailureKind, UnixMillis};
    use crfty_engine::history_store::HistoryStore;

    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let a = media(fixture.path(), "a.mkv", 5)?;
    let alias = fixture.path().join("alias.mkv");
    fs::hard_link(&a, &alias)?;
    let b = media(fixture.path(), "b.mkv", 6)?;
    let remote = interrupt_remote_encode(fixture.path(), &a)?;
    let recovered = Trace::start(fixture.path())?;
    assert_eq!(
        recovered.item_state(QueueItemId(1)),
        Some(&QueueItemState::Finished(ItemOutcome::Incomplete))
    );
    assert_eq!(recovered.state.remote_holds, [remote].into());
    recovered.engine.shutdown()?;
    let mut store = HistoryStore::open(fixture.path())?;
    store.compact_operations(SessionState::Idle, UnixMillis(2_000))?;
    store.scrub()?;
    let recorded = store
        .detail(&crfty_core::ObservationId::Native(remote))?
        .ok_or("missing interrupted worker observation")?;
    assert!(recorded.paths.is_none());
    let crfty_core::Observation::Native(native) = recorded.observation else {
        return Err("remote run has no native evidence".into());
    };
    assert_eq!(
        native.remote,
        Some(crfty_core::RemoteExecution {
            slot: crfty_core::ExecutionSlotId::FIRST_REMOTE,
            platform: crfty_core::WorkerPlatform {
                os: crfty_core::WorkerOs::Windows,
                architecture: crfty_core::WorkerArchitecture::X86_64,
            },
        })
    );
    drop(store);

    let mut trace = Trace::start(fixture.path())?;
    assert_eq!(trace.state.remote_holds, [remote].into());
    trace.engine.commands.submit_queue(QueueCommand::Retry {
        item_id: QueueItemId(1),
        patch: None,
    })?;
    trace.add(&[(&alias, Operation::Analyze), (&b, Operation::Analyze)])?;
    trace.command(SessionCommand::Start)?;
    let assigned = trace.prepared(&b)?;
    assert_eq!(trace.finished(assigned.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    for id in [QueueItemId(1), QueueItemId(2)] {
        assert!(matches!(trace.item_state(id),
            Some(QueueItemState::Finished(ItemOutcome::Failed(FailureFacts {
                kind: FailureKind::RemoteUnsettled { run_id }, ..
            }))) if *run_id == remote));
    }
    assert_eq!(trace.state.conversion_runs.len(), 2);
    trace.command(SessionCommand::ConfirmWorkerStopped { run_id: remote })?;
    trace.engine.shutdown()?;

    let mut trace = Trace::start(fixture.path())?;
    assert!(trace.state.remote_holds.is_empty());
    trace.engine.commands.submit_queue(QueueCommand::Retry {
        item_id: QueueItemId(2),
        patch: None,
    })?;
    trace.command(SessionCommand::Start)?;
    let assigned = trace.prepared(&alias)?;
    assert_eq!(trace.finished(assigned.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    trace.engine.shutdown()?;
    Ok(())
}

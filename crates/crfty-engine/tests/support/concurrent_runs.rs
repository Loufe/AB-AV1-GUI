use super::*;
use crfty_core::{ExecutionSlotId, JobSpec, Observation, ObservationId, SuccessReply};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

struct Trace<'a> {
    path: &'a Path,
    live: AppState,
    recorded: Vec<ObservationId>,
}

impl Trace<'_> {
    fn commit(&mut self, command: Command) -> Result<SuccessReply> {
        let applied = apply_with_resources(&mut self.live, command, &ResourceFacts::new())
            .map_err(|rejection| rejection.reason)?;
        if let Some(delta) = &applied.durable {
            if let DurableDelta::ItemFinished { run_id, .. } = delta {
                self.recorded.push(ObservationId::Native(*run_id));
            }
            HistoryStore::open(self.path)?.append_operations(std::slice::from_ref(delta), true)?;
            self.verify_restart()?;
        }
        Ok(applied.reply)
    }

    fn verify_restart(&self) -> Result<()> {
        let mut store = HistoryStore::open(self.path)?;
        let OperationalState::Ready(replayed) = store.operations()? else {
            return Err("committed prefix did not replay".into());
        };
        assert_eq!(replayed.state, self.live.durable);
        let page = store.page(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: Some(BTreeSet::from([
                OutcomeClass::Analyzed,
                OutcomeClass::Incomplete,
            ])),
            search: None,
            after: None,
            limit: 10,
        })?;
        assert_eq!(page.ids, self.recorded);
        for observed in crfty_core::observations(&self.live.durable) {
            let id = ObservationId::Native(observed.run_id);
            let entry = store.detail(&id)?.ok_or("missing native observation")?;
            assert_eq!(entry.observation, Observation::Native(Box::new(observed)));
        }
        Ok(())
    }

    fn start(&mut self, expected: u64, slot: ExecutionSlotId) -> Result<JobSpec> {
        let mut observed = synthetic_media_observation();
        observed.path_hash = PathHash(format!("path-{expected}"));
        observed.binding.content_key = ContentKey(format!("video-{expected}"));
        observed.binding.identity.file_id = FileSystemId::Unix {
            device: 1,
            inode: expected,
        };
        let run = journal::start_run(
            |command| self.commit(command),
            Placement::Local {
                slot,
                observation: Some(Box::new(observed)),
            },
        )?;
        assert_eq!(run.item_id, QueueItemId(expected));
        assert_eq!(run.slot, slot);
        Ok(run)
    }

    fn finish(&mut self, job: &JobSpec, outcome: ItemOutcome) -> Result<()> {
        if outcome == ItemOutcome::Analyzed {
            self.commit(journal::record_analysis(
                job,
                fixture_analysis(&job.execution),
            ))?;
        }
        self.commit(journal::terminal(job, outcome, None))?;
        Ok(())
    }
}

#[test]
fn every_committed_prefix_reopens_with_dispatch_order_and_terminal_history() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut trace = Trace {
        path: directory.path(),
        live: AppState::default(),
        recorded: Vec::new(),
    };
    let requests = ["a.mkv", "b.mkv", "c.mkv"].map(|input| QueueAddRequest {
        input: input.into(),
        path_hash: None,
        identity: None,
        timestamp_reliability: crfty_core::TimestampReliability::Unknown,
        parameters: crfty_core::JobParameters {
            operation: Operation::Analyze,
            intent: AnalysisIntent::Refresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
        },
    });
    trace.commit(Command::Queue(QueueCommand::AddMany {
        requests: requests.into(),
    }))?;
    trace.commit(Command::System(SystemCommand::ToolsDiscovered {
        availability: fixture_available(),
    }))?;
    trace.commit(Command::Session(SessionCommand::Start))?;
    let a = trace.start(1, ExecutionSlotId::LOCAL)?;
    let b = trace.start(2, ExecutionSlotId(1))?;
    trace.finish(&b, ItemOutcome::Analyzed)?;
    let c = trace.start(3, b.slot)?;
    trace.finish(&c, ItemOutcome::Analyzed)?;
    assert_eq!(
        trace
            .live
            .durable
            .queue
            .iter()
            .map(|item| item.id.0)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert!(
        HistoryStore::open(trace.path)?
            .compact_operations(SessionState::Idle, UnixMillis(3_000))
            .is_err()
    );

    let OperationalState::Ready(recovered) = HistoryStore::open(trace.path)?.operations()? else {
        return Err("recovery failed".into());
    };
    trace.live = AppState {
        durable: recovered.state,
        ..AppState::default()
    };
    trace.finish(&a, ItemOutcome::Incomplete)?;
    assert_eq!(
        trace.recorded,
        [4, 6, 2].map(|id| ObservationId::Native(RunId(id)))
    );
    HistoryStore::open(trace.path)?.compact_operations(SessionState::Idle, UnixMillis(4_000))?;
    trace.verify_restart()?;
    trace.commit(Command::Queue(QueueCommand::Retry {
        item_id: a.item_id,
        patch: None,
    }))?;
    trace.commit(Command::System(SystemCommand::ToolsDiscovered {
        availability: fixture_available(),
    }))?;
    trace.commit(Command::Session(SessionCommand::Start))?;
    let retried = trace.start(1, a.slot)?;
    assert_eq!((retried.claim_id, retried.run_id), (ClaimId(7), RunId(8)));
    Ok(())
}

use std::{
    collections::BTreeSet,
    error::Error,
    path::{Path, PathBuf},
};

use crfty_core::{
    AnalysisIntent, AnalysisResult, AppState, Command, DurableDelta, ExecutionSlotId,
    HardwareDecoder, ItemOutcome, JobSpec, MediaObservation, Operation, OutputTarget,
    OverwriteDecision, Preparation, QueueAddRequest, QueueCommand, ReservedJob, ResourceFacts,
    SessionCommand, SuccessReply, SystemCommand, Telemetry, TimestampReliability, ToolAvailability,
    ToolRevisions, UnixMillis, WorkerCommand, WorkerPlatform, apply_with_resources,
};
use crfty_engine::history_store::HistoryStore;

#[derive(Default)]
pub struct RunJournal {
    pub state: AppState,
    pub operations: Vec<DurableDelta>,
}

impl RunJournal {
    pub fn submit(&mut self, command: Command) -> Result<SuccessReply, Box<dyn Error>> {
        let applied = apply_with_resources(&mut self.state, command, &ResourceFacts::new())
            .map_err(|rejection| rejection.reason)?;
        self.operations.extend(applied.durable);
        Ok(applied.reply)
    }

    pub fn write(&self, directory: &Path) -> Result<(), Box<dyn Error>> {
        HistoryStore::open(directory)?.append_operations(&self.operations, true)?;
        Ok(())
    }
}

pub enum Placement {
    Local {
        slot: ExecutionSlotId,
        observation: Option<Box<MediaObservation>>,
    },
    Remote {
        slot: ExecutionSlotId,
        platform: WorkerPlatform,
        observation: Box<MediaObservation>,
        revisions: ToolRevisions,
        hardware_decoders: BTreeSet<HardwareDecoder>,
    },
}

pub fn begin_session(
    mut submit: impl FnMut(Command) -> Result<SuccessReply, Box<dyn Error>>,
    requests: Vec<QueueAddRequest>,
    availability: ToolAvailability,
) -> Result<(), Box<dyn Error>> {
    let queued = u32::try_from(requests.len())?;
    let reply = submit(Command::Queue(QueueCommand::AddMany { requests }))?;
    assert!(matches!(reply, SuccessReply::QueueAdded(summary) if summary.added == queued));
    assert_eq!(
        submit(Command::System(SystemCommand::ToolsDiscovered {
            availability
        }))?,
        SuccessReply::Accepted
    );
    assert_eq!(
        submit(Command::Session(SessionCommand::Start))?,
        SuccessReply::Accepted
    );
    Ok(())
}

pub fn reserve(
    mut submit: impl FnMut(Command) -> Result<SuccessReply, Box<dyn Error>>,
) -> Result<Box<ReservedJob>, Box<dyn Error>> {
    let reply = submit(Command::Worker(WorkerCommand::ReserveNext))?;
    let SuccessReply::Reserved(Some(reserved)) = reply else {
        return Err(format!("expected a reservation, got {reply:?}").into());
    };
    Ok(reserved)
}

pub fn prepare(
    mut submit: impl FnMut(Command) -> Result<SuccessReply, Box<dyn Error>>,
    reserved: &ReservedJob,
    placement: Placement,
) -> Result<JobSpec, Box<dyn Error>> {
    let ReservedJob {
        item_id,
        claim_id,
        run_id,
        ..
    } = *reserved;
    let assignment = match placement {
        Placement::Local { slot, observation } => WorkerCommand::PrepareReserved {
            slot,
            item_id,
            claim_id,
            run_id,
            observation,
        },
        Placement::Remote {
            slot,
            platform,
            observation,
            revisions,
            hardware_decoders,
        } => WorkerCommand::PrepareRemote {
            slot,
            platform,
            item_id,
            claim_id,
            run_id,
            observation,
            revisions,
            hardware_decoders,
        },
    };
    let reply = submit(Command::Worker(assignment))?;
    let SuccessReply::Prepared(Preparation::Claimed(Some(prepared))) = reply else {
        return Err(format!("expected an assignment, got {reply:?}").into());
    };
    Ok(prepared.spec)
}

pub fn start_run(
    mut submit: impl FnMut(Command) -> Result<SuccessReply, Box<dyn Error>>,
    placement: Placement,
) -> Result<JobSpec, Box<dyn Error>> {
    let reserved = reserve(&mut submit)?;
    let prepared = prepare(&mut submit, &reserved, placement)?;
    assert_eq!(
        submit(Command::Worker(WorkerCommand::Started {
            item_id: prepared.item_id,
            claim_id: prepared.claim_id,
            run_id: prepared.run_id,
            at: UnixMillis(1_000),
        }))?,
        SuccessReply::Accepted
    );
    Ok(prepared)
}

pub fn record_analysis(run: &JobSpec, result: AnalysisResult) -> Command {
    Command::Worker(WorkerCommand::RecordAnalysis {
        at: UnixMillis(1_020),
        item_id: run.item_id,
        claim_id: run.claim_id,
        run_id: run.run_id,
        result: Box::new(result),
    })
}

pub fn terminal(
    run: &JobSpec,
    outcome: ItemOutcome,
    final_telemetry: Option<Telemetry>,
) -> Command {
    Command::Worker(WorkerCommand::Terminal {
        item_id: run.item_id,
        claim_id: run.claim_id,
        run_id: run.run_id,
        outcome,
        at: UnixMillis(2_000),
        final_telemetry,
        phase_spans: Vec::new(),
    })
}

pub fn conversion(input: PathBuf, output_target: OutputTarget) -> QueueAddRequest {
    QueueAddRequest {
        input,
        path_hash: None,
        identity: None,
        timestamp_reliability: TimestampReliability::Unknown,
        parameters: crfty_core::JobParameters {
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target,
            overwrite: OverwriteDecision::FollowSettings,
        },
    }
}

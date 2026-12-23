use crfty_core::{
    AnalysisIntent, ClaimId, DurableDelta, ExecutionSettings, ItemOutcome, JobAction, JobSpec,
    Operation, OutputTarget, OverwriteDecision, QueueItem, QueueItemId, QueueItemState,
    ReservedJob, RunId, UnixMillis,
};
use std::path::PathBuf;

pub(crate) fn prepared() -> Vec<DurableDelta> {
    prepared_for(QueueItemId(1), ClaimId(1), RunId(2))
}

pub(crate) fn prepared_for(
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> Vec<DurableDelta> {
    let item = QueueItem {
        id: item_id,
        last_run: None,
        input: PathBuf::from("synthetic.mkv"),
        parameters: crfty_core::JobParameters {
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
        },
        state: QueueItemState::Queued,
    };
    let reserved = ReservedJob {
        pending_index: 0,
        item_id: item.id,
        claim_id,
        run_id,
        input: item.input.clone(),
        parameters: item.parameters.clone(),
    };
    let mut execution = ExecutionSettings::default();
    execution.profile.revisions.ab_av1 = "synthetic-ab-av1".to_owned();
    execution.profile.revisions.ffmpeg = "synthetic-ffmpeg".to_owned();
    execution.profile.revisions.encoder = "synthetic-encoder".to_owned();
    let spec = JobSpec {
        slot: crfty_core::ExecutionSlotId::LOCAL,
        remote_platform: None,
        background_cores: None,
        item_id: item.id,
        claim_id: reserved.claim_id,
        run_id: reserved.run_id,
        input: item.input.clone(),
        source: None,
        parameters: item.parameters.clone(),
        execution,
        action: JobAction::Encode {
            selected_analysis: None,
        },
    };
    vec![
        DurableDelta::QueueAdded { items: vec![item] },
        DurableDelta::ItemReserved {
            job: Box::new(reserved),
        },
        DurableDelta::ItemPrepared {
            observation: None,
            spec: Box::new(spec),
        },
    ]
}

pub(crate) fn stopped() -> DurableDelta {
    stopped_for(QueueItemId(1), ClaimId(1), RunId(2))
}

pub(crate) fn stopped_for(item_id: QueueItemId, claim_id: ClaimId, run_id: RunId) -> DurableDelta {
    DurableDelta::ItemFinished {
        stage: crfty_core::TerminalStage::Prepared,
        item_id,
        claim_id,
        run_id,
        outcome: ItemOutcome::Stopped,
        at: UnixMillis(123),
        phase_spans: Vec::new(),
        searches: Vec::new(),
    }
}

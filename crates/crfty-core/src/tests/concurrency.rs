use super::*;
use crate::{ExecutionSlotId, ReservedJob, apply_durable_batch};

fn reserve(state: &mut AppState) -> Box<ReservedJob> {
    let applied = apply_ok(state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = applied.reply else {
        panic!("expected an available queue row")
    };
    job
}

fn prepare(job: &ReservedJob, slot: u64, observation: Option<MediaObservation>) -> Command {
    Command::Worker(WorkerCommand::PrepareReserved {
        slot: ExecutionSlotId(slot),
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
        observation: observation.map(Box::new),
    })
}

fn reserve_second() -> (AppState, Box<ReservedJob>) {
    let mut state = active_state();
    let mut request = add_request("other.mkv");
    request.intent = AnalysisIntent::Refresh;
    apply_ok(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![request],
        }),
    );
    let job = reserve(&mut state);
    (state, job)
}

#[test]
fn refresh_cannot_reassign_a_busy_slot_or_an_active_video() {
    let (mut state, job) = reserve_second();
    let distinct = media_observation("other");
    let mut same_file = distinct.clone();
    same_file.binding.identity.file_id = prepared_video().binding.identity.file_id;
    let mut same_content = prepared_video();
    same_content.path_hash = distinct.path_hash.clone();
    same_content.binding.identity.file_id = distinct.binding.identity.file_id.clone();
    let before = state.clone();
    for command in [
        prepare(&job, 0, Some(distinct.clone())),
        Command::Worker(WorkerCommand::ReserveNext),
        Command::Worker(WorkerCommand::Finished),
    ] {
        apply_rejected(&mut state, command);
        assert_eq!(state, before);
    }
    for observation in [Some(same_file), Some(same_content), None] {
        let result = apply_ok(&mut state, prepare(&job, 1, observation));
        assert_eq!(result.reply, SuccessReply::ContentBusy);
        assert!(result.durable.is_empty());
        assert_eq!(state, before);
    }
    apply_ok(&mut state, prepare(&job, 1, Some(distinct)));
    let before = state.clone();
    for (claim_id, run_id, telemetry_run) in [
        (ClaimId(1), job.run_id, job.run_id),
        (job.claim_id, RunId(2), job.run_id),
        (job.claim_id, job.run_id, RunId(2)),
    ] {
        apply_rejected(
            &mut state,
            Command::Worker(WorkerCommand::Terminal {
                item_id: job.item_id,
                claim_id,
                run_id,
                outcome: ItemOutcome::Incomplete,
                at: UnixMillis(2_000),
                phase_spans: Vec::new(),
                final_telemetry: Some(Telemetry {
                    run_id: telemetry_run,
                    sequence: 1,
                    phase: JobPhase::Finalizing,
                    progress: JobProgress::Phase,
                    fps_centi: None,
                    eta_ms: None,
                }),
            }),
        );
        assert_eq!(state, before);
    }
    let stop = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    assert_eq!(stop.effects, [Effect::ForceStop]);
}

fn stopped(item_id: QueueItemId, claim_id: ClaimId, run_id: RunId) -> Command {
    Command::Worker(WorkerCommand::Terminal {
        item_id,
        claim_id,
        run_id,
        outcome: ItemOutcome::Stopped,
        at: UnixMillis(2_000),
        phase_spans: Vec::new(),
        final_telemetry: None,
    })
}

#[test]
fn waiting_reservation_applies_its_own_reuse_policy_after_settlement() {
    for intent in [AnalysisIntent::Refresh, AnalysisIntent::ReuseIfFresh] {
        let mut state = active_state();
        let mut copy = add_request("copy.mkv");
        copy.intent = intent;
        apply_ok(
            &mut state,
            Command::Queue(QueueCommand::AddMany {
                requests: vec![copy],
            }),
        );
        let job = reserve(&mut state);
        let mut duplicate = prepared_video();
        duplicate.path_hash = PathHash("copy".to_owned());
        duplicate.binding.identity = destructive("copy", 10);
        let waiting = apply_ok(&mut state, prepare(&job, 1, Some(duplicate.clone())));
        assert_eq!(waiting.reply, SuccessReply::ContentBusy);
        apply_ok(
            &mut state,
            Command::Session(SessionCommand::CancelRun { run_id: RunId(2) }),
        );
        apply_ok(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
        let result = apply_ok(&mut state, prepare(&job, 1, Some(duplicate)));
        let SuccessReply::Claimed(Some(claimed)) = result.reply else {
            panic!("settled content must be eligible for preparation")
        };
        assert_eq!(claimed.spec.run_id, job.run_id);
        assert_eq!(
            claimed.spec.action.selected_analysis().is_some(),
            intent == AnalysisIntent::ReuseIfFresh
        );
    }
}

#[test]
fn targeted_stop_follows_one_assignment_through_settlement() {
    let (mut state, job) = reserve_second();
    let cancel = |run_id| Command::Session(SessionCommand::CancelRun { run_id });
    apply_rejected(&mut state, cancel(job.run_id));
    apply_ok(
        &mut state,
        prepare(&job, 1, Some(media_observation("other"))),
    );
    let request = apply_ok(&mut state, cancel(job.run_id));
    assert_eq!(request.effects, [Effect::CancelRun { run_id: job.run_id }]);
    assert!(request.durable.is_empty());
    assert!(apply_ok(&mut state, cancel(job.run_id)).effects.is_empty());
    apply_rejected(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
    apply_ok(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
    assert!(state.cancelled_runs.is_empty());
    apply_rejected(&mut state, cancel(job.run_id));
    assert_eq!(state.session, SessionState::Running);
    assert_eq!(state.aggregates.stopped, 1);
    let retried = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id: job.item_id,
            patch: None,
        }),
    );
    assert_eq!(retried.effects, [Effect::QueueChanged]);
    let retry = reserve(&mut state);
    apply_ok(
        &mut state,
        prepare(&retry, 1, Some(media_observation("other"))),
    );
    apply_rejected(
        &mut state,
        stopped(retry.item_id, retry.claim_id, retry.run_id),
    );
    apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    apply_ok(&mut state, cancel(RunId(2)));
    apply_ok(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
    assert_eq!(state.session, SessionState::StopAfterCurrent);
}

#[test]
fn drain_releases_unassigned_work_even_if_the_probe_failed() {
    let (mut state, job) = reserve_second();
    apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    let result = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(2_000),
            disposition: crate::ReservationDisposition::Failed(FailureFacts::new(
                FailureKind::OutputPrepare,
                "unavailable",
            )),
        }),
    );
    assert!(matches!(
        result.durable.as_slice(),
        [DurableDelta::ReservationReleased { .. }]
    ));
    assert_eq!(state.aggregates, SessionAggregates::default());
}

#[test]
fn finish_observes_the_pending_queue_and_tool_verification_atomically() {
    let mut state = AppState::default();
    start_session(&mut state);
    let empty = apply_ok(&mut state, Command::Worker(WorkerCommand::ReserveNext));
    assert_eq!(empty.reply, SuccessReply::Reserved(None));
    let added = apply_ok(&mut state, add_command("late.mkv"));
    assert_eq!(added.effects, [Effect::QueueChanged]);
    let finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    assert_eq!(finished.reply, SuccessReply::ContinueSession);
    assert!(finished.ephemeral.is_empty());
    assert_eq!(state.session, SessionState::Running);
    apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Failed(ProbeFailure::TimedOut {
                capability: ToolCapability::FfprobeVersion,
            }),
        }),
    );
    let finished = apply_ok(&mut state, Command::Worker(WorkerCommand::Finished));
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Idle);
    let added = apply_ok(&mut state, add_command("later.mkv"));
    assert!(added.effects.is_empty());
    assert_eq!(state.session, SessionState::Idle);
}

#[test]
fn release_and_drain_keep_the_reserved_head_before_the_reordered_tail() {
    let (mut state, job) = reserve_second();
    for name in ["third.mkv", "fourth.mkv"] {
        apply_ok(&mut state, add_command(name));
    }
    apply_ok(&mut state, reorder_pending_command(&[4, 3]));
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::ReleaseReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
        }),
    );
    assert_queue_shape(&state, &[1, 2, 4, 3]);
    let next = reserve(&mut state);
    assert_eq!(next.item_id, job.item_id);
    assert_eq!(next.run_id, RunId(6));
    apply_rejected(
        &mut state,
        prepare(&job, 1, Some(media_observation("other"))),
    );
    apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    let result = apply_ok(
        &mut state,
        prepare(&next, 1, Some(media_observation("other"))),
    );
    assert_eq!(result.reply, SuccessReply::Claimed(None));
    assert_queue_shape(&state, &[1, 2, 4, 3]);
    assert_eq!(
        state
            .durable
            .next_reservable()
            .map(|item| item.map(|item| item.id)),
        Ok(Some(job.item_id))
    );
    assert_eq!(state.durable.conversion_runs.len(), 1);
    apply_rejected(&mut state, Command::Worker(WorkerCommand::Finished));
}

#[test]
fn replay_checks_assignment_exclusivity_and_retains_older_active_ids()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, job) = reserve_second();
    let before = state.durable.clone();
    let prepared = apply_ok(
        &mut state,
        prepare(&job, 1, Some(media_observation("other"))),
    );
    let snapshot = |durable: &crate::DurableState| -> Result<_, serde_json::Error> {
        Ok(replay(&encode_snapshot(
            "test",
            UnixMillis(0),
            JournalSequence(0),
            durable,
        )?))
    };
    for durable in [&before, &state.durable] {
        let restored = snapshot(durable)?;
        assert!(restored.corruption.is_none(), "{:?}", restored.corruption);
        assert_eq!(restored.state, *durable);
    }
    for corrupt in [
        |spec: &mut crate::JobSpec| spec.slot = ExecutionSlotId::LOCAL,
        |spec: &mut crate::JobSpec| spec.claim_id = ClaimId(1),
        |spec: &mut crate::JobSpec| spec.run_id = RunId(2),
        |spec: &mut crate::JobSpec| {
            spec.source = Some(crate::PreparedSource::from(&prepared_video()))
        },
    ] {
        let mut deltas = prepared.durable.clone();
        let Some(DurableDelta::ItemPrepared { spec }) = deltas.last_mut() else {
            return Err("missing prepared delta".into());
        };
        corrupt(spec);
        assert!(apply_durable_batch(&before, &deltas).is_err());
        let mut tampered = state.durable.clone();
        corrupt(
            &mut tampered
                .conversion_runs
                .get_mut(&job.run_id)
                .ok_or("missing run")?
                .spec,
        );
        assert!(snapshot(&tampered)?.corruption.is_some());
    }
    state.durable.queue.reverse();
    assert!(snapshot(&state.durable)?.corruption.is_some());
    Ok(())
}

#[test]
fn replay_cannot_skip_the_pending_head_or_reuse_a_released_pair() {
    let mut state = active_state();
    for name in ["second.mkv", "third.mkv"] {
        apply_ok(&mut state, add_command(name));
    }
    let before = state.durable.clone();
    let job = reserve(&mut state);
    let mut bypass = job.clone();
    bypass.item_id = QueueItemId(3);
    bypass.input = PathBuf::from("third.mkv");
    assert!(apply_durable_batch(&before, &[DurableDelta::ItemReserved { job: bypass }]).is_err());
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::ReleaseReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
        }),
    );
    assert!(apply_durable_batch(&state.durable, &[DurableDelta::ItemReserved { job }]).is_err());
}

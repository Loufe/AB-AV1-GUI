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
        prepare(&job, 1, Some(same_file)),
        prepare(&job, 1, Some(same_content)),
        prepare(&job, 1, None),
        Command::Worker(WorkerCommand::ReserveNext),
        Command::Worker(WorkerCommand::Finished),
    ] {
        apply_rejected(&mut state, command);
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
    assert_eq!(
        stop.effects,
        vec![
            Effect::KillActiveRun {
                run_id: Some(RunId(2))
            },
            Effect::KillActiveRun {
                run_id: Some(RunId(4))
            },
        ]
    );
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

use crate::test_support::{
    active_state, add_command, apply_and_journal, apply_ok, apply_rejected, reserve_and_prepare,
    start_session, transaction,
};
use crate::{
    AppState, ClaimId, Command, DurableDelta, FailureFacts, FailureKind, ItemOutcome,
    JournalEnvelope, JournalSequence, OutputState, QueueCommand, QueueItemId, QueueItemState,
    Replacement, RunId, SessionAggregates, SessionCommand, SessionState, SuccessReply, UnixMillis,
    WorkerCommand, encode_record, encode_snapshot, replay,
};

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn reserved_item_can_be_durably_stopped_before_preparation() {
    let mut state = AppState::default();
    let mut durable = Vec::new();
    durable.extend(apply_ok(&mut state, add_command("video.mkv")).durable);
    let _started = start_session(&mut state);
    durable.extend(apply_ok(&mut state, Command::ReserveNext(Default::default())).durable);
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    durable.extend(stopped.durable);
    assert!(matches!(
        state.durable.queue.first().expect("queue item").state,
        QueueItemState::Finished(ItemOutcome::Stopped)
    ));

    let bytes = crate::test_support::encode_transitions(JournalSequence(0), &durable)
        .expect("reservation journal");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn new_reservation_cannot_reuse_a_prepared_run_identity() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("first.mkv"));
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let _started = start_session(&mut state);
    // Prepare then finish the first item so RunId(2) keeps a conversion run
    // that outlives its reservation.
    let _prepared = reserve_and_prepare(&mut state);
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert!(state.durable.conversion_runs.contains_key(&RunId(2)));

    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected second reservation");
    };
    assert_eq!((job.claim_id, job.run_id), (ClaimId(3), RunId(4)));

    let _abandoned = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(2),
            claim_id: ClaimId(4),
            run_id: RunId(2),
            at: UnixMillis(2_000),
        }),
    );

    assert!(matches!(
        state
            .durable
            .queue
            .iter()
            .find(|item| item.id == QueueItemId(2))
            .expect("second item")
            .state,
        QueueItemState::Reserved { .. }
    ));
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn reservation_identity_survives_removal_restart_and_compaction() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("first.mkv"),
    );
    start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation");
    };
    assert_eq!((job.claim_id, job.run_id), (ClaimId(1), RunId(2)));
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(1),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    let removed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![job.item_id],
        }),
    );
    assert_eq!(removed.reply, SuccessReply::Accepted);
    assert!(state.durable.queue.is_empty());
    assert!(state.durable.conversion_runs.is_empty());
    let compacted = encode_snapshot(
        "test",
        UnixMillis(2),
        JournalSequence(sequence),
        &state.durable,
    )
    .expect("snapshot");
    for journal in [&bytes, &compacted] {
        let replayed = replay(journal);
        assert!(replayed.corruption.is_none());
        assert_eq!(replayed.state.runtime_id_high_water, 2);
        let mut restarted = AppState {
            durable: replayed.state,
            ..AppState::default()
        };
        apply_ok(&mut restarted, add_command("second.mkv"));
        start_session(&mut restarted);
        let next = apply_ok(&mut restarted, Command::ReserveNext(Default::default()));
        let SuccessReply::Reserved(Some(job)) = next.reply else {
            panic!("expected next reservation");
        };
        assert_eq!((job.claim_id, job.run_id), (ClaimId(3), RunId(4)));
    }
}

#[test]
fn runtime_identity_exhaustion_is_atomic_and_does_not_consume_empty_reservations() {
    for mark in [
        crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID - 1,
        crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID,
        u64::MAX,
    ] {
        let mut state = AppState::default();
        state.durable.runtime_id_high_water = mark;
        start_session(&mut state);
        let empty = apply_ok(&mut state, Command::ReserveNext(Default::default()));
        assert_eq!(empty.reply, SuccessReply::Reserved(None));
        assert!(empty.durable.is_none());
        apply_ok(&mut state, add_command("video.mkv"));
        let before = state.durable.clone();
        let _exhausted = apply_rejected(&mut state, Command::ReserveNext(Default::default()));

        assert_eq!(state.durable, before);
    }
    let mut state = AppState::default();
    state.durable.runtime_id_high_water = crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID - 3;
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let last = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = last.reply else {
        panic!("expected final safe pair");
    };
    assert_eq!(
        job.run_id.0,
        crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID - 1
    );
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn replay_rejects_nonsequential_runtime_pairs_atomically() {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let initial = state.durable.clone();
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation");
    };
    for (claim, run) in [(0, 0), (2, 1), (3, 4), (1, 1), (u64::MAX - 1, u64::MAX)] {
        let mut invalid = job.clone();
        invalid.claim_id = ClaimId(claim);
        invalid.run_id = RunId(run);
        let mut bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &initial).expect("snapshot");
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(0),
                delta: DurableDelta::ItemReserved { job: invalid },
            })
            .expect("record"),
        );
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.state, initial);
    }
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn snapshot_rejects_a_mark_below_retained_ids_or_above_wire_precision() {
    let state = active_state();
    for mark in [0, 1, crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID + 1] {
        let mut invalid = state.durable.clone();
        invalid.runtime_id_high_water = mark;
        let bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &invalid).expect("snapshot");
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.valid_prefix_len, 0);
    }
    let exhausted = crate::DurableState {
        runtime_id_high_water: crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID - 1,
        ..crate::DurableState::default()
    };
    let bytes =
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), &exhausted).expect("snapshot");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, exhausted);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and journal assertions")]
fn reservation_release_preserves_order_and_replays_without_an_outcome() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let _first = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("first.mkv"),
    );
    let _second = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("second.mkv"),
    );
    let _started = start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation")
    };
    let before = state.durable.queue.clone();
    state.session = SessionState::Idle;
    let release = Command::Worker(WorkerCommand::ReleaseReservation {
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
    });
    let released = apply_and_journal(&mut state, &mut bytes, &mut sequence, release.clone());
    assert_eq!(released.reply, SuccessReply::Accepted);
    assert!(released.ephemeral.is_empty());
    assert_eq!(state.aggregates, SessionAggregates::default());
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        before.iter().map(|item| item.id).collect::<Vec<_>>()
    );
    assert_eq!(
        state.durable.queue.first().expect("first item").state,
        QueueItemState::Queued
    );
    assert!(state.durable.conversion_runs.is_empty());
    let restored = replay(&bytes);
    assert!(restored.corruption.is_none());
    assert_eq!(restored.state, state.durable);
    let _rejection = apply_rejected(&mut state, release.clone());
    assert_eq!(state.durable.runtime_id_high_water, 2);
    let compacted = encode_snapshot(
        "test",
        UnixMillis(0),
        JournalSequence(sequence),
        &state.durable,
    )
    .expect("snapshot");
    let mut restarted = AppState {
        durable: replay(&compacted).state,
        ..AppState::default()
    };
    let _started = start_session(&mut restarted);
    let next = apply_ok(&mut restarted, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(next)) = next.reply else {
        panic!("fresh reservation expected")
    };
    assert_eq!((next.claim_id, next.run_id), (ClaimId(3), RunId(4)));
    restarted.session = SessionState::Idle;
    let _rejection = apply_rejected(&mut restarted, release);
}

#[test]
fn reservation_failure_records_reason_and_replays_without_a_prepared_run() {
    for facts in [
        FailureFacts::new(
            FailureKind::Internal,
            "preparation rejected invalid execution settings",
        ),
        FailureFacts::new(FailureKind::LibraryAccess, "server library unavailable"),
    ] {
        assert_reservation_failure(facts);
    }
}

fn assert_reservation_failure(facts: FailureFacts) {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("input.mkv"),
    );
    let _started = start_session(&mut state);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected reservation")
    };
    let _stop = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(10),
            disposition: crate::ReservationDisposition::Stopped,
        }),
    );

    let failed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::AbandonReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            at: UnixMillis(10),
            disposition: crate::ReservationDisposition::Failed(facts.clone()),
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    assert_eq!(
        state.durable.queue.first().map(|item| &item.state),
        Some(&QueueItemState::Finished(ItemOutcome::Failed(facts)))
    );
    assert_eq!(state.aggregates.runs.failed, 1);
    assert_eq!(state.aggregates.runs.stopped, 0);
    assert!(state.durable.conversion_runs.is_empty());
    let restored = replay(&bytes);
    assert!(restored.corruption.is_none());
    assert_eq!(restored.state, state.durable);
}

#[test]
fn release_rejects_prepared_or_output_bearing_reservations() {
    let mut state = active_state();
    let release = Command::Worker(WorkerCommand::ReleaseReservation {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
    });
    state.session = SessionState::Idle;
    let _rejection = apply_rejected(&mut state, release.clone());
    if let Some(item) = state.durable.queue.first_mut() {
        item.state = QueueItemState::Reserved {
            pending_index: 0,
            claim_id: ClaimId(1),
            run_id: RunId(2),
        };
    }
    let _rejection = apply_rejected(&mut state, release.clone());
    state.durable.conversion_runs.clear();
    let mut output = transaction(OutputState::Started, Replacement::KeepOriginal);
    output.run_id = RunId(2);
    state.durable.outputs.insert(RunId(2), output);
    let _rejection = apply_rejected(&mut state, release);
}

use crate::test_support::{
    add_command, added_without_skips, apply_ok, apply_rejected, assert_queue_shape,
    queue_added_delta, reorder_pending_command, reserve_and_prepare, start_session,
};
use crate::{
    AppState, ClaimId, Command, DurableDelta, FailureFacts, FailureKind, ItemOutcome,
    JournalSequence, Preparation, QueueItemId, RunId, SuccessReply, UnixMillis, WorkerCommand,
    replay,
};

#[test]
fn reservation_is_atomic_and_uses_current_queue_order() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("first.mkv"));
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let moved = apply_ok(&mut state, reorder_pending_command(&[2, 1]));
    assert_eq!(moved.reply, SuccessReply::Accepted);
    let _started = start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected an atomic reservation");
    };
    assert_eq!(job.item_id, QueueItemId(2));

    let _competing = apply_rejected(&mut state, Command::ReserveNext(Default::default()));
}

/// Builds `[1 Finished, 2 Claimed (active), 3 Queued, 4 Queued, 5 Queued]`.
fn reorder_fixture() -> AppState {
    let mut state = AppState::default();
    for id in 1..=5 {
        let added = apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let start = start_session(&mut state);
    assert_eq!(start.reply, SuccessReply::Accepted);
    let first = reserve_and_prepare(&mut state);
    assert!(matches!(
        first.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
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
    let second = reserve_and_prepare(&mut state);
    assert!(matches!(
        second.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    state
}

#[test]
fn whole_pending_order_reorders_atomically_around_the_frozen_prefix() {
    let mut state = reorder_fixture();
    let applied = apply_ok(&mut state, reorder_pending_command(&[5, 3, 4]));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueReordered {
            pending_order: vec![QueueItemId(5), QueueItemId(3), QueueItemId(4)],
        }),
    );
    assert_queue_shape(&state, &[1, 2, 5, 3, 4]);

    let identity = apply_ok(&mut state, reorder_pending_command(&[5, 3, 4]));
    assert_eq!(identity.reply, SuccessReply::Accepted);
    assert!(identity.durable.is_none());
    assert_queue_shape(&state, &[1, 2, 5, 3, 4]);
}

#[test]
fn whole_pending_order_preserves_frozen_items_in_queue_order() {
    let mut state = reorder_fixture();
    state.durable.queue.swap(0, 1);
    assert_queue_shape(&state, &[2, 1, 3, 4, 5]);

    let applied = apply_ok(&mut state, reorder_pending_command(&[5, 3, 4]));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_queue_shape(&state, &[2, 1, 5, 3, 4]);
}

#[test]
fn whole_pending_order_rejects_every_non_permutation_without_mutation() {
    let cases: [(&str, &[u64], &str); 8] = [
        (
            "duplicate",
            &[3, 3, 5],
            "pending order contains duplicate item ids",
        ),
        ("omitted", &[3, 4], "pending order omits a queued item"),
        (
            "unknown",
            &[3, 4, 99],
            "pending order contains an unknown item",
        ),
        (
            "active",
            &[2, 3, 4],
            "pending order contains a non-pending item",
        ),
        (
            "finished",
            &[1, 3, 4],
            "pending order contains a non-pending item",
        ),
        (
            "duplicate takes precedence",
            &[99, 3, 3],
            "pending order contains duplicate item ids",
        ),
        (
            "unknown before active",
            &[99, 2, 3],
            "pending order contains an unknown item",
        ),
        (
            "active before unknown",
            &[2, 99, 3],
            "pending order contains a non-pending item",
        ),
    ];
    for (name, order, reason) in cases {
        let mut state = reorder_fixture();
        let applied = apply_rejected(&mut state, reorder_pending_command(order));
        assert_eq!(applied.reason, reason.to_owned(), "{name}");

        assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    }
}

#[test]
fn whole_pending_order_rejects_a_submission_made_stale_by_a_queue_edit() {
    let mut state = reorder_fixture();
    let stale_order = [5, 4, 3];
    let added = apply_ok(&mut state, add_command("video-6.mkv"));
    assert_eq!(added.reply, added_without_skips(1));

    let applied = apply_rejected(&mut state, reorder_pending_command(&stale_order));
    assert_eq!(
        applied.reason,
        "pending order omits a queued item".to_owned()
    );

    assert_queue_shape(&state, &[1, 2, 3, 4, 5, 6]);
}

#[test]
fn claim_during_reorder_rejects_the_stale_order_and_allows_a_fresh_move() {
    let mut state = AppState::default();
    for id in 1..=3 {
        apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
    }
    start_session(&mut state);
    let drag = reorder_pending_command(&[3, 1, 2]);
    let claim = reserve_and_prepare(&mut state);
    assert!(matches!(
        claim.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let claimed = state.durable.queue.clone();
    apply_rejected(&mut state, drag);
    assert_eq!(state.durable.queue, claimed);

    apply_ok(&mut state, reorder_pending_command(&[3, 2]));
    assert_queue_shape(&state, &[1, 3, 2]);
    assert_eq!(state.durable.queue.first(), claimed.first());
}

#[test]
fn reorder_of_the_only_pending_item_above_active_is_a_no_op() {
    let mut state = AppState::default();
    for id in 1..=3 {
        let added = apply_ok(&mut state, add_command(format!("video-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let start = start_session(&mut state);
    assert_eq!(start.reply, SuccessReply::Accepted);
    let first = reserve_and_prepare(&mut state);
    assert!(matches!(
        first.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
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
    let second = reserve_and_prepare(&mut state);
    assert!(matches!(
        second.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));

    let applied = apply_ok(&mut state, reorder_pending_command(&[3]));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(applied.durable.is_none());
    assert_queue_shape(&state, &[1, 2, 3]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_applies_one_atomic_pending_order() {
    let bytes = crate::test_support::encode_transitions(
        JournalSequence(0),
        &[
            queue_added_delta(1, "one.mkv"),
            queue_added_delta(2, "two.mkv"),
            queue_added_delta(3, "three.mkv"),
            DurableDelta::QueueReordered {
                pending_order: vec![QueueItemId(3), QueueItemId(1), QueueItemId(2)],
            },
        ],
    )
    .expect("journal records");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(
        replayed
            .state
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(3), QueueItemId(1), QueueItemId(2)],
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_an_incomplete_pending_order_without_changing_the_queue() {
    let bytes = crate::test_support::encode_transitions(
        JournalSequence(0),
        &[
            queue_added_delta(1, "one.mkv"),
            queue_added_delta(2, "two.mkv"),
            DurableDelta::QueueReordered {
                pending_order: vec![QueueItemId(2)],
            },
        ],
    )
    .expect("journal records");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert_eq!(
        replayed
            .state
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        [QueueItemId(1), QueueItemId(2)]
    );
}

use std::path::PathBuf;

use crate::test_support::{
    active_state, add_command, add_request, added_without_skips, apply_and_journal, apply_ok,
    apply_rejected, assert_queue_shape, queue_added_delta, queue_order, start_session,
};
use crate::{
    AnalysisIntent, AppState, ClaimId, Command, DurableDelta, EncodeCompletion, FailureFacts,
    FailureKind, ItemOutcome, JournalEnvelope, JournalSequence, MediaSkipReason, Operation,
    OutputTarget, OverwriteDecision, PolicySkipReason, Preparation, PrepareCommand, QueueCommand,
    QueueItemEdit, QueueItemId, QueueItemState, RemuxCompletion, RunId, SessionState, SuccessReply,
    TerminalSkipReason, UnixMillis, WorkerCommand, encode_record, encode_snapshot, replay,
};

/// A settled queue for the admin-command decision tables: items 1 (Failed)
/// and 2 (Stopped) are finished, item 3 takes the given state, items 4 and 5
/// are queued. Item and session states are set directly — the command flows
/// that produce them are exercised by the lifecycle tests.
#[expect(clippy::expect_used, reason = "fixture setup")]
fn admin_fixture(third: QueueItemState, session: SessionState) -> AppState {
    let mut state = AppState::default();
    for id in 1..=5 {
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    state
        .durable
        .queue
        .first_mut()
        .expect("first administrative fixture item")
        .state = QueueItemState::Finished(ItemOutcome::Failed(FailureFacts::new(
        FailureKind::Internal,
        "fixture",
    )));
    state
        .durable
        .queue
        .get_mut(1)
        .expect("second administrative fixture item")
        .state = QueueItemState::Finished(ItemOutcome::Stopped);
    state
        .durable
        .queue
        .get_mut(2)
        .expect("third administrative fixture item")
        .state = third;
    state.session = session;
    state
}

fn claimed_state() -> QueueItemState {
    QueueItemState::Claimed {
        claim_id: ClaimId(30),
        run_id: RunId(31),
    }
}

#[test]
fn remove_many_is_one_canonical_transition_and_preserves_retained_order() {
    let mut state = admin_fixture(claimed_state(), SessionState::Running);
    let applied = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            // Input is deliberately not in queue order.
            item_ids: vec![QueueItemId(5), QueueItemId(2), QueueItemId(4)],
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueItemsRemoved {
            item_ids: vec![QueueItemId(2), QueueItemId(4), QueueItemId(5)]
        })
    );
    assert_queue_shape(&state, &[1, 3]);
}

#[test]
fn removal_follows_reordered_queue_not_numeric_ids() {
    let mut state = admin_fixture(claimed_state(), SessionState::Running);
    apply_ok(
        &mut state,
        Command::Queue(QueueCommand::ReorderPending {
            pending_order: vec![QueueItemId(5), QueueItemId(4)],
        }),
    );
    let applied = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![QueueItemId(4), QueueItemId(1), QueueItemId(5)],
        }),
    );
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueItemsRemoved {
            item_ids: vec![QueueItemId(1), QueueItemId(5), QueueItemId(4)],
        })
    );
    assert_queue_shape(&state, &[2, 3]);
}

#[test]
fn remove_many_rejects_empty_duplicate_unknown_or_active_sets_atomically() {
    let active_states = [
        QueueItemState::Reserved {
            pending_index: 0,
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
        claimed_state(),
        QueueItemState::Running {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
    ];
    for active in active_states {
        for item_ids in [
            Vec::new(),
            vec![QueueItemId(4), QueueItemId(4)],
            vec![QueueItemId(4), QueueItemId(9)],
            vec![QueueItemId(4), QueueItemId(3)],
        ] {
            let mut state = admin_fixture(active.clone(), SessionState::Running);
            let before = state.durable.clone();
            let _applied = apply_rejected(
                &mut state,
                Command::Queue(QueueCommand::RemoveMany { item_ids }),
            );

            assert_eq!(state.durable, before);
        }
    }
}

#[test]
fn clear_is_refused_while_a_session_is_active() {
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let _applied = apply_rejected(&mut state, Command::Queue(QueueCommand::Clear));

        assert_eq!(state.durable.queue.len(), 5, "{session:?}");
    }
}

#[test]
fn clear_removes_pending_and_finished_items_but_never_an_active_one() {
    // A crash-recovered claim can outlive its session; clear leaves it alone.
    let mut state = admin_fixture(claimed_state(), SessionState::Idle);
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(applied.durable.is_some());
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueItemsRemoved {
            item_ids: vec![
                QueueItemId(1),
                QueueItemId(2),
                QueueItemId(4),
                QueueItemId(5)
            ]
        })
    );
    assert_eq!(queue_order(&state), vec![3]);
    // A settled queue clears to empty, and an empty clear is an accepted no-op.
    let mut state = admin_fixture(QueueItemState::Queued, SessionState::Idle);
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(applied.durable.is_some());
    assert!(state.durable.queue.is_empty());
    let empty = apply_ok(&mut state, Command::Queue(QueueCommand::Clear));
    assert_eq!(empty.reply, SuccessReply::Accepted);
    assert!(empty.durable.is_none());
}

#[test]
fn clear_completed_keeps_failed_items_and_runs_in_any_session_state() {
    for session in [
        SessionState::Idle,
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let applied = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
        assert_eq!(applied.reply, SuccessReply::Accepted, "{session:?}");
        assert_eq!(
            applied.durable,
            Some(DurableDelta::QueueItemsRemoved {
                item_ids: vec![QueueItemId(2)]
            }),
            "{session:?}"
        );
        assert_eq!(queue_order(&state), vec![1, 3, 4, 5], "{session:?}");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn clear_completed_removes_every_terminal_outcome_except_failed_and_incomplete() {
    let outcomes = [
        ItemOutcome::Analyzed,
        ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup),
        ItemOutcome::NotWorthwhile {
            attempts: Vec::new(),
        },
        ItemOutcome::Stopped,
        ItemOutcome::Skipped {
            reason: TerminalSkipReason::Policy(PolicySkipReason::Media(
                MediaSkipReason::AlreadyAv1Matroska,
            )),
        },
        ItemOutcome::Incomplete,
        ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
    ];
    let mut state = AppState::default();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let id = u64::try_from(index).expect("small index") + 1;
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
        state
            .durable
            .queue
            .get_mut(index)
            .expect("newly added queue item")
            .state = QueueItemState::Finished(outcome);
    }
    let applied = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(applied.durable.is_some());
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueItemsRemoved {
            item_ids: (1..=6).map(QueueItemId).collect()
        })
    );
    assert_eq!(queue_order(&state), vec![7, 8]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn retry_requeues_a_finished_item_to_the_end_in_any_session_state() {
    for session in [
        SessionState::Idle,
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let applied = apply_ok(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: None,
            }),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted, "{session:?}");
        assert_eq!(
            applied.durable,
            Some(DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
            }),
            "{session:?}"
        );
        assert_queue_shape(&state, &[2, 3, 4, 5, 1]);
        let retried = state.durable.queue.last().expect("requeued item");
        assert_eq!(retried.state, QueueItemState::Queued, "{session:?}");
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn patched_retry_resolves_every_field_and_requeues_in_one_transition() {
    for (operation, expected_intent) in [
        (Operation::Convert, AnalysisIntent::Refresh),
        (Operation::Analyze, AnalysisIntent::Refresh),
    ] {
        let mut state = admin_fixture(claimed_state(), SessionState::Idle);
        let applied = apply_ok(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit {
                    operation: Some(operation),
                    intent: Some(expected_intent),
                    output_target: Some(OutputTarget::Suffix {
                        suffix: "_recovered".to_owned(),
                    }),
                    overwrite: Some(OverwriteDecision::Allow),
                }),
            }),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted);
        assert_eq!(
            applied.durable,
            Some(DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                parameters: crate::JobParameters {
                    operation,
                    intent: expected_intent,
                    output_target: OutputTarget::Suffix {
                        suffix: "_recovered".to_owned()
                    },
                    overwrite: OverwriteDecision::Allow,
                },
            })
        );
        let retried = state.durable.queue.last().expect("retried item");
        assert_eq!(retried.id, QueueItemId(1));
        assert_eq!(retried.parameters.operation, operation);
        assert_eq!(retried.parameters.intent, expected_intent);
        assert_eq!(retried.state, QueueItemState::Queued);
    }
}

#[test]
fn patched_retry_is_idle_only_even_for_an_identity_patch() {
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let before = state.durable.clone();
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit::default()),
            }),
        );

        assert_eq!(state.durable, before);
    }

    let mut idle = admin_fixture(claimed_state(), SessionState::Idle);
    let identity = apply_ok(
        &mut idle,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: Some(QueueItemEdit::default()),
        }),
    );
    assert_eq!(identity.reply, SuccessReply::Accepted);
    assert!(identity.durable.is_some());
    assert_queue_shape(&idle, &[2, 3, 4, 5, 1]);
}

#[test]
fn retry_is_refused_for_missing_active_or_pending_items() {
    let active_states = [
        QueueItemState::Reserved {
            pending_index: 0,
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
        claimed_state(),
        QueueItemState::Running {
            claim_id: ClaimId(30),
            run_id: RunId(31),
        },
    ];
    for active in active_states {
        let mut state = admin_fixture(active.clone(), SessionState::Running);
        // Item 3 is active, item 4 is queued, item 9 does not exist.
        for target in [QueueItemId(3), QueueItemId(4), QueueItemId(9)] {
            let _applied = apply_rejected(
                &mut state,
                Command::Queue(QueueCommand::Retry {
                    item_id: target,
                    patch: None,
                }),
            );
        }
        assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
    }
}

#[test]
fn retry_flows_through_the_next_reservation_and_replays() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    for input in ["first.mkv", "second.mkv"] {
        let added = apply_and_journal(&mut state, &mut bytes, &mut sequence, add_command(input));
        assert_eq!(added.reply, added_without_skips(1));
    }
    let started = start_session(&mut state);
    assert_eq!(started.reply, SuccessReply::Accepted);
    let reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: None,
        }),
    );
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let failed = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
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
    assert_eq!(failed.reply, SuccessReply::Accepted);
    // Retry sends the failure behind the remaining pending item.
    let retried = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: None,
        }),
    );
    assert_eq!(retried.reply, SuccessReply::Accepted);
    assert_queue_shape(&state, &[2, 1]);
    // The next reservation claims item 2 — the retried item waits its turn —
    // and the old run's lineage still records the failure.
    let next = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let SuccessReply::Reserved(Some(job)) = next.reply else {
        panic!("expected a reservation for item 2");
    };
    assert_eq!(job.item_id, QueueItemId(2));
    assert!(
        state
            .durable
            .conversion_runs
            .get(&RunId(2))
            .is_some_and(|run| run.finished().is_some())
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn edit_resolves_partial_patches_against_the_current_tuple() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0;
    let added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    assert_eq!(added.reply, added_without_skips(1));
    let applied = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Queue(QueueCommand::Edit {
            item_id: QueueItemId(1),
            patch: QueueItemEdit {
                operation: Some(Operation::Analyze),
                overwrite: Some(OverwriteDecision::Deny),
                ..QueueItemEdit::default()
            },
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    // The journaled delta carries the resolved tuple: patched fields plus the
    // item's unchanged intent and output target.
    assert_eq!(
        applied.durable,
        Some(DurableDelta::QueueEdited {
            item_id: QueueItemId(1),
            parameters: crate::JobParameters {
                operation: Operation::Analyze,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::Deny,
            },
        })
    );
    let edited_item = state.durable.queue.first().expect("edited queue item");
    assert_eq!(edited_item.parameters.operation, Operation::Analyze);
    assert_eq!(edited_item.parameters.overwrite, OverwriteDecision::Deny);
    // Patches that change nothing are accepted no-ops with no durable record.
    for patch in [
        QueueItemEdit::default(),
        QueueItemEdit {
            operation: Some(Operation::Analyze),
            ..QueueItemEdit::default()
        },
    ] {
        let noop = apply_and_journal(
            &mut state,
            &mut bytes,
            &mut sequence,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(1),
                patch,
            }),
        );
        assert_eq!(noop.reply, SuccessReply::Accepted);
        assert!(noop.durable.is_none());
    }
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
fn edit_is_idle_only_and_targets_queued_items() {
    // Session gate: a non-idle session refuses edits even of queued items —
    // the running session's rules are frozen.
    for session in [
        SessionState::Running,
        SessionState::StopAfterCurrent,
        SessionState::ForceStopping,
    ] {
        let mut state = admin_fixture(claimed_state(), session.clone());
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(4),
                patch: QueueItemEdit {
                    operation: Some(Operation::Analyze),
                    ..QueueItemEdit::default()
                },
            }),
        );
    }
    // Item gate while idle: finished, crash-recovered active, and missing
    // items all refuse.
    let mut state = admin_fixture(claimed_state(), SessionState::Idle);
    for target in [QueueItemId(1), QueueItemId(3), QueueItemId(9)] {
        let _applied = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: target,
                patch: QueueItemEdit {
                    operation: Some(Operation::Analyze),
                    ..QueueItemEdit::default()
                },
            }),
        );
    }
    assert_queue_shape(&state, &[1, 2, 3, 4, 5]);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn queue_targets_are_validated_before_add_edit_and_patched_retry() {
    let invalid_targets = [
        OutputTarget::Suffix {
            suffix: "../escape".to_owned(),
        },
        OutputTarget::Suffix {
            suffix: "trailing. ".to_owned(),
        },
        OutputTarget::SeparateFolder {
            directory: PathBuf::from("   "),
            source_root: None,
        },
    ];

    for target in &invalid_targets {
        let mut request = add_request("video.mkv");
        request.parameters.output_target = target.clone();
        let mut state = AppState::default();
        let _added = apply_rejected(
            &mut state,
            Command::AddToQueue {
                requests: vec![request],
            },
        );

        assert!(state.durable.queue.is_empty());

        let accepted = apply_ok(&mut state, add_command("video.mkv"));
        assert_eq!(accepted.reply, added_without_skips(1));
        let _edited = apply_rejected(
            &mut state,
            Command::Queue(QueueCommand::Edit {
                item_id: QueueItemId(1),
                patch: QueueItemEdit {
                    output_target: Some(target.clone()),
                    ..QueueItemEdit::default()
                },
            }),
        );

        assert_eq!(
            state
                .durable
                .queue
                .first()
                .expect("retained queue item")
                .parameters
                .output_target,
            OutputTarget::Replace
        );

        let mut retry_state = admin_fixture(claimed_state(), SessionState::Idle);
        let _retried = apply_rejected(
            &mut retry_state,
            Command::Queue(QueueCommand::Retry {
                item_id: QueueItemId(1),
                patch: Some(QueueItemEdit {
                    output_target: Some(target.clone()),
                    ..QueueItemEdit::default()
                }),
            }),
        );

        assert!(matches!(
            retry_state
                .durable
                .queue
                .first()
                .expect("retry fixture item")
                .state,
            QueueItemState::Finished(_)
        ));
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn retry_and_remove_many_survive_compacted_snapshot() {
    let mut state = AppState::default();
    for id in 1..=3 {
        let added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
        assert_eq!(added.reply, added_without_skips(1));
    }
    state.durable.queue.first_mut().expect("queued item").state =
        QueueItemState::Finished(ItemOutcome::Stopped);
    let retried = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id: QueueItemId(1),
            patch: Some(QueueItemEdit {
                operation: Some(Operation::Analyze),
                intent: Some(AnalysisIntent::Refresh),
                ..QueueItemEdit::default()
            }),
        }),
    );
    assert_eq!(retried.reply, SuccessReply::Accepted);
    let removed = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![QueueItemId(2)],
        }),
    );
    assert_eq!(removed.reply, SuccessReply::Accepted);

    let compacted = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        JournalSequence(9),
        &state.durable,
    )
    .expect("compacted snapshot");
    let replayed = replay(&compacted);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.next_sequence, JournalSequence(9));
    assert_eq!(replayed.state, state.durable);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_invalid_atomic_removal_sets() {
    for (item_ids, expected) in [
        (Vec::new(), "empty"),
        (vec![QueueItemId(1), QueueItemId(1)], "duplicate"),
        (vec![QueueItemId(9)], "does not exist"),
    ] {
        let mut bytes = encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            delta: queue_added_delta(1, "one.mkv"),
        })
        .expect("head record");
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(1),
                delta: DurableDelta::QueueItemsRemoved { item_ids },
            })
            .expect("removal record"),
        );
        let replayed = replay(&bytes);
        let corruption = replayed.corruption.expect("invalid removal set");
        assert!(corruption.reason.contains(expected), "{corruption:?}");
        assert_eq!(replayed.state.queue.len(), 1);
    }

    let mut bytes = crate::test_support::encode_transitions(
        JournalSequence(0),
        &[
            queue_added_delta(1, "one.mkv"),
            DurableDelta::ItemReserved {
                job: Box::new(crate::ReservedJob {
                    pending_index: 0,
                    item_id: QueueItemId(1),
                    claim_id: ClaimId(1),
                    run_id: RunId(2),
                    input: PathBuf::from("one.mkv"),
                    parameters: crate::JobParameters {
                        operation: Operation::Convert,
                        intent: AnalysisIntent::ReuseIfFresh,
                        output_target: OutputTarget::Replace,
                        overwrite: crate::OverwriteDecision::FollowSettings,
                    },
                }),
            },
        ],
    )
    .expect("active head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(2),
            delta: DurableDelta::QueueItemsRemoved {
                item_ids: vec![QueueItemId(1)],
            },
        })
        .expect("active removal record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("active removal");
    assert!(corruption.reason.contains("active"));
    assert_eq!(replayed.state.queue.len(), 1);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_retries_of_pending_and_edits_of_finished_items() {
    // A queued item cannot be requeued.
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        delta: queue_added_delta(1, "one.mkv"),
    })
    .expect("head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            delta: DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
            },
        })
        .expect("requeue record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("requeue of a queued item");
    assert!(corruption.reason.contains("retried item"));

    // A finished item cannot be edited.
    let mut bytes = crate::test_support::encode_transitions(
        JournalSequence(0),
        &[
            queue_added_delta(1, "one.mkv"),
            DurableDelta::ItemReserved {
                job: Box::new(crate::ReservedJob {
                    pending_index: 0,
                    item_id: QueueItemId(1),
                    claim_id: ClaimId(1),
                    run_id: RunId(2),
                    input: PathBuf::from("one.mkv"),
                    parameters: crate::JobParameters {
                        operation: Operation::Convert,
                        intent: AnalysisIntent::ReuseIfFresh,
                        output_target: OutputTarget::Replace,
                        overwrite: crate::OverwriteDecision::FollowSettings,
                    },
                }),
            },
            DurableDelta::ItemFinished {
                stage: crate::TerminalStage::Reservation,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Stopped,
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
            },
        ],
    )
    .expect("head record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(3),
            delta: DurableDelta::QueueEdited {
                item_id: QueueItemId(1),
                parameters: crate::JobParameters {
                    operation: Operation::Analyze,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: OverwriteDecision::FollowSettings,
                },
            },
        })
        .expect("edit record"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("edit of a finished item");
    assert!(corruption.reason.contains("edited item"));
}

#[test]
#[expect(clippy::expect_used, reason = "fixture serialization")]
fn snapshot_rejects_queue_ids_outside_the_mark_or_repeated() {
    let mut state = active_state();
    let _second = apply_ok(&mut state, add_command("second.mkv"));
    let valid = state.durable;
    assert_eq!(valid.queue_item_id_high_water, 2);
    assert!(!valid.conversion_runs.is_empty());
    let corruptions: [fn(&mut crate::DurableState); 5] = [
        |durable| {
            durable.queue_item_id_high_water = crate::DurableState::MAX_QUEUE_AND_RUNTIME_ID + 1
        },
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(0);
            }
        },
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(3);
            }
        },
        |durable| {
            if let Some(item) = durable.queue.last_mut() {
                item.id = QueueItemId(1);
            }
        },
        |durable| {
            for run in durable.conversion_runs.values_mut() {
                run.spec.item_id = QueueItemId(3);
            }
        },
    ];
    for corrupt in corruptions {
        let mut invalid = valid.clone();
        corrupt(&mut invalid);
        let bytes =
            encode_snapshot("test", UnixMillis(0), JournalSequence(0), &invalid).expect("snapshot");
        let replayed = replay(&bytes);
        assert!(replayed.corruption.is_some());
        assert_eq!(replayed.valid_prefix_len, 0);
    }
    let bytes =
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), &valid).expect("snapshot");
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, valid);
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and terminal assertions")]
fn incomplete_is_retained_and_retry_preserves_its_previous_run() {
    let mut state = active_state();
    let run = state
        .durable
        .conversion_runs
        .values()
        .next()
        .expect("run")
        .clone();
    let _stopped = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: run.spec.item_id,
            claim_id: run.spec.claim_id,
            run_id: run.spec.run_id,
            outcome: ItemOutcome::Stopped,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );

    let incomplete = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: run.spec.item_id,
            claim_id: run.spec.claim_id,
            run_id: run.spec.run_id,
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(2000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(incomplete.reply, SuccessReply::Accepted);
    assert_eq!(state.aggregates.runs.incomplete, 1);
    let _finished = apply_ok(&mut state, Command::FinishSession);
    let clear = apply_ok(&mut state, Command::Queue(QueueCommand::ClearCompleted));
    assert!(clear.durable.is_none());
    let retry = apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id: run.spec.item_id,
            patch: None,
        }),
    );
    assert_eq!(retry.reply, SuccessReply::Accepted);
    assert_eq!(
        state.durable.queue.first().expect("item").state,
        QueueItemState::Queued
    );
    assert_eq!(
        state
            .durable
            .conversion_runs
            .get(&run.spec.run_id)
            .expect("previous run")
            .outcome(),
        Some(&ItemOutcome::Incomplete)
    );
    assert_eq!(
        state
            .durable
            .conversion_runs
            .get(&run.spec.run_id)
            .expect("previous run")
            .analysis,
        run.analysis
    );
}

#[test]
fn retry_defers_to_the_unfinished_job_until_it_leaves_the_queue() -> Result<(), &'static str> {
    let mut state = admin_fixture(
        QueueItemState::Finished(ItemOutcome::Stopped),
        SessionState::Idle,
    );
    apply_ok(&mut state, add_command("clip-1.mkv"));
    let original = QueueItemId(1);
    let existing = QueueItemId(6);
    let retry = |patch| {
        Command::Queue(QueueCommand::Retry {
            item_id: original,
            patch,
        })
    };
    for other in [QueueItemState::Queued, claimed_state()] {
        state
            .durable
            .queue
            .last_mut()
            .ok_or("expected re-add")?
            .state = other;
        let first = state.durable.queue.first().ok_or("missing original")?;
        let actions = crate::item_actions(&state.durable, &state.session, first);
        assert_eq!(
            actions.retry,
            crate::RetryAction::AlreadyQueued {
                id: existing,
                index: 5
            }
        );
        assert!(!actions.edit_and_retry);
        let delta = DurableDelta::QueueRetried {
            item_id: original,
            parameters: first.parameters.clone(),
        };
        let before = state.clone();
        for patch in [
            None,
            Some(QueueItemEdit {
                operation: Some(Operation::Analyze),
                ..Default::default()
            }),
        ] {
            let rejected = apply_rejected(&mut state, retry(patch));
            assert!(rejected.reason.contains("row 6"));
        }
        assert!(crate::apply_durable_transition(&mut state.durable, &delta, false).is_err());
        assert_eq!(state, before);
    }
    state.durable.queue.last_mut().ok_or("missing other")?.state =
        QueueItemState::Finished(ItemOutcome::Analyzed);
    apply_ok(&mut state, retry(None));
    assert_eq!(queue_order(&state), [2, 3, 4, 5, 6, 1]);
    Ok(())
}

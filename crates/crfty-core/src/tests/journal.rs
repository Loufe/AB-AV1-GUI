mod format;

use std::path::PathBuf;

use crate::journal::{
    COMPACTION_HARD_LIMIT_BYTES, COMPACTION_IDLE_MIN_RATIO, JOURNAL_SCHEMA_VERSION,
};
use crate::test_support::{active_state, add_command, apply_ok, queue_added_delta};
use crate::{
    AnalysisIntent, AppState, COMPACTION_IDLE_MIN_JOURNAL_BYTES, ClaimId, Command, DurableDelta,
    ItemOutcome, JournalEnvelope, JournalSequence, Operation, OutputTarget, OverwriteDecision,
    QueueCommand, QueueItemId, QueueItemState, RunId, SuccessReply, UnixMillis, compaction_due,
    compaction_quiescent, encode_record, encode_snapshot, replay,
};
use proptest::prelude::*;

#[test]
fn journal_skip_fields_only_accept_reasons_their_stage_produces() -> Result<(), serde_json::Error> {
    use crate::{JobAction, TerminalSkipReason};
    use serde_json::{Value, from_value, json, to_value};

    #[derive(serde::Deserialize)]
    struct SkipFixtures {
        policy: [Value; 4],
        terminal_only: Value,
        queue_add_only: [Value; 3],
    }

    let fixtures: SkipFixtures = serde_json::from_str(include_str!(
        "../../tests/fixtures/journal/skip_reasons.json"
    ))?;
    for encoded in fixtures.policy {
        let action = json!({"Skip": {"reason": encoded}});
        let JobAction::Skip { reason } = from_value(action.clone())? else {
            panic!("policy reason must decode as a skip action");
        };
        assert_eq!(to_value(JobAction::Skip { reason })?, action);

        let outcome = json!({"Skipped": {"reason": encoded}});
        let expected = ItemOutcome::Skipped {
            reason: TerminalSkipReason::Policy(reason),
        };
        assert_eq!(from_value::<ItemOutcome>(outcome.clone())?, expected);
        assert_eq!(to_value(expected)?, outcome);
    }

    assert!(from_value::<JobAction>(json!({"Skip": {"reason": fixtures.terminal_only}})).is_err());
    let collision = json!({"Skipped": {"reason": fixtures.terminal_only}});
    let expected = ItemOutcome::Skipped {
        reason: TerminalSkipReason::OutputExists,
    };
    assert_eq!(from_value::<ItemOutcome>(collision.clone())?, expected);
    assert_eq!(to_value(expected)?, collision);

    for reason in fixtures.queue_add_only {
        assert!(from_value::<JobAction>(json!({"Skip": {"reason": reason}})).is_err());
        assert!(from_value::<ItemOutcome>(json!({"Skipped": {"reason": reason}})).is_err());
    }
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn journal_ignores_only_an_unterminated_final_record() {
    let delta = queue_added_delta(1, "one.mkv");
    let first = JournalEnvelope {
        sequence: JournalSequence(0),
        delta: &delta,
    };
    let second = JournalEnvelope {
        sequence: JournalSequence(1),
        delta: &delta,
    };
    let mut bytes = encode_record(&first).expect("first record");
    let intact_len = bytes.len();
    let mut torn = encode_record(&second).expect("second record");
    assert_eq!(torn.pop(), Some(b'\n'));
    bytes.extend(torn);
    let replayed = replay(&bytes);
    assert!(replayed.ignored_torn_tail);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.next_sequence, JournalSequence(1));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn journal_degrades_on_nonfinal_corruption() {
    let first = JournalEnvelope {
        sequence: JournalSequence(0),
        delta: queue_added_delta(1, "one.mkv"),
    };
    let mut bytes = encode_record(&first).expect("first record");
    let intact_len = bytes.len();
    bytes.extend(b"not-json\n");
    bytes.extend(encode_record(&first).expect("following record"));
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert!(!replayed.ignored_torn_tail);
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn snapshot_head_seeds_state_and_continues_sequence_numbering() {
    let mut compacted = crate::DurableState::default();
    crate::fold(&mut compacted, &queue_added_delta(1, "one.mkv"));
    let mut bytes = encode_snapshot("1.2.3", UnixMillis(1_000), JournalSequence(7), &compacted)
        .expect("snapshot");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(7),
            delta: queue_added_delta(2, "two.mkv"),
        })
        .expect("tail record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert!(!replayed.ignored_torn_tail);
    assert_eq!(replayed.state.queue.len(), 2);
    assert_eq!(replayed.next_sequence, JournalSequence(8));
    assert_eq!(replayed.valid_prefix_len, bytes.len());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_a_snapshot_after_the_journal_head() {
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        delta: queue_added_delta(1, "one.mkv"),
    })
    .expect("head record");
    let intact_len = bytes.len();
    bytes.extend(
        encode_snapshot(
            "1.2.3",
            UnixMillis(1_000),
            JournalSequence(1),
            &crate::DurableState::default(),
        )
        .expect("snapshot"),
    );
    let replayed = replay(&bytes);
    let corruption = replayed.corruption.expect("snapshot after head");
    assert_eq!(corruption.offset, intact_len);
    assert!(corruption.reason.contains("snapshot"));
    assert_eq!(replayed.state.queue.len(), 1);
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_a_mismatched_sequence_after_a_snapshot() {
    let mut bytes = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        JournalSequence(7),
        &crate::DurableState::default(),
    )
    .expect("snapshot");
    let intact_len = bytes.len();
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            delta: queue_added_delta(1, "one.mkv"),
        })
        .expect("stale record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert_eq!(replayed.next_sequence, JournalSequence(7));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_reports_old_and_future_schema_versions_before_decoding_the_payload() {
    for unsupported in [JOURNAL_SCHEMA_VERSION - 1, JOURNAL_SCHEMA_VERSION + 1] {
        let line =
            format!("{{\"schema_version\":{unsupported},\"record\":{{\"Unknown\":null}}}}\n");
        let replayed = replay(line.as_bytes());
        let corruption = replayed.corruption.expect("unsupported schema");
        assert_eq!(
            corruption.reason,
            format!("unsupported journal schema {unsupported}")
        );
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn torn_tail_after_a_snapshot_still_seeds_the_snapshot_state() {
    let mut state = crate::DurableState::default();
    crate::fold(&mut state, &queue_added_delta(1, "one.mkv"));
    let mut bytes =
        encode_snapshot("1.2.3", UnixMillis(1_000), JournalSequence(3), &state).expect("snapshot");
    let intact_len = bytes.len();
    let mut torn = encode_record(&JournalEnvelope {
        sequence: JournalSequence(3),
        delta: queue_added_delta(2, "two.mkv"),
    })
    .expect("torn record");
    assert_eq!(torn.pop(), Some(b'\n'));
    bytes.extend(torn);
    let replayed = replay(&bytes);
    assert!(replayed.ignored_torn_tail);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state);
    assert_eq!(replayed.next_sequence, JournalSequence(3));
    assert_eq!(replayed.valid_prefix_len, intact_len);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn compacting_a_replayed_journal_preserves_state_and_sequence() {
    let mut bytes = Vec::new();
    for sequence in 0..3_u64 {
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(sequence),
                delta: queue_added_delta(sequence + 1, &format!("{sequence}.mkv")),
            })
            .expect("journal record"),
        );
    }
    let original = replay(&bytes);
    assert!(original.corruption.is_none());
    let mut compacted = encode_snapshot(
        "1.2.3",
        UnixMillis(1_000),
        original.next_sequence,
        &original.state,
    )
    .expect("snapshot");
    let tail = encode_record(&JournalEnvelope {
        sequence: original.next_sequence,
        delta: queue_added_delta(4, "after.mkv"),
    })
    .expect("tail record");
    bytes.extend(tail.clone());
    compacted.extend(tail);
    let replayed_original = replay(&bytes);
    let replayed_compacted = replay(&compacted);
    assert!(replayed_original.corruption.is_none());
    assert!(replayed_compacted.corruption.is_none());
    assert_eq!(replayed_compacted.state, replayed_original.state);
    assert_eq!(
        replayed_compacted.next_sequence,
        replayed_original.next_sequence
    );
}

#[test]
fn compaction_size_policy_requires_floor_and_ratio_or_hard_cap() {
    assert!(!compaction_due(COMPACTION_IDLE_MIN_JOURNAL_BYTES - 1, 0));
    assert!(compaction_due(
        COMPACTION_IDLE_MIN_JOURNAL_BYTES,
        COMPACTION_IDLE_MIN_JOURNAL_BYTES / COMPACTION_IDLE_MIN_RATIO
    ));
    assert!(!compaction_due(
        COMPACTION_IDLE_MIN_JOURNAL_BYTES,
        COMPACTION_IDLE_MIN_JOURNAL_BYTES
    ));
    assert!(compaction_due(COMPACTION_HARD_LIMIT_BYTES, u64::MAX));
}

#[test]
fn journal_settlement_tracks_the_reservation_through_completion() {
    use crate::test_support::{fail_active_run, prepared_video, start_session};
    use crate::{ExecutionSlotId, PrepareCommand, WorkerCommand};

    let mut state = AppState::default();
    assert!(state.durable.journal_settled());
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    assert!(state.durable.journal_settled());
    apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(!state.durable.journal_settled());
    apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(prepared_video())),
        }),
    );
    assert!(!state.durable.journal_settled());
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert!(!state.durable.journal_settled());
    fail_active_run(&mut state);
    assert!(state.durable.journal_settled());
}

#[test]
fn replay_rejects_a_fabricated_run_on_a_new_queue_item() -> Result<(), Box<dyn std::error::Error>> {
    let mut delta = queue_added_delta(1, "one.mkv");
    let DurableDelta::QueueAdded { items } = &mut delta else {
        return Err("missing queue addition".into());
    };
    items.first_mut().ok_or("missing item")?.last_run = Some(RunId(2));
    let result = replay(&encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        delta,
    })?);
    assert!(result.corruption.is_some());
    assert!(result.state.queue.is_empty());
    Ok(())
}

#[test]
fn compaction_waits_for_an_idle_session_and_settled_queue() {
    let mut settled = AppState::default();
    crate::fold(&mut settled.durable, &queue_added_delta(1, "one.mkv"));
    assert!(compaction_quiescent(&settled));
    assert!(!compaction_quiescent(&active_state()));
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_semantically_impossible_durable_transition() {
    let envelope = JournalEnvelope {
        sequence: JournalSequence(0),
        delta: DurableDelta::ItemRunning {
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            at: UnixMillis(1_000),
        },
    };
    let replayed = replay(&encode_record(&envelope).expect("journal record"));
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_retains_valid_prefix_before_an_invalid_transition() {
    let mut bytes = encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        delta: queue_added_delta(1, "video.mkv"),
    })
    .expect("valid prefix");
    let prefix_len = bytes.len();
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(1),
            delta: DurableDelta::ItemRunning {
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id: RunId(3),
                at: UnixMillis(1_000),
            },
        })
        .expect("invalid transition"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert_eq!(replayed.valid_prefix_len, prefix_len);
    assert_eq!(replayed.next_sequence, JournalSequence(1));
    assert_eq!(
        replayed.state.queue.first().map(|item| &item.state),
        Some(&QueueItemState::Queued)
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn replay_rejects_invalid_queue_output_targets_before_folding() {
    let invalid_target = || OutputTarget::Suffix {
        suffix: "../escape".to_owned(),
    };

    let mut invalid_add = queue_added_delta(1, "one.mkv");
    let DurableDelta::QueueAdded { items } = &mut invalid_add else {
        panic!("queue fixture must add an item");
    };
    items
        .first_mut()
        .expect("queue fixture item")
        .parameters
        .output_target = invalid_target();
    let replayed = replay(
        &encode_record(&JournalEnvelope {
            sequence: JournalSequence(0),
            delta: invalid_add,
        })
        .expect("invalid add record"),
    );
    assert!(replayed.corruption.is_some());
    assert!(replayed.state.queue.is_empty());

    let replayed = replay(
        &crate::test_support::encode_transitions(
            JournalSequence(0),
            &[
                queue_added_delta(1, "one.mkv"),
                DurableDelta::QueueEdited {
                    item_id: QueueItemId(1),
                    parameters: crate::JobParameters {
                        operation: Operation::Convert,
                        intent: AnalysisIntent::ReuseIfFresh,
                        output_target: invalid_target(),
                        overwrite: OverwriteDecision::FollowSettings,
                    },
                },
            ],
        )
        .expect("invalid edit record"),
    );
    assert!(replayed.corruption.is_some());
    assert_eq!(
        replayed
            .state
            .queue
            .first()
            .map(|item| &item.parameters.output_target),
        Some(&OutputTarget::Replace)
    );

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
    .expect("finished item record");
    bytes.extend(
        encode_record(&JournalEnvelope {
            sequence: JournalSequence(3),
            delta: DurableDelta::QueueRetried {
                item_id: QueueItemId(1),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: invalid_target(),
                    overwrite: OverwriteDecision::FollowSettings,
                },
            },
        })
        .expect("invalid retry record"),
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert!(
        replayed
            .state
            .queue
            .first()
            .is_some_and(|item| matches!(item.state, QueueItemState::Finished(_)))
    );
}

proptest! {
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn replay_equals_live_fold(operations in prop::collection::vec(any::<bool>(), 0..80)) {
        let mut live = AppState::default();
        let mut emitted = Vec::new();
        for (index, remove) in operations.into_iter().enumerate() {
            let added = apply_ok(
                &mut live,
                add_command(PathBuf::from(format!("video-{index}.mkv"))),
            );
            let item_id = match added.durable.as_ref() {
                Some(DurableDelta::QueueAdded { items }) => items.first().expect("queue fixture item").id,
                _ => panic!("expected an added item"),
            };
            emitted.extend(added.durable);
            if remove {
                let removed = apply_ok(
                    &mut live,
                    Command::Queue(QueueCommand::RemoveMany {
                        item_ids: vec![item_id],
                    }),
                );
                prop_assert_eq!(removed.reply, SuccessReply::Accepted);
                emitted.extend(removed.durable);
            }
        }
        let mut bytes = Vec::new();
        for (sequence, delta) in emitted.into_iter().enumerate() {
            let envelope = JournalEnvelope {
                sequence: JournalSequence(u64::try_from(sequence).expect("small sequence")),
                delta,
            };
            bytes.extend(encode_record(&envelope).expect("serializable delta"));
        }
        let replayed = replay(&bytes);
        prop_assert!(replayed.corruption.is_none());
        prop_assert_eq!(replayed.state, live.durable);
    }
}

#[test]
fn committed_rows_validate_key_and_boundary_before_mutating()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{JournalReplay, JournalRow};

    let mut replayed = JournalReplay::empty();
    let snapshot = encode_snapshot("test", UnixMillis(1), JournalSequence(7), &replayed.state)?;
    let key = JournalRow::Delta(JournalSequence(7));
    let record = encode_record(&JournalEnvelope {
        sequence: JournalSequence(7),
        delta: &queue_added_delta(1, "one.mkv"),
    })?;
    assert!(replayed.push_row(key, &snapshot).is_err());
    replayed.push_row(JournalRow::Snapshot, &snapshot)?;
    let before = replayed.clone();
    let mut truncated = record.clone();
    assert_eq!(truncated.pop(), Some(b'\n'));
    let joined = [record.as_slice(), record.as_slice()].concat();
    for (bad_key, bytes) in [
        (JournalRow::Snapshot, &record),
        (JournalRow::Delta(JournalSequence(8)), &record),
        (key, &truncated),
        (key, &joined),
        (JournalRow::Snapshot, &snapshot),
    ] {
        assert!(replayed.push_row(bad_key, bytes).is_err());
        assert_eq!(replayed, before);
    }
    replayed.push_row(key, &record)?;
    assert_eq!(replayed, replay(&[snapshot, record].concat()));
    Ok(())
}

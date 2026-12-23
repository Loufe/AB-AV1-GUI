use std::path::PathBuf;

use crate::test_support::{
    active_state, add_command, apply_and_journal, apply_ok, apply_rejected, artifact_identity,
    assert_live_and_replay_agree, destructive_identity, fail_active_run, journal_applied,
    prepared_video, resource, start_session, transaction, verified_analysis,
};
use crate::{
    AppState, ArtifactIdentity, ClaimId, Command, ConflictKind, ContentKey, DurableDelta,
    FileTimeNs, JournalEnvelope, JournalSequence, OutputDelta, OutputState, PrepareCommand,
    QueueItemId, Replacement, RunId, SuccessReply, UnixMillis, WorkerCommand, encode_record,
    encode_snapshot, replay,
};

#[test]
fn settlement_depends_on_the_replacement_mode() {
    let artifact = artifact_identity("output", 20);
    let committed = OutputState::Committed {
        final_identity: artifact.clone(),
    };
    let retired = OutputState::Retired {
        final_identity: artifact.clone(),
    };

    let keep = transaction(committed.clone(), Replacement::KeepOriginal);
    assert_eq!(keep.settled_identity(), Some(&artifact));
    assert!(keep.is_settled());

    // Replace mode is not done until the original is retired, so the
    // committed artifact does not answer as a settled one.
    let replacing = transaction(committed, Replacement::RetireOriginal);
    assert_eq!(replacing.settled_identity(), None);
    assert!(!replacing.is_settled());

    let replaced = transaction(retired, Replacement::RetireOriginal);
    assert_eq!(replaced.settled_identity(), Some(&artifact));
    assert!(replaced.is_settled());
}

#[test]
fn retire_intent_is_promoted_but_not_settled() {
    let artifact = artifact_identity("output", 20);
    let intent = transaction(
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert_eq!(intent.promoted_identity(), Some(&artifact));
    assert_eq!(intent.settled_identity(), None);
    assert!(!intent.is_settled());
}

#[test]
fn promotion_covers_every_state_that_placed_the_artifact() {
    let artifact = artifact_identity("output", 20);
    for state in [
        OutputState::Committed {
            final_identity: artifact.clone(),
        },
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        OutputState::Retired {
            final_identity: artifact.clone(),
        },
    ] {
        for replacement in [Replacement::KeepOriginal, Replacement::RetireOriginal] {
            assert_eq!(
                transaction(state.clone(), replacement).promoted_identity(),
                Some(&artifact)
            );
        }
    }
    for state in [
        OutputState::Started,
        OutputState::Ready {
            staging_identity: artifact.clone(),
        },
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::IdentityMismatch,
            detail: String::new(),
        },
    ] {
        assert_eq!(
            transaction(state, Replacement::KeepOriginal).promoted_identity(),
            None
        );
    }
}

#[test]
fn abandoned_and_conflicted_transactions_settle_without_an_artifact() {
    for state in [
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::InspectionFailed,
            detail: "unreadable".to_owned(),
        },
    ] {
        for replacement in [Replacement::KeepOriginal, Replacement::RetireOriginal] {
            let settled = transaction(state.clone(), replacement);
            assert!(settled.is_settled());
            assert_eq!(settled.settled_identity(), None);
        }
    }
}

fn assert_output_started_at_live_and_replay_boundaries(
    state: &mut AppState,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = run_id;
    let delta = OutputDelta::OutputStarted {
        transaction: Box::new(started),
    };
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Output(delta.clone())),
        DurableDelta::Output(delta),
        accepted,
    )
}

#[test]
fn output_requires_an_active_run_in_live_state_and_replay() -> Result<(), serde_json::Error> {
    let mut state = active_state();
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(99), false)?;
    let mut finished = state.clone();
    fail_active_run(&mut finished);
    assert_output_started_at_live_and_replay_boundaries(&mut finished, RunId(2), false)?;
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), true)?;
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), false)
}

#[test]
fn journal_tracks_a_conflict_until_removal_or_a_new_preparation()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::test_support::reserve_and_prepare;
    use crate::{FailureFacts, FailureKind, ItemOutcome, QueueCommand};

    let mut state = active_state();
    let item_id = QueueItemId(1);
    let run_id = RunId(2);
    assert_output_started_at_live_and_replay_boundaries(&mut state, run_id, true)?;
    assert!(!state.durable.journal_settled());
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::Conflict {
            run_id,
            kind: ConflictKind::IdentityMismatch,
            detail: "fixture".into(),
        })),
    );
    fail_active_run(&mut state);
    assert!(!state.durable.journal_settled());
    let mut removed = state.clone();
    apply_ok(
        &mut removed,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![item_id],
        }),
    );
    assert!(removed.durable.outputs.contains_key(&run_id));
    assert!(removed.durable.journal_settled());

    apply_ok(
        &mut state,
        Command::Queue(QueueCommand::Retry {
            item_id,
            patch: None,
        }),
    );
    assert!(!state.durable.journal_settled());
    apply_ok(&mut state, Command::ReserveNext(Default::default()));
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::ReleaseReservation {
            item_id,
            claim_id: ClaimId(3),
            run_id: RunId(4),
        }),
    );
    let snapshot = |state: &AppState| {
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), &state.durable)
    };
    let restored = replay(&snapshot(&state)?);
    assert_eq!(restored.corruption, None);
    assert!(!restored.state.journal_settled());

    reserve_and_prepare(&mut state);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id,
            claim_id: ClaimId(5),
            run_id: RunId(6),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(3_000),
            phase_spans: vec![],
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert!(state.durable.journal_settled());
    assert_eq!(replay(&snapshot(&state)?).state, state.durable);
    for stale in [None, Some(run_id)] {
        state
            .durable
            .queue
            .first_mut()
            .ok_or("missing item")?
            .last_run = stale;
        assert!(replay(&snapshot(&state)?).corruption.is_some());
    }
    Ok(())
}

#[test]
fn snapshot_rejects_an_output_that_disagrees_with_the_prepared_source()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = active_state();
    assert_output_started_at_live_and_replay_boundaries(&mut state, RunId(2), true)?;
    let snapshot = |state: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(0), JournalSequence(0), state)
    };
    assert!(replay(&snapshot(&state.durable)?).corruption.is_none());

    let output = state
        .durable
        .outputs
        .get_mut(&RunId(2))
        .ok_or("expected active output")?;
    output.input = PathBuf::from("different.mkv");
    assert!(replay(&snapshot(&state.durable)?).corruption.is_some());
    Ok(())
}

#[test]
fn output_ledger_rejects_skipped_and_mismatched_transitions() -> Result<(), serde_json::Error> {
    let mut state = active_state();
    let _skipped = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputCommitted {
            run_id: RunId(2),
            final_identity: artifact_identity("encoded", 8),
        })),
    );

    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let accepted = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    assert_eq!(accepted.reply, SuccessReply::Accepted);
    let _ready_without_staging = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: artifact_identity("staging", 8),
        })),
    );

    let staging_created = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("staging", 0),
        })),
    );
    assert_eq!(staging_created.reply, SuccessReply::Accepted);
    let _repeated_staging = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("staging", 0),
        })),
    );
    let _empty_ready = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: artifact_identity("staging", 0),
        })),
    );

    let _foreign_ready = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: artifact_identity("other", 8),
        })),
    );

    let ready = OutputDelta::OutputReady {
        run_id: RunId(2),
        staging_identity: artifact_identity("staging", 8),
    };
    assert_live_and_replay_agree(
        &mut state,
        Command::Worker(WorkerCommand::Output(ready.clone())),
        DurableDelta::Output(ready),
        true,
    )
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn restage_moves_the_staging_pin_and_is_refused_after_abandonment() {
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session(&mut state);
    for command in [
        Command::ReserveNext(Default::default()),
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(prepared_video())),
        }),
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(verified_analysis()),
        }),
    ] {
        let _applied = apply_and_journal(&mut state, &mut bytes, &mut sequence, command);
    }
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let _output = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    let _created = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("empty", 0),
        })),
    );
    // The ready pin holds: an artifact on a different file id is rejected.
    let _stale = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: artifact_identity("wrong", 5),
        })),
    );

    let next_path = PathBuf::from(".fresh.mkv");
    let retry = Command::Worker(WorkerCommand::Output(OutputDelta::RetryStaging {
        run_id: RunId(2),
        staging_identity: Some(destructive_identity("empty", 0)),
        next_path: next_path.clone(),
    }));
    let before = state.clone();
    apply_rejected(&mut state, retry.clone());
    assert_eq!(state, before);
    let facts = state
        .durable
        .active_writes()
        .chain(std::iter::once(next_path.as_path()))
        .map(|path| {
            (
                path.to_owned(),
                resource(path.to_str().expect("fixture name"), None),
            )
        })
        .collect();
    let applied =
        crate::apply_with_resources(&mut state, retry, &facts).expect("distinct retry stage");
    journal_applied(&mut bytes, &mut sequence, applied);
    apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingDiscarded {
            run_id: RunId(2),
        })),
    );
    let restaged = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("fresh", 0),
        })),
    );
    assert_eq!(restaged.reply, SuccessReply::Accepted);
    assert_eq!(
        state
            .durable
            .outputs
            .get(&RunId(2))
            .expect("restaged transaction")
            .state,
        OutputState::StagingCreated {
            initial: destructive_identity("fresh", 0),
        }
    );
    // The ready pin follows the recreated staging file.
    let ready = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: ArtifactIdentity {
                content_key: ContentKey("ck-retry".to_owned()),
                destructive: destructive_identity("fresh", 9),
            },
        })),
    );
    assert_eq!(ready.reply, SuccessReply::Accepted);
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);

    // Retry-after-abandonment is unrepresentable: a settled transaction
    // refuses to restage.
    let mut abandoned_state = active_state();
    let mut abandoned = transaction(OutputState::Started, Replacement::KeepOriginal);
    abandoned.run_id = RunId(2);
    for delta in [
        OutputDelta::OutputStarted {
            transaction: Box::new(abandoned),
        },
        OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("empty", 0),
        },
        OutputDelta::AbandonStagingIntent {
            run_id: RunId(2),
            staging_identity: destructive_identity("empty", 0),
        },
        OutputDelta::Abandoned { run_id: RunId(2) },
    ] {
        let applied = apply_ok(
            &mut abandoned_state,
            Command::Worker(WorkerCommand::Output(delta)),
        );
        assert_eq!(applied.reply, SuccessReply::Accepted);
    }
    let _refused = apply_rejected(
        &mut abandoned_state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("fresh", 0),
        })),
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn ready_abandonment_checks_identity_at_live_and_replay_boundaries() {
    let artifact = artifact_identity("ready", 20);
    let mut different_size = artifact.destructive.clone();
    different_size.size += 1;
    let mut different_time = artifact.destructive.clone();
    different_time.modified_ns = Some(FileTimeNs(42));
    for observed in [
        artifact.destructive.clone(),
        different_size,
        different_time,
        artifact_identity("other", 20).destructive,
    ] {
        let expected = observed == artifact.destructive;
        let mut state = active_state();
        let mut output = transaction(
            OutputState::Ready {
                staging_identity: artifact.clone(),
            },
            Replacement::KeepOriginal,
        );
        output.run_id = RunId(2);
        state.durable.outputs.insert(RunId(2), output);
        let mut bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &state.durable)
            .expect("snapshot");
        let delta = OutputDelta::AbandonStagingIntent {
            run_id: RunId(2),
            staging_identity: observed,
        };
        bytes.extend(
            encode_record(&JournalEnvelope {
                sequence: JournalSequence(0),
                delta: DurableDelta::Output(delta.clone()),
            })
            .expect("record"),
        );
        let applied = crate::apply(&mut state, Command::Worker(WorkerCommand::Output(delta)));
        assert_eq!(applied.is_ok(), expected);
        let recovered = replay(&bytes);
        assert_eq!(recovered.corruption.is_none(), expected);
        if expected {
            assert_eq!(recovered.state, state.durable);
        }
    }
}

#[test]
fn abandonment_authority_ends_at_promotion_and_partial_staging_keeps_its_owner() {
    let artifact = artifact_identity("staging", 20);
    let mut grown = artifact.destructive.clone();
    grown.size += 10;
    let partial = transaction(
        OutputState::StagingCreated {
            initial: artifact.destructive.clone(),
        },
        Replacement::KeepOriginal,
    );
    assert!(partial.can_abandon_staging(&grown));
    assert!(!partial.can_abandon_staging(&artifact_identity("replacement", 20).destructive));
    for state in [
        OutputState::Committed {
            final_identity: artifact.clone(),
        },
        OutputState::RetireIntent {
            final_identity: artifact.clone(),
        },
        OutputState::Retired {
            final_identity: artifact.clone(),
        },
        OutputState::Abandoned,
    ] {
        assert!(
            !transaction(state, Replacement::KeepOriginal)
                .can_abandon_staging(&artifact.destructive)
        );
    }
}

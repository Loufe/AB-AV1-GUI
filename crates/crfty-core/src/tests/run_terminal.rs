use crate::test_support::{
    active_state, add_command, apply_ok, apply_rejected, artifact_identity,
    assert_live_and_replay_agree, destructive_identity, media_observation, prepared_video,
    reserve_and_prepare, reserve_and_prepare_observed, start_session, transaction,
    verified_analysis,
};
use crate::transition::validate_terminal_evidence;
use crate::{
    AppState, AttemptTerminal, AttemptTrials, ClaimId, Command, ConflictKind, DecodeMode,
    DurableDelta, DurationMs, EncodeCompletion, FailureFacts, FailureKind, ItemOutcome, JobAction,
    JobPhase, JournalEnvelope, JournalSequence, MediaContainer, OutputDelta, OutputState,
    PhaseSpan, Preparation, PrepareCommand, QualityMetric, QualityTarget, QueueItemId,
    RemuxCompletion, Replacement, RunId, RunTrials, SuccessReply, TerminalSkipReason, UnixMillis,
    VideoCodec, WorkerCommand, apply_durable_transition, encode_record, encode_snapshot, replay,
};

#[test]
fn terminal_is_rejected_until_output_ledger_is_settled() {
    let mut state = active_state();
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    let output = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(started),
        })),
    );
    assert_eq!(output.reply, SuccessReply::Accepted);
    let _terminal = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Stopped,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
}

#[test]
fn converted_requires_a_successfully_committed_output() {
    let mut state = active_state();
    let _without_output = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );

    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
                transaction: Box::new(started),
            })),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Output(OutputDelta::Conflict {
                run_id: RunId(2),
                kind: ConflictKind::InspectionFailed,
                detail: "fixture conflict".to_owned(),
            })),
        )
        .reply,
        SuccessReply::Accepted
    );
    let _conflicted = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
}

#[test]
fn an_unreportable_terminal_rejects_without_mutating_live_or_replayed_state()
-> Result<(), serde_json::Error> {
    let mut state = active_state();
    let mut started = transaction(OutputState::Started, Replacement::KeepOriginal);
    started.run_id = RunId(2);
    for output in [
        OutputDelta::OutputStarted {
            transaction: Box::new(started),
        },
        OutputDelta::StagingCreated {
            run_id: RunId(2),
            initial: destructive_identity("staging", 0),
        },
        OutputDelta::OutputReady {
            run_id: RunId(2),
            staging_identity: artifact_identity("staging", 8),
        },
        OutputDelta::OutputCommitted {
            run_id: RunId(2),
            final_identity: artifact_identity("staging", 8),
        },
    ] {
        let applied = apply_ok(&mut state, Command::Worker(WorkerCommand::Output(output)));
        assert_eq!(applied.reply, SuccessReply::Accepted);
    }
    let outcome = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: 10,
        output_size: 8,
        encode_decode: DecodeMode::Software,
    });
    // The terminal evidence is complete; only the observation it would record
    // lacks the encode duration, which the check after the evidence catches.
    let terminal = |phase_spans: Vec<PhaseSpan>| {
        (
            Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: outcome.clone(),
                at: UnixMillis(2_000),
                phase_spans: phase_spans.clone(),
                searches: Vec::new(),
                final_telemetry: None,
            }),
            DurableDelta::ItemFinished {
                stage: crate::TerminalStage::Prepared,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: outcome.clone(),
                at: UnixMillis(2_000),
                phase_spans,
                searches: Vec::new(),
            },
        )
    };
    let (command, delta) = terminal(Vec::new());
    assert_eq!(
        apply_rejected(&mut state.clone(), command.clone()).reason,
        "live encode measurement requires an encode duration"
    );
    assert_live_and_replay_agree(&mut state, command, delta, false)?;
    let (command, delta) = terminal(vec![PhaseSpan {
        phase: JobPhase::Encoding,
        duration: DurationMs(1_000),
    }]);
    assert_live_and_replay_agree(&mut state, command, delta, true)?;
    assert!(state.durable.journal_settled());
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn remuxed_requires_a_remux_action_and_committed_output() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mp4"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let mut observation = media_observation("remux-content");
    observation.metadata.codec = VideoCodec::Av1;
    observation.metadata.container = MediaContainer::Other("mov,mp4".to_owned());
    let prepared = apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation)),
        }),
    );
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let running = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(running.reply, SuccessReply::Accepted);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared remux run");
    assert_eq!(run.spec.action, JobAction::Remux);
    assert_eq!(run.started_at(), Some(UnixMillis(1_000)));
    let mut output = transaction(
        OutputState::Committed {
            final_identity: artifact_identity("remux-output", 20),
        },
        Replacement::KeepOriginal,
    );
    output.run_id = RunId(2);
    output.input_identity = destructive_identity("input", 10_000);
    let live_remux = ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
        input_size: 10_000,
        output_size: 20,
    });
    assert!(validate_terminal_evidence(run, Some(&output), &live_remux).is_ok());
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup),
        )
        .is_ok()
    );
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        )
        .is_err()
    );
    assert_eq!(
        validate_terminal_evidence(run, None, &live_remux),
        Err("successful outcome requires a settled output")
    );
    let mismatched_size = ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
        input_size: 10_000,
        output_size: 30,
    });
    assert_eq!(
        validate_terminal_evidence(run, Some(&output), &mismatched_size),
        Err("completion measurements disagree with the settled output")
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn successful_outcomes_require_a_started_run_and_matching_evidence() {
    // Claimed but never Started: a live success is impossible from this state,
    // and recovery derives Stopped for it — Converted must be rejected.
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let _analysis = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(verified_analysis()),
        }),
    );
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("claimed run");
    assert_eq!(run.stage, crate::RunStage::Claimed);
    let mut output = transaction(
        OutputState::Committed {
            final_identity: artifact_identity("encoded", 20),
        },
        Replacement::KeepOriginal,
    );
    output.run_id = RunId(2);
    assert!(
        validate_terminal_evidence(
            run,
            Some(&output),
            &ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        )
        .is_err()
    );
    let started_state = active_state();
    let started_run = started_state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("started run");
    assert!(started_run.started_at().is_some());
    let mismatched_size = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: 11,
        output_size: 20,
        encode_decode: DecodeMode::Software,
    });
    assert_eq!(
        validate_terminal_evidence(started_run, Some(&output), &mismatched_size),
        Err("completion measurements disagree with the settled output")
    );
    assert!(
        validate_terminal_evidence(
            started_run,
            Some(&output),
            &ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                input_size: 10,
                output_size: 20,
                encode_decode: DecodeMode::Software,
            }),
        )
        .is_ok()
    );
}

#[test]
fn completion_deserialization_rejects_evidence_for_the_wrong_operation() {
    for value in [
        serde_json::json!({
            "Converted": {"LiveRemux": {"input_size": 100, "output_size": 70}}
        }),
        serde_json::json!({
            "Remuxed": {"LiveEncode": {
                "input_size": 100, "output_size": 70, "encode_decode": "Software"
            }}
        }),
        serde_json::json!({
            "Remuxed": {"LiveRemux": {
                "input_size": 100, "output_size": 70, "encode_decode": "Software"
            }}
        }),
    ] {
        assert!(serde_json::from_value::<ItemOutcome>(value).is_err());
    }
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn failed_terminal_invariants_check_conflict_state_and_diagnostic_bound() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let prepared = apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("failed-content"))),
        }),
    );
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared run");

    let conflict_failure = ItemOutcome::Failed(FailureFacts::new(
        FailureKind::OutputConflict,
        "output settled as a conflict",
    ));
    // OutputConflict asserts a conflicted transaction; without one it lies.
    assert!(validate_terminal_evidence(run, None, &conflict_failure).is_err());
    let mut conflicted = transaction(
        OutputState::Conflict {
            kind: ConflictKind::InspectionFailed,
            detail: "fixture".to_owned(),
        },
        Replacement::KeepOriginal,
    );
    conflicted.run_id = RunId(2);
    assert!(validate_terminal_evidence(run, Some(&conflicted), &conflict_failure).is_ok());
    assert!(validate_terminal_evidence(run, Some(&conflicted), &ItemOutcome::Stopped).is_err());
    assert!(validate_terminal_evidence(run, Some(&conflicted), &ItemOutcome::Incomplete).is_err());
    // Other failure kinds carry no output requirement.
    let plain_failure = ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture"));
    assert!(validate_terminal_evidence(run, None, &plain_failure).is_ok());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn not_worthwhile_terminal_validates_attempt_consistency() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _prepared = reserve_and_prepare(&mut state);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared encode run");
    // Not-worthwhile requires an encode run that never produced analysis or output.
    assert!(run.analysis.is_none());

    // Every attempt sits inside the requested/floor fallback window (90..=95)
    // with a valid measurement, so the verdict is coherent with the job.
    let coherent = ItemOutcome::NotWorthwhile {
        attempts: vec![
            crate::AnalysisAttempt {
                target: QualityTarget(95),
                last_measurement: Some(verified_analysis().measurement),
            },
            crate::AnalysisAttempt {
                target: QualityTarget(90),
                last_measurement: None,
            },
        ],
    };
    assert!(validate_terminal_evidence(run, None, &coherent).is_ok());
    let mut decided = run.clone();
    decided.finish(&coherent, UnixMillis(30), &[]);
    assert!(matches!(decided.verdict(None).map(|verdict|verdict.kind),
       Some(crate::VerdictKind::NotWorthwhile{best_prediction:Some(prediction),..}) if prediction==verified_analysis().measurement));

    // An attempt above the requested target cannot belong to this job.
    let above_requested = ItemOutcome::NotWorthwhile {
        attempts: vec![crate::AnalysisAttempt {
            target: QualityTarget(96),
            last_measurement: None,
        }],
    };
    assert!(validate_terminal_evidence(run, None, &above_requested).is_err());

    // No attempts at all is likewise inconsistent with a not-worthwhile claim.
    let no_attempts = ItemOutcome::NotWorthwhile {
        attempts: Vec::new(),
    };
    assert!(validate_terminal_evidence(run, None, &no_attempts).is_err());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn output_exists_skip_terminal_requires_producing_run_without_output() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _prepared = reserve_and_prepare(&mut state);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("prepared encode run");
    assert!(run.spec.action.produces_output());

    let skip = ItemOutcome::Skipped {
        reason: TerminalSkipReason::OutputExists,
    };
    // An output-producing run that wrote nothing may skip because the target
    // already exists on disk.
    assert!(validate_terminal_evidence(run, None, &skip).is_ok());

    // A settled output transaction contradicts an output-exists skip.
    let committed = transaction(
        OutputState::Committed {
            final_identity: artifact_identity("encoded", 7),
        },
        Replacement::KeepOriginal,
    );
    assert!(validate_terminal_evidence(run, Some(&committed), &skip).is_err());
}

#[test]
fn claimed_policy_skip_requires_the_prepared_reason_in_live_and_replayed_state()
-> Result<(), serde_json::Error> {
    use crate::{MediaSkipReason, PolicySkipReason, TerminalStage};

    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let mut observation = prepared_video();
    observation.metadata.width = 640;
    observation.metadata.height = 480;
    reserve_and_prepare_observed(&mut state, Some(observation));

    for (pixels, accepted) in [(307_201, false), (307_200, true)] {
        let outcome = ItemOutcome::Skipped {
            reason: TerminalSkipReason::Policy(PolicySkipReason::Media(
                MediaSkipReason::LowResolution {
                    pixels,
                    minimum: crate::policy::MIN_VIDEO_PIXELS,
                },
            )),
        };
        assert_live_and_replay_agree(
            &mut state,
            Command::Worker(WorkerCommand::Terminal {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: outcome.clone(),
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
                final_telemetry: None,
            }),
            DurableDelta::ItemFinished {
                stage: TerminalStage::Prepared,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome,
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches: Vec::new(),
            },
            accepted,
        )?;
    }
    assert_eq!(state.aggregates.runs.skipped, 1);
    assert!(crate::observations(&state.durable).is_empty());
    Ok(())
}

#[test]
fn snapshot_revalidates_terminal_evidence_and_the_derived_verdict()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    reserve_and_prepare(&mut state);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::NotWorthwhile {
                attempts: vec![crate::AnalysisAttempt {
                    target: crate::DEFAULT_VMAF_TARGET,
                    last_measurement: None,
                }],
            },
            at: UnixMillis(10),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    let read = |snapshot: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(20), JournalSequence(5), snapshot)
            .map(|bytes| replay(&bytes))
    };
    assert_eq!(read(&state.durable)?.state, state.durable);

    let mut altered = state.durable.clone();
    let run = altered
        .conversion_runs
        .get_mut(&RunId(2))
        .ok_or("missing run")?;
    let crate::RunStage::Finished(crate::FinishedRun {
        outcome: ItemOutcome::NotWorthwhile { attempts },
        ..
    }) = &mut run.stage
    else {
        return Err("missing terminal outcome".into());
    };
    attempts.clear();
    assert!(read(&altered)?.corruption.is_some());

    let verdict = state
        .durable
        .records
        .values_mut()
        .find_map(|record| record.verdict.as_mut())
        .ok_or("missing verdict")?;
    verdict.decided_at = UnixMillis(11);
    assert!(read(&state.durable)?.corruption.is_some());
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "fixture setup and replay assertions")]
fn interrupted_terminals_reject_output_evidence_and_replay_rejects_unsettled_failure() {
    let state = active_state();
    let run = state.durable.conversion_runs.values().next().expect("run");
    for outcome in [ItemOutcome::Incomplete, ItemOutcome::Stopped] {
        assert!(validate_terminal_evidence(run, None, &outcome).is_ok());
        let abandoned = transaction(OutputState::Abandoned, Replacement::KeepOriginal);
        assert!(validate_terminal_evidence(run, Some(&abandoned), &outcome).is_ok());
        for output_state in [
            OutputState::Started,
            OutputState::Committed {
                final_identity: artifact_identity("output", 4),
            },
            OutputState::Conflict {
                kind: ConflictKind::InspectionFailed,
                detail: "fixture conflict".to_owned(),
            },
        ] {
            let output = transaction(output_state, Replacement::KeepOriginal);
            assert!(validate_terminal_evidence(run, Some(&output), &outcome).is_err());
        }
    }
    let mut unfinished = state.durable.clone();
    let mut output = transaction(OutputState::Started, Replacement::KeepOriginal);
    output.run_id = run.spec.run_id;
    unfinished.outputs.insert(output.run_id, output);
    let snapshot =
        encode_snapshot("test", UnixMillis(0), JournalSequence(1), &unfinished).expect("snapshot");
    let terminal = DurableDelta::ItemFinished {
        stage: crate::TerminalStage::Prepared,
        item_id: run.spec.item_id,
        claim_id: run.spec.claim_id,
        run_id: run.spec.run_id,
        outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture failure")),
        at: UnixMillis(2000),
        phase_spans: Vec::new(),
        searches: Vec::new(),
    };
    let record = encode_record(&JournalEnvelope {
        sequence: JournalSequence(1),
        delta: terminal,
    })
    .expect("record");
    let restored = replay(&[snapshot, record].concat());
    assert!(restored.corruption.is_some());
    assert_eq!(restored.state, unfinished);
}

#[test]
fn search_trials_reach_history_beside_the_observation_and_never_inside_live_state() {
    let state = active_state();
    let measurement = verified_analysis().measurement;
    let searched = AttemptTrials {
        target: QualityTarget(95),
        decode: DecodeMode::Software,
        trials: vec![None, Some(measurement)],
        terminal: AttemptTerminal::Selected { trial: Some(1) },
    };
    let finish = |searches: Vec<AttemptTrials>| {
        let mut state = state.durable.clone();
        let recording = apply_durable_transition(
            &mut state,
            &DurableDelta::ItemFinished {
                stage: crate::TerminalStage::Prepared,
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                outcome: ItemOutcome::Stopped,
                at: UnixMillis(1_000),
                phase_spans: Vec::new(),
                searches,
            },
            false,
        );
        match recording {
            Ok(Some(recording)) => (state, recording),
            other => panic!("terminal produced no recording: {other:?}"),
        }
    };
    let (without_state, without) = finish(Vec::new());
    let (with_state, with) = finish(vec![searched.clone()]);
    assert_eq!(with_state, without_state);
    assert_eq!(with.observation, without.observation);
    assert_eq!(without.trials, None);
    assert_eq!(
        with.trials,
        Some(RunTrials {
            metric: QualityMetric::Vmaf,
            attempts: vec![searched],
        })
    );
}

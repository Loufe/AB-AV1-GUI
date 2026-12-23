use crate::test_support::{
    active_state, add_command, add_request, added_without_skips, apply_ok, apply_rejected,
    assert_live_and_replay_agree, fail_active_run, media_observation, prepared_video,
    reserve_and_prepare, reserve_and_prepare_observed, start_session, verified_analysis,
};
use crate::{
    AppState, ClaimId, Command, ConversionRun, DurableDelta, DurationMs, Effect, FailureFacts,
    FailureKind, ItemOutcome, JobAction, JobPhase, JobProgress, JournalEnvelope, JournalSequence,
    Operation, PhaseSpan, Preparation, PrepareCommand, QualityScore, QueueItemId, QueueItemState,
    RunId, SessionFinish, SessionState, SuccessReply, Telemetry, TerminalSkipReason, UnixMillis,
    WorkerCommand, encode_record, encode_snapshot, observations, replay,
};

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn reducer_enforces_session_claim_and_terminal_ordering() {
    let mut state = AppState::default();
    let add = apply_ok(&mut state, add_command("video.mkv"));
    assert_eq!(add.reply, added_without_skips(1));
    let start = start_session(&mut state);
    assert_eq!(start.effects, vec![Effect::StartWorker]);
    let claim = reserve_and_prepare(&mut state);
    assert!(matches!(
        claim.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let _stale = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(99),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );

    assert!(matches!(
        state.durable.queue.first().expect("queue item").state,
        QueueItemState::Claimed { .. }
    ));
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: Some(Telemetry {
                run_id: RunId(2),
                sequence: 20,
                phase: JobPhase::Encoding,
                progress: JobProgress::OutputPositionMs(100),
                fps_centi: None,
                eta_ms: None,
            }),
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    assert_eq!(state.session, SessionState::Running);
    let finished = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(finished.reply, SuccessReply::Finished(SessionFinish::Ended));
    assert_eq!(state.session, SessionState::Idle);
    assert!(!state.telemetry.contains_key(&RunId(2)));
}

#[test]
fn background_analysis_is_frozen_at_claim_and_checked_on_replay()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = AppState::default();
    let mut request = add_request("background.mkv");
    request.parameters.operation = Operation::Analyze;
    let _added = apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![request],
        },
    );
    let _started = start_session(&mut state);
    let cap = std::num::NonZeroU16::new(2);
    state.settings.background_analysis_cores = cap;
    let SuccessReply::Prepared(Preparation::Claimed(job)) = reserve_and_prepare(&mut state).reply
    else {
        return Err("expected an Analyze job".into());
    };
    state.settings.background_analysis_cores = None;
    let spec = job.spec;
    assert_eq!(spec.background_cores, cap);
    let mut cached = verified_analysis();
    cached.measurement.background_cores = cap;
    let run = state
        .durable
        .conversion_runs
        .get(&spec.run_id)
        .ok_or("missing job")?;
    assert!(run.validate_analysis(&verified_analysis()).is_err());
    run.validate_analysis(&cached)?;
    let mut reused = spec;
    reused.action = JobAction::Analyze {
        selected_analysis: Some(Box::new(cached)),
    };
    assert!(reused.validate_prepared(reused.run_id).is_err());
    reused.background_cores = None;
    reused.validate_prepared(reused.run_id)?;
    let mut invalid = serde_json::to_value(&state.settings)?;
    *invalid
        .get_mut("background_analysis_cores")
        .ok_or("missing setting")? = serde_json::json!(0);
    assert!(serde_json::from_value::<crate::Settings>(invalid).is_err());
    Ok(())
}

#[test]
fn a_run_finished_before_its_process_started_has_no_start_instant() {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    reserve_and_prepare(&mut state);
    let stage = |state: &AppState| {
        state
            .durable
            .conversion_runs
            .get(&RunId(2))
            .map(|run| run.stage.clone())
    };
    assert_eq!(stage(&state), Some(crate::RunStage::Claimed));
    let outcome = ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture"));
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: outcome.clone(),
            at: UnixMillis(2_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(
        stage(&state),
        Some(crate::RunStage::Finished(crate::FinishedRun {
            outcome,
            started_at: None,
            finished_at: UnixMillis(2_000),
            phase_spans: Vec::new(),
        }))
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn run_facts_fold_start_finish_instants_and_phase_spans() {
    let mut state = active_state();
    let spans = vec![
        PhaseSpan {
            phase: JobPhase::Preparing,
            duration: DurationMs(40),
        },
        PhaseSpan {
            phase: JobPhase::Analyzing,
            duration: DurationMs(65_000),
        },
    ];
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(2_000),
            phase_spans: spans.clone(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    let run = state
        .durable
        .conversion_runs
        .get(&RunId(2))
        .expect("finished run");
    assert_eq!(
        run.stage,
        crate::RunStage::Finished(crate::FinishedRun {
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            started_at: Some(UnixMillis(1_000)),
            finished_at: UnixMillis(2_000),
            phase_spans: spans,
        })
    );
}

#[test]
fn checked_transitions_preserve_prepared_facts_across_clock_changes()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    let original = media_observation("synthetic-content");
    assert!(matches!(
        reserve_and_prepare_observed(&mut app, Some(original.clone())).reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let before = app.durable.clone();
    let mut rotated = original.clone();
    rotated.metadata.rotation_degrees = 90;
    let mut later = original.clone();
    later.metadata.rotation_degrees = 180;
    let spans = vec![PhaseSpan {
        phase: JobPhase::Encoding,
        duration: DurationMs(777),
    }];
    let deltas = vec![
        DurableDelta::ItemRunning {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(200),
        },
        DurableDelta::MediaObserved {
            observation: Box::new(rotated),
        },
        DurableDelta::ItemFinished {
            stage: crate::TerminalStage::Prepared,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(100),
            phase_spans: spans.clone(),
            searches: Vec::new(),
        },
        DurableDelta::MediaObserved {
            observation: Box::new(later),
        },
    ];
    let mut checked = before.clone();
    let mut anonymized = before.clone();
    let mut recordings = Vec::new();
    let mut anonymized_recordings = Vec::new();
    for delta in &deltas {
        recordings.extend(crate::apply_durable_transition(&mut checked, delta, true)?);
        anonymized_recordings.extend(crate::apply_durable_transition(
            &mut anonymized,
            delta,
            false,
        )?);
    }
    let [recording] = recordings.as_slice() else {
        return Err("expected one recording".into());
    };
    assert_eq!(
        recording.observation.source,
        Some(crate::SourceFacts::from_media(
            original.binding.content_key,
            &original.metadata
        ))
    );
    assert_eq!(recording.observation.started_at, Some(UnixMillis(200)));
    assert_eq!(recording.observation.finished_at, Some(UnixMillis(100)));
    assert_eq!(
        recording.paths.as_ref().map(|paths| paths.source.as_path()),
        Some(std::path::Path::new("synthetic.mkv"))
    );
    assert_eq!(recording.observation.validate(), Ok(()));
    assert_eq!(anonymized, checked);
    let [anonymized_recording] = anonymized_recordings.as_slice() else {
        return Err("expected one anonymized recording".into());
    };
    assert_eq!(anonymized_recording.observation, recording.observation);
    assert_eq!(anonymized_recording.paths, None);
    assert_eq!(
        checked
            .conversion_runs
            .get(&RunId(2))
            .and_then(ConversionRun::finished)
            .map(|finished| &finished.phase_spans),
        Some(&spans)
    );
    let mut bytes = encode_snapshot("fixture", UnixMillis(0), JournalSequence(0), &before)?;
    bytes.extend(crate::test_support::encode_transitions(
        JournalSequence(0),
        &deltas,
    )?);
    let restored = replay(&bytes);
    assert_eq!(restored.corruption, None);
    assert_eq!(restored.state, checked);
    Ok(())
}

#[test]
fn invalid_preparation_leaves_the_observation_and_reservation_unchanged()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    assert!(matches!(
        apply_ok(&mut app, Command::ReserveNext(Default::default())).reply,
        SuccessReply::Reserved(Some(_))
    ));
    let reserved = app.clone();
    let observation = media_observation("synthetic-content");
    let prepare = |observation| {
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(observation)),
        })
    };
    let mut invalid_observation = observation.clone();
    invalid_observation.metadata.width = 0;
    apply_rejected(&mut app, prepare(invalid_observation));
    assert_eq!(app, reserved);

    let prepared = apply_ok(&mut app, prepare(observation));
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let mut malformed = prepared.durable.ok_or("missing preparation")?;
    let DurableDelta::ItemPrepared { spec, .. } = &mut malformed else {
        return Err("missing preparation".into());
    };
    let Some(source) = &mut spec.source else {
        return Err("missing prepared source".into());
    };
    source.facts.width = 1;
    let mut rejected = reserved.durable.clone();
    assert!(crate::apply_durable_transition(&mut rejected, &malformed, true).is_err());
    assert_eq!(rejected, reserved.durable);

    let mut bytes = encode_snapshot(
        "fixture",
        UnixMillis(0),
        JournalSequence(0),
        &reserved.durable,
    )?;
    bytes.extend(encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        delta: &malformed,
    })?);
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_some());
    assert_eq!(replayed.state, reserved.durable);
    Ok(())
}

#[test]
fn checked_transitions_exclude_skips_and_reservation_only_terminals()
-> Result<(), Box<dyn std::error::Error>> {
    let mut app = AppState::default();
    assert_eq!(
        apply_ok(&mut app, add_command("synthetic.mkv")).reply,
        added_without_skips(1)
    );
    start_session(&mut app);
    assert!(matches!(
        apply_ok(&mut app, Command::ReserveNext(Default::default())).reply,
        SuccessReply::Reserved(Some(_))
    ));
    let terminal = DurableDelta::ItemFinished {
        stage: crate::TerminalStage::Reservation,
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        outcome: ItemOutcome::Failed(FailureFacts::new(
            FailureKind::Internal,
            "synthetic preparation failure",
        )),
        at: UnixMillis(100),
        phase_spans: Vec::new(),
        searches: Vec::new(),
    };
    let mut reservation = app.durable.clone();
    assert!(crate::apply_durable_transition(&mut reservation, &terminal, true)?.is_none());
    assert!(reservation.conversion_runs.is_empty());
    let mut app = active_state();
    let terminal = DurableDelta::ItemFinished {
        stage: crate::TerminalStage::Prepared,
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RunId(2),
        outcome: ItemOutcome::Skipped {
            reason: TerminalSkipReason::OutputExists,
        },
        at: UnixMillis(100),
        phase_spans: Vec::new(),
        searches: Vec::new(),
    };
    assert!(crate::apply_durable_transition(&mut app.durable, &terminal, true)?.is_none());
    assert!(observations(&app.durable).is_empty());
    Ok(())
}

#[test]
fn snapshot_checks_embedded_run_identity_stage_and_analysis()
-> Result<(), Box<dyn std::error::Error>> {
    let state = active_state().durable;
    let corruption = |state: &crate::DurableState| {
        encode_snapshot("test", UnixMillis(0), JournalSequence(1), state)
            .map(|bytes| replay(&bytes).corruption)
    };
    assert!(corruption(&state)?.is_none());
    let invalid_cases: [fn(&mut ConversionRun); 4] = [
        |run| run.spec.run_id = RunId(1),
        |run| run.stage = crate::RunStage::Claimed,
        |run| {
            run.stage = crate::RunStage::Finished(crate::FinishedRun {
                outcome: ItemOutcome::Stopped,
                started_at: run.started_at(),
                finished_at: UnixMillis(2_000),
                phase_spans: Vec::new(),
            });
        },
        |run| {
            if let Some(result) = &mut run.analysis {
                result.measurement.score = QualityScore(u16::MAX);
            }
        },
    ];
    for corrupt in invalid_cases {
        let mut invalid = state.clone();
        corrupt(
            invalid
                .conversion_runs
                .get_mut(&RunId(2))
                .ok_or("missing run")?,
        );
        assert!(corruption(&invalid)?.is_some());
    }
    Ok(())
}

fn assert_started_at_live_and_replay_boundaries(
    state: &mut AppState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let at = UnixMillis(1_000);
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Started {
            item_id,
            claim_id,
            run_id,
            at,
        }),
        DurableDelta::ItemRunning {
            item_id,
            claim_id,
            run_id,
            at,
        },
        accepted,
    )
}

fn assert_analysis_at_live_and_replay_boundaries(
    state: &mut AppState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let result = Box::new(verified_analysis());
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id,
            claim_id,
            run_id,
            result: result.clone(),
        }),
        DurableDelta::AnalysisRecorded {
            other_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id,
            claim_id,
            run_id,
            result,
        },
        accepted,
    )
}

#[test]
fn analysis_requires_the_same_active_claim_in_live_state_and_replay()
-> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let prepared = apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(prepared_video())),
        }),
    );
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(99),
        false,
    )?;
    for (item, claim) in [(99, 1), (1, 99)] {
        assert_analysis_at_live_and_replay_boundaries(
            &mut state,
            QueueItemId(item),
            ClaimId(claim),
            RunId(2),
            false,
        )?;
    }
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    Ok(())
}

#[test]
fn finished_run_rejects_analysis_in_live_state_and_replay() -> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    let claimed = reserve_and_prepare(&mut state);
    assert!(matches!(
        claimed.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    fail_active_run(&mut state);
    assert_analysis_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )
}

#[test]
fn started_requires_the_same_prepared_claim_in_live_state_and_replay()
-> Result<(), serde_json::Error> {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("video.mkv"));
    start_session(&mut state);
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    let prepared = apply_ok(
        &mut state,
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
    for (item, claim, run) in [(99, 1, 2), (1, 99, 2), (1, 1, 99)] {
        assert_started_at_live_and_replay_boundaries(
            &mut state,
            QueueItemId(item),
            ClaimId(claim),
            RunId(run),
            false,
        )?;
    }
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        true,
    )?;
    assert_started_at_live_and_replay_boundaries(
        &mut state,
        QueueItemId(1),
        ClaimId(1),
        RunId(2),
        false,
    )?;
    Ok(())
}

#[test]
fn worker_rejections_preserve_the_reason() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let record = |run_id| {
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id,
            result: Box::new(verified_analysis()),
        })
    };
    let recorded = apply_ok(&mut state, record(RunId(2)));
    assert_eq!(recorded.reply, SuccessReply::Accepted);

    let duplicate = apply_rejected(&mut state, record(RunId(2)));
    let reason = "analysis is already recorded".to_owned();
    assert_eq!(duplicate.reason, reason.clone());

    let terminal = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Analyzed,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    let reason = "analyzed outcome is incompatible with the run state".to_owned();
    assert_eq!(terminal.reason, reason.clone());
}

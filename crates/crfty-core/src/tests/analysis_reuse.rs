use crate::test_support::{
    add_command, add_request, apply_and_journal, apply_ok, apply_rejected, media_observation,
    reserve_and_prepare, start_session, start_session_with_tools, verified_analysis,
    verified_execution, verified_tools_with_decoders,
};
use crate::{
    AnalysisIntent, AppState, ClaimId, Command, DecodeMode, ExecutionSettings, FailureFacts,
    FailureKind, FileRecord, ItemOutcome, JobAction, Operation, PathHash, Preparation,
    PrepareCommand, QualityTarget, QueueItemId, RunId, SuccessReply, UnixMillis, WorkerCommand,
    permitted_profiles, replay, select_job_action,
};

#[test]
fn durable_analysis_is_selected_for_the_same_content_and_profile() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("first.mkv"));
    let _started = start_session(&mut state);
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let mut moved_observation = media_observation("same-content");
    moved_observation.path_hash = PathHash("moved-path".to_owned());
    let prepared = apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(moved_observation)),
        }),
    );
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    let recorded = apply_ok(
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
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    let failed = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture boundary",
            )),
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    let _second = apply_ok(&mut state, add_command("moved.mkv"));
    let reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(matches!(reserved.reply, SuccessReply::Reserved(Some(_))));
    let prepared = apply_ok(
        &mut state,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(2),
            claim_id: ClaimId(3),
            run_id: RunId(4),
            observation: Some(Box::new(media_observation("same-content"))),
        }),
    );
    let SuccessReply::Prepared(Preparation::Claimed(job)) = prepared.reply else {
        panic!("expected prepared reused job");
    };
    assert_eq!(
        job.spec.action.selected_analysis(),
        Some(&verified_analysis())
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn analysis_selection_prefers_exact_then_lowest_qualifying_target() {
    let settings = verified_execution();
    let mut record = FileRecord::new(
        media_observation("selection").metadata,
        crate::UnixMillis(10),
    );
    let mut fallback = verified_analysis();
    fallback.successful_target = QualityTarget(93);
    fallback.failed_attempts = vec![crate::AnalysisAttempt {
        target: QualityTarget(95),
        last_measurement: None,
    }];
    let mut exact = verified_analysis();
    exact.successful_target = QualityTarget(95);
    let mut higher = verified_analysis();
    higher.successful_target = QualityTarget(96);
    higher.fallback = crate::test_support::range(96, 90, 1);
    record.record_analysis(fallback, &Default::default());
    record.record_analysis(higher, &Default::default());
    record.record_analysis(exact.clone(), &Default::default());
    assert_eq!(
        crate::policy::select_analysis(&record, &settings),
        Some(&exact)
    );

    let mut lower_request = settings;
    lower_request.fallback = crate::test_support::range(94, 90, 1);
    let selected =
        crate::policy::select_analysis(&record, &lower_request).expect("qualifying analysis");
    assert_eq!(selected.successful_target, QualityTarget(95));
}

#[test]
fn analysis_selection_chooses_the_highest_reusable_fallback() {
    let settings = verified_execution();
    let mut record = FileRecord::new(
        media_observation("fallback selection").metadata,
        crate::UnixMillis(10),
    );
    let mut fallback = verified_analysis();
    fallback.successful_target = QualityTarget(92);
    record.record_analysis(fallback.clone(), &Default::default());

    fallback.successful_target = QualityTarget(93);
    record.record_analysis(fallback.clone(), &Default::default());

    let mut different_request = fallback.clone();
    different_request.successful_target = QualityTarget(94);
    different_request.fallback = crate::test_support::range(95, 90, 2);
    record.record_analysis(different_request, &Default::default());

    assert_eq!(
        crate::policy::select_analysis(&record, &settings),
        Some(&fallback)
    );
}

#[test]
fn analysis_metric_is_profile_identity_and_unknown_metrics_are_rejected()
-> Result<(), Box<dyn std::error::Error>> {
    let mut record = FileRecord::new(
        media_observation("metric-selection").metadata,
        crate::UnixMillis(10),
    );
    record.record_analysis(verified_analysis(), &Default::default());
    let wire = serde_json::to_value(&record)?;
    assert_eq!(
        wire.pointer("/analyses/0/0/metric"),
        Some(&serde_json::json!("Vmaf"))
    );
    let restored: FileRecord = serde_json::from_value(wire)?;
    assert!(crate::policy::select_analysis(&restored, &verified_execution()).is_some());
    let mut request = serde_json::to_value(verified_execution())?;
    for metric in ["Xpsnr", "Ssim", ""] {
        let Some(slot) = request.pointer_mut("/profile/metric") else {
            panic!("serialized execution names its metric");
        };
        *slot = serde_json::json!(metric);
        assert!(serde_json::from_value::<ExecutionSettings>(request.clone()).is_err());
    }
    Ok(())
}

#[test]
fn refresh_intent_forces_a_new_search_over_a_qualifying_cached_analysis() {
    let mut record = FileRecord::new(
        media_observation("refresh-content").metadata,
        crate::UnixMillis(10),
    );
    record.record_analysis(verified_analysis(), &Default::default());
    assert!(matches!(
        select_job_action(
            None,
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution()
        ),
        JobAction::Encode {
            selected_analysis: Some(_)
        }
    ));
    assert_eq!(
        select_job_action(
            None,
            Some(&record),
            Operation::Convert,
            AnalysisIntent::Refresh,
            &verified_execution()
        ),
        JobAction::Encode {
            selected_analysis: None
        }
    );

    // End to end: a Refresh item prepared against cached content journals a
    // spec without reuse, and replay recomputes the same intent-aware action.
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
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let _prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("refresh-content"))),
        }),
    );
    let _recorded = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(verified_analysis()),
        }),
    );
    let _finished = apply_and_journal(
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
    let mut refresh = add_request("video.mkv");
    refresh.parameters.intent = AnalysisIntent::Refresh;
    let _refresh_added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::AddToQueue {
            requests: vec![refresh],
        },
    );
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(2),
            claim_id: ClaimId(3),
            run_id: RunId(4),
            observation: Some(Box::new(media_observation("refresh-content"))),
        }),
    );
    let SuccessReply::Prepared(Preparation::Claimed(job)) = prepared.reply else {
        panic!("expected refreshed claim");
    };
    assert_eq!(job.spec.parameters.intent, AnalysisIntent::Refresh);
    assert_eq!(
        job.spec.action,
        JobAction::Encode {
            selected_analysis: None
        }
    );
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
}

#[test]
fn software_fallback_analysis_is_permitted_under_a_hardware_spec() {
    // The pure gate: a software-prepared run has no wider ladder; a
    // hardware-prepared run also accepts its software-decode variant.
    let software = verified_execution();
    assert_eq!(
        permitted_profiles(&software),
        vec![software.profile.clone()]
    );
    let mut hardware = verified_execution();
    hardware.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let mut fallback_profile = hardware.profile.clone();
    fallback_profile.decode_mode = DecodeMode::Software;
    assert_eq!(
        permitted_profiles(&hardware),
        vec![hardware.profile.clone(), fallback_profile.clone()]
    );

    // Reducer + replay: the software-fallback result is recorded under the
    // hardware spec; the journal replays it through the same widened gate.
    let mut state = AppState::default();
    let mut bytes = Vec::new();
    let mut sequence = 0_u64;
    let _added = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        add_command("video.mkv"),
    );
    let _started = start_session_with_tools(
        &mut state,
        verified_tools_with_decoders(&[crate::HardwareDecoder::H264Cuvid]),
    );
    let _reserved = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::ReserveNext(Default::default()),
    );
    let prepared = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Prepare(PrepareCommand::Local {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            observation: Some(Box::new(media_observation("ladder-content"))),
        }),
    );
    let SuccessReply::Prepared(Preparation::Claimed(job)) = prepared.reply else {
        panic!("expected hardware-prepared claim");
    };
    assert_eq!(
        job.spec.execution.profile.decode_mode,
        DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid)
    );
    // An unrelated profile is still rejected.
    let mut wrong = verified_analysis();
    wrong.profile = hardware.profile.clone();
    wrong.profile.preset = wrong.profile.preset.saturating_add(1);
    let _rejected = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(wrong),
        }),
    );

    let mut fallback = verified_analysis();
    fallback.profile = fallback_profile;
    let recorded = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(fallback),
        }),
    );
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);

    // The ladder is one-directional: a software-prepared run never records a
    // hardware result.
    let _finished = apply_ok(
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
    let _added = apply_ok(&mut state, add_command("again.mkv"));
    let _claimed = reserve_and_prepare(&mut state);
    let mut hardware_result = verified_analysis();
    hardware_result.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let _rejected = apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(4),
            claim_id: ClaimId(4),
            run_id: RunId(5),
            result: Box::new(hardware_result),
        }),
    );
}

#[test]
fn analyses_recorded_under_hardware_decode_are_not_reused_elsewhere() {
    // The decode mode is part of the analysis identity (ADR-007): hardware
    // and software measurements are not interchangeable, and the pin is
    // decoder-granular — a Cuvid analysis re-searches under Qsv.
    let mut hardware = verified_execution();
    hardware.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Cuvid);
    let mut result = verified_analysis();
    result.profile = hardware.profile.clone();
    let mut record = FileRecord::new(
        media_observation("pin-content").metadata,
        crate::UnixMillis(10),
    );
    record.record_analysis(result.clone(), &Default::default());
    assert_eq!(
        crate::policy::select_analysis(&record, &verified_execution()),
        None
    );
    let mut qsv = hardware.clone();
    qsv.profile.decode_mode = DecodeMode::Hardware(crate::HardwareDecoder::H264Qsv);
    assert_eq!(crate::policy::select_analysis(&record, &qsv), None);
    assert_eq!(
        crate::policy::select_analysis(&record, &hardware),
        Some(&result)
    );
}

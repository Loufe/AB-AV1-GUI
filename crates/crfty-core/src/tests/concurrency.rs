use std::path::PathBuf;

use crate::test_support::{
    active_state, add_command, add_request, apply_ok, apply_rejected, artifact_identity,
    assert_queue_shape, destructive_identity, located_tools, media_observation, prepared_video,
    reorder_pending_command, start_session, transaction, verified_analysis,
};
use crate::{
    AnalysisIntent, AppState, ClaimId, Command, DecodeMode, DurableDelta, Effect, ExecutionSlotId,
    FailureFacts, FailureKind, ItemOutcome, JobPhase, JobProgress, JournalSequence,
    MediaObservation, Operation, OutputDelta, OutputState, OutputTarget, OverwriteDecision,
    PathHash, Preparation, PrepareCommand, ProbeFailure, QueueAddRequest, QueueCommand,
    QueueItemId, Replacement, ReservedJob, RunId, SessionAggregates, SessionCommand, SessionFinish,
    SessionState, SuccessReply, SystemCommand, Telemetry, ToolCapability, ToolRevisions,
    ToolVerification, UnixMillis, VideoCodec, WorkerCommand, apply_durable_transition,
    encode_snapshot, replay,
};

fn reserve(state: &mut AppState) -> Box<ReservedJob> {
    let applied = apply_ok(state, Command::ReserveNext(Default::default()));
    let SuccessReply::Reserved(Some(job)) = applied.reply else {
        panic!("expected an available queue row")
    };
    job
}

fn prepare(job: &ReservedJob, slot: u64, observation: Option<MediaObservation>) -> Command {
    Command::Prepare(PrepareCommand::Local {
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
    request.parameters.intent = AnalysisIntent::Refresh;
    apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![request],
        },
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
        Command::ReserveNext(Default::default()),
        Command::FinishSession,
    ] {
        apply_rejected(&mut state, command);
        assert_eq!(state, before);
    }
    for observation in [Some(same_file), Some(same_content), None] {
        let result = apply_ok(&mut state, prepare(&job, 1, observation));
        assert_eq!(
            result.reply,
            SuccessReply::Prepared(Preparation::ContentBusy {
                slot: ExecutionSlotId::LOCAL
            })
        );
        assert!(result.durable.is_none());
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
                searches: Vec::new(),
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
        searches: Vec::new(),
        final_telemetry: None,
    })
}

#[test]
fn waiting_reservation_applies_its_own_reuse_policy_after_settlement() {
    for intent in [AnalysisIntent::Refresh, AnalysisIntent::ReuseIfFresh] {
        let mut state = active_state();
        let mut copy = add_request("copy.mkv");
        copy.parameters.intent = intent;
        apply_ok(
            &mut state,
            Command::AddToQueue {
                requests: vec![copy],
            },
        );
        let job = reserve(&mut state);
        let mut duplicate = prepared_video();
        duplicate.path_hash = PathHash("copy".to_owned());
        duplicate.binding.identity = destructive_identity("copy", 10);
        let waiting = apply_ok(&mut state, prepare(&job, 1, Some(duplicate.clone())));
        assert_eq!(
            waiting.reply,
            SuccessReply::Prepared(Preparation::ContentBusy {
                slot: ExecutionSlotId::LOCAL
            })
        );
        apply_ok(
            &mut state,
            Command::Session(SessionCommand::CancelRun { run_id: RunId(2) }),
        );
        apply_ok(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
        let result = apply_ok(&mut state, prepare(&job, 1, Some(duplicate)));
        let SuccessReply::Prepared(Preparation::Claimed(claimed)) = result.reply else {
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
    assert!(request.durable.is_none());
    assert!(apply_ok(&mut state, cancel(job.run_id)).effects.is_empty());
    apply_rejected(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
    apply_ok(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
    assert!(state.cancelled_runs.is_empty());
    apply_rejected(&mut state, cancel(job.run_id));
    assert_eq!(state.session, SessionState::Running);
    assert_eq!(state.aggregates.runs.stopped, 1);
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
                FailureKind::LibraryAccess,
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
    let empty = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert_eq!(empty.reply, SuccessReply::Reserved(None));
    let added = apply_ok(&mut state, add_command("late.mkv"));
    assert_eq!(added.effects, [Effect::QueueChanged]);
    let finished = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(
        finished.reply,
        SuccessReply::Finished(SessionFinish::Continue)
    );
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
    let finished = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(finished.reply, SuccessReply::Finished(SessionFinish::Ended));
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
    assert_eq!(result.reply, SuccessReply::Prepared(Preparation::Released));
    assert_queue_shape(&state, &[1, 2, 4, 3]);
    assert_eq!(
        state
            .durable
            .next_reservation(|_| true)
            .map(|item| item.map(|item| item.item_id)),
        Ok(Some(job.item_id))
    );
    assert_eq!(state.durable.conversion_runs.len(), 1);
    apply_rejected(&mut state, Command::FinishSession);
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
        let mut delta = prepared.durable.clone().ok_or("missing prepared delta")?;
        let DurableDelta::ItemPrepared { spec, .. } = &mut delta else {
            return Err("missing prepared delta".into());
        };
        corrupt(spec);
        assert!(apply_durable_transition(&mut before.clone(), &delta, true).is_err());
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
fn durable_reservations_and_preparations_preserve_the_queue_overwrite_policy()
-> Result<(), &'static str> {
    let mut state = AppState::default();
    state.settings.output.overwrite_existing = true;
    let mut request = add_request("keep-output.mkv");
    request.parameters.overwrite = OverwriteDecision::Deny;
    apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![request],
        },
    );
    start_session(&mut state);

    let mut pending = state.durable.clone();
    let job = reserve(&mut state);
    assert_eq!(job.parameters.overwrite, OverwriteDecision::Deny);
    let mut tampered = job.clone();
    tampered.parameters.overwrite = OverwriteDecision::FollowSettings;
    assert_eq!(
        apply_durable_transition(
            &mut pending,
            &DurableDelta::ItemReserved { job: tampered },
            true,
        ),
        Err("reservation does not match an available queue item")
    );

    let mut reserved = state.durable.clone();
    let Some(DurableDelta::ItemPrepared {
        mut spec,
        observation,
    }) = apply_ok(&mut state, prepare(&job, 0, None)).durable
    else {
        return Err("missing preparation");
    };
    assert_eq!(spec.parameters, job.parameters);
    assert!(!spec.execution.overwrite_existing);
    let mut wrong_execution = spec.clone();
    wrong_execution.execution.overwrite_existing = true;
    assert_eq!(
        apply_durable_transition(
            &mut reserved,
            &DurableDelta::ItemPrepared {
                spec: wrong_execution,
                observation: observation.clone()
            },
            true,
        ),
        Err("prepared overwrite behavior disagrees with job parameters")
    );
    spec.parameters.overwrite = OverwriteDecision::FollowSettings;
    assert_eq!(
        apply_durable_transition(
            &mut reserved,
            &DurableDelta::ItemPrepared { spec, observation },
            true
        ),
        Err("prepared job does not match its reservation or media record")
    );
    Ok(())
}

#[test]
fn deferred_rows_keep_priority_through_reorder_removal_restart_and_release()
-> Result<(), Box<dyn std::error::Error>> {
    let mut state = active_state();
    for name in ["second.mkv", "third.mkv", "fourth.mkv", "fifth.mkv"] {
        apply_ok(&mut state, add_command(name));
    }
    let mut bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &state.durable)?;
    let mut sequence = 0;
    let reserve_eligible = Command::ReserveNext(crate::ReservationFilter {
        remote_only: false,
        deferred: [QueueItemId(2), QueueItemId(3)].into(),
    });
    let reserved = crate::test_support::apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        reserve_eligible.clone(),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        return Err("missing first eligible reservation".into());
    };
    assert_eq!((job.item_id, job.pending_index), (QueueItemId(4), 2));
    assert_queue_shape(&state, &[1, 4, 2, 3, 5]);
    apply_rejected(&mut state, reserve_eligible);
    let mut invalid = state.durable.clone();
    if let Some(crate::QueueItem {
        state: crate::QueueItemState::Reserved { pending_index, .. },
        ..
    }) = invalid.queue.get_mut(1)
    {
        *pending_index = 4;
    }
    let corrupt = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &invalid)?;
    assert!(replay(&corrupt).corruption.is_some());
    for command in [
        reorder_pending_command(&[3, 2, 5]),
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![QueueItemId(2)],
        }),
        add_command("sixth.mkv"),
        Command::Session(SessionCommand::CancelRun { run_id: RunId(2) }),
        stopped(QueueItemId(1), ClaimId(1), RunId(2)),
    ] {
        crate::test_support::apply_and_journal(&mut state, &mut bytes, &mut sequence, command);
    }
    assert_queue_shape(&state, &[1, 4, 3, 5, 6]);
    let snapshot = encode_snapshot(
        "test",
        UnixMillis(0),
        JournalSequence(sequence),
        &state.durable,
    )?;
    for journal in [bytes, snapshot] {
        let restored = replay(&journal);
        assert!(restored.corruption.is_none(), "{:?}", restored.corruption);
        assert_eq!(restored.state, state.durable);
        let mut restarted = AppState {
            durable: restored.state,
            ..AppState::default()
        };
        apply_ok(
            &mut restarted,
            Command::Worker(WorkerCommand::ReleaseReservation {
                item_id: job.item_id,
                claim_id: job.claim_id,
                run_id: job.run_id,
            }),
        );
        assert_queue_shape(&restarted, &[1, 3, 4, 5, 6]);
        start_session(&mut restarted);
        let next = reserve(&mut restarted);
        assert_eq!(next.item_id, QueueItemId(3));
        assert!(next.run_id > job.run_id);
    }
    Ok(())
}

#[test]
fn replay_rejects_inconsistent_pending_positions_and_reused_pairs() {
    let mut state = active_state();
    for name in ["second.mkv", "third.mkv"] {
        apply_ok(&mut state, add_command(name));
    }
    let before = state.durable.clone();
    let job = reserve(&mut state);
    let mut bypass = job.clone();
    bypass.item_id = QueueItemId(3);
    bypass.input = PathBuf::from("third.mkv");
    assert!(
        apply_durable_transition(
            &mut before.clone(),
            &DurableDelta::ItemReserved { job: bypass },
            true
        )
        .is_err()
    );
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::ReleaseReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
        }),
    );
    assert!(
        apply_durable_transition(
            &mut state.durable.clone(),
            &DurableDelta::ItemReserved { job },
            true
        )
        .is_err()
    );
}

fn prepare_remote(job: &ReservedJob, slot: ExecutionSlotId) -> Command {
    Command::Prepare(PrepareCommand::Remote {
        platform: crate::WorkerPlatform {
            os: crate::WorkerOs::Windows,
            architecture: crate::WorkerArchitecture::X86_64,
        },
        slot,
        item_id: job.item_id,
        claim_id: job.claim_id,
        run_id: job.run_id,
        observation: Box::new(media_observation("remote")),
        revisions: ToolRevisions {
            ab_av1: "worker-ab-av1".into(),
            ffmpeg: "worker-ffmpeg".into(),
            encoder: "worker-encoder".into(),
        },
        hardware_decoders: [crate::HardwareDecoder::H264Qsv].into(),
    })
}

fn remote_request() -> QueueAddRequest {
    let mut request = add_request("remote.mkv");
    request.parameters.output_target = OutputTarget::SeparateFolder {
        directory: "destination".into(),
        source_root: None,
    };
    request
}

fn reserve_remote(request: QueueAddRequest) -> (AppState, Box<ReservedJob>) {
    let mut state = AppState::default();
    state.settings.hardware_decode = true;
    apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![request],
        },
    );
    start_session(&mut state);
    let job = reserve(&mut state);
    (state, job)
}

#[test]
fn remote_search_keeps_other_live_probes_and_replays_without_the_registry()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, job) = reserve_remote(remote_request());
    let local = |token: &str| {
        crate::test_support::located(ToolVerification::Verified {
            revisions: ToolRevisions {
                encoder: format!("probe:{token}"),
                ..crate::test_support::tool_revisions()
            },
            hardware_decoders: Default::default(),
        })
    };
    state.tools = local("local");
    let mut command = prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE);
    let Command::Prepare(PrepareCommand::Remote { revisions, .. }) = &mut command else {
        return Err("missing remote preparation".into());
    };
    revisions.encoder = "probe:current".into();
    let SuccessReply::Prepared(Preparation::Claimed(claim)) = apply_ok(&mut state, command).reply
    else {
        return Err("missing remote claim".into());
    };
    let key = claim.spec.content_key().ok_or("missing source")?;
    let record = state.durable.records.get_mut(key).ok_or("missing record")?;
    let probes = ["local".into(), "busy".into(), "expired".into()].into();
    for encoder in [
        "probe:local",
        "probe:busy",
        "probe:expired",
        "bundled:test-ffmpeg",
    ] {
        let mut result = verified_analysis();
        result.profile.revisions.encoder = encoder.into();
        record.record_analysis(result, &probes);
    }
    let mut bytes = encode_snapshot("test", UnixMillis(10), JournalSequence(0), &state.durable)?;
    let mut result = verified_analysis();
    result.profile = claim.spec.execution.profile.clone();
    let mut sequence = 0;
    let applied = crate::test_support::apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: ["busy".into(), "current".into(), "unrelated".into()].into(),
            at: UnixMillis(20),
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            result: Box::new(result),
        }),
    );
    assert!(
        matches!(applied.durable, Some(DurableDelta::AnalysisRecorded { other_probes, .. })
        if other_probes == ["local".into(), "busy".into()].into())
    );
    let restored = replay(&bytes);
    assert_eq!(restored.corruption, None);
    assert_eq!(restored.state, state.durable);
    let record = restored.state.records.get(key).ok_or("lost record")?;
    assert_eq!(record.analyses.len(), 4);
    assert!(crate::policy::select_analysis(record, &claim.spec.execution).is_some());
    for (encoder, reusable) in [
        ("probe:local", true),
        ("probe:busy", true),
        ("probe:expired", false),
        ("bundled:test-ffmpeg", true),
    ] {
        let mut execution = crate::test_support::verified_execution();
        execution.profile.revisions.encoder = encoder.into();
        assert_eq!(
            crate::policy::select_analysis(record, &execution).is_some(),
            reusable,
            "{encoder}"
        );
    }
    let restarted = AppState {
        durable: restored.state,
        tools: local("new"),
        ..Default::default()
    };
    let status = crate::project_row_status(
        &restarted,
        crate::ScanFacts::Scanned {
            content_key: key,
            metadata: &media_observation("remote").metadata,
        },
    );
    assert_eq!(status.historical, crate::HistoricalLevel::Analyzed);
    assert_eq!(
        status.applicable,
        crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Inapplicable
        }
    );
    Ok(())
}

#[test]
fn remote_preparation_binds_the_worker_profile_and_holds_the_source_until_settlement() {
    let (mut state, job) = reserve_remote(remote_request());
    let before = state.durable.clone();
    let remote = ExecutionSlotId::FIRST_REMOTE;
    apply_rejected(&mut state, prepare_remote(&job, ExecutionSlotId::LOCAL));
    apply_rejected(
        &mut state,
        prepare(&job, remote.0, Some(media_observation("remote"))),
    );
    assert_eq!(state.durable, before);
    let result = apply_ok(&mut state, prepare_remote(&job, remote));
    let SuccessReply::Prepared(Preparation::Claimed(claimed)) = result.reply else {
        panic!("no remote claim")
    };
    let profile = &claimed.spec.execution.profile;
    assert_eq!(profile.revisions.ab_av1, "worker-ab-av1");
    assert_eq!(profile.revisions.ffmpeg, "worker-ffmpeg");
    assert_eq!(profile.revisions.encoder, "worker-encoder");
    assert_eq!(
        profile.decode_mode,
        DecodeMode::Hardware(crate::HardwareDecoder::H264Qsv)
    );
    assert_eq!(state.durable.remote_holds, [job.run_id].into());
    let mut replayed = before.clone();
    let Some(delta) = &result.durable else {
        panic!("missing prepared delta");
    };
    assert!(apply_durable_transition(&mut replayed, delta, true).is_ok());
    assert_eq!(replayed, state.durable);
    apply_rejected(
        &mut state,
        Command::Session(SessionCommand::ConfirmWorkerStopped { run_id: job.run_id }),
    );
    apply_rejected(
        &mut state,
        Command::Worker(WorkerCommand::RemoteSettled {
            run_id: RunId(4),
            withdrawn: false,
        }),
    );
    apply_ok(
        &mut state,
        Command::Session(SessionCommand::CancelRun { run_id: job.run_id }),
    );
    apply_rejected(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
    let settled = Command::Worker(WorkerCommand::RemoteSettled {
        run_id: job.run_id,
        withdrawn: false,
    });
    apply_ok(&mut state, settled.clone());
    assert!(state.durable.remote_holds.is_empty());
    apply_rejected(&mut state, settled);
    apply_ok(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
}

#[test]
fn remote_only_reservations_skip_known_local_inputs_before_allocating_ids() {
    let mut state = active_state();
    let mut analysis = remote_request();
    analysis.parameters.operation = Operation::Analyze;
    let mut unsupported = remote_request();
    unsupported.input = "unsupported.webm".into();
    apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![analysis, unsupported, add_request("replace.mkv")],
        },
    );
    let remote = Command::ReserveNext(crate::ReservationFilter {
        remote_only: true,
        deferred: Default::default(),
    });
    let before = state.clone();
    assert_eq!(
        apply_ok(&mut state, remote.clone()).reply,
        SuccessReply::Reserved(None)
    );
    assert_eq!(state, before);
    let mut eligible = remote_request();
    eligible.input = "candidate.MP4".into();
    apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![eligible],
        },
    );
    let SuccessReply::Reserved(Some(job)) = apply_ok(&mut state, remote).reply else {
        panic!("expected a remote candidate")
    };
    assert_eq!(
        (job.item_id, job.run_id, job.pending_index),
        (QueueItemId(5), RunId(4), 3)
    );
    assert_queue_shape(&state, &[1, 5, 2, 3, 4]);
}

#[test]
fn remote_refusal_leaves_the_reservation_unassigned() {
    let mut analysis = remote_request();
    analysis.parameters.operation = Operation::Analyze;
    for (request, codec) in [
        (analysis, VideoCodec::H264),
        (add_request("replace.mkv"), VideoCodec::H264),
        (remote_request(), VideoCodec::Av1),
    ] {
        let (mut state, job) = reserve_remote(request);
        let before = state.durable.clone();
        let mut command = prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE);
        let Command::Prepare(PrepareCommand::Remote { observation, .. }) = &mut command else {
            panic!("missing remote preparation")
        };
        observation.metadata.codec = codec;
        let local = prepare(&job, 0, Some(*observation.clone()));
        let result = apply_ok(&mut state, command);
        assert_eq!(
            result.reply,
            SuccessReply::Prepared(Preparation::RequiresLocal)
        );
        assert_eq!(state.durable, before);
        let result = apply_ok(&mut state, local);
        assert!(matches!(
            result.reply,
            SuccessReply::Prepared(Preparation::Claimed(_))
        ));
        assert!(state.durable.remote_holds.is_empty());
    }
}

#[test]
fn closing_and_draining_release_a_remote_reservation_before_local_fallback() {
    for stop in [
        Command::Session(SessionCommand::StopAfterCurrent),
        Command::Session(SessionCommand::ForceStop),
        Command::System(SystemCommand::BeginShutdown),
    ] {
        let (mut state, job) = reserve_remote(add_request("replace.mkv"));
        apply_ok(&mut state, stop);
        let result = apply_ok(
            &mut state,
            prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
        );
        assert_eq!(result.reply, SuccessReply::Prepared(Preparation::Released));
        assert!(matches!(
            result.durable.as_slice(),
            [DurableDelta::ReservationReleased { .. }]
        ));
        assert!(state.durable.remote_holds.is_empty());
    }
}

#[test]
fn remote_ownership_survives_removal_readd_and_aliases_until_operator_confirmation()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, job) = reserve_remote(remote_request());
    apply_ok(
        &mut state,
        prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
    );
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            outcome: ItemOutcome::Incomplete,
            at: UnixMillis(2_000),
            phase_spans: vec![],
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    apply_ok(
        &mut state,
        Command::Queue(QueueCommand::RemoveMany {
            item_ids: vec![job.item_id],
        }),
    );
    assert_eq!(
        state.durable.protected_inputs(RunId(4)).collect::<Vec<_>>(),
        [job.input.as_path()]
    );
    assert!(!state.durable.journal_settled());
    apply_ok(&mut state, add_command("alias.mkv"));
    let alias = reserve(&mut state);

    let snapshot = |state: &crate::DurableState| -> Result<_, serde_json::Error> {
        Ok(replay(&encode_snapshot(
            "test",
            UnixMillis(0),
            JournalSequence(0),
            state,
        )?))
    };
    let before = state.durable.clone();
    assert_eq!(snapshot(&before)?.state, before);
    let mut invalid = before.clone();
    invalid.remote_holds.insert(alias.run_id);
    assert!(snapshot(&invalid)?.corruption.is_some());

    let source = media_observation("remote");
    let mut same_path_hash = media_observation("alias");
    same_path_hash.path_hash = source.path_hash;
    let mut same_file = media_observation("alias");
    same_file.binding.identity.file_id = source.binding.identity.file_id;
    let mut same_content = media_observation("alias");
    same_content.binding.content_key = source.binding.content_key;
    for observed in [
        None,
        Some(same_path_hash),
        Some(same_file),
        Some(same_content.clone()),
    ] {
        let blocked = apply_ok(&mut state, prepare(&alias, 0, observed));
        assert_eq!(
            blocked.reply,
            SuccessReply::Prepared(Preparation::SourceHeld { run_id: job.run_id })
        );
        assert!(blocked.durable.is_none());
        assert_eq!(state.durable, before);
    }
    let confirm = Command::Session(SessionCommand::ConfirmWorkerStopped { run_id: job.run_id });
    let release = apply_ok(&mut state, confirm.clone());
    apply_rejected(&mut state, confirm);
    let admitted = apply_ok(&mut state, prepare(&alias, 0, Some(same_content)));
    let admitted = admitted.durable.ok_or("missing prepared delta")?;
    let release = release.durable.ok_or("missing settlement delta")?;
    let mut folded = before.clone();
    assert!(apply_durable_transition(&mut folded, &admitted, true).is_err());
    assert_eq!(folded, before);
    apply_durable_transition(&mut folded, &release, true)?;
    apply_durable_transition(&mut folded, &admitted, true)?;
    assert_eq!(folded, state.durable);
    state.durable.remote_holds.insert(job.run_id);
    assert!(snapshot(&state.durable)?.corruption.is_some());
    Ok(())
}

#[test]
fn publication_requires_a_settled_remote_process_and_preserves_the_original() {
    let (mut state, job) = reserve_remote(remote_request());
    let result = apply_ok(
        &mut state,
        prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
    );
    let SuccessReply::Prepared(Preparation::Claimed(claimed)) = result.reply else {
        panic!("no remote claim")
    };
    let mut result = verified_analysis();
    result.profile = claimed.spec.execution.profile;
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            result: Box::new(result),
        }),
    );
    let output = |replacement| {
        let mut transaction = transaction(OutputState::Started, replacement);
        transaction.input = job.input.clone();
        transaction.run_id = job.run_id;
        transaction.input_identity = media_observation("remote").binding.identity;
        Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
            transaction: Box::new(transaction),
        }))
    };
    apply_rejected(&mut state, output(Replacement::RetireOriginal));
    apply_ok(&mut state, output(Replacement::KeepOriginal));
    let staging_identity = artifact_identity("stage", 1_000);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::StagingCreated {
            run_id: job.run_id,
            initial: staging_identity.destructive.clone(),
        })),
    );
    let ready = Command::Worker(WorkerCommand::Output(OutputDelta::OutputReady {
        run_id: job.run_id,
        staging_identity,
    }));
    apply_rejected(&mut state, ready.clone());
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RemoteSettled {
            run_id: job.run_id,
            withdrawn: false,
        }),
    );
    apply_ok(&mut state, ready);
}

fn withdraw(job: &ReservedJob) -> Command {
    Command::Worker(WorkerCommand::RemoteSettled {
        run_id: job.run_id,
        withdrawn: true,
    })
}

#[test]
fn settled_contributor_stop_records_the_run_and_returns_the_row_to_the_tail()
-> Result<(), Box<dyn std::error::Error>> {
    let (mut state, job) = reserve_remote(remote_request());
    apply_ok(
        &mut state,
        prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
    );
    apply_ok(&mut state, add_command("next.mkv"));
    let terminal = stopped(job.item_id, job.claim_id, job.run_id);
    apply_rejected(&mut state, terminal.clone());
    let mut held = state.durable.clone();
    apply_ok(&mut state, withdraw(&job));
    let mut settled = state.durable.clone();
    let applied = apply_ok(&mut state, terminal.clone());
    assert_eq!(state.aggregates.runs.stopped, 1);
    assert!(state.cancelled_runs.is_empty());
    assert!(state.durable.remote_holds.is_empty());
    let [other, retry] = state.durable.queue.as_slice() else {
        panic!("expected the untouched row followed by the stopped contributor's row")
    };
    assert_eq!(other.id, QueueItemId(2));
    assert_eq!(retry.id, job.item_id);
    assert_eq!(retry.parameters, remote_request().parameters);
    assert_eq!(retry.state, crate::QueueItemState::Queued);
    let delta = applied.durable.ok_or("missing terminal delta")?;
    assert!(apply_durable_transition(&mut held, &delta, true).is_err());
    let mut invalid = delta.clone();
    if let DurableDelta::ItemFinished { outcome, .. } = &mut invalid {
        *outcome = ItemOutcome::Incomplete;
    }
    assert!(apply_durable_transition(&mut settled, &invalid, true).is_err());
    let recorded = apply_durable_transition(&mut settled, &delta, true)?;
    assert!(recorded.is_some());
    assert_eq!(recorded.as_ref(), applied.recording.as_deref());
    assert_eq!(settled, state.durable);
    assert!(apply_durable_transition(&mut settled, &delta, true).is_err());
    apply_rejected(&mut state, terminal);
    Ok(())
}

#[test]
fn controller_cancellation_overrides_contributor_stop_on_either_side_of_settlement() {
    for before in [true, false] {
        let (mut state, job) = reserve_remote(remote_request());
        apply_ok(
            &mut state,
            prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
        );
        for cancellation in [
            Command::Session(SessionCommand::CancelRun { run_id: job.run_id }),
            Command::Session(SessionCommand::ForceStop),
            Command::System(SystemCommand::BeginShutdown),
        ] {
            let mut run = state.clone();
            if before {
                apply_ok(&mut run, cancellation.clone());
            }
            apply_ok(&mut run, withdraw(&job));
            if !before {
                apply_ok(&mut run, cancellation);
            }
            apply_ok(&mut run, stopped(job.item_id, job.claim_id, job.run_id));
            assert_eq!(
                run.durable.queue.first().map(|item| &item.state),
                Some(&crate::QueueItemState::Finished(ItemOutcome::Stopped))
            );
            assert!(run.cancelled_runs.is_empty());
        }
    }
}

#[test]
fn regular_settlement_does_not_authorize_a_contributor_stop() {
    let (mut state, job) = reserve_remote(remote_request());
    apply_ok(
        &mut state,
        prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
    );
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RemoteSettled {
            run_id: job.run_id,
            withdrawn: false,
        }),
    );
    apply_rejected(&mut state, withdraw(&job));
    apply_rejected(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
}

#[test]
fn a_contributor_stopping_during_a_drain_leaves_the_retry_for_next_session() {
    let (mut state, job) = reserve_remote(remote_request());
    apply_ok(
        &mut state,
        prepare_remote(&job, ExecutionSlotId::FIRST_REMOTE),
    );
    apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    apply_ok(&mut state, withdraw(&job));
    apply_ok(&mut state, stopped(job.item_id, job.claim_id, job.run_id));
    let result = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(result.reply, SuccessReply::Finished(SessionFinish::Ended));
    assert_eq!(
        state.durable.queue.first().map(|item| &item.state),
        Some(&crate::QueueItemState::Queued)
    );
}

#[test]
fn replay_rejects_a_contributor_requeue_for_a_local_run() {
    let mut state = active_state();
    apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let mut original = state.durable.clone();
    let result = apply_ok(&mut state, stopped(QueueItemId(1), ClaimId(1), RunId(2)));
    let Some(mut delta) = result.durable else {
        panic!("missing terminal delta")
    };
    if let DurableDelta::ItemFinished { stage, .. } = &mut delta {
        *stage = crate::TerminalStage::WorkerRequeued;
    }
    assert!(apply_durable_transition(&mut original, &delta, false).is_err());
}

#[test]
fn contributor_requeue_preserves_the_position_of_a_concurrent_reservation() {
    let (mut state, remote) = reserve_remote(remote_request());
    apply_ok(
        &mut state,
        prepare_remote(&remote, ExecutionSlotId::FIRST_REMOTE),
    );
    apply_ok(&mut state, add_command("deferred.mkv"));
    apply_ok(&mut state, add_command("eligible.mkv"));
    let reserved = apply_ok(
        &mut state,
        Command::ReserveNext(crate::ReservationFilter {
            remote_only: false,
            deferred: [QueueItemId(2)].into(),
        }),
    );
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        panic!("expected a reservation after the deferred row")
    };
    assert_queue_shape(&state, &[1, 3, 2]);
    apply_ok(&mut state, withdraw(&remote));
    apply_ok(
        &mut state,
        stopped(remote.item_id, remote.claim_id, remote.run_id),
    );
    assert_queue_shape(&state, &[3, 2, 1]);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::ReleaseReservation {
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
        }),
    );
    assert_queue_shape(&state, &[2, 3, 1]);
}

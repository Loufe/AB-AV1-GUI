use crate::test_support::{
    add_command, apply_and_journal, assert_live_and_replay_agree, basic_scan_state,
    media_observation, observe_row, start_session, verified_analysis,
};
use crate::{
    AnalysisCommand, AnalysisGenerationId, AnalysisRowId, AppState, ClaimId, Command, ContentKey,
    DestructiveIdentity, DurableDelta, FailureFacts, FailureKind, FileRecord, FileSystemId,
    ItemOutcome, JournalSequence, MediaContainer, MediaObservation, PathHash, PrepareCommand,
    QueueItemId, RunId, UnixMillis, VideoCodec, VideoMeta, WorkerCommand, encode_snapshot, replay,
};

#[test]
fn moved_or_duplicated_paths_join_the_probable_content_record_after_observation() {
    let first = media_observation("shared-content");
    let mut second = first.clone();
    second.path_hash = PathHash("path-shared-content-copy".to_owned());
    second.binding.identity = DestructiveIdentity {
        file_id: FileSystemId::Unix {
            device: 1,
            inode: 999,
        },
        ..second.binding.identity
    };
    let mut durable = crate::DurableState::default();
    for observation in [first, second] {
        crate::fold(
            &mut durable,
            &DurableDelta::MediaObserved {
                observation: Box::new(observation),
            },
        );
    }

    assert_eq!(durable.paths.len(), 2);
    assert_eq!(durable.records.len(), 1);
    assert!(
        durable
            .paths
            .values()
            .all(|binding| binding.content_key == ContentKey("shared-content".to_owned()))
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn media_record_and_analysis_checkpoint_replay_as_one_state() {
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
            observation: Some(Box::new(media_observation("durable-content"))),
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
    let _terminal = apply_and_journal(
        &mut state,
        &mut bytes,
        &mut sequence,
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

    let replayed = replay(&bytes);
    assert!(replayed.corruption.is_none());
    assert_eq!(replayed.state, state.durable);
    assert_eq!(
        replayed
            .state
            .records
            .get(&ContentKey("durable-content".to_owned()))
            .expect("content record")
            .analyses
            .len(),
        1
    );
}

#[test]
fn incomplete_media_and_content_size_changes_fail_live_replay_and_snapshots()
-> Result<(), serde_json::Error> {
    let mut state = basic_scan_state();
    let observed = media_observation("synthetic-content");
    let valid = observe_row(&mut state, 2, &observed);
    assert!(valid.durable.is_some());
    let invalid_cases: [fn(&mut MediaObservation); 4] = [
        |observed| observed.metadata.width = 0,
        |observed| observed.metadata.duration_ms = 0,
        |observed| observed.metadata.size_bytes += 1,
        |observed| {
            observed.path_hash = PathHash("another-synthetic-path".to_owned());
            observed.binding.identity.size += 1;
            observed.metadata.size_bytes += 1;
        },
    ];
    for corrupt in invalid_cases {
        let mut invalid = observed.clone();
        corrupt(&mut invalid);
        let invalid = Box::new(invalid);
        let delta = DurableDelta::MediaObserved {
            observation: invalid.clone(),
        };
        assert_live_and_replay_agree(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(2),
                observation: invalid,
            }),
            delta.clone(),
            false,
        )?;
        let mut forged = state.durable.clone();
        crate::fold(&mut forged, &delta);
        let bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(1), &forged)?;
        assert!(replay(&bytes).corruption.is_some());
    }
    Ok(())
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn file_record_round_trips_through_json() {
    let mut record = FileRecord::new(
        VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 10_000,
            audio: vec![crate::AudioStreamMeta {
                codec: Some(crate::AudioCodec::Eac3),
                channels: Some(6),
                ..Default::default()
            }],
            subtitle_count: 2,
        },
        crate::UnixMillis(10),
    );
    record.record_analysis(verified_analysis(), &Default::default());
    record.verdict = Some(crate::Verdict {
        kind: crate::VerdictKind::Remuxed {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: Some(10_000),
            output_size: Some(9_500),
        },
        source_run: RunId(11),
        decided_at: UnixMillis(4_000),
    });
    // serde_json rejects non-string map keys, so the profile-keyed index must
    // serialize as an entry list; this fails if that representation regresses.
    let encoded = serde_json::to_string(&record).expect("serialize file record");
    let decoded: FileRecord = serde_json::from_str(&encoded).expect("deserialize file record");
    assert_eq!(decoded, record);
}

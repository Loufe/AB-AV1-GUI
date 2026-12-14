//! Fixtures shared across the crate's test modules, so every test derives
//! from the same run shapes and tool picture.

use std::path::PathBuf;

use crate::{
    AnalysisCommand, AnalysisDisplayText, AnalysisGenerationId, AnalysisIntent, AnalysisProfile,
    AnalysisResult, AnalysisRowId, AppState, Applied, ArtifactIdentity, AudioCodec,
    AudioStreamMeta, BasicScanDisposition, ClaimId, Command, ContentKey, ConversionRun, Crf,
    DecodeMode, DestructiveIdentity, DiscoveredEntry, DiscoveredKind, DurableDelta, DurationMs,
    EncodeCompletion, ExecutionSettings, FailureFacts, FailureKind, FileSystemId, FileTimeNs,
    ItemOutcome, JobAction, JobPhase, JobSpec, JournalEnvelope, JournalSequence, LocatedTool,
    LocatedTools, MediaContainer, MediaObservation, Operation, OutputState, OutputTarget,
    OutputTransaction, OverwriteDecision, PathBinding, PathHash, PhaseSpan, QualityMetric,
    QualityScore, QualityTarget, QueueAddRequest, QueueCommand, QueueItemId, QueueItemState,
    Replacement, ResourceIdentity, RunId, SearchMeasurement, SessionCommand, SuccessReply,
    SystemCommand, ToolAvailability, ToolRevisions, ToolSource, ToolVerification, UnixMillis,
    VideoCodec, VideoMeta, WorkerCommand, encode_record, encode_snapshot, observations, replay,
};

pub(crate) fn apply_ok(state: &mut AppState, command: Command) -> Applied {
    match crate::apply(state, command) {
        Ok(applied) => applied,
        Err(rejection) => panic!("command unexpectedly rejected: {}", rejection.reason),
    }
}

pub(crate) fn apply_rejected(state: &mut AppState, command: Command) -> crate::Rejection {
    match crate::apply(state, command) {
        Err(rejection) => rejection,
        Ok(applied) => panic!("command unexpectedly accepted: {:?}", applied.reply),
    }
}

pub(crate) fn located_tools() -> LocatedTools {
    let tool = |name: &str| LocatedTool {
        source: ToolSource::SearchPath,
        path: PathBuf::from(format!("/usr/bin/{name}")),
    };
    LocatedTools {
        ab_av1: tool("ab-av1"),
        ffmpeg: tool("ffmpeg"),
        ffprobe: tool("ffprobe"),
    }
}

pub(crate) fn located(verification: ToolVerification) -> ToolAvailability {
    ToolAvailability::Located {
        tools: located_tools(),
        verification,
    }
}

pub(crate) fn key(name: &str) -> ContentKey {
    ContentKey(name.to_owned())
}

pub(crate) fn meta(codec: VideoCodec, size_bytes: u64) -> VideoMeta {
    VideoMeta {
        codec,
        container: MediaContainer::Matroska,
        width: 1920,
        height: 1080,
        rotation_degrees: 0,
        duration_ms: 600_000,
        size_bytes,
        audio: vec![AudioStreamMeta {
            codec: Some(AudioCodec::Aac),
            channels: Some(2),
            ..Default::default()
        }],
        subtitle_count: 0,
    }
}

pub(crate) fn prepared_source(facts: crate::SourceFacts) -> crate::PreparedSource {
    crate::PreparedSource {
        path_hash: crate::PathHash(facts.content_key.0.clone()),
        changed_ns: None,
        identity: DestructiveIdentity {
            file_id: FileSystemId::Unix {
                device: 1,
                inode: 1,
            },
            size: facts.size_bytes,
            modified_ns: None,
        },
        facts,
    }
}

pub(crate) fn spec(run: u64, content_key: &ContentKey, operation: Operation) -> JobSpec {
    JobSpec {
        slot: crate::ExecutionSlotId::LOCAL,
        remote_platform: None,
        background_cores: None,
        item_id: QueueItemId(run),
        claim_id: ClaimId(run),
        run_id: RunId(run),
        input: PathBuf::from(format!("input-{run}.mkv")),
        source: Some(prepared_source(crate::SourceFacts::from_media(
            content_key.clone(),
            &meta(crate::VideoCodec::Hevc, 8_000),
        ))),
        operation,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: OutputTarget::Suffix {
            suffix: "-av1".to_owned(),
        },
        execution: ExecutionSettings::production(AnalysisProfile::production(), false),
        action: JobAction::Encode {
            selected_analysis: None,
        },
    }
}

pub(crate) fn analysis(crf_milli: u32, score_centi: u16) -> AnalysisResult {
    AnalysisResult {
        requested_target: QualityTarget(95),
        successful_target: QualityTarget(95),
        fallback_floor: QualityTarget(90),
        fallback_step: 1,
        failed_attempts: Vec::new(),
        measurement: SearchMeasurement {
            crf: Crf(crf_milli),
            score: QualityScore(score_centi),
            predicted_size: 1_000,
            predicted_percent_basis_points: 5_000,
            predicted_duration_ms: 60_000,
            background_cores: None,
            from_cache: false,
        },
        profile: AnalysisProfile::production(),
    }
}

/// A converted-shaped run with an analysis and both phase spans; callers
/// override the outcome and, where the outcome demands it, the analysis.
pub(crate) fn finished_run(
    run: u64,
    content_key: &ContentKey,
    outcome: ItemOutcome,
    finished_at: UnixMillis,
) -> ConversionRun {
    ConversionRun {
        search_assessment: None,
        spec: spec(run, content_key, Operation::Convert),
        analysis: Some(analysis(24_000, 9_512)),
        output_content_key: None,
        outcome: Some(outcome),
        started_at: Some(UnixMillis(finished_at.0.saturating_sub(1_000))),
        finished_at: Some(finished_at),
        phase_spans: vec![
            PhaseSpan {
                phase: JobPhase::Analyzing,
                duration: DurationMs(60_000),
            },
            PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(240_000),
            },
        ],
    }
}

pub(crate) fn live(input_size: u64, output_size: u64) -> EncodeCompletion {
    EncodeCompletion::LiveEncode {
        input_size,
        output_size,
        encode_decode: DecodeMode::Software,
    }
}

pub(crate) fn identity(size: u64) -> DestructiveIdentity {
    DestructiveIdentity {
        file_id: FileSystemId::Unix {
            device: 1,
            inode: size,
        },
        size,
        modified_ns: None,
    }
}

pub(crate) fn assessed_observations(state: &crate::DurableState) -> Vec<crate::NativeObservation> {
    crate::observations(state)
        .into_iter()
        .map(|mut observation| {
            match &mut observation.outcome {
                crate::ObservedOutcome::Analyzed { search } => {
                    search.assessment = Some(crate::SourceAssessment::Matched);
                }
                crate::ObservedOutcome::Converted { search, encode } => {
                    search.assessment = Some(crate::SourceAssessment::Matched);
                    encode.assessment = Some(crate::SourceAssessment::Matched);
                }
                crate::ObservedOutcome::Remuxed { remux } => {
                    remux.assessment = Some(crate::SourceAssessment::Matched);
                }
                _ => {}
            }
            observation
        })
        .collect()
}

pub(crate) fn tool_revisions() -> ToolRevisions {
    ToolRevisions {
        ab_av1: "test-ab-av1".to_owned(),
        ffmpeg: "test-ffmpeg".to_owned(),
        encoder: "test-svt".to_owned(),
    }
}

/// Verified tools with no hardware decoder, so a composed claim decodes in
/// software and matches [`verified_execution`] exactly.
pub(crate) fn verified_tools() -> ToolAvailability {
    verified_tools_with_decoders(&[])
}

pub(crate) fn verified_tools_with_decoders(
    decoders: &[crate::HardwareDecoder],
) -> ToolAvailability {
    located(ToolVerification::Verified {
        revisions: tool_revisions(),
        hardware_decoders: decoders.iter().copied().collect(),
    })
}

pub(crate) fn verified_execution() -> ExecutionSettings {
    let mut profile = AnalysisProfile::production();
    let revisions = tool_revisions();
    profile.ab_av1_revision = revisions.ab_av1;
    profile.ffmpeg_revision = revisions.ffmpeg;
    profile.encoder_revision = revisions.encoder;
    ExecutionSettings::production(profile, false)
}

pub(crate) fn verified_analysis() -> AnalysisResult {
    let execution = verified_execution();
    AnalysisResult {
        requested_target: execution.requested_target,
        successful_target: execution.requested_target,
        fallback_floor: execution.fallback_floor,
        fallback_step: execution.fallback_step,
        failed_attempts: Vec::new(),
        measurement: SearchMeasurement {
            crf: Crf(30_000),
            score: QualityScore(9_500),
            predicted_size: 1_000,
            predicted_percent_basis_points: 5_000,
            predicted_duration_ms: 60_000,
            background_cores: None,
            from_cache: false,
        },
        profile: execution.profile,
    }
}

/// Reports located tools, then starts the session. Nearly every session
/// test needs both because `AppState` defaults to tools-missing (fail-closed).
pub(crate) fn start_session(state: &mut AppState) -> crate::Applied {
    start_session_with_tools(state, verified_tools())
}

pub(crate) fn start_session_with_tools(
    state: &mut AppState,
    availability: ToolAvailability,
) -> crate::Applied {
    let discovered = apply_ok(
        state,
        Command::System(SystemCommand::ToolsDiscovered { availability }),
    );
    assert_eq!(discovered.reply, SuccessReply::Accepted);
    apply_ok(state, Command::Session(SessionCommand::Start))
}

pub(crate) fn add_command(input: impl Into<PathBuf>) -> Command {
    Command::Queue(QueueCommand::AddMany {
        requests: vec![add_request(input)],
    })
}

/// A convert add with no enqueue facts: absent facts fail open, so the item
/// always enqueues (unless its path is already queued).
pub(crate) fn added_without_skips(added: u32) -> SuccessReply {
    SuccessReply::QueueAdded(crate::QueueAddSummary {
        added,
        skipped: Vec::new(),
    })
}

pub(crate) fn add_request(input: impl Into<PathBuf>) -> QueueAddRequest {
    QueueAddRequest {
        input: input.into(),
        path_hash: None,
        identity: None,
        timestamp_reliability: crate::TimestampReliability::Unknown,
        operation: Operation::Convert,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: OutputTarget::Replace,
        overwrite: OverwriteDecision::FollowSettings,
    }
}

pub(crate) fn artifact_identity(name: &str, size: u64) -> ArtifactIdentity {
    ArtifactIdentity {
        content_key: ContentKey(name.to_owned()),
        destructive: destructive_identity(name, size),
    }
}

pub(crate) fn destructive_identity(name: &str, size: u64) -> DestructiveIdentity {
    DestructiveIdentity {
        file_id: FileSystemId::Unix {
            device: 1,
            inode: u64::from(name.as_bytes().first().copied().unwrap_or_default()),
        },
        size,
        modified_ns: Some(FileTimeNs(size)),
    }
}

pub(crate) fn resource(name: &str, inode: Option<u64>) -> ResourceIdentity {
    ResourceIdentity {
        parent: FileSystemId::Unix {
            device: 1,
            inode: 7,
        },
        name: name.into(),
        object: inode.map(|inode| FileSystemId::Unix { device: 1, inode }),
    }
}

pub(crate) fn transaction(state: OutputState, replacement: Replacement) -> OutputTransaction {
    OutputTransaction {
        run_id: RunId(9),
        input: PathBuf::from("video.mkv"),
        input_identity: destructive_identity("input", 10),
        staging: PathBuf::from(".output.mkv.crfty-9.part"),
        final_path: PathBuf::from("output.mkv"),
        final_preimage: None,
        replacement,
        state,
    }
}

pub(crate) fn media_observation(content: &str) -> MediaObservation {
    MediaObservation {
        observed_at: crate::UnixMillis(10),
        changed_ns: None,
        path_hash: PathHash(format!("path-{content}")),
        binding: PathBinding {
            identity: DestructiveIdentity {
                modified_ns: Some(FileTimeNs(1)),
                ..destructive_identity(content, 10_000)
            },
            content_key: ContentKey(content.to_owned()),
        },
        metadata: VideoMeta {
            codec: VideoCodec::H264,
            container: MediaContainer::Matroska,
            width: 1_280,
            height: 720,
            rotation_degrees: 0,
            duration_ms: 60_000,
            size_bytes: 10_000,
            audio: vec![crate::AudioStreamMeta {
                codec: Some(crate::AudioCodec::Aac),
                channels: Some(2),
                ..Default::default()
            }],
            subtitle_count: 0,
        },
    }
}

pub(crate) fn converted_verdict(source_run: RunId) -> crate::Verdict {
    crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: None,
            output_size: None,
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run,
        decided_at: UnixMillis(5_000),
    }
}

pub(crate) fn not_worthwhile_verdict(source_run: RunId) -> crate::Verdict {
    let execution = verified_execution();
    crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            best_prediction: None,
            metric: QualityMetric::Vmaf,
            requested: execution.requested_target,
            floor: execution.fallback_floor,
        },
        source_run,
        decided_at: UnixMillis(5_000),
    }
}

pub(crate) fn basic_scan_state() -> AppState {
    basic_scan_state_with_files(["movie.mkv"])
}

pub(crate) fn analysis_display(text: &str) -> AnalysisDisplayText {
    AnalysisDisplayText {
        text: text.to_owned(),
        lossy: false,
    }
}

pub(crate) fn discovered_entry(
    id: u64,
    parent: Option<u64>,
    kind: DiscoveredKind,
    name: &str,
    path: &str,
) -> DiscoveredEntry {
    DiscoveredEntry {
        id: AnalysisRowId(id),
        parent: parent.map(AnalysisRowId),
        kind,
        display_name: analysis_display(name),
        display_path: analysis_display(path),
    }
}

pub(crate) fn basic_scan_state_with_files(
    names: impl IntoIterator<Item = impl AsRef<str>>,
) -> AppState {
    let mut state = AppState {
        tools: verified_tools(),
        ..AppState::default()
    };
    assert!(matches!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::Begin {
                roots: vec![analysis_display("root")],
            }),
        )
        .reply,
        SuccessReply::AnalysisStarted { .. }
    ));
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation: AnalysisGenerationId(1),
                entries: vec![discovered_entry(
                    1,
                    None,
                    DiscoveredKind::Folder,
                    "root",
                    "root"
                )],
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    let entries = (2..).zip(names).map(|(id, name)| {
        let name = name.as_ref();
        discovered_entry(
            id,
            Some(1),
            DiscoveredKind::File,
            name,
            &format!("root/{name}"),
        )
    });
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation: AnalysisGenerationId(1),
                entries: entries.collect(),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::FinishDiscovery {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::BeginBasicScan {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    state
}

pub(crate) fn observe_row(
    state: &mut AppState,
    row_id: u64,
    observation: &MediaObservation,
) -> crate::Applied {
    let applied = apply_ok(
        state,
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(row_id),
            observation: Box::new(observation.clone()),
        }),
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    applied
}

pub(crate) fn queue_order(state: &AppState) -> Vec<u64> {
    state.durable.queue.iter().map(|item| item.id.0).collect()
}

pub(crate) fn reorder_pending_command(pending_order: &[u64]) -> Command {
    Command::Queue(QueueCommand::ReorderPending {
        pending_order: pending_order.iter().copied().map(QueueItemId).collect(),
    })
}

/// Dispatched items keep their positions regardless of completion order.
pub(crate) fn assert_queue_shape(state: &AppState, expected: &[u64]) {
    assert_eq!(queue_order(state), expected);
    let mut frontier = 0;
    for item in &state.durable.queue {
        let class = match item.state {
            QueueItemState::Finished(_)
            | QueueItemState::Claimed { .. }
            | QueueItemState::Running { .. } => 0,
            QueueItemState::Reserved { .. } => 1,
            QueueItemState::Queued => 2,
        };
        assert!(class >= frontier, "queue prefix invariant violated");
        frontier = class;
    }
}

/// Applies `command` live and replays `delta` (the durable record the same
/// command emits) from a snapshot of the prior state, asserting both
/// boundaries agree on acceptance and, when accepted, on the folded state.
pub(crate) fn assert_live_and_replay_agree(
    state: &mut AppState,
    command: Command,
    delta: DurableDelta,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let before = state.clone();
    let applied = crate::apply(state, command);
    let mut bytes = encode_snapshot("test", UnixMillis(0), JournalSequence(0), &before.durable)?;
    bytes.extend(encode_record(&JournalEnvelope {
        sequence: JournalSequence(0),
        deltas: vec![delta],
    })?);
    let restored = replay(&bytes);
    assert_eq!(restored.corruption.is_none(), accepted);
    if accepted {
        let Ok(applied) = applied else {
            panic!("valid transition was rejected");
        };
        assert_eq!(applied.reply, SuccessReply::Accepted);
        assert_eq!(applied.durable.len(), 1);
        assert_eq!(restored.state, state.durable);
        let compacted = replay(&encode_snapshot(
            "test",
            UnixMillis(0),
            restored.next_sequence,
            &restored.state,
        )?);
        assert_eq!(compacted.corruption, None);
        assert_eq!(compacted.state, restored.state);
        assert_eq!(
            observations(&compacted.state),
            observations(&state.durable),
            "the observation view agrees across live and replayed state"
        );
    } else {
        assert!(applied.is_err());
        assert_eq!(*state, before);
        assert_eq!(restored.state, before.durable);
    }
    Ok(())
}

pub(crate) fn queue_added_delta(id: u64, name: &str) -> DurableDelta {
    DurableDelta::QueueAdded {
        items: vec![crate::QueueItem {
            id: QueueItemId(id),
            input: PathBuf::from(name),
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: OutputTarget::Replace,
            overwrite: OverwriteDecision::FollowSettings,
            state: QueueItemState::Queued,
        }],
    }
}

pub(crate) fn active_state() -> AppState {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _claimed = reserve_and_prepare(&mut state);
    let _running = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    let _analysis = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            at: crate::UnixMillis(20),
            assessment: crate::SourceAssessment::Matched,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(verified_analysis()),
        }),
    );
    state
}

pub(crate) fn fail_active_run(state: &mut AppState) {
    let failed = apply_ok(
        state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture failure",
            )),
            at: UnixMillis(2_000),
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
}

pub(crate) fn prepared_video() -> MediaObservation {
    let mut observation = media_observation("fixture-source");
    observation.binding.identity = destructive_identity("input", 10);
    observation.metadata.size_bytes = 10;
    observation
}

pub(crate) fn reserve_and_prepare(state: &mut AppState) -> crate::Applied {
    reserve_and_prepare_observed(state, Some(prepared_video()))
}

pub(crate) fn reserve_and_prepare_observed(
    state: &mut AppState,
    observation: Option<MediaObservation>,
) -> crate::Applied {
    let reserved = apply_ok(state, Command::Worker(WorkerCommand::ReserveNext));
    let SuccessReply::Reserved(Some(job)) = reserved.reply else {
        return reserved;
    };
    apply_ok(
        state,
        Command::Worker(WorkerCommand::PrepareReserved {
            slot: crate::ExecutionSlotId::LOCAL,
            item_id: job.item_id,
            claim_id: job.claim_id,
            run_id: job.run_id,
            observation: observation.map(Box::new),
        }),
    )
}

pub(crate) fn apply_and_journal(
    state: &mut AppState,
    bytes: &mut Vec<u8>,
    sequence: &mut u64,
    command: Command,
) -> crate::Applied {
    journal_applied(bytes, sequence, apply_ok(state, command))
}

#[expect(clippy::expect_used, reason = "fixture setup")]
pub(crate) fn journal_applied(
    bytes: &mut Vec<u8>,
    sequence: &mut u64,
    applied: crate::Applied,
) -> crate::Applied {
    if !applied.durable.is_empty() {
        let envelope = JournalEnvelope {
            sequence: JournalSequence(*sequence),
            deltas: applied.durable.clone(),
        };
        bytes.extend(encode_record(&envelope).expect("journal delta"));
        *sequence = sequence.saturating_add(1);
    }
    applied
}

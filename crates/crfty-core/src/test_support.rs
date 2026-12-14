//! Fixtures shared across the crate's test modules, so every test derives
//! from the same run shapes and tool picture.

use std::path::PathBuf;

use crate::{
    AnalysisIntent, AnalysisProfile, AnalysisResult, AppState, Applied, AudioCodec,
    AudioStreamMeta, ClaimId, Command, ContentKey, ConversionRun, Crf, DecodeMode,
    DestructiveIdentity, DurationMs, EncodeCompletion, ExecutionSettings, FileSystemId,
    ItemOutcome, JobAction, JobPhase, JobSpec, LocatedTool, LocatedTools, MediaContainer,
    Operation, OutputTarget, PhaseSpan, QualityScore, QualityTarget, QueueItemId, RunId,
    SearchMeasurement, ToolAvailability, ToolSource, ToolVerification, UnixMillis, VideoCodec,
    VideoMeta,
};

pub(crate) fn apply_ok(state: &mut AppState, command: Command) -> Applied {
    match crate::apply(state, command) {
        Ok(applied) => applied,
        Err(rejection) => panic!("command unexpectedly rejected: {}", rejection.reason),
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

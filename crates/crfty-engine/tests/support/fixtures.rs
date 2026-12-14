//! Setup values shared by integration tests and fixture processes.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crfty_core::{
    AnalysisIntent, ExecutionSettings, HardwareDecoder, JobParameters, LocatedTool, LocatedTools,
    Operation, OutputTarget, OverwriteDecision, QueueAddRequest, TimestampReliability,
    ToolRevisions, ToolSource,
};
use crfty_engine::{
    coordinator::{EngineConfig, FixedTools, ToolsConfig},
    tools::MediaTools,
};

pub fn revisions(label: &str) -> ToolRevisions {
    ToolRevisions {
        ab_av1: label.to_owned(),
        ffmpeg: label.to_owned(),
        encoder: label.to_owned(),
    }
}

pub fn located(media: MediaTools, source: ToolSource) -> LocatedTools {
    LocatedTools {
        ab_av1: LocatedTool {
            source,
            path: media.ab_av1,
        },
        ffmpeg: LocatedTool {
            source,
            path: media.ffmpeg,
        },
        ffprobe: LocatedTool {
            source,
            path: media.ffprobe,
        },
    }
}

pub fn fixed_tools(
    media: MediaTools,
    source: ToolSource,
    revision: &str,
    hardware_decoders: impl IntoIterator<Item = HardwareDecoder>,
) -> ToolsConfig {
    ToolsConfig::Fixed(FixedTools {
        tools: located(media, source),
        revisions: revisions(revision),
        hardware_decoders: hardware_decoders.into_iter().collect(),
    })
}

pub fn engine_config(
    directory: &Path,
    tools: ToolsConfig,
    execution: ExecutionSettings,
) -> EngineConfig {
    EngineConfig {
        data_dir: directory.to_path_buf(),
        config_path: directory.join("config.json"),
        tools,
        execution,
    }
}

/// Absent enqueue facts keep preparation and claim-time policy under test.
pub fn queue_request(
    input: PathBuf,
    operation: Operation,
    intent: AnalysisIntent,
    output_target: OutputTarget,
    overwrite: OverwriteDecision,
) -> QueueAddRequest {
    QueueAddRequest {
        input,
        path_hash: None,
        identity: None,
        timestamp_reliability: TimestampReliability::Unknown,
        parameters: JobParameters {
            operation,
            intent,
            output_target,
            overwrite,
        },
    }
}

pub fn conversion(input: PathBuf, output_target: OutputTarget) -> QueueAddRequest {
    queue_request(
        input,
        Operation::Convert,
        AnalysisIntent::ReuseIfFresh,
        output_target,
        OverwriteDecision::FollowSettings,
    )
}

/// Content identity hashes the bytes independently of the media scenario.
pub fn write_distinct_media(path: &Path, seed: u8) -> io::Result<()> {
    fs::write(path, [seed; 8192])
}

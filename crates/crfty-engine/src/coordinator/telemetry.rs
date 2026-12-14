//! Pure conversions from adapter progress to domain values: progress and
//! throughput samples.

use crfty_core::{
    CRF_FIXED_SCALE, Crf, JobProgress, QualityScore, SearchTrial, VMAF_SCORE_FIXED_SCALE,
};

use crate::{
    ab_av1::{EncodeTelemetry, SearchTelemetry},
    rate::RateSample,
    remux::RemuxTelemetry,
};

pub(super) fn encode_rate_sample(encode: &EncodeTelemetry) -> RateSample {
    RateSample {
        frames: Some(encode.frame),
        fps_gauge: Some(encode.fps),
        work_done: encode.position.as_millis() as f64,
    }
}

pub(super) fn output_position(encode: &EncodeTelemetry) -> JobProgress {
    JobProgress::OutputPositionMs(encode.position.as_millis().try_into().unwrap_or(u64::MAX))
}

pub(super) fn search_trial(telemetry: &SearchTelemetry) -> SearchTrial {
    // The adapter validates CRF and VMAF ranges before publishing a trial.
    SearchTrial {
        completed: telemetry.completed_trials,
        crf: Crf((telemetry.last.crf * CRF_FIXED_SCALE as f32).round() as u32),
        vmaf: QualityScore(
            (telemetry.last.vmaf * f32::from(VMAF_SCORE_FIXED_SCALE)).round() as u16,
        ),
    }
}

pub(super) fn remux_progress(telemetry: &RemuxTelemetry) -> JobProgress {
    JobProgress::OutputPositionMs(telemetry.position_ms)
}

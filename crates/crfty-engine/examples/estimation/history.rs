//! The benchmark supplies independent cohort verification and packet counts.
//! History owns admission of observed phases, settled sizes and search pairs.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use crfty_core::{
    ContentKey, DecodeMode, DecodePreference, EncodeMeasurement, ExecutionSettings,
    NativeObservation, Observation, ObservedOutcome, Operation, OutputKind, RunId, SearchEvidence,
    ToolRevisions, decoder_candidates,
};
use crfty_engine::history_store::read_estimation_snapshot;
use serde::Deserialize;

use super::{Benchmark, Capture, Label, Outcome, Reason, Reference, Split, Target, split};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Bindings {
    profile: String,
    tools: Vec<Tools>,
    runs: Vec<Run>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tools {
    id: String,
    claim: ExecutionSettings,
    executed: ToolRevisions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    id: String,
    sequence: u64,
    run_id: RunId,
    verified: Option<Verification>,
    streams: Option<Streams>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    executor: String,
    executed: ToolRevisions,
    constrained: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Streams {
    input_video: u64,
    output_key: ContentKey,
    output_video: u64,
}

impl Bindings {
    pub(super) fn outcomes(
        self,
        benchmark: &Benchmark,
        partition: Split,
        directory: &Path,
    ) -> Result<Vec<Outcome>, String> {
        benchmark.validate()?;
        if self.profile != benchmark.profile {
            return Err("History bindings name a different profile".into());
        }
        let mut tools = BTreeMap::new();
        for group in &self.tools {
            group.claim.validate()?;
            let revisions = &group.executed;
            if [&revisions.ab_av1, &revisions.ffmpeg, &revisions.encoder]
                .iter()
                .any(|s| s.trim().is_empty())
                || tools.insert(group.id.as_str(), group).is_some()
            {
                return Err("missing executed revision or duplicate tool cohort".into());
            }
        }
        let mut captures: BTreeMap<_, _> = benchmark
            .manifest
            .captures
            .iter()
            .filter(|capture| {
                let group = split(&capture.work);
                group == Split::Train || group == partition
            })
            .map(|capture| (capture.id.as_str(), capture))
            .collect();
        let mut requests = BTreeMap::new();
        let mut sequences = BTreeSet::new();
        // Check the complete request before opening SQLite. Even excluded runs
        // must belong to this partition and follow the original capture.
        for run in self.runs {
            let capture = captures
                .remove(run.id.as_str())
                .ok_or("unexpected or repeated History binding")?;
            let group = tools
                .get(capture.tools.as_str())
                .ok_or("missing tool cohort")?;
            benchmark.check_sequence(capture, run.sequence, &mut sequences)?;
            requests.insert(run.sequence, (capture, *group, run));
        }
        if !captures.is_empty() {
            return Err("missing History binding".into());
        }
        let observations = read_estimation_snapshot(directory, &sequences)
            .map_err(|e| format!("reading benchmark History: {e}"))?;
        observations
            .into_iter()
            .map(|(sequence, observation)| {
                let (capture, group, run) = requests
                    .remove(&sequence)
                    .ok_or("unexpected History sequence")?;
                run.project(benchmark.target, capture, group, &observation)
            })
            .collect()
    }
}

impl Run {
    fn project(
        self,
        target: Target,
        capture: &Capture,
        group: &Tools,
        observation: &Observation,
    ) -> Result<Outcome, String> {
        let Observation::Native(native) = observation else {
            return Err("translated observation cannot label a native capture".into());
        };
        if native.run_id != self.run_id {
            return Err("History run identity mismatch".into());
        }
        if let Some(source) = &native.source {
            if source.content_key.0.replace(':', "-") != capture.key {
                return Err("History content key mismatch".into());
            }
            if let Some(input) = &capture.input
                && (input.codec != source.codec
                    || input.width != source.width
                    || input.height != source.height
                    || (target != Target::OutputBytes && input.basis != source.duration_ms))
            {
                return Err("captured media disagrees with History".into());
            }
        }
        let label = self
            .label(target, capture, group, observation, native)
            .unwrap_or_else(Label::Excluded);
        let reference = observation
            .prediction_pair()
            .and_then(|pair| match (&label, target) {
                (Label::Size { .. }, Target::OutputBytes) => {
                    std::num::NonZeroU64::new(pair.predicted.predicted_size)
                        .map(Reference::SizeBytes)
                }
                (Label::Phase { .. }, Target::EncodeMs) => pair
                    .predicted
                    .foreground_duration_ms()
                    .and_then(std::num::NonZeroU64::new)
                    .map(Reference::ForegroundEncodeMs),
                _ => None,
            });
        Ok(Outcome {
            id: self.id,
            label,
            reference,
        })
    }

    fn label(
        &self,
        target: Target,
        capture: &Capture,
        group: &Tools,
        observation: &Observation,
        native: &NativeObservation,
    ) -> Result<Label, Reason> {
        let (search, encode) = match (native.operation, &native.outcome) {
            (Operation::Analyze, ObservedOutcome::Analyzed { search })
                if target == Target::SearchMs =>
            {
                (search, None)
            }
            (Operation::Convert, ObservedOutcome::Converted { search, encode }) => {
                (search, Some(encode))
            }
            _ => return Err(Reason::IneligibleOutcome),
        };
        let verified = self.verified.as_ref().ok_or(Reason::UnverifiedContext)?;
        let profile = &group.claim.profile;
        // Claim revisions include proxies. Only the independent execution
        // record can establish which FFmpeg and encoder actually ran.
        if verified.executor != capture.executor
            || verified.executed != group.executed
            || verified.executed.ab_av1 != native.revisions.ab_av1
            || native.revisions.ab_av1 != profile.ab_av1_revision
            || native.revisions.ffmpeg != profile.ffmpeg_revision
            || native.revisions.encoder != profile.encoder_revision
            || !search_matches_claim(native, search, &group.claim)
            || (target != Target::OutputBytes && (verified.constrained || native.throttled))
        {
            return Err(Reason::UnverifiedContext);
        }
        // The encode starts with the search decoder and can retry in software.
        // Search eligibility uses its own profile and measured span.
        if target != Target::SearchMs
            && let Some(EncodeMeasurement::Live { decode, .. }) = encode.map(|e| &e.measurement)
            && *decode != search.analysis.profile.decode_mode
            && *decode != DecodeMode::Software
        {
            return Err(Reason::UnverifiedContext);
        }
        let sequence = self.sequence;
        match target {
            Target::SearchMs | Target::EncodeMs => {
                let operation = if target == Target::SearchMs {
                    Operation::Analyze
                } else {
                    Operation::Convert
                };
                let sample = observation
                    .rate_sample(operation)
                    .ok_or(Reason::MissingMeasurement)?;
                Ok(Label::Phase {
                    sequence,
                    ms: sample.elapsed.0,
                })
            }
            Target::OutputBytes => {
                let fact = observation
                    .reduction_fact()
                    .filter(|fact| fact.kind == OutputKind::Converted)
                    .ok_or(Reason::MissingMeasurement)?;
                let bytes = self.streams.as_ref().ok_or(Reason::MissingStreams)?;
                if bytes.output_key.0.is_empty()
                    || encode.and_then(|e| e.output_content_key.as_ref()) != Some(&bytes.output_key)
                    || fact.source.size_bytes != fact.sizes.input
                    || bytes.input_video == 0
                    || bytes.input_video > fact.sizes.input
                    || bytes.output_video == 0
                    || bytes.output_video > fact.sizes.output
                    || capture
                        .input
                        .as_ref()
                        .is_some_and(|input| input.basis != bytes.input_video)
                {
                    return Err(Reason::MissingStreams);
                }
                Ok(Label::Size {
                    sequence,
                    total: fact.sizes.output,
                    video: bytes.output_video,
                })
            }
        }
    }
}

fn search_matches_claim(
    native: &NativeObservation,
    search: &SearchEvidence,
    claim: &ExecutionSettings,
) -> bool {
    if let DecodeMode::Hardware(decoder) = claim.profile.decode_mode
        && (claim.decode_preference == DecodePreference::SoftwareOnly
            || !native
                .source
                .as_ref()
                .is_some_and(|source| decoder_candidates(&source.codec).contains(&decoder)))
    {
        return false;
    }
    if native.throttled && native.operation != Operation::Analyze {
        return false;
    }
    // A fresh search applies one CPU limit to the entire fallback ladder.
    let limit = search.analysis.measurement.background_cores;
    if search
        .analysis
        .failed_attempts
        .iter()
        .filter_map(|attempt| attempt.last_measurement)
        .any(|measurement| measurement.background_cores != limit)
    {
        return false;
    }
    let restricted = limit.is_some();
    if search.duration.is_some() || native.throttled {
        return native.throttled == restricted && search.analysis.validate_for(claim).is_ok();
    }
    // An interrupted run can retain its fresh analysis without phase spans.
    // Only reuse can carry a restricted prediction into an unrestricted run.
    (!restricted && search.analysis.validate_for(claim).is_ok())
        || search.analysis.validate_reusable_for(claim).is_ok()
}

#[cfg(test)]
mod tests;

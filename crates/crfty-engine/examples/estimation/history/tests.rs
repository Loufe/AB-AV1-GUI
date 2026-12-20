use super::*;
use crate::{Benchmark, Split};
use crfty_core::{DurationMs, EncodeEvidence, HardwareDecoder, QualityTarget};
use crfty_engine::history_store::HistoryStore;
use std::{error::Error, num::NonZeroU16};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn fixture(target: Target) -> TestResult<(Benchmark, Bindings, NativeObservation)> {
    let mut benchmark: Benchmark =
        serde_json::from_str(include_str!("../fixtures/history-manifest.json"))?;
    let bindings = serde_json::from_str(include_str!("../fixtures/history-bindings.json"))?;
    let native = serde_json::from_str(include_str!(
        "../../../../crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json"
    ))?;
    benchmark.target = target;
    if target != Target::OutputBytes {
        benchmark.manifest.stage_inputs = ["codec", "width", "height", "duration_ms"]
            .map(String::from)
            .into();
        for input in benchmark
            .manifest
            .captures
            .iter_mut()
            .filter_map(|c| c.input.as_mut())
        {
            input.basis = 600_000;
        }
    }
    Ok((benchmark, bindings, native))
}

fn replay(
    benchmark: &Benchmark,
    bindings: Bindings,
    native: NativeObservation,
) -> TestResult<Outcome> {
    let dir = tempfile::tempdir()?;
    let mut store = HistoryStore::open(dir.path())?;
    store.record(Observation::Native(Box::new(native)), None, false)?;
    drop(store);
    let outcomes = bindings.outcomes(&benchmark.plan(Split::Validation)?, dir.path())?;
    outcomes
        .into_iter()
        .next()
        .ok_or_else(|| "missing outcome".into())
}

fn conversion(
    native: &mut NativeObservation,
) -> TestResult<(&mut SearchEvidence, &mut EncodeEvidence)> {
    match &mut native.outcome {
        ObservedOutcome::Converted { search, encode } => Ok((search, encode)),
        _ => Err("expected conversion".into()),
    }
}

fn restrict_search(search: &mut SearchEvidence) {
    let limit = NonZeroU16::new(2);
    search.analysis.measurement.background_cores = limit;
    for measurement in search
        .analysis
        .failed_attempts
        .iter_mut()
        .filter_map(|attempt| attempt.last_measurement.as_mut())
    {
        measurement.background_cores = limit;
    }
}

#[test]
fn settled_size_and_post_search_reference_stay_distinct() -> TestResult {
    let (benchmark, bindings, native) = fixture(Target::OutputBytes)?;
    let outcome = replay(&benchmark, bindings, native)?;
    assert!(matches!(
        outcome.label,
        Label::Size {
            sequence: 1,
            total: 3_250_000,
            video: 3_200_000
        }
    ));
    assert_eq!(
        outcome.reference,
        std::num::NonZeroU64::new(3_100_000).map(Reference::SizeBytes)
    );
    let summary = benchmark.plan(Split::Validation)?.replay(vec![outcome])?;
    let report = serde_json::to_value(summary.first().ok_or("missing scope")?)?;
    assert_eq!(
        report
            .pointer("/metrics/post_search/returned/rows")
            .and_then(|v| v.as_u64()),
        Some(1)
    );
    assert_eq!(
        report
            .pointer("/metrics/candidate/returned/rows")
            .and_then(|v| v.as_u64()),
        Some(0)
    );
    Ok(())
}

#[test]
fn a_missing_or_mismatched_stream_measurement_cannot_become_a_size_ratio() -> TestResult {
    for fault in ["absent", "basis", "identity", "size"] {
        let (benchmark, mut bindings, native) = fixture(Target::OutputBytes)?;
        let run = bindings.runs.first_mut().ok_or("missing run")?;
        let streams = run.streams.as_mut().ok_or("missing streams")?;
        match fault {
            "basis" => streams.input_video += 1,
            "identity" => streams.output_key = ContentKey("different".into()),
            "size" => streams.output_video = 3_250_001,
            _ => run.streams = None,
        }
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            outcome.label,
            Label::Excluded(Reason::MissingStreams)
        ));
        assert_eq!(outcome.reference, None);
    }
    Ok(())
}

#[test]
fn search_and_encode_use_their_own_phase_and_only_foreground_predictions() -> TestResult {
    for (target, expected, reference) in [
        (Target::SearchMs, 61000, None),
        (Target::EncodeMs, 251000, Some(240000)),
    ] {
        let (benchmark, bindings, native) = fixture(target)?;
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(outcome.label, Label::Phase{ms,..} if ms==expected));
        assert_eq!(
            outcome.reference,
            reference
                .and_then(std::num::NonZeroU64::new)
                .map(Reference::ForegroundEncodeMs)
        );
    }
    let (benchmark, mut bindings, mut native) = fixture(Target::EncodeMs)?;
    bindings
        .tools
        .first_mut()
        .ok_or("missing tools")?
        .claim
        .fallback = crfty_core::FallbackRange::new(QualityTarget(94), QualityTarget(90), 1)?;
    let (search, _) = conversion(&mut native)?;
    restrict_search(search);
    search.duration = None;
    let outcome = replay(&benchmark, bindings, native)?;
    assert!(matches!(outcome.label, Label::Phase { ms: 251000, .. }));
    assert_eq!(outcome.reference, None);
    Ok(())
}

#[test]
fn an_applicable_reused_search_can_label_size_and_encode_for_a_different_request() -> TestResult {
    for target in [Target::OutputBytes, Target::EncodeMs] {
        let (benchmark, mut bindings, mut native) = fixture(target)?;
        let claim = &mut bindings.tools.first_mut().ok_or("missing tools")?.claim;
        claim.fallback = crfty_core::FallbackRange::new(QualityTarget(94), QualityTarget(90), 2)?;
        let (search, _) = conversion(&mut native)?;
        search.duration = None;
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            (target, outcome.label),
            (Target::OutputBytes, Label::Size { sequence: 1, .. })
                | (
                    Target::EncodeMs,
                    Label::Phase {
                        sequence: 1,
                        ms: 251000
                    }
                )
        ));
        assert!(outcome.reference.is_some());
    }
    Ok(())
}

#[test]
fn a_fresh_search_must_match_the_claim_and_reuse_must_satisfy_it() -> TestResult {
    for (request, duration) in [(94, Some(DurationMs(61000))), (96, None)] {
        let (benchmark, mut bindings, mut native) = fixture(Target::EncodeMs)?;
        let claim = &mut bindings.tools.first_mut().ok_or("missing tools")?.claim;
        claim.fallback =
            crfty_core::FallbackRange::new(QualityTarget(request), QualityTarget(90), 1)?;
        let (search, _) = conversion(&mut native)?;
        search.duration = duration;
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            outcome.label,
            Label::Excluded(Reason::UnverifiedContext)
        ));
        assert_eq!(outcome.reference, None);
    }
    Ok(())
}

#[test]
fn a_missing_search_span_can_keep_a_fresh_search_profile_after_decode_fallback() -> TestResult {
    for target in [Target::SearchMs, Target::EncodeMs] {
        let (benchmark, bindings, mut native) = fixture(target)?;
        let (search, _) = conversion(&mut native)?;
        search.analysis.profile.decode_mode = DecodeMode::Software;
        search.duration = None;
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            (target, outcome.label),
            (
                Target::SearchMs,
                Label::Excluded(Reason::MissingMeasurement)
            ) | (
                Target::EncodeMs,
                Label::Phase {
                    sequence: 1,
                    ms: 251000
                }
            )
        ));
    }
    Ok(())
}

#[test]
fn analyzed_outcomes_supply_search_time_only_for_analyze_runs() -> TestResult {
    for (target, operation) in [
        (Target::SearchMs, Operation::Analyze),
        (Target::SearchMs, Operation::Convert),
        (Target::EncodeMs, Operation::Analyze),
        (Target::OutputBytes, Operation::Analyze),
    ] {
        let (benchmark, bindings, mut native) = fixture(target)?;
        let ObservedOutcome::Converted { search, .. } = native.outcome else {
            return Err("expected conversion".into());
        };
        native.operation = operation;
        native.outcome = ObservedOutcome::Analyzed { search };
        let outcome = replay(&benchmark, bindings, native)?;
        if target == Target::SearchMs && operation == Operation::Analyze {
            assert!(matches!(
                outcome.label,
                Label::Phase {
                    sequence: 1,
                    ms: 61000
                }
            ));
        } else {
            assert!(matches!(
                outcome.label,
                Label::Excluded(Reason::IneligibleOutcome)
            ));
        }
        assert_eq!(outcome.reference, None);
    }
    Ok(())
}

#[test]
fn a_fresh_restricted_search_cannot_be_claimed_as_foreground() -> TestResult {
    for target in [Target::SearchMs, Target::EncodeMs, Target::OutputBytes] {
        let (benchmark, bindings, mut native) = fixture(target)?;
        let (search, _) = conversion(&mut native)?;
        restrict_search(search);
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            outcome.label,
            Label::Excluded(Reason::UnverifiedContext)
        ));
        assert_eq!(outcome.reference, None);
    }
    Ok(())
}

#[test]
fn contradictory_attempt_limits_exclude_the_search_timing() -> TestResult {
    let (benchmark, bindings, mut native) = fixture(Target::SearchMs)?;
    let (search, _) = conversion(&mut native)?;
    let failed = search
        .analysis
        .failed_attempts
        .first_mut()
        .ok_or("missing failed attempt")?;
    failed
        .last_measurement
        .as_mut()
        .ok_or("missing measurement")?
        .background_cores = NonZeroU16::new(2);
    let outcome = replay(&benchmark, bindings, native)?;
    assert!(matches!(
        outcome.label,
        Label::Excluded(Reason::UnverifiedContext)
    ));
    Ok(())
}

#[test]
fn an_impossible_encode_decoder_does_not_disqualify_the_search_phase() -> TestResult {
    for target in [Target::SearchMs, Target::EncodeMs, Target::OutputBytes] {
        let (benchmark, bindings, mut native) = fixture(target)?;
        let (search, encode) = conversion(&mut native)?;
        search.analysis.profile.decode_mode = DecodeMode::Software;
        let EncodeMeasurement::Live { decode, .. } = &mut encode.measurement else {
            return Err("expected live measurement".into());
        };
        *decode = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);
        let outcome = replay(&benchmark, bindings, native)?;
        assert!(matches!(
            (target, outcome.label),
            (Target::SearchMs, Label::Phase { ms: 61000, .. })
                | (
                    Target::EncodeMs | Target::OutputBytes,
                    Label::Excluded(Reason::UnverifiedContext)
                )
        ));
        assert_eq!(outcome.reference, None);
    }
    Ok(())
}

#[test]
fn a_probe_token_scopes_the_claim_but_cannot_identify_the_executed_encoder() -> TestResult {
    for target in [Target::SearchMs, Target::EncodeMs, Target::OutputBytes] {
        for copied_token in [false, true] {
            let (benchmark, mut bindings, mut native) = fixture(target)?;
            let group = bindings.tools.first_mut().ok_or("missing tool cohort")?;
            let token = format!("probe:{}", "a".repeat(32));
            group.claim.profile.revisions.encoder.clone_from(&token);
            native.revisions.encoder.clone_from(&token);
            let (search, _) = conversion(&mut native)?;
            search.analysis.profile.revisions.encoder.clone_from(&token);
            if copied_token {
                group.executed.encoder.clone_from(&token);
                let run = bindings.runs.first_mut().ok_or("missing run")?;
                let verified = run.verified.as_mut().ok_or("missing verification")?;
                verified.executed.encoder = token;
            }
            let outcome = replay(&benchmark, bindings, native)?;
            if copied_token {
                assert!(matches!(
                    outcome.label,
                    Label::Excluded(Reason::UnverifiedContext)
                ));
                assert_eq!(outcome.reference, None);
            } else {
                assert!(matches!(
                    outcome.label,
                    Label::Phase { .. } | Label::Size { .. }
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn matching_claims_alone_cannot_establish_execution_comparability() -> TestResult {
    for fault in [
        "unknown",
        "executor",
        "encoder",
        "limited",
        "throttled",
        "claim",
        "preset",
        "decode_preference",
        "decoder_codec",
    ] {
        let (benchmark, mut bindings, mut native) = fixture(Target::EncodeMs)?;
        let run = bindings.runs.first_mut().ok_or("missing run")?;
        let verified = run.verified.as_mut().ok_or("missing verification")?;
        match fault {
            "unknown" => run.verified = None,
            "executor" => verified.executor = "other".into(),
            "encoder" => verified.executed.encoder = "different".into(),
            "limited" => verified.constrained = true,
            "throttled" => native.throttled = true,
            "claim" => native.revisions.ffmpeg = "different".into(),
            _ => {
                let claim = &mut bindings.tools.first_mut().ok_or("missing tools")?.claim;
                match fault {
                    "preset" => claim.profile.preset += 1,
                    "decode_preference" => claim.decode_preference = DecodePreference::SoftwareOnly,
                    "decoder_codec" => {
                        claim.profile.decode_mode =
                            DecodeMode::Hardware(HardwareDecoder::HevcCuvid);
                        let (search, _) = conversion(&mut native)?;
                        search.analysis.profile.decode_mode = claim.profile.decode_mode;
                    }
                    _ => return Err("unknown fault".into()),
                }
            }
        }
        assert!(
            matches!(
                replay(&benchmark, bindings, native)?.label,
                Label::Excluded(Reason::UnverifiedContext)
            ),
            "{fault}"
        );
    }
    Ok(())
}

#[test]
fn wrong_run_or_content_fails_the_join() -> TestResult {
    let (benchmark, bindings, mut native) = fixture(Target::SearchMs)?;
    native.run_id = RunId(404);
    assert!(replay(&benchmark, bindings, native).is_err());
    let (benchmark, bindings, mut native) = fixture(Target::SearchMs)?;
    native.source.as_mut().ok_or("missing source")?.content_key = ContentKey("different".into());
    assert!(replay(&benchmark, bindings, native).is_err());
    Ok(())
}

#[test]
fn wrong_partition_is_rejected_before_sqlite_is_opened() -> TestResult {
    let (benchmark, _) = crate::tests::fixture()?;
    let (_, mut bindings, _) = fixture(Target::OutputBytes)?;
    bindings.runs.first_mut().ok_or("missing run")?.id = "c6".into();
    let dir = tempfile::tempdir()?;
    let result = bindings.outcomes(&benchmark.plan(Split::Holdout)?, dir.path());
    assert!(matches!(result, Err(reason) if reason.contains("unexpected or repeated")));
    assert_eq!(dir.path().read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn search_time_requires_a_positive_span() -> TestResult {
    for duration in [None, Some(DurationMs(0))] {
        let (benchmark, bindings, mut native) = fixture(Target::SearchMs)?;
        let (search, _) = conversion(&mut native)?;
        search.duration = duration;
        assert!(matches!(
            replay(&benchmark, bindings, native)?.label,
            Label::Excluded(Reason::MissingMeasurement)
        ));
    }
    Ok(())
}

#[test]
fn five_earlier_native_keys_supply_both_models_without_target_predictions() -> TestResult {
    let (mut benchmark, _) = super::super::tests::fixture()?;
    let (_, mut bindings, template) = fixture(Target::OutputBytes)?;
    let dir = tempfile::tempdir()?;
    let mut store = HistoryStore::open(dir.path())?;
    let mut runs = Vec::new();
    benchmark.manifest.captures.truncate(6);
    benchmark.manifest.observations.truncate(6);
    for (index, capture) in benchmark.manifest.captures.iter_mut().enumerate() {
        let sequence = u64::try_from(index)? + 1;
        let mut native = template.clone();
        let (_, mut fixture_bindings, _) = fixture(Target::OutputBytes)?;
        let mut run = fixture_bindings.runs.pop().ok_or("missing run")?;
        native.run_id = RunId(sequence);
        native.source.as_mut().ok_or("missing source")?.content_key =
            ContentKey(capture.key.clone());
        run.id = capture.id.clone();
        run.sequence = sequence;
        run.run_id = native.run_id;
        let input = capture.input.as_mut().ok_or("missing input")?;
        input.basis = 7_900_000;
        input.carried = 50_000;
        store.record(Observation::Native(Box::new(native)), None, false)?;
        runs.push(run);
    }
    drop(store);
    bindings.runs = runs;
    let plan = benchmark.plan(Split::Validation)?;
    let outcomes = bindings.outcomes(&plan, dir.path())?;
    let scopes = plan.replay(outcomes)?;
    let report = serde_json::to_value(scopes.first().ok_or("missing scope")?)?;
    for method in ["candidate", "comparator"] {
        assert_eq!(
            report
                .pointer(&format!(
                    "/metrics/{method}/error/median_absolute_log_error"
                ))
                .and_then(|v| v.as_f64()),
            Some(0.0)
        );
    }
    assert!(
        report
            .pointer("/metrics/post_search/error/median_absolute_log_error")
            .and_then(|v| v.as_f64())
            .is_some_and(|error| error > 0.0)
    );
    Ok(())
}

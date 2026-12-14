use super::*;
use crfty_engine::history_store::HistoryStore;
use std::error::Error;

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
    let outcomes = bindings.outcomes(benchmark, Split::Validation, dir.path())?;
    outcomes
        .into_iter()
        .next()
        .ok_or_else(|| "missing outcome".into())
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
    let summary = benchmark.replay(Split::Validation, vec![outcome])?;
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
    let (benchmark, bindings, mut native) = fixture(Target::EncodeMs)?;
    let ObservedOutcome::Converted { search, .. } = &mut native.outcome else {
        return Err("expected conversion".into());
    };
    search.analysis.measurement.background_cores = std::num::NonZeroU16::new(2);
    search.duration = None;
    let outcome = replay(&benchmark, bindings, native)?;
    assert!(matches!(outcome.label, Label::Phase { ms: 251000, .. }));
    assert_eq!(outcome.reference, None);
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
                bindings
                    .tools
                    .first_mut()
                    .ok_or("missing tools")?
                    .claim
                    .profile
                    .preset += 1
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
    let (benchmark, bindings, _) = fixture(Target::EncodeMs)?;
    let dir = tempfile::tempdir()?;
    let result = bindings.outcomes(&benchmark, Split::Holdout, dir.path());
    assert!(matches!(result, Err(reason) if reason.contains("unexpected or repeated")));
    assert_eq!(dir.path().read_dir()?.count(), 0);
    Ok(())
}

#[test]
fn failed_source_assessment_and_reused_search_are_not_measured_searches() -> TestResult {
    for reused in [false, true] {
        let (benchmark, bindings, mut native) = fixture(Target::SearchMs)?;
        let ObservedOutcome::Converted { search, .. } = &mut native.outcome else {
            return Err("expected conversion".into());
        };
        if reused {
            search.duration = None;
        } else {
            search.assessment = None;
        }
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
    let outcomes = bindings.outcomes(&benchmark, Split::Validation, dir.path())?;
    let scopes = benchmark.replay(Split::Validation, outcomes)?;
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

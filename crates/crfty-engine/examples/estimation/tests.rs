use super::*;

fn fixture() -> Result<(Benchmark, Vec<Outcome>), String> {
    let benchmark =
        serde_json::from_str(include_str!("fixtures/manifest.json")).map_err(|e| e.to_string())?;
    let outcomes = serde_json::from_str(include_str!("fixtures/validation.json"))
        .map_err(|e| e.to_string())?;
    Ok((benchmark, outcomes))
}

#[test]
fn size_uses_measured_video_and_target_carried_bytes() -> Result<(), String> {
    let (benchmark, outcomes) = fixture()?;
    let scopes = benchmark.replay(Split::Validation, outcomes)?;
    let [scope] = scopes.as_slice() else {
        return Err("expected one scope".into());
    };
    assert_eq!(scope.excluded.get(&Reason::MissingStreams), Some(&1));
    assert_eq!(scope.ladder_rows.get(&Tier::CodecResolution), Some(&1));
    let metrics = serde_json::to_value(&scope.metrics).map_err(|e| e.to_string())?;
    assert_eq!(
        metrics.pointer("/labeled/rows"),
        Some(&serde_json::json!(2))
    );
    assert_eq!(
        metrics.pointer("/candidate/weighted_coverage"),
        Some(&serde_json::json!(0.5))
    );
    assert_eq!(
        metrics.pointer("/candidate/error/median_absolute_log_error"),
        Some(&serde_json::json!(0.0))
    );
    Ok(())
}

#[test]
fn wrong_cohort_or_later_training_rows_cannot_supply_support() -> Result<(), String> {
    for field in ["tools", "executor", "horizon"] {
        let (mut benchmark, outcomes) = fixture()?;
        let target = benchmark
            .manifest
            .captures
            .iter_mut()
            .find(|c| c.id == "c6")
            .ok_or("missing target")?;
        match field {
            "tools" => target.tools = "other".into(),
            "executor" => target.executor = "other".into(),
            _ => target.horizon = 2,
        }
        for scope in benchmark.replay(Split::Validation, outcomes)? {
            assert!(scope.ladder_rows.is_empty());
        }
    }
    Ok(())
}

#[test]
fn validation_rejects_missing_duplicate_and_sealed_outcomes() -> Result<(), String> {
    let (benchmark, mut outcomes) = fixture()?;
    outcomes.pop();
    assert!(benchmark.replay(Split::Validation, outcomes).is_err());
    for id in ["c1", "c9"] {
        let (_, mut outcomes) = fixture()?;
        outcomes.push(Outcome {
            id: id.into(),
            label: Label::Excluded(Reason::MissingMeasurement),
        });
        assert!(benchmark.replay(Split::Validation, outcomes).is_err());
    }
    Ok(())
}

#[test]
fn reject_cross_work_keys_future_inputs_and_unmatched_observations() -> Result<(), String> {
    for field in ["key", "stage", "work", "import", "sequence"] {
        let (mut benchmark, outcomes) = fixture()?;
        let manifest = &mut benchmark.manifest;
        let target = manifest
            .captures
            .iter_mut()
            .find(|c| c.id == "c6")
            .ok_or("missing target")?;
        let obs = manifest
            .observations
            .iter_mut()
            .find(|o| o.sequence == 6)
            .ok_or("missing observation")?;
        match field {
            "key" => target.key = "k1".into(),
            "stage" => manifest.stage_inputs.push("predicted_size".into()),
            "work" => obs.work = "w10".into(),
            "import" => obs.provenance = manifest::Provenance::Imported,
            _ => {
                for capture in manifest.captures.iter_mut().skip(5) {
                    capture.horizon = 6;
                }
            }
        }
        assert!(
            benchmark.replay(Split::Validation, outcomes).is_err(),
            "{field}"
        );
    }
    Ok(())
}

#[test]
fn phase_labels_and_size_labels_are_not_interchangeable() -> Result<(), String> {
    let (mut benchmark, mut outcomes) = fixture()?;
    benchmark.target = Target::SearchMs;
    benchmark.manifest.stage_inputs = ["codec", "width", "height", "duration_ms"]
        .map(String::from)
        .into();
    for input in benchmark
        .manifest
        .captures
        .iter_mut()
        .filter_map(|c| c.input.as_mut())
    {
        input.carried = 0;
    }
    assert!(benchmark.replay(Split::Validation, fixture()?.1).is_err());
    for outcome in &mut outcomes {
        if let Label::Size { sequence, .. } = outcome.label {
            outcome.label = Label::Phase { sequence, ms: 300 };
        }
    }
    let scopes = benchmark.replay(Split::Validation, outcomes)?;
    assert!(scopes.iter().any(|s| !s.ladder_rows.is_empty()));
    Ok(())
}

#[test]
fn validation_rows_never_train_a_later_holdout_capture() -> Result<(), String> {
    let (mut benchmark, mut outcomes) = fixture()?;
    let target = benchmark
        .manifest
        .captures
        .last_mut()
        .ok_or("missing target")?;
    target.horizon = 8;
    outcomes.truncate(5);
    outcomes.push(Outcome {
        id: "c9".into(),
        label: Label::Size {
            sequence: 9,
            total: 600,
            video: 500,
        },
    });
    let replay = benchmark.join(Split::Holdout, outcomes)?;
    assert_eq!(replay.targets.len(), 1);
    assert_eq!(
        replay.training.keys().copied().collect::<Vec<_>>(),
        [1, 2, 3, 4, 5]
    );
    Ok(())
}

use crfty_core::VideoCodec;
use serde_json::{Value, json};

use super::*;
use crate::{Benchmark, Manifest, model::Input};

fn report(benchmarks: impl IntoIterator<Item = Benchmark>) -> Result<Value, String> {
    let files: Vec<_> = benchmarks
        .into_iter()
        .map(|benchmark| ManifestFile {
            benchmark,
            digest: "fixture".into(),
        })
        .collect();
    serde_json::to_value(audit(&files)?).map_err(|error| error.to_string())
}

fn fixture(document: &str) -> Result<Benchmark, String> {
    serde_json::from_str(document).map_err(|error| error.to_string())
}

fn counts(works: usize, keys: usize, rows: usize, input_rows: usize, input_works: usize) -> Value {
    json!({
        "works": works, "content_keys": keys, "rows": rows,
        "rows_with_inputs": input_rows, "works_with_inputs": input_works
    })
}

fn paired_counts(works: usize, keys: usize, missing: usize, conflicts: usize) -> Value {
    json!({
        "works": works, "content_keys": keys,
        "missing_input_keys": missing, "conflicting_input_keys": conflicts
    })
}

#[test]
fn reports_only_aggregate_counts_for_the_included_manifests() -> Result<(), String> {
    let empty = counts(0, 0, 0, 0, 0);
    let one = counts(1, 1, 1, 1, 1);
    let benchmarks = [
        fixture(include_str!("../fixtures/manifest.json"))?,
        fixture(include_str!("../fixtures/history-manifest.json"))?,
        fixture(include_str!("../fixtures/pilot-manifest.json"))?,
    ];
    assert_eq!(
        report(benchmarks)?,
        json!({
            "evidence": "manifest_only",
            "holdout_support_minimum": {"labeled_works": 40, "overlap_works": 30},
            "matched_inputs": [],
            "benchmarks": [
                {
                    "manifest_blake2b_256": "fixture", "revision": "synthetic-v1", "profile": "copy-audio", "target": "output_bytes",
                    "scopes": [{
                        "executor": "e1", "tools": "t1", "train": counts(5, 5, 5, 5, 5),
                        "validation": counts(1, 3, 3, 2, 1), "holdout": one,
                        "holdout_shortfall": {"labeled_works": 39, "overlap_works": 29},
                        "meets_holdout_capture_minimum": false
                    }]
                },
                {
                    "manifest_blake2b_256": "fixture", "revision": "synthetic-history-v1", "profile": "copy-audio", "target": "output_bytes",
                    "scopes": [{
                        "executor": "e1", "tools": "t1", "train": empty,
                        "validation": one, "holdout": empty,
                        "holdout_shortfall": {"labeled_works": 40, "overlap_works": 30},
                        "meets_holdout_capture_minimum": false
                    }]
                },
                {
                    "manifest_blake2b_256": "fixture", "revision": "size-pilot-v1", "profile": "vmaf90-svt11-video", "target": "output_bytes",
                    "scopes": [{
                        "executor": "linux-pilot", "tools": "svt-4-2-0-151",
                        "train": counts(2, 6, 6, 6, 2), "validation": one, "holdout": empty,
                        "holdout_shortfall": {"labeled_works": 40, "overlap_works": 30},
                        "meets_holdout_capture_minimum": false
                    }]
                }
            ]
        })
    );
    Ok(())
}

#[test]
fn support_minimum_uses_unique_works_within_each_cohort() -> Result<(), String> {
    let works: Vec<_> = (0..1_000)
        .map(|index| format!("audit-work-{index}"))
        .filter(|work| split(work) == Split::Holdout)
        .take(40)
        .collect();
    let mut captures = Vec::new();
    for (executor, tools, total, input_works) in [
        ("e2", "t1", 39, 30),
        ("e1", "t2", 40, 29),
        ("e1", "t1", 40, 30),
    ] {
        for (index, work) in works.iter().take(total).enumerate() {
            let input = || {
                (index < input_works).then_some(Input {
                    codec: VideoCodec::H264,
                    width: 1920,
                    height: 1080,
                    basis: 1_000,
                    carried: 0,
                })
            };
            let key = format!("key-{index}");
            let capture = |id, key| Capture {
                id,
                key,
                work: work.clone(),
                input: input(),
                executor: executor.into(),
                tools: tools.into(),
                horizon: 0,
            };
            captures.push(capture(format!("{executor}-{tools}-{index}"), key.clone()));
            if index == 0 {
                captures.push(capture(format!("{executor}-{tools}-repeat"), key));
                captures.push(capture(
                    format!("{executor}-{tools}-segment"),
                    "other-key".into(),
                ));
            }
        }
    }
    let benchmark = Benchmark {
        target: Target::EncodeMs,
        profile: "encode-profile".into(),
        manifest: Manifest {
            revision: "capture-boundary".into(),
            stage_inputs: ["codec", "width", "height", "duration_ms"]
                .map(String::from)
                .into(),
            captures,
            observations: Vec::new(),
        },
    };
    let result = report([benchmark])?;
    let scopes = result
        .pointer("/benchmarks/0/scopes")
        .and_then(Value::as_array)
        .ok_or("expected scope array")?;
    let [enough, missing_inputs, missing_works] = scopes.as_slice() else {
        return Err("expected three separate scopes".into());
    };
    for (scope, executor, tools, expected, shortfall) in [
        (enough, "e1", "t1", counts(40, 41, 42, 32, 30), (0, 0)),
        (
            missing_inputs,
            "e1",
            "t2",
            counts(40, 41, 42, 31, 29),
            (0, 1),
        ),
        (
            missing_works,
            "e2",
            "t1",
            counts(39, 40, 41, 32, 30),
            (1, 0),
        ),
    ] {
        assert_eq!(scope.get("executor"), Some(&json!(executor)));
        assert_eq!(scope.get("tools"), Some(&json!(tools)));
        assert_eq!(scope.get("holdout"), Some(&expected));
        assert_eq!(
            scope.get("meets_holdout_capture_minimum"),
            Some(&json!(shortfall == (0, 0)))
        );
        assert_eq!(
            scope.get("holdout_shortfall"),
            Some(&json!({"labeled_works": shortfall.0, "overlap_works": shortfall.1}))
        );
    }
    assert_eq!(
        result.pointer("/matched_inputs/0/holdout"),
        Some(&paired_counts(29, 30, 11, 0))
    );
    assert_eq!(
        result.pointer("/matched_inputs/1/holdout"),
        Some(&paired_counts(30, 31, 9, 0))
    );
    Ok(())
}

#[test]
fn validates_each_manifest_and_checks_grouping_across_scopes() -> Result<(), String> {
    let load = || fixture(include_str!("../fixtures/history-manifest.json"));
    let other_scope = || -> Result<Benchmark, String> {
        let mut second = load()?;
        second.profile = "other-profile".into();
        second.manifest.revision = "other-revision".into();
        let capture = second
            .manifest
            .captures
            .first_mut()
            .ok_or("missing capture")?;
        capture.executor = "other-executor".into();
        capture.tools = "other-tools".into();
        Ok(second)
    };
    assert!(report([load()?, other_scope()?]).is_ok());

    let mut second = other_scope()?;
    second
        .manifest
        .captures
        .first_mut()
        .ok_or("missing capture")?
        .work = "w10".into();
    assert_eq!(
        report([load()?, second]),
        Err("manifests 1 and 2 assign the same content key to different source works".into())
    );

    let mut invalid = load()?;
    invalid.manifest.stage_inputs.push("future_input".into());
    assert_eq!(
        report([load()?, invalid]),
        Err("manifest 2: stage inputs do not match the target".into())
    );
    Ok(())
}

#[test]
fn matches_exact_stage_inputs_across_manifests_without_exposing_keys() -> Result<(), String> {
    let first = || fixture(include_str!("../fixtures/manifest.json"));
    let second = || fixture(include_str!("../fixtures/paired-manifest.json"));
    let paired = report([first()?, second()?])?;
    assert_eq!(
        paired.get("matched_inputs"),
        Some(&json!([{
            "left": {"manifest": 1, "executor": "e1", "tools": "t1"},
            "right": {"manifest": 2, "executor": "e2", "tools": "t2"},
            "train": paired_counts(1, 1, 0, 0),
            "validation": paired_counts(1, 2, 0, 0),
            "holdout": paired_counts(0, 0, 1, 0)
        }]))
    );

    let mut changed = second()?;
    for capture in &mut changed.manifest.captures {
        if let Some(input) = &mut capture.input {
            input.carried += 1;
        }
    }
    let mismatched = report([first()?, changed])?;
    for (partition, missing, conflicts) in
        [("train", 0, 1), ("validation", 0, 2), ("holdout", 1, 0)]
    {
        assert_eq!(
            mismatched.pointer(&format!("/matched_inputs/0/{partition}")),
            Some(&paired_counts(0, 0, missing, conflicts))
        );
    }
    Ok(())
}

#[test]
fn a_conflicting_repeat_cannot_hide_behind_an_exact_match() -> Result<(), String> {
    let paired = include_str!("../fixtures/paired-manifest.json");
    for reverse in [false, true] {
        let mut second = fixture(paired)?;
        second
            .manifest
            .captures
            .retain(|capture| capture.work == "w9");
        for mut repeat in fixture(paired)?.manifest.captures {
            match repeat.id.as_str() {
                "p2" => repeat.input.as_mut().ok_or("missing input")?.width += 1,
                "p3" => repeat.input = None,
                _ => continue,
            }
            repeat.id.push_str("-repeat");
            second.manifest.captures.push(repeat);
        }
        if reverse {
            second.manifest.captures.reverse();
        }
        let mut benchmarks = [fixture(include_str!("../fixtures/manifest.json"))?, second];
        if reverse {
            benchmarks.reverse();
        }
        let result = report(benchmarks)?;
        assert_eq!(
            result.pointer("/matched_inputs/0/validation"),
            Some(&paired_counts(1, 1, 0, 1))
        );
    }
    Ok(())
}

#[test]
fn pairs_stay_within_a_target_and_profile() -> Result<(), String> {
    let load = || fixture(include_str!("../fixtures/paired-manifest.json"));
    let mut changed = load()?;
    changed.profile = "other-profile".into();
    let mut search = load()?;
    search.target = Target::SearchMs;
    let mut encode = load()?;
    encode.target = Target::EncodeMs;
    for benchmark in [&mut search, &mut encode] {
        benchmark.manifest.stage_inputs = ["codec", "width", "height", "duration_ms"]
            .map(String::from)
            .into();
        for capture in &mut benchmark.manifest.captures {
            if let Some(input) = &mut capture.input {
                input.carried = 0;
            }
        }
    }
    for benchmark in [&mut changed, &mut search] {
        for capture in &mut benchmark.manifest.captures {
            capture.tools = "t3".into();
        }
    }
    let result = report([load()?, changed, search, encode])?;
    assert_eq!(result.get("matched_inputs"), Some(&json!([])));
    Ok(())
}

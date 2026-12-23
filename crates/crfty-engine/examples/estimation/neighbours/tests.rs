use serde_json::{Value, json};

use super::{super::*, *};

type TestResult = Result<(), String>;

#[test]
fn prediction_uses_the_eleven_closest_ranks_and_the_earlier_of_equals() {
    // Ranks are evenly spaced, so the target between positions 10 and 11 has
    // five closer works on each side. Positions 5 and 16 tie for the last place.
    let works: Vec<_> = (0..22_u32)
        .map(|position| ([f64::from(position).exp()], f64::from(position)))
        .collect();
    let target = [10.5_f64.exp()];
    assert_eq!(nearest(&target, &works), Some([5.0, 10.0, 15.0]));

    let reversed: Vec<_> = works.iter().rev().copied().collect();
    assert_eq!(nearest(&target, &reversed), Some([6.0, 11.0, 16.0]));

    assert_eq!(nearest(&target, works.split_at(1).1), None);
}

#[test]
fn every_coordinate_counts_equally_whatever_its_unit() {
    let works: Vec<_> = (0..24_u32)
        .map(|position| {
            let value = f64::from(position);
            ([value, 1e6 * f64::from(position % 2)], value)
        })
        .collect();
    // Position p is 2p doubled ranks away, plus 24 for the odd works. That admits
    // the even works to 16 and the odd works 1 and 3. Raw units would admit no odd work.
    let mixed = nearest(&[0.0, 0.0], &works);
    assert_eq!(mixed, Some([0.0, 6.0, 16.0]));
}

struct Corpus {
    manifest: Value,
    outcomes: Vec<Value>,
    evidence: Vec<Value>,
}

impl Corpus {
    /// Training works whose settled size is twice the projection, followed by
    /// one validation work with the same evidence.
    fn new(training: usize) -> Self {
        let works = |wanted: Split| {
            (0..)
                .map(|number: u32| format!("work-{number}"))
                .filter(move |work| split(work) == wanted)
        };
        let works = works(Split::Train)
            .take(training)
            .chain(works(Split::Validation).take(1));
        let mut corpus = Self {
            manifest: json!({
                "target": "output_bytes",
                "profile": "profile",
                "manifest": {
                    "revision": "revision",
                    "stage_inputs": ["codec", "width", "height", "video_bytes", "carried_bytes"],
                    "captures": [],
                    "observations": [],
                },
            }),
            outcomes: Vec::new(),
            evidence: Vec::new(),
        };
        let mut captures = Vec::new();
        let mut observations = Vec::new();
        for (index, work) in works.enumerate() {
            let sequence = index + 1;
            let id = format!("c{sequence}");
            captures.push(json!({
                "id": id, "work": work, "key": id, "executor": "e", "tools": "t", "horizon": index,
                "input": {"codec": "H264", "width": 1920, "height": 1080, "basis": 1000, "carried": 7},
            }));
            observations.push(json!({"sequence": sequence, "work": work, "provenance": "native"}));
            corpus.outcomes.push(json!({
                "id": id,
                "label": {"size": {"sequence": sequence, "total": 200, "video": 150}},
                "reference": {"size_bytes": 100},
            }));
            corpus.evidence.push(json!({
                "id": id,
                "trial": {"crf": 30.0, "predicted_percent": 20.0},
                "window": {"si_mean": 50.0, "mafd_mean": 1.0},
            }));
        }
        if let Some(manifest) = corpus.manifest.get_mut("manifest") {
            manifest["captures"] = captures.into();
            manifest["observations"] = observations.into();
        }
        corpus
    }

    fn first_capture(&mut self, field: &str, value: Value) -> TestResult {
        *self
            .manifest
            .pointer_mut(&format!("/manifest/captures/0{field}"))
            .ok_or("missing capture field")? = value;
        Ok(())
    }

    fn report(self) -> Result<Value, String> {
        let text = |e: serde_json::Error| e.to_string();
        let benchmark: Benchmark = serde_json::from_value(self.manifest).map_err(text)?;
        let plan = benchmark.plan(Split::Validation)?;
        let replay = plan.join(serde_json::from_value(self.outcomes.into()).map_err(text)?)?;
        let evidence = serde_json::from_value(self.evidence.into()).map_err(text)?;
        serde_json::to_value(compare(&plan, &replay, evidence, "digest".into())?).map_err(text)
    }

    fn prediction(self) -> Result<Value, String> {
        let report = self.report()?;
        let prediction = report.pointer("/scopes/0/predictions/0");
        Ok(prediction.ok_or("missing prediction")?.clone())
    }
}

#[test]
fn each_candidate_multiplies_its_own_base() -> TestResult {
    let prediction = Corpus::new(22).prediction()?;
    assert_eq!(
        prediction,
        json!({
            "id": "c23",
            "measured": 200.0,
            "projection": 100.0,
            "ladder": 157.0,
            "trial_neighbours": [200.0, 200.0, 200.0],
            "trial_and_content_neighbours": [200.0, 200.0, 200.0],
            "content_neighbours": [157.0, 157.0, 157.0],
        })
    );
    Ok(())
}

#[test]
fn training_works_outside_the_rule_give_no_support() -> TestResult {
    for (field, value) in [
        ("/input/codec", json!("Hevc")),
        ("/input/width", json!(3840)),
        ("/executor", json!("other")),
        ("/tools", json!("other")),
    ] {
        let mut corpus = Corpus::new(22);
        corpus.first_capture(field, value)?;
        let prediction = corpus.prediction()?;
        for candidate in ["trial_neighbours", "content_neighbours"] {
            assert_eq!(prediction.get(candidate), Some(&Value::Null), "{field}");
        }
    }
    Ok(())
}

#[test]
fn a_missing_window_withholds_only_the_content_candidates() -> TestResult {
    let mut corpus = Corpus::new(22);
    let target = corpus.evidence.last_mut().ok_or("missing evidence")?;
    target["window"] = Value::Null;
    let prediction = corpus.prediction()?;
    assert_ne!(prediction.get("trial_neighbours"), Some(&Value::Null));
    for candidate in ["trial_and_content_neighbours", "content_neighbours"] {
        assert_eq!(prediction.get(candidate), Some(&Value::Null));
    }
    Ok(())
}

#[test]
fn evidence_must_match_the_replayed_captures_exactly() -> TestResult {
    let mut missing = Corpus::new(22);
    missing.evidence.pop();
    assert_eq!(
        missing.report().err().as_deref(),
        Some("missing neighbour evidence")
    );

    let mut foreign = Corpus::new(22);
    foreign
        .evidence
        .push(json!({"id": "c99", "trial": null, "window": null}));
    assert_eq!(
        foreign.report().err().as_deref(),
        Some("neighbour evidence outside the requested partitions")
    );

    let mut repeated = Corpus::new(22);
    let again = repeated.evidence.first().ok_or("missing evidence")?.clone();
    repeated.evidence.push(again);
    assert_eq!(
        repeated.report().err().as_deref(),
        Some("duplicate neighbour evidence")
    );
    Ok(())
}

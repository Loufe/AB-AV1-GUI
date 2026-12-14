//! Frozen, pathless source-work assignments and capture horizons for evaluation.

use blake2::{Blake2b, Digest, digest::consts::U32};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

const SPLIT_PREFIX: &[u8] = b"crfty-estimation-v1:";
const TRAINING_HORIZON: usize = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub(super) revision: String,
    pub(super) stage_inputs: Vec<String>,
    pub(super) captures: Vec<Capture>,
    pub(super) observations: Vec<Observation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capture {
    pub(super) id: String,
    pub(super) key: String,
    pub(super) input: Option<super::model::Input>,
    pub(super) work: String,
    pub(super) executor: String,
    pub(super) tools: String,
    pub(super) horizon: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    pub(super) sequence: u64,
    pub(super) work: String,
    pub(super) provenance: Provenance,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Provenance {
    Native,
    Imported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Split {
    Train,
    Validation,
    Holdout,
}

impl Manifest {
    pub(super) fn validate(&self) -> Result<(), String> {
        if !valid_id(&self.revision) {
            return Err("revision must be a pathless identifier".to_owned());
        }

        let mut inputs = HashSet::new();
        for (index, input) in self.stage_inputs.iter().enumerate() {
            if !valid_id(input) || !inputs.insert(input) {
                return Err(format!(
                    "stage input {} must be a unique pathless identifier",
                    index + 1
                ));
            }
        }

        if self.captures.is_empty() {
            return Err("manifest must contain at least one capture".to_owned());
        }
        let mut capture_ids = HashSet::new();
        let mut previous_horizon = 0;
        for (index, capture) in self.captures.iter().enumerate() {
            let number = index + 1;
            for (field, value) in [
                ("id", &capture.id),
                ("work", &capture.work),
                ("executor", &capture.executor),
                ("tools", &capture.tools),
            ] {
                if !valid_id(value) {
                    return Err(format!(
                        "capture {number} {field} must be a pathless identifier"
                    ));
                }
            }
            if !capture_ids.insert(&capture.id) {
                return Err(format!("capture {number} duplicates a target ID"));
            }
            if capture.horizon < previous_horizon {
                return Err(format!(
                    "capture {number} horizon precedes an earlier capture"
                ));
            }
            previous_horizon = capture.horizon;
        }

        let mut previous_sequence = 0;
        for (index, observation) in self.observations.iter().enumerate() {
            let number = index + 1;
            if observation.sequence <= previous_sequence {
                return Err(format!(
                    "observation {number} sequence must be positive and strictly increasing"
                ));
            }
            if !valid_id(&observation.work) {
                return Err(format!(
                    "observation {number} work must be a pathless identifier"
                ));
            }
            previous_sequence = observation.sequence;
        }
        Ok(())
    }

    pub(super) fn horizon<'a>(
        &'a self,
        capture: &Capture,
    ) -> impl Iterator<Item = &'a Observation> + use<'a> {
        let available = self
            .observations
            .partition_point(|observation| observation.sequence <= capture.horizon);
        // Excluded rows still occupy space in the retained horizon.
        self.observations
            .iter()
            .take(available)
            .rev()
            .take(TRAINING_HORIZON)
    }
}

pub(super) fn valid_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

pub(super) fn split(work: &str) -> Split {
    let [first, ..]: [u8; 32] = Blake2b::<U32>::new()
        .chain_update(SPLIT_PREFIX)
        .chain_update(work.as_bytes())
        .finalize()
        .into();
    match first {
        0..=153 => Split::Train,
        154..=204 => Split::Validation,
        205..=255 => Split::Holdout,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn capture(id: &str, horizon: u64) -> Capture {
        Capture {
            id: id.to_owned(),
            key: id.to_owned(),
            input: None,
            work: "work-831".to_owned(),
            executor: "executor-1".to_owned(),
            tools: "tools-1".to_owned(),
            horizon,
        }
    }

    fn observation(sequence: u64, work: &str, provenance: Provenance) -> Observation {
        Observation {
            sequence,
            work: work.to_owned(),
            provenance,
        }
    }

    fn manifest(captures: Vec<Capture>, observations: Vec<Observation>) -> Manifest {
        Manifest {
            revision: "revision-1".to_owned(),
            stage_inputs: vec!["basic_scan".to_owned()],
            captures,
            observations,
        }
    }

    #[test]
    fn split_matches_independent_blake2b_256_vectors() {
        // First bytes computed with hashlib.blake2b(..., digest_size=32):
        // 0, 153, 154, 204, 205, and 255, respectively.
        for (work, expected) in [
            ("work-412", Split::Train),
            ("work-50", Split::Train),
            ("work-714", Split::Validation),
            ("work-96", Split::Validation),
            ("work-831", Split::Holdout),
            ("work-20", Split::Holdout),
        ] {
            assert_eq!(split(work), expected, "{work}");
        }
    }

    #[test]
    fn pathless_ids_exclude_paths_and_free_text() {
        assert!(valid_id("a"));
        assert!(valid_id("P4-th_1"));
        for value in [
            "", "-id", "../id", "a/b", r"a\b", "a:b", "a.txt", "a b", "été",
        ] {
            assert!(!valid_id(value));
        }
        let mut target = capture("target-1", 0);
        target.executor = "example/path".to_owned();
        assert_eq!(
            manifest(vec![target], Vec::new()).validate(),
            Err("capture 1 executor must be a pathless identifier".to_owned())
        );
    }

    #[test]
    fn manifest_requires_explicit_provenance_and_rejects_unknown_fields() -> serde_json::Result<()>
    {
        let document = |observation| {
            json!({
                "revision": "revision-1",
                "stage_inputs": ["basic_scan"],
                "captures": [{
                    "id": "target-1", "key":"k1", "work": "work-831", "executor": "executor-1",
                    "tools": "tools-1", "horizon": 0
                }],
                "observations": [observation]
            })
        };
        let parsed: Manifest = serde_json::from_value(document(json!({
            "sequence": 1, "work": "work-50", "provenance": "native"
        })))?;
        assert_eq!(parsed.validate(), Ok(()));
        assert!(
            serde_json::from_value::<Manifest>(document(json!({
                "sequence": 1, "work": "work-50", "provenance": "native", "path": "example/path"
            })))
            .is_err()
        );
        assert!(
            serde_json::from_value::<Manifest>(document(json!({
                "sequence": 1, "work": "work-50"
            })))
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn captures_have_a_single_horizon_in_capture_order() {
        assert!(manifest(Vec::new(), Vec::new()).validate().is_err());
        assert!(
            manifest(
                vec![capture("target-1", 1), capture("target-1", 2)],
                Vec::new()
            )
            .validate()
            .is_err()
        );
        assert!(
            manifest(
                vec![capture("target-1", 2), capture("target-2", 1)],
                Vec::new()
            )
            .validate()
            .is_err()
        );
        assert_eq!(
            manifest(
                vec![capture("target-1", 2), capture("target-2", 2)],
                Vec::new()
            )
            .validate(),
            Ok(())
        );
    }

    #[test]
    fn observation_sequences_are_positive_and_strictly_increasing() {
        for sequences in [[0, 1], [1, 1], [2, 1]] {
            let observations = sequences
                .map(|sequence| observation(sequence, "work-50", Provenance::Native))
                .into();
            assert!(
                manifest(vec![capture("target-1", 2)], observations)
                    .validate()
                    .is_err()
            );
        }
    }

    #[test]
    fn raw_horizon_stays_fixed_across_later_appends() {
        let mut manifest = manifest(
            vec![
                capture("target-1", 0),
                capture("target-2", 7),
                capture("target-3", 10),
            ],
            vec![
                observation(1, "work-50", Provenance::Native),
                observation(2, "work-714", Provenance::Native),
                observation(3, "work-831", Provenance::Native),
                observation(4, "work-50", Provenance::Imported),
                observation(5, "work-412", Provenance::Native),
                observation(8, "work-50", Provenance::Native),
            ],
        );
        assert_eq!(manifest.validate(), Ok(()));
        let training_sequences = |manifest: &Manifest| {
            manifest
                .captures
                .iter()
                .map(|capture| {
                    manifest
                        .horizon(capture)
                        .map(|observation| observation.sequence)
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let expected = [vec![], vec![5, 4, 3, 2, 1], vec![8, 5, 4, 3, 2, 1]];
        assert_eq!(training_sequences(&manifest), expected);
        manifest
            .observations
            .push(observation(11, "work-50", Provenance::Native));
        assert_eq!(manifest.validate(), Ok(()));
        assert_eq!(training_sequences(&manifest), expected);
    }

    #[test]
    fn excluded_rows_consume_the_raw_training_limit() {
        let observations = (1..=10_002)
            .map(|sequence| match sequence {
                1 | 2 | 10_000 | 10_002 => observation(sequence, "work-50", Provenance::Native),
                _ => observation(sequence, "work-50", Provenance::Imported),
            })
            .collect();
        let manifest = manifest(vec![capture("target-1", 10_001)], observations);
        assert_eq!(manifest.validate(), Ok(()));
        let sequences = manifest
            .captures
            .iter()
            .flat_map(|capture| manifest.horizon(capture))
            .filter(|observation| observation.provenance == Provenance::Native)
            .map(|observation| observation.sequence)
            .collect::<Vec<_>>();
        assert_eq!(sequences, [10_000, 2]);
    }
}

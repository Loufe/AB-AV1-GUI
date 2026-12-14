//! Offline replay over pathless, independently qualified captures.
//! Only the selected partition and training outcomes enter a replay.

mod manifest;
mod model;
mod score;
mod weights;

use std::{collections::BTreeMap, env, fs, path::Path};

use crfty_core::VideoCodec;
use manifest::{Capture, Manifest, Split, split, valid_id};
use model::{Sample, Tier};
use score::{Prediction, Row};
use serde::{Deserialize, Serialize};

const SEED: u64 = 0x4352_4654_5901;

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Target {
    SearchMs,
    EncodeMs,
    OutputBytes,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Benchmark {
    target: Target,
    profile: String,
    manifest: Manifest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Outcome {
    id: String,
    label: Label,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Label {
    Phase {
        sequence: u64,
        ms: u64,
    },
    Size {
        sequence: u64,
        total: u64,
        video: u64,
    },
    Excluded(Reason),
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Reason {
    MissingMeasurement,
    UnverifiedContext,
    MissingStreams,
    IneligibleOutcome,
}

struct Training<'a> {
    capture: &'a Capture,
    numerator: u64,
}

struct Replay<'a> {
    training: BTreeMap<u64, Training<'a>>,
    targets: Vec<(&'a Capture, Result<u64, Reason>)>,
}

#[derive(Default)]
struct Scope {
    rows: Vec<Row>,
    tiers: BTreeMap<Tier, usize>,
    excluded: BTreeMap<Reason, usize>,
}

#[derive(Serialize)]
struct Summary<'a> {
    executor: &'a str,
    tools: &'a str,
    excluded: BTreeMap<Reason, usize>,
    ladder_rows: BTreeMap<Tier, usize>,
    absence_only_size_coverage: Option<f64>,
    metrics: score::Report,
}

impl Capture {
    fn cohort(&self) -> (&str, &str) {
        (&self.executor, &self.tools)
    }
}

impl Benchmark {
    fn validate(&self) -> Result<(), String> {
        self.manifest.validate()?;
        if !valid_id(&self.profile) {
            return Err("invalid profile identifier".into());
        }
        let expected: &[&str] = match self.target {
            Target::SearchMs | Target::EncodeMs => &["codec", "width", "height", "duration_ms"],
            Target::OutputBytes => &["codec", "width", "height", "video_bytes", "carried_bytes"],
        };
        if self.manifest.stage_inputs != expected {
            return Err("stage inputs do not match the target".into());
        }
        let mut works = BTreeMap::new();
        for capture in &self.manifest.captures {
            if !valid_id(&capture.key)
                || works
                    .insert(&capture.key, &capture.work)
                    .is_some_and(|w| w != &capture.work)
            {
                return Err("invalid content key or conflicting source works".into());
            }
            if let Some(input) = &capture.input
                && (input.basis == 0
                    || input.width == 0
                    || input.height == 0
                    || matches!(input.codec, VideoCodec::Other(_))
                    || (self.target != Target::OutputBytes && input.carried != 0))
            {
                return Err("invalid stage evidence, use null for unavailable inputs".into());
            }
        }
        Ok(())
    }

    fn join(&self, partition: Split, outcomes: Vec<Outcome>) -> Result<Replay<'_>, String> {
        self.validate()?;
        let mut labels = BTreeMap::new();
        for outcome in outcomes {
            if labels.insert(outcome.id, outcome.label).is_some() {
                return Err("duplicate outcome".into());
            }
        }
        let mut training = BTreeMap::new();
        let mut targets = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for capture in &self.manifest.captures {
            let group = split(&capture.work);
            if group != Split::Train && group != partition {
                continue;
            }
            let label = labels
                .remove(&capture.id)
                .ok_or("missing outcome or exclusion")?;
            let (sequence, measured, numerator) = match label {
                Label::Excluded(reason) => {
                    if group == partition {
                        targets.push((capture, Err(reason)));
                    }
                    continue;
                }
                Label::Phase { sequence, ms } if self.target != Target::OutputBytes && ms > 0 => {
                    (sequence, ms, ms)
                }
                Label::Size {
                    sequence,
                    total,
                    video,
                } if self.target == Target::OutputBytes && video > 0 && video <= total => {
                    (sequence, total, video)
                }
                _ => return Err("invalid measurement for target".into()),
            };
            let observations = &self.manifest.observations;
            let observation = observations
                .binary_search_by_key(&sequence, |o| o.sequence)
                .ok()
                .and_then(|i| observations.get(i))
                .ok_or("unknown observation")?;
            if sequence <= capture.horizon
                || observation.work != capture.work
                || observation.provenance != manifest::Provenance::Native
                || !used.insert(sequence)
            {
                return Err("measurement must reference a distinct later native observation of the same work".into());
            }
            if group == Split::Train {
                training.insert(sequence, Training { capture, numerator });
            } else {
                targets.push((capture, Ok(measured)));
            }
        }
        if !labels.is_empty() {
            return Err("outcome outside the requested partitions".into());
        }
        Ok(Replay { training, targets })
    }

    fn replay(&self, partition: Split, outcomes: Vec<Outcome>) -> Result<Vec<Summary<'_>>, String> {
        let Replay { training, targets } = self.join(partition, outcomes)?;
        if targets.is_empty() {
            return Err("no captures in requested partition".into());
        }
        // A cohort with no labels must still appear with failing support.
        let mut scopes = BTreeMap::<_, Scope>::new();
        for capture in &self.manifest.captures {
            scopes.entry(capture.cohort()).or_default();
        }
        for (capture, label) in targets {
            let scope = scopes.entry(capture.cohort()).or_default();
            let measured = match label {
                Ok(value) => value,
                Err(reason) => {
                    *scope.excluded.entry(reason).or_default() += 1;
                    continue;
                }
            };
            let samples = self.manifest.horizon(capture).filter_map(|obs| {
                let row = training.get(&obs.sequence)?;
                let peer = row.capture;
                if peer.cohort() != capture.cohort() {
                    return None;
                }
                Some(Sample {
                    key: &peer.key,
                    input: peer.input.as_ref()?,
                    measured: row.numerator,
                })
            });
            let (candidate, ladder) = capture
                .input
                .as_ref()
                .map(|input| model::predict(input, samples))
                .unwrap_or_default();
            if let Some((tier, _)) = ladder {
                *scope.tiers.entry(tier).or_default() += 1;
            }
            scope.rows.push(Row {
                work: capture.work.clone(),
                measured: measured as f64,
                candidate: candidate.map(|[lower, point, upper]| Prediction {
                    lower,
                    point,
                    upper,
                }),
                comparator: ladder,
            });
        }
        scopes
            .into_iter()
            .map(|((executor, tools), scope)| {
                Ok(Summary {
                    executor,
                    tools,
                    excluded: scope.excluded,
                    ladder_rows: scope.tiers,
                    absence_only_size_coverage: (self.target == Target::OutputBytes
                        && !scope.rows.is_empty())
                    .then_some(0.0),
                    metrics: score::score(&scope.rows, SEED)?,
                })
            })
            .collect()
    }
}

fn read<T: serde::de::DeserializeOwned>(path: &Path, kind: &str) -> Result<T, String> {
    let bytes = fs::read(path).map_err(|e| format!("reading {kind}: {e}"))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| format!("invalid {kind} at line {}, column {}", e.line(), e.column()))
}

fn main() -> Result<(), String> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [mode, manifest, outcomes] = args.as_slice() else {
        return Err("usage: estimation validation|holdout MANIFEST OUTCOMES".into());
    };
    let partition = match mode.to_str() {
        Some("validation") => Split::Validation,
        Some("holdout") => Split::Holdout,
        _ => return Err("choose validation or holdout explicitly".into()),
    };
    let benchmark: Benchmark = read(Path::new(manifest), "manifest")?;
    let scopes = benchmark.replay(partition, read(Path::new(outcomes), "outcomes")?)?;
    let report = serde_json::json!({
        "revision": benchmark.manifest.revision,
        "profile": benchmark.profile,
        "target": benchmark.target,
        "partition": partition,
        "scopes": scopes,
    });
    serde_json::to_writer_pretty(std::io::stdout().lock(), &report)
        .map_err(|e| format!("writing report: {e}"))
}

#[cfg(test)]
mod tests;

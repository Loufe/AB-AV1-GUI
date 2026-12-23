//! Offline replay over pathless, independently qualified captures.
//! Only the selected partition and training outcomes enter a replay.

mod audit;
mod cli;
mod history;
mod manifest;
mod model;
mod neighbours;
mod score;
mod weights;

use std::collections::BTreeMap;

use crfty_core::VideoCodec;
use manifest::{Capture, Manifest, Split, split, valid_id};
use model::{Abstention, Sample, Tier};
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

struct ManifestFile {
    benchmark: Benchmark,
    digest: String,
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
    reference: Option<Reference>,
}

#[derive(Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Reference {
    SizeBytes(std::num::NonZeroU64),
    ForegroundEncodeMs(std::num::NonZeroU64),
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
    outcome: Measurement,
}

struct Measurement {
    value: u64,
    reference: Option<u64>,
}

struct ReplayPlan<'a> {
    benchmark: &'a Benchmark,
    partition: Split,
}

struct Replay<'a> {
    training: BTreeMap<u64, Training<'a>>,
    targets: Vec<(&'a Capture, Result<Measurement, Reason>)>,
}

impl<'a> Training<'a> {
    fn sample(&self) -> Option<Sample<'a>> {
        Some(Sample {
            key: &self.capture.key,
            input: self.capture.input.as_ref()?,
            measured: self.numerator,
        })
    }
}

impl<'a> Replay<'a> {
    /// Labeled training rows the target could have learned from, newest first.
    fn peers(
        &self,
        manifest: &'a Manifest,
        target: &'a Capture,
    ) -> impl Iterator<Item = &Training<'a>> {
        manifest
            .horizon(target)
            .filter_map(|observation| self.training.get(&observation.sequence))
            .filter(|row| row.capture.cohort() == target.cohort())
    }
}

#[derive(Default)]
struct Scope {
    rows: Vec<Row>,
    tiers: BTreeMap<Tier, usize>,
    excluded: BTreeMap<Reason, usize>,
    abstentions: BTreeMap<Abstention, usize>,
}

#[derive(Serialize)]
struct Summary<'a> {
    executor: &'a str,
    tools: &'a str,
    excluded: BTreeMap<Reason, usize>,
    abstentions: BTreeMap<Abstention, usize>,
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

    fn check_sequence(
        &self,
        capture: &Capture,
        sequence: u64,
        used: &mut std::collections::BTreeSet<u64>,
    ) -> Result<(), String> {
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
            return Err(
                "measurement must reference a distinct later native observation of the same work"
                    .into(),
            );
        }
        Ok(())
    }

    fn plan(&self, partition: Split) -> Result<ReplayPlan<'_>, String> {
        self.validate()?;
        let plan = ReplayPlan {
            benchmark: self,
            partition,
        };
        if !plan.captures().any(|(_, group)| group == partition) {
            return Err("no captures in requested partition".into());
        }
        Ok(plan)
    }
}

impl<'a> ReplayPlan<'a> {
    fn captures(&self) -> impl Iterator<Item = (&'a Capture, Split)> {
        self.benchmark
            .manifest
            .captures
            .iter()
            .filter_map(|capture| {
                let group = split(&capture.work);
                (group == Split::Train || group == self.partition).then_some((capture, group))
            })
    }

    fn join(&self, outcomes: Vec<Outcome>) -> Result<Replay<'a>, String> {
        let target = self.benchmark.target;
        let mut labels = BTreeMap::new();
        for outcome in outcomes {
            if labels
                .insert(outcome.id, (outcome.label, outcome.reference))
                .is_some()
            {
                return Err("duplicate outcome".into());
            }
        }
        let mut training = BTreeMap::new();
        let mut targets = Vec::new();
        let mut used = std::collections::BTreeSet::new();
        for (capture, group) in self.captures() {
            let (label, reference) = labels
                .remove(&capture.id)
                .ok_or("missing outcome or exclusion")?;
            let reference = match (target, reference) {
                (_, None) => None,
                (Target::OutputBytes, Some(Reference::SizeBytes(n)))
                | (Target::EncodeMs, Some(Reference::ForegroundEncodeMs(n)))
                    if !matches!(label, Label::Excluded(_)) =>
                {
                    Some(n.get())
                }
                _ => return Err("post-search reference does not match label".into()),
            };
            let (sequence, measured, numerator) = match label {
                Label::Excluded(reason) => {
                    if group == self.partition {
                        targets.push((capture, Err(reason)));
                    }
                    continue;
                }
                Label::Phase { sequence, ms } if target != Target::OutputBytes && ms > 0 => {
                    (sequence, ms, ms)
                }
                Label::Size {
                    sequence,
                    total,
                    video,
                } if target == Target::OutputBytes && video > 0 && video <= total => {
                    (sequence, total, video)
                }
                _ => return Err("invalid measurement for target".into()),
            };
            self.benchmark
                .check_sequence(capture, sequence, &mut used)?;
            let outcome = Measurement {
                value: measured,
                reference,
            };
            if group == Split::Train {
                training.insert(
                    sequence,
                    Training {
                        capture,
                        numerator,
                        outcome,
                    },
                );
            } else {
                targets.push((capture, Ok(outcome)));
            }
        }
        if !labels.is_empty() {
            return Err("outcome outside the requested partitions".into());
        }
        Ok(Replay { training, targets })
    }

    fn summaries(&self, replay: &Replay<'a>) -> Result<Vec<Summary<'a>>, String> {
        // A cohort with no labels must still appear with failing support.
        let mut scopes = BTreeMap::<_, Scope>::new();
        for capture in &self.benchmark.manifest.captures {
            scopes.entry(capture.cohort()).or_default();
        }
        for (capture, label) in &replay.targets {
            let scope = scopes.entry(capture.cohort()).or_default();
            let measured = match label {
                Ok(value) => value,
                Err(reason) => {
                    *scope.excluded.entry(*reason).or_default() += 1;
                    continue;
                }
            };
            let samples = replay
                .peers(&self.benchmark.manifest, capture)
                .filter_map(Training::sample);
            let (candidate, ladder) = capture
                .input
                .as_ref()
                .map(|input| model::predict(input, samples))
                .unwrap_or((Err(Abstention::MissingInput), None));
            let candidate = match candidate {
                Ok(interval) => Some(interval),
                Err(reason) => {
                    *scope.abstentions.entry(reason).or_default() += 1;
                    None
                }
            };
            if let Some((tier, _)) = ladder {
                *scope.tiers.entry(tier).or_default() += 1;
            }
            scope.rows.push(Row {
                work: capture.work.clone(),
                measured: measured.value as f64,
                post_search: measured.reference.map(|point| point as f64),
                candidate: candidate.map(|[lower, point, upper]| Prediction {
                    lower,
                    point,
                    upper,
                }),
                comparator: ladder.map(|(_, point)| point),
                tier: ladder.map(|(tier, _)| tier),
            });
        }
        scopes
            .into_iter()
            .map(|((executor, tools), scope)| {
                Ok(Summary {
                    executor,
                    tools,
                    excluded: scope.excluded,
                    abstentions: scope.abstentions,
                    ladder_rows: scope.tiers,
                    absence_only_size_coverage: (self.benchmark.target == Target::OutputBytes
                        && !scope.rows.is_empty())
                    .then_some(0.0),
                    metrics: score::score(&scope.rows, SEED)?,
                })
            })
            .collect()
    }
}

fn main() -> Result<(), String> {
    cli::run(
        &std::env::args_os().skip(1).collect::<Vec<_>>(),
        std::io::stdout().lock(),
    )
}

#[cfg(test)]
mod tests;

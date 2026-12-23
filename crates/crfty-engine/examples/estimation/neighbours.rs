//! Nearest-work size candidates that need evidence the pre-search model never sees.
//!
//! The rule and its constants are preregistered. Tuning them on scored outcomes
//! would turn the comparison into a fit.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{Replay, ReplayPlan, SEED, Target, Training, manifest::Capture, model, score};
use score::{Prediction, Row};

const NEIGHBOURS: usize = 11;
const MIN_WORKS: usize = 22;

/// Validation works whose outcomes under the pilot's shorter profile are known.
const PILOT_VALIDATION: [&str; 4] = [
    "ytugc-Animation_2160P-6f3b",
    "ytugc-Gaming_2160P-2b92",
    "ytugc-HowTo_1080P-03fd",
    "ytugc-Lecture_1080P-1969",
];

/// What a finished search and its window revealed about one capture.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Evidence {
    id: String,
    trial: Option<Trial>,
    window: Option<Window>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Trial {
    crf: f64,
    predicted_percent: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    si_mean: f64,
    mafd_mean: f64,
}

impl Evidence {
    fn trial(&self) -> Option<[f64; 2]> {
        let trial = self.trial.as_ref()?;
        Some([trial.crf, trial.predicted_percent])
    }

    fn content(&self) -> Option<[f64; 2]> {
        let window = self.window.as_ref()?;
        Some([window.si_mean, window.mafd_mean])
    }

    fn trial_and_content(&self) -> Option<[f64; 4]> {
        let [crf, percent] = self.trial()?;
        let [si, mafd] = self.content()?;
        Some([crf, percent, si, mafd])
    }

    fn is_finite(&self) -> bool {
        let values = self.trial().into_iter().chain(self.content());
        values.flatten().all(f64::is_finite)
    }
}

#[derive(Serialize)]
pub(super) struct Report<'a> {
    evidence_blake2b_256: String,
    scopes: Vec<Scope<'a>>,
}

#[derive(Serialize)]
struct Scope<'a> {
    executor: &'a str,
    tools: &'a str,
    comparisons: Vec<Comparison>,
    predictions: Vec<Predictions<'a>>,
}

#[derive(Serialize)]
struct Comparison {
    works: &'static str,
    candidate: &'static str,
    comparator: &'static str,
    metrics: score::Report,
}

/// Every labeled target, so that individual misses stay visible beside medians.
#[derive(Serialize)]
struct Predictions<'a> {
    id: &'a str,
    #[serde(skip)]
    capture: &'a Capture,
    measured: f64,
    projection: Option<f64>,
    ladder: Option<f64>,
    trial_neighbours: Option<[f64; 3]>,
    trial_and_content_neighbours: Option<[f64; 3]>,
    content_neighbours: Option<[f64; 3]>,
}

type Candidate = fn(&Predictions<'_>) -> Option<[f64; 3]>;
type Comparator = fn(&Predictions<'_>) -> Option<f64>;
type Included = fn(&Capture) -> bool;

const COMPARISONS: [(&str, Candidate, &str, Comparator); 4] = [
    (
        "trial_neighbours",
        |row| row.trial_neighbours,
        "projection",
        |row| row.projection,
    ),
    (
        "trial_and_content_neighbours",
        |row| row.trial_and_content_neighbours,
        "projection",
        |row| row.projection,
    ),
    (
        "trial_and_content_neighbours",
        |row| row.trial_and_content_neighbours,
        "trial_neighbours",
        |row| row.trial_neighbours.map(|[_, point, _]| point),
    ),
    (
        "content_neighbours",
        |row| row.content_neighbours,
        "ladder",
        |row| row.ladder,
    ),
];

const SUBSETS: [(&str, Included); 4] = [
    ("all", |_| true),
    ("without_pilot", |capture| {
        !PILOT_VALIDATION.contains(&capture.work.as_str())
    }),
    ("1080p", |capture| capture.work.contains("_1080P-")),
    ("2160p", |capture| capture.work.contains("_2160P-")),
];

pub(super) fn compare<'a>(
    plan: &ReplayPlan<'a>,
    replay: &Replay<'a>,
    evidence: Vec<Evidence>,
    digest: String,
) -> Result<Report<'a>, String> {
    if plan.benchmark.target != Target::OutputBytes {
        return Err("neighbours predict output bytes only".into());
    }
    let evidence = index(plan, evidence)?;
    let mut scopes = BTreeMap::<_, Vec<Predictions<'a>>>::new();
    for (capture, label) in &replay.targets {
        let rows = scopes.entry(capture.cohort()).or_default();
        if let Ok(outcome) = label {
            let peers: Vec<_> = replay
                .peers(&plan.benchmark.manifest, capture)
                .filter(|peer| comparable(capture, peer.capture))
                .collect();
            let input = capture.input.as_ref();
            let projection = outcome.reference.map(|bytes| bytes as f64);
            let neighbourhood = Neighbourhood {
                capture,
                peers: &peers,
                evidence: &evidence,
            };
            let corrected = |ratios: Option<[f64; 3]>| {
                let projection = projection?;
                Some(ratios?.map(|ratio| projection * ratio))
            };
            rows.push(Predictions {
                id: &capture.id,
                capture,
                measured: outcome.value as f64,
                projection,
                ladder: input.and_then(|input| {
                    let samples = replay
                        .peers(&plan.benchmark.manifest, capture)
                        .filter_map(Training::sample);
                    model::predict(input, samples).1.map(|(_, point)| point)
                }),
                trial_neighbours: corrected(
                    neighbourhood.ratios(Evidence::trial, projection_ratio),
                ),
                trial_and_content_neighbours: corrected(
                    neighbourhood.ratios(Evidence::trial_and_content, projection_ratio),
                ),
                content_neighbours: input.and_then(|input| {
                    neighbourhood
                        .ratios(Evidence::content, stream_ratio)
                        .map(|ratios| ratios.map(|ratio| input.apply(ratio)))
                }),
            });
        }
    }
    let scopes = scopes
        .into_iter()
        .map(|((executor, tools), predictions)| {
            Ok(Scope {
                executor,
                tools,
                comparisons: comparisons(&predictions)?,
                predictions,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Report {
        evidence_blake2b_256: digest,
        scopes,
    })
}

/// Requires evidence for exactly the captures being replayed, so another
/// partition's rows cannot slip in and a missing row cannot pass as an abstention.
fn index<'a>(
    plan: &ReplayPlan<'a>,
    evidence: Vec<Evidence>,
) -> Result<BTreeMap<&'a str, Evidence>, String> {
    let mut supplied = BTreeMap::new();
    for row in evidence {
        if !row.is_finite() {
            return Err("neighbour evidence must be finite".into());
        }
        if supplied.insert(row.id.clone(), row).is_some() {
            return Err("duplicate neighbour evidence".into());
        }
    }
    let mut works = BTreeSet::new();
    let mut evidence = BTreeMap::new();
    for (capture, _) in plan.captures() {
        if !works.insert((capture.cohort(), &capture.work)) {
            return Err("neighbours need one capture per work and group".into());
        }
        let row = supplied
            .remove(&capture.id)
            .ok_or("missing neighbour evidence")?;
        evidence.insert(capture.id.as_str(), row);
    }
    if !supplied.is_empty() {
        return Err("neighbour evidence outside the requested partitions".into());
    }
    Ok(evidence)
}

fn comparisons(predictions: &[Predictions<'_>]) -> Result<Vec<Comparison>, String> {
    let mut comparisons = Vec::with_capacity(SUBSETS.len() * COMPARISONS.len());
    for (works, included) in SUBSETS {
        for (candidate, predict, comparator, reference) in COMPARISONS {
            let rows: Vec<_> = predictions
                .iter()
                .filter(|row| included(row.capture))
                .map(|row| Row {
                    work: row.capture.work.clone(),
                    measured: row.measured,
                    post_search: None,
                    candidate: predict(row).map(|[lower, point, upper]| Prediction {
                        lower,
                        point,
                        upper,
                    }),
                    comparator: reference(row),
                    tier: None,
                })
                .collect();
            comparisons.push(Comparison {
                works,
                candidate,
                comparator,
                metrics: score::score(&rows, SEED)?,
            });
        }
    }
    Ok(comparisons)
}

fn comparable(target: &Capture, peer: &Capture) -> bool {
    match (&target.input, &peer.input) {
        (Some(target), Some(peer)) => target.codec == peer.codec && target.shares_scale(peer),
        _ => false,
    }
}

fn projection_ratio(peer: &Training<'_>) -> Option<f64> {
    Some(peer.outcome.value as f64 / peer.outcome.reference? as f64)
}

fn stream_ratio(peer: &Training<'_>) -> Option<f64> {
    Some(peer.numerator as f64 / peer.capture.input.as_ref()?.basis as f64)
}

struct Neighbourhood<'r, 'a> {
    capture: &'a Capture,
    /// Eligible training rows, newest first.
    peers: &'r [&'r Training<'a>],
    evidence: &'r BTreeMap<&'a str, Evidence>,
}

impl Neighbourhood<'_, '_> {
    fn ratios<const N: usize>(
        &self,
        coordinates: impl Fn(&Evidence) -> Option<[f64; N]>,
        ratio: impl Fn(&Training<'_>) -> Option<f64>,
    ) -> Option<[f64; 3]> {
        let coordinates = |capture: &Capture| coordinates(self.evidence.get(capture.id.as_str())?);
        let target = coordinates(self.capture)?;
        let works: Vec<_> = self
            .peers
            .iter()
            .rev()
            .filter_map(|peer| Some((coordinates(peer.capture)?, ratio(peer)?)))
            .collect();
        nearest(&target, &works)
    }
}

/// The smallest, median and largest ratio among the works closest in rank.
/// A new value from the same distribution falls between the extremes of eleven
/// with probability 10/12, close to the nominal 80% interval.
fn nearest<const N: usize>(target: &[f64; N], works: &[([f64; N], f64)]) -> Option<[f64; 3]> {
    if works.len() < MIN_WORKS {
        return None;
    }
    let mut ranked: Vec<_> = works
        .iter()
        .map(|(coordinates, ratio)| (distance(target, coordinates, works), *ratio))
        .collect();
    // A stable sort leaves equally close works in capture order.
    ranked.sort_by_key(|(distance, _)| *distance);
    let mut ratios: Vec<_> = ranked
        .into_iter()
        .take(NEIGHBOURS)
        .map(|(_, ratio)| ratio)
        .collect();
    ratios.sort_unstable_by(f64::total_cmp);
    Some([
        *ratios.first()?,
        *ratios.get(NEIGHBOURS / 2)?,
        *ratios.last()?,
    ])
}

fn distance<const N: usize>(left: &[f64; N], right: &[f64; N], works: &[([f64; N], f64)]) -> usize {
    left.iter()
        .zip(right)
        .enumerate()
        .map(|(axis, (left, right))| {
            let rank = |value: &f64| doubled_rank(value, works, axis);
            rank(left).abs_diff(rank(right))
        })
        .sum()
}

/// Twice the number of works below the value, plus the number of ties. Integers
/// keep equal distances equal.
fn doubled_rank<const N: usize>(value: &f64, works: &[([f64; N], f64)], axis: usize) -> usize {
    works
        .iter()
        .filter_map(|(coordinates, _)| coordinates.get(axis))
        .map(|other| usize::from(other < value) + usize::from(other <= value))
        .sum()
}

#[cfg(test)]
mod tests;

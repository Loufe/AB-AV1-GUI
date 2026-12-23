//! Offline scoring within one preregistered target and execution cohort.

mod bootstrap;
mod quantile;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use serde::Serialize;

use self::quantile::Distribution;
use crate::{model::Tier, weights::Sum};

pub(super) struct Row {
    pub(super) work: String,
    pub(super) measured: f64,
    pub(super) post_search: Option<f64>,
    pub(super) candidate: Option<Prediction>,
    pub(super) comparator: Option<f64>,
    /// The ladder tier behind the comparator, when the ladder supplied it.
    pub(super) tier: Option<Tier>,
}

pub(super) struct Prediction {
    pub(super) lower: f64,
    pub(super) point: f64,
    pub(super) upper: f64,
}

#[derive(Serialize)]
pub(super) struct Report {
    seed: u64,
    labeled: Counts,
    candidate: CandidateMetrics,
    comparator: ModelMetrics,
    post_search: Option<ModelMetrics>,
    ladder_coverage: BTreeMap<Tier, Option<f64>>,
    overlap: Overlap,
    improvement: Option<Improvement>,
    gates: Gates,
}

#[derive(Serialize)]
struct Counts {
    works: usize,
    rows: usize,
}

impl Counts {
    fn of<T>(groups: &[&[T]]) -> Self {
        Self {
            works: groups.len(),
            rows: groups.iter().map(|group| group.len()).sum(),
        }
    }
}

#[derive(Serialize)]
struct CandidateMetrics {
    #[serde(flatten)]
    model: ModelMetrics,
    calibration: Option<Calibration>,
}

#[derive(Serialize)]
struct ModelMetrics {
    returned: Counts,
    weighted_coverage: Option<f64>,
    error: Option<ErrorMetrics>,
}

#[derive(Serialize)]
struct ErrorMetrics {
    median_absolute_log_error: f64,
    p90_absolute_log_error: f64,
    median_signed_log_error: f64,
}

#[derive(Serialize)]
struct Calibration {
    observed_interval_coverage: f64,
    median_interval_width_ratio: f64,
}

#[derive(Serialize)]
struct Overlap {
    #[serde(flatten)]
    counts: Counts,
    candidate: Option<ErrorMetrics>,
    comparator: Option<ErrorMetrics>,
}

#[derive(Serialize)]
struct Improvement {
    candidate_to_comparator_median_ratio: Option<f64>,
    median_absolute_log_error_difference: f64,
    bootstrap_interval_95: [f64; 2],
}

#[derive(Serialize)]
struct Gates {
    support: bool,
    coverage: bool,
    point_error: bool,
    directional_bias: bool,
    calibration: bool,
    improvement: bool,
    all_pass: bool,
}

#[derive(Default)]
struct Work {
    labeled: usize,
    candidate: Vec<Returned>,
    comparator: Vec<f64>,
    post_search: Vec<f64>,
    tiers: BTreeMap<Tier, usize>,
    overlap: Vec<Pair>,
}

struct Returned {
    error: f64,
    contains_measured: bool,
    width_ratio: f64,
}

struct Pair {
    candidate: f64,
    comparator: f64,
}

pub(super) fn score(rows: &[Row], seed: u64) -> Result<Report, String> {
    let mut works = BTreeMap::<&str, Work>::new();
    for (index, row) in rows.iter().enumerate() {
        let (candidate, comparator) =
            score_row(row).map_err(|reason| format!("scoring row {}: {reason}", index + 1))?;
        let work = works.entry(&row.work).or_default();
        work.labeled += 1;
        if let Some(point) = row.post_search {
            work.post_search.push(log_error(point, row.measured));
        }
        if let Some(tier) = row.tier {
            *work.tiers.entry(tier).or_default() += 1;
        }
        if let (Some(candidate), Some(comparator)) = (&candidate, comparator) {
            work.overlap.push(Pair {
                candidate: candidate.error,
                comparator,
            });
        }
        work.candidate.extend(candidate);
        work.comparator.extend(comparator);
    }

    let labeled = Counts {
        works: works.len(),
        rows: rows.len(),
    };
    let candidate_groups = represented(works.values().map(|work| work.candidate.as_slice()));

    let overlap_groups = represented(works.values().map(|work| work.overlap.as_slice()));

    let candidate = CandidateMetrics {
        model: ModelMetrics {
            returned: Counts::of(&candidate_groups),
            weighted_coverage: mean_over_works(
                works
                    .values()
                    .map(|work| fraction(work.candidate.len(), work.labeled)),
                labeled.works,
            ),
            error: ErrorMetrics::of(&candidate_groups, |row| row.error),
        },
        calibration: calibration(&candidate_groups),
    };
    let points = |values: fn(&Work) -> &[f64]| {
        let groups = represented(works.values().map(values));
        ModelMetrics {
            returned: Counts::of(&groups),
            weighted_coverage: mean_over_works(
                works
                    .values()
                    .map(|work| fraction(values(work).len(), work.labeled)),
                labeled.works,
            ),
            error: ErrorMetrics::of(&groups, |error| *error),
        }
    };
    let comparator = points(|work| &work.comparator);
    let post_search = works
        .values()
        .any(|work| !work.post_search.is_empty())
        .then(|| points(|work| &work.post_search));
    let overlap_candidate = Distribution::new(&overlap_groups, |row| row.candidate.abs());
    let overlap_comparator = Distribution::new(&overlap_groups, |row| row.comparator.abs());
    let overlap = Overlap {
        counts: Counts::of(&overlap_groups),
        candidate: ErrorMetrics::from_absolute(&overlap_groups, &overlap_candidate, |row| {
            row.candidate
        }),
        comparator: ErrorMetrics::from_absolute(&overlap_groups, &overlap_comparator, |row| {
            row.comparator
        }),
    };
    let improvement = improvement(&overlap, &overlap_candidate, &overlap_comparator, seed);
    let gates = Gates::for_metrics(&labeled, &candidate, &overlap, improvement.as_ref());

    let ladder_coverage = [Tier::CodecResolution, Tier::Codec, Tier::Global]
        .into_iter()
        .filter(|tier| works.values().any(|work| work.tiers.contains_key(tier)))
        .map(|tier| {
            let coverage = mean_over_works(
                works.values().map(|work| {
                    fraction(
                        work.tiers.get(&tier).copied().unwrap_or_default(),
                        work.labeled,
                    )
                }),
                labeled.works,
            );
            (tier, coverage)
        })
        .collect();
    Ok(Report {
        ladder_coverage,
        post_search,
        seed,
        labeled,
        candidate,
        comparator,
        overlap,
        improvement,
        gates,
    })
}

fn score_row(row: &Row) -> Result<(Option<Returned>, Option<f64>), &'static str> {
    if row.work.trim().is_empty() {
        return Err("source work ID must be nonempty");
    }
    if !positive(row.measured) {
        return Err("measured value must be positive and finite");
    }
    if row.comparator.is_some_and(|point| !positive(point)) {
        return Err("comparator point must be positive and finite");
    }
    let candidate = row
        .candidate
        .as_ref()
        .map(|prediction| {
            if ![prediction.lower, prediction.point, prediction.upper]
                .into_iter()
                .all(positive)
                || prediction.lower > prediction.point
                || prediction.point > prediction.upper
            {
                return Err("candidate interval and point must be positive, finite, and ordered");
            }
            let width_ratio = prediction.upper / prediction.lower;
            if !width_ratio.is_finite() {
                return Err("candidate interval width ratio must be finite");
            }
            Ok(Returned {
                error: log_error(prediction.point, row.measured),
                contains_measured: (prediction.lower..=prediction.upper).contains(&row.measured),
                width_ratio,
            })
        })
        .transpose()?;
    Ok((
        candidate,
        row.comparator.map(|point| log_error(point, row.measured)),
    ))
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn log_error(predicted: f64, measured: f64) -> f64 {
    let ratio = predicted / measured;
    if (0.5..=2.0).contains(&ratio) {
        ((predicted - measured) / measured).ln_1p()
    } else if ratio.is_normal() {
        ratio.ln()
    } else {
        predicted.ln() - measured.ln()
    }
}

fn represented<'a, T: 'a>(groups: impl Iterator<Item = &'a [T]>) -> Vec<&'a [T]> {
    groups.filter(|group| !group.is_empty()).collect()
}

fn fraction(numerator: usize, denominator: usize) -> f64 {
    numerator as f64 / denominator as f64
}

fn mean_over_works(fractions: impl Iterator<Item = f64>, works: usize) -> Option<f64> {
    if works == 0 {
        return None;
    }
    let mut sum = Sum::default();
    for value in fractions {
        sum.add(value);
    }
    Some(sum.total() / works as f64)
}

impl ErrorMetrics {
    fn of<T>(groups: &[&[T]], error: impl Fn(&T) -> f64) -> Option<Self> {
        Self::from_absolute(
            groups,
            &Distribution::new(groups, |row| error(row).abs()),
            error,
        )
    }

    fn from_absolute<T>(
        groups: &[&[T]],
        absolute: &Distribution,
        error: impl Fn(&T) -> f64,
    ) -> Option<Self> {
        Some(Self {
            median_absolute_log_error: absolute.quantile(0.5)?,
            p90_absolute_log_error: absolute.quantile(0.9)?,
            median_signed_log_error: Distribution::new(groups, error).quantile(0.5)?,
        })
    }
}

fn calibration(groups: &[&[Returned]]) -> Option<Calibration> {
    let coverage = groups.iter().map(|group| {
        fraction(
            group.iter().filter(|row| row.contains_measured).count(),
            group.len(),
        )
    });
    Some(Calibration {
        observed_interval_coverage: mean_over_works(coverage, groups.len())?,
        median_interval_width_ratio: Distribution::new(groups, |row| row.width_ratio)
            .quantile(0.5)?,
    })
}

fn improvement(
    overlap: &Overlap,
    candidate: &Distribution,
    comparator: &Distribution,
    seed: u64,
) -> Option<Improvement> {
    let candidate_median = overlap.candidate.as_ref()?.median_absolute_log_error;
    let comparator_median = overlap.comparator.as_ref()?.median_absolute_log_error;
    Some(Improvement {
        candidate_to_comparator_median_ratio: (comparator_median > 0.0)
            .then(|| candidate_median / comparator_median),
        median_absolute_log_error_difference: candidate_median - comparator_median,
        bootstrap_interval_95: bootstrap::paired_interval(candidate, comparator, seed)?,
    })
}

impl Gates {
    fn for_metrics(
        labeled: &Counts,
        candidate: &CandidateMetrics,
        overlap: &Overlap,
        improvement_metrics: Option<&Improvement>,
    ) -> Self {
        let support =
            super::audit::Support::shortfall(labeled.works, overlap.counts.works).is_zero();
        let coverage = candidate
            .model
            .weighted_coverage
            .is_some_and(|rate| rate >= 0.75);
        let point_error = candidate.model.error.as_ref().is_some_and(|error| {
            error.median_absolute_log_error <= 1.25_f64.ln()
                && error.p90_absolute_log_error <= 2.0_f64.ln()
        });
        let directional_bias = candidate
            .model
            .error
            .as_ref()
            .is_some_and(|error| error.median_signed_log_error.abs() <= 1.10_f64.ln());
        let calibration = candidate
            .calibration
            .as_ref()
            .is_some_and(|value| (0.70..=0.90).contains(&value.observed_interval_coverage));
        let improvement = improvement_metrics.is_some_and(|value| {
            value
                .candidate_to_comparator_median_ratio
                .is_some_and(|ratio| ratio <= 0.90)
                && value
                    .bootstrap_interval_95
                    .last()
                    .is_some_and(|upper| *upper < 0.0)
        });
        Self {
            support,
            coverage,
            point_error,
            directional_bias,
            calibration,
            improvement,
            all_pass: support
                && coverage
                && point_error
                && directional_bias
                && calibration
                && improvement,
        }
    }
}

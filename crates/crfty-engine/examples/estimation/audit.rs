//! Counts stage captures before opening measured outcomes.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use super::{Capture, ManifestFile, Split, Target, split};

mod pairs;

const MINIMUM: Support = Support {
    labeled_works: 40,
    overlap_works: 30,
};

#[derive(Serialize)]
struct Report<'a> {
    evidence: &'static str,
    holdout_support_minimum: Support,
    benchmarks: Vec<BenchmarkReport<'a>>,
    matched_inputs: Vec<pairs::Pair<'a>>,
}

#[derive(Serialize)]
pub(super) struct Support {
    labeled_works: usize,
    overlap_works: usize,
}

impl Support {
    pub(super) fn shortfall(labeled: usize, overlap: usize) -> Self {
        Self {
            labeled_works: MINIMUM.labeled_works.saturating_sub(labeled),
            overlap_works: MINIMUM.overlap_works.saturating_sub(overlap),
        }
    }

    pub(super) fn is_zero(&self) -> bool {
        self.labeled_works == 0 && self.overlap_works == 0
    }
}

#[derive(Serialize)]
struct BenchmarkReport<'a> {
    revision: &'a str,
    manifest_blake2b_256: &'a str,
    profile: &'a str,
    target: Target,
    scopes: Vec<Scope<'a>>,
}

#[derive(Serialize)]
struct Scope<'a> {
    executor: &'a str,
    tools: &'a str,
    train: Counts,
    validation: Counts,
    holdout: Counts,
    holdout_shortfall: Support,
    meets_holdout_capture_minimum: bool,
}

#[derive(Serialize)]
struct Counts {
    works: usize,
    content_keys: usize,
    rows: usize,
    rows_with_inputs: usize,
    works_with_inputs: usize,
}

#[derive(Default)]
struct Captures<'a> {
    works: HashSet<&'a str>,
    keys: HashSet<&'a str>,
    rows: usize,
    rows_with_inputs: usize,
    works_with_inputs: HashSet<&'a str>,
}

impl<'a> Captures<'a> {
    fn add(&mut self, capture: &'a Capture) {
        self.works.insert(&capture.work);
        self.keys.insert(&capture.key);
        self.rows += 1;
        if capture.input.is_some() {
            self.rows_with_inputs += 1;
            self.works_with_inputs.insert(&capture.work);
        }
    }

    fn counts(&self) -> Counts {
        Counts {
            works: self.works.len(),
            content_keys: self.keys.len(),
            rows: self.rows,
            rows_with_inputs: self.rows_with_inputs,
            works_with_inputs: self.works_with_inputs.len(),
        }
    }
}

pub(super) fn audit(benchmarks: &[ManifestFile]) -> Result<impl Serialize + '_, String> {
    if benchmarks.is_empty() {
        return Err("provide at least one manifest".into());
    }
    let mut content_works = HashMap::<&str, (&str, usize)>::new();
    let mut reports = Vec::new();
    let mut groups = Vec::new();
    for (index, ManifestFile { benchmark, digest }) in benchmarks.iter().enumerate() {
        let number = index + 1;
        benchmark
            .validate()
            .map_err(|reason| format!("manifest {number}: {reason}"))?;
        let mut cohorts = BTreeMap::new();
        for capture in &benchmark.manifest.captures {
            let (work, previous) = *content_works
                .entry(&capture.key)
                .or_insert((&capture.work, number));
            if work != capture.work {
                return Err(format!(
                    "manifests {previous} and {number} assign the same content key to different source works"
                ));
            }
            let (executor, tools) = capture.cohort();
            let (partitions, group) = cohorts.entry((executor, tools)).or_insert_with(|| {
                (
                    BTreeMap::<_, Captures<'_>>::new(),
                    pairs::Group::new(number, benchmark, executor, tools),
                )
            });
            partitions
                .entry(split(&capture.work))
                .or_default()
                .add(capture);
            group.add(capture);
        }
        let scopes = cohorts
            .into_iter()
            .map(|((executor, tools), (mut partitions, group))| {
                groups.push(group);
                let mut counts = |group| partitions.remove(&group).unwrap_or_default().counts();
                let holdout = counts(Split::Holdout);
                // Qualifying labels and overlapping predictions can only reduce these bounds.
                let holdout_shortfall =
                    Support::shortfall(holdout.works, holdout.works_with_inputs);
                Scope {
                    executor,
                    tools,
                    train: counts(Split::Train),
                    validation: counts(Split::Validation),
                    holdout,
                    meets_holdout_capture_minimum: holdout_shortfall.is_zero(),
                    holdout_shortfall,
                }
            })
            .collect();
        reports.push(BenchmarkReport {
            revision: &benchmark.manifest.revision,
            manifest_blake2b_256: digest,
            profile: &benchmark.profile,
            target: benchmark.target,
            scopes,
        });
    }

    Ok(Report {
        evidence: "manifest_only",
        holdout_support_minimum: MINIMUM,
        benchmarks: reports,
        matched_inputs: pairs::compare(&groups),
    })
}

#[cfg(test)]
mod tests;

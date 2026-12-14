//! Counts stage captures before opening measured outcomes.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;

use super::{Capture, ManifestFile, Split, Target, split};

pub(super) const MIN_LABELED_WORKS: usize = 40;
pub(super) const MIN_OVERLAP_WORKS: usize = 30;

#[derive(Serialize)]
struct Report<'a> {
    evidence: &'static str,
    holdout_support_minimum: SupportMinimum,
    benchmarks: Vec<BenchmarkReport<'a>>,
}

#[derive(Serialize)]
struct SupportMinimum {
    labeled_works: usize,
    overlap_works: usize,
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
    for (index, ManifestFile { benchmark, digest }) in benchmarks.iter().enumerate() {
        let number = index + 1;
        benchmark
            .validate()
            .map_err(|reason| format!("manifest {number}: {reason}"))?;
        let mut cohorts = BTreeMap::<_, BTreeMap<Split, Captures<'_>>>::new();
        for capture in &benchmark.manifest.captures {
            let (work, previous) = *content_works
                .entry(&capture.key)
                .or_insert((&capture.work, number));
            if work != capture.work {
                return Err(format!(
                    "manifests {previous} and {number} assign the same content key to different source works"
                ));
            }
            cohorts
                .entry(capture.cohort())
                .or_default()
                .entry(split(&capture.work))
                .or_default()
                .add(capture);
        }
        let scopes = cohorts
            .into_iter()
            .map(|((executor, tools), mut partitions)| {
                let mut counts = |group| partitions.remove(&group).unwrap_or_default().counts();
                let holdout = counts(Split::Holdout);
                // Qualifying labels and overlapping predictions can only reduce these bounds.
                let meets_holdout_capture_minimum = holdout.works >= MIN_LABELED_WORKS
                    && holdout.works_with_inputs >= MIN_OVERLAP_WORKS;
                Scope {
                    executor,
                    tools,
                    train: counts(Split::Train),
                    validation: counts(Split::Validation),
                    holdout,
                    meets_holdout_capture_minimum,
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
        holdout_support_minimum: SupportMinimum {
            labeled_works: MIN_LABELED_WORKS,
            overlap_works: MIN_OVERLAP_WORKS,
        },
        benchmarks: reports,
    })
}

#[cfg(test)]
mod tests;

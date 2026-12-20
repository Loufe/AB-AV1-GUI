//! Match pre-search inputs across independent execution groups, without outcomes.

use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::{Benchmark, Capture, Split, Target, model::Input, split};

#[derive(Clone, Copy, Serialize)]
struct Scope<'a> {
    manifest: usize,
    executor: &'a str,
    tools: &'a str,
}

pub(super) struct Group<'a> {
    scope: Scope<'a>,
    target: Target,
    profile: &'a str,
    inputs: HashMap<(&'a str, &'a str), Evidence<'a>>,
}

#[derive(Default)]
enum Evidence<'a> {
    #[default]
    Missing,
    Complete(&'a Input),
    Conflict,
}

#[derive(Serialize)]
pub(super) struct Pair<'a> {
    left: Scope<'a>,
    right: Scope<'a>,
    train: Counts,
    validation: Counts,
    holdout: Counts,
}

#[derive(Serialize)]
struct Counts {
    works: usize,
    content_keys: usize,
    missing_input_keys: usize,
    conflicting_input_keys: usize,
}

#[derive(Default)]
struct Comparison<'a> {
    works: HashSet<&'a str>,
    matches: usize,
    missing: usize,
    conflicts: usize,
}

impl Comparison<'_> {
    fn counts(self) -> Counts {
        Counts {
            works: self.works.len(),
            content_keys: self.matches,
            missing_input_keys: self.missing,
            conflicting_input_keys: self.conflicts,
        }
    }
}

impl<'a> Group<'a> {
    pub(super) fn new(
        manifest: usize,
        benchmark: &'a Benchmark,
        executor: &'a str,
        tools: &'a str,
    ) -> Self {
        Self {
            scope: Scope {
                manifest,
                executor,
                tools,
            },
            target: benchmark.target,
            profile: &benchmark.profile,
            inputs: HashMap::new(),
        }
    }

    pub(super) fn add(&mut self, capture: &'a Capture) {
        let evidence = self
            .inputs
            .entry((&capture.work, &capture.key))
            .or_default();
        if let Some(input) = &capture.input {
            // A later matching repeat cannot undo a disagreement.
            match evidence {
                Evidence::Missing => *evidence = Evidence::Complete(input),
                Evidence::Complete(previous) if *previous != input => {
                    *evidence = Evidence::Conflict
                }
                _ => {}
            }
        }
    }

    fn compare(&self, other: &Self) -> Option<Pair<'a>> {
        if self.target != other.target
            || self.profile != other.profile
            || (self.scope.executor == other.scope.executor
                && self.scope.tools == other.scope.tools)
        {
            return None;
        }
        let mut train = Comparison::default();
        let mut validation = Comparison::default();
        let mut holdout = Comparison::default();
        for (&(work, key), left) in &self.inputs {
            let Some(right) = other.inputs.get(&(work, key)) else {
                continue;
            };
            let group = match split(work) {
                Split::Train => &mut train,
                Split::Validation => &mut validation,
                Split::Holdout => &mut holdout,
            };
            match (left, right) {
                (Evidence::Missing, _) | (_, Evidence::Missing) => group.missing += 1,
                (Evidence::Complete(a), Evidence::Complete(b)) if a == b => {
                    group.works.insert(work);
                    group.matches += 1;
                }
                _ => group.conflicts += 1,
            }
        }
        Some(Pair {
            left: self.scope,
            right: other.scope,
            train: train.counts(),
            validation: validation.counts(),
            holdout: holdout.counts(),
        })
    }
}

pub(super) fn compare<'a>(mut groups: &[Group<'a>]) -> Vec<Pair<'a>> {
    let mut pairs = Vec::new();
    while let Some((left, rest)) = groups.split_first() {
        pairs.extend(rest.iter().filter_map(|right| left.compare(right)));
        groups = rest;
    }
    pairs
}

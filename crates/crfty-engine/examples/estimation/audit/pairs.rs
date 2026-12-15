//! Match pre-search inputs across independent execution groups, without outcomes.

use std::collections::HashSet;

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
    inputs: HashSet<(&'a str, &'a str, &'a Input)>,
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
}

#[derive(Default)]
struct Matched<'a> {
    works: HashSet<&'a str>,
    keys: HashSet<&'a str>,
}

impl Matched<'_> {
    fn counts(self) -> Counts {
        Counts {
            works: self.works.len(),
            content_keys: self.keys.len(),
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
            inputs: HashSet::new(),
        }
    }

    pub(super) fn add(&mut self, capture: &'a Capture) {
        if let Some(input) = &capture.input {
            self.inputs.insert((&capture.work, &capture.key, input));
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
        let mut train = Matched::default();
        let mut validation = Matched::default();
        let mut holdout = Matched::default();
        for &(work, key, _) in self.inputs.intersection(&other.inputs) {
            let matched = match split(work) {
                Split::Train => &mut train,
                Split::Validation => &mut validation,
                Split::Holdout => &mut holdout,
            };
            matched.works.insert(work);
            matched.keys.insert(key);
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

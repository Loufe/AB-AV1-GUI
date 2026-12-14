//! Each represented source work contributes one unit of weight.

pub(super) struct Distribution {
    sorted: Vec<Value>,
    works: usize,
}

struct Value {
    value: f64,
    work: usize,
    weight: f64,
}

impl Distribution {
    pub(super) fn new<T>(groups: &[&[T]], value: impl Fn(&T) -> f64) -> Self {
        let mut sorted = Vec::with_capacity(groups.iter().map(|group| group.len()).sum());
        for (work, group) in groups.iter().enumerate() {
            let weight = 1.0 / group.len() as f64;
            sorted.extend(group.iter().map(|row| Value {
                value: value(row),
                work,
                weight,
            }));
        }
        sorted.sort_unstable_by(|a, b| a.value.total_cmp(&b.value).then(a.work.cmp(&b.work)));
        Self {
            sorted,
            works: groups.len(),
        }
    }

    pub(super) fn works(&self) -> usize {
        self.works
    }

    pub(super) fn quantile(&self, fraction: f64) -> Option<f64> {
        self.reweighted_quantile(fraction, |_| 1)
    }

    pub(super) fn reweighted_quantile(
        &self,
        fraction: f64,
        copies: impl Fn(usize) -> usize,
    ) -> Option<f64> {
        // The bootstrap draws as many groups as the original sample. Leave room for
        // rounding in the reciprocal row weights at an exact cumulative-weight tie.
        let cutoff = (self.works as f64 * fraction).next_down().next_down();
        let mut cumulative = Sum::default();
        for value in &self.sorted {
            let copies = copies(value.work);
            if copies == 0 {
                continue;
            }
            cumulative.add(value.weight * copies as f64);
            if cumulative.total() >= cutoff {
                return Some(value.value);
            }
        }
        None
    }
}

#[derive(Default)]
pub(super) struct Sum {
    total: f64,
    correction: f64,
}

impl Sum {
    pub(super) fn add(&mut self, value: f64) {
        let adjusted = value - self.correction;
        let next = self.total + adjusted;
        self.correction = (next - self.total) - adjusted;
        self.total = next;
    }

    pub(super) fn total(&self) -> f64 {
        self.total
    }
}

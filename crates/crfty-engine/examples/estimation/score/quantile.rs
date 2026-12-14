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
        // Each resample has the original number of works, including repeats.
        crate::weights::quantile(
            self.sorted
                .iter()
                .map(|v| (v.value, v.weight * copies(v.work) as f64)),
            self.works as f64 * fraction,
        )
    }
}

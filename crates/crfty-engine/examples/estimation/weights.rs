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

// Allow for rounding at exact cumulative ties when a key or a work
// divides its weight across several rows.
pub(super) fn quantile(sorted: impl Iterator<Item = (f64, f64)>, threshold: f64) -> Option<f64> {
    let cutoff = threshold.next_down().next_down();
    let mut cumulative = Sum::default();
    for (value, weight) in sorted {
        if weight > 0.0 {
            cumulative.add(weight);
            if cumulative.total() >= cutoff {
                return Some(value);
            }
        }
    }
    None
}

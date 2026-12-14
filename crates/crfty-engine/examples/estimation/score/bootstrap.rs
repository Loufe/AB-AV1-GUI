//! Paired resampling changes only work multiplicities in the sorted distributions.

use super::quantile::Distribution;

const RESAMPLES: usize = 10_000;
const TAIL_SIZE: usize = RESAMPLES * 25 / 1000;

pub(super) fn paired_interval(
    candidate: &Distribution,
    comparator: &Distribution,
    seed: u64,
) -> Option<[f64; 2]> {
    let works = candidate.works();
    if works == 0 {
        return None;
    }
    let mut random = SplitMix64(seed);
    let mut multiplicities = vec![0; works];
    let mut differences = Vec::with_capacity(RESAMPLES);
    for _ in 0..RESAMPLES {
        multiplicities.fill(0);
        for _ in 0..works {
            *multiplicities.get_mut(random.index(works))? += 1;
        }
        let copies = |work| multiplicities.get(work).copied().unwrap_or_default();
        let candidate_median = candidate.reweighted_quantile(0.5, copies)?;
        let comparator_median = comparator.reweighted_quantile(0.5, copies)?;
        differences.push(candidate_median - comparator_median);
    }
    differences.sort_unstable_by(f64::total_cmp);
    // Inverse CDF ranks are one-based, including when a rank is an integer.
    Some([
        *differences.get(TAIL_SIZE - 1)?,
        *differences.get(RESAMPLES - TAIL_SIZE - 1)?,
    ])
}

// SplitMix64 keeps draws reproducible across platforms and supports every u64 seed.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut bits = self.0;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^ (bits >> 31)
    }

    fn index(&mut self, works: usize) -> usize {
        let bound = works as u64;
        let threshold = bound.wrapping_neg() % bound;
        loop {
            let bits = self.next();
            if bits >= threshold {
                return (bits % bound) as usize;
            }
        }
    }
}

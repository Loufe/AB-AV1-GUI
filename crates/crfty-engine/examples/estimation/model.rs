//! Native estimators for one pre-search target and compatible cohort.

use crate::weights::{Sum, quantile};
use std::collections::BTreeMap;

use crfty_core::VideoCodec;
use serde::{Deserialize, Serialize};

#[path = "../../../crfty-core/src/estimation/ladder.rs"]
mod ladder;

pub(super) use ladder::Tier;
use ladder::{GroupedRates, ResolutionBucket};

const DIFFERENT_CODEC_WEIGHT: f64 = 0.25;
const MIN_MATCHING_KEYS: usize = 5;
const MIN_EFFECTIVE_KEYS: f64 = 5.0;
const MAX_INTERVAL_RATIO: f64 = 4.0;

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub(super) codec: VideoCodec,
    pub(super) width: u32,
    pub(super) height: u32,
    /// Source duration in milliseconds or source video bytes.
    pub(super) basis: u64,
    /// Estimated carried bytes for size. Zero for timing.
    pub(super) carried: u64,
}

impl Input {
    fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    fn bucket(&self) -> Option<ResolutionBucket> {
        ResolutionBucket::from_dimensions(self.width, self.height)
    }

    /// Whether either frame has less than twice the pixels of the other.
    pub(super) fn shares_scale(&self, other: &Self) -> bool {
        resolution_weight(self.pixels(), other.pixels()) > 0.0
    }

    pub(super) fn apply(&self, ratio: f64) -> f64 {
        self.basis as f64 * ratio + self.carried as f64
    }
}

pub(super) struct Sample<'a> {
    pub(super) key: &'a str,
    pub(super) input: &'a Input,
    /// Measured phase milliseconds or measured output video bytes.
    pub(super) measured: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Abstention {
    MissingInput,
    InsufficientMatchingKeys,
    LowEffectiveSupport,
    WideInterval,
    UnavailableQuantile,
}

type Candidate = Result<[f64; 3], Abstention>;

/// The caller supplies qualified native observations with positive evidence
/// that were available at the target's pre-search capture.
pub(super) fn predict<'a>(
    target: &Input,
    samples: impl Iterator<Item = Sample<'a>>,
) -> (Candidate, Option<(Tier, f64)>) {
    let mut ladder = GroupedRates::default();
    let mut kernel = BTreeMap::<&str, KeyRates>::new();
    let target_pixels = target.pixels();
    for sample in samples {
        let ratio = sample.measured as f64 / sample.input.basis as f64;
        ladder.insert(&sample.input.codec, sample.input.bucket(), ratio);

        let same_codec = target.codec == sample.input.codec;
        let codec_weight = if same_codec {
            1.0
        } else {
            DIFFERENT_CODEC_WEIGHT
        };
        let weight = codec_weight * resolution_weight(target_pixels, sample.input.pixels());
        if weight > 0.0 {
            kernel
                .entry(sample.key)
                .or_default()
                .insert(WeightedRate { ratio, weight }, same_codec);
        }
    }
    let candidate = kernel_quantiles(&kernel).map(|ratios| ratios.map(|ratio| target.apply(ratio)));
    let comparator = ladder
        .estimate(&target.codec, target.bucket())
        .map(|(tier, ratio)| (tier, target.apply(ratio)));
    (candidate, comparator)
}

fn resolution_weight(left_pixels: u64, right_pixels: u64) -> f64 {
    let ratio = left_pixels.max(right_pixels) as f64 / left_pixels.min(right_pixels) as f64;
    (1.0 - ratio.log2()).max(0.0)
}

struct WeightedRate {
    ratio: f64,
    weight: f64,
}

#[derive(Default)]
struct KeyRates {
    rates: Vec<WeightedRate>,
    total_weight: Sum,
    largest_weight: f64,
    same_codec: bool,
}

impl KeyRates {
    fn insert(&mut self, rate: WeightedRate, same_codec: bool) {
        self.total_weight.add(rate.weight);
        self.largest_weight = self.largest_weight.max(rate.weight);
        self.same_codec |= same_codec;
        self.rates.push(rate);
    }

    fn capped_rates(&self) -> impl Iterator<Item = WeightedRate> {
        let scale = self.largest_weight / self.total_weight.total();
        self.rates.iter().map(move |rate| WeightedRate {
            ratio: rate.ratio,
            weight: rate.weight * scale,
        })
    }
}

fn kernel_quantiles(kernel: &BTreeMap<&str, KeyRates>) -> Candidate {
    let keys = kernel.values();
    if keys.clone().filter(|rates| rates.same_codec).count() < MIN_MATCHING_KEYS {
        return Err(Abstention::InsufficientMatchingKeys);
    }
    // A key's cap is exactly its largest individual weight. Scaling every
    // cap by the same factor leaves effective sample size unchanged and
    // keeps equal caps exact at the minimum support threshold.
    let largest = keys
        .clone()
        .map(|key| key.largest_weight)
        .fold(0.0, f64::max);
    let (weight, squared_weight) = keys
        .clone()
        .map(|key| key.largest_weight / largest)
        .fold((0.0, 0.0), |(sum, squares), weight| {
            (sum + weight, squares + weight * weight)
        });
    if weight * weight < MIN_EFFECTIVE_KEYS * squared_weight {
        return Err(Abstention::LowEffectiveSupport);
    }

    let mut rates: Vec<_> = keys.flat_map(KeyRates::capped_rates).collect();
    rates.sort_by(|a, b| a.ratio.total_cmp(&b.ratio));
    let mut total = Sum::default();
    for key in kernel.values() {
        total.add(key.largest_weight);
    }
    let [lower, median, upper] = [0.1, 0.5, 0.9].map(|fraction| {
        quantile(
            rates.iter().map(|rate| (rate.ratio, rate.weight)),
            total.total() * fraction,
        )
    });
    let (Some(lower), Some(median), Some(upper)) = (lower, median, upper) else {
        return Err(Abstention::UnavailableQuantile);
    };
    if upper > MAX_INTERVAL_RATIO * lower {
        return Err(Abstention::WideInterval);
    }
    Ok([lower, median, upper])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(codec: VideoCodec, width: u32, height: u32) -> Input {
        Input {
            codec,
            width,
            height,
            basis: 1,
            carried: 0,
        }
    }

    fn samples<'a>(
        input: &'a Input,
        labels: &'a [(&'a str, u64)],
    ) -> impl Iterator<Item = Sample<'a>> {
        labels.iter().map(|&(key, measured)| Sample {
            key,
            input,
            measured,
        })
    }

    #[test]
    fn quantiles_take_the_first_crossing_and_scale_video_before_adding_carried_bytes() {
        let source = Input {
            basis: 8,
            carried: 200,
            ..input(VideoCodec::Hevc, 1920, 1080)
        };
        let target = Input {
            basis: 80,
            carried: 20,
            ..input(VideoCodec::Hevc, 1080, 1920)
        };
        let labels = [
            ("a", 8),
            ("b", 9),
            ("c", 10),
            ("d", 11),
            ("e", 12),
            ("f", 13),
            ("g", 14),
            ("h", 15),
            ("i", 16),
            ("j", 17),
        ];
        assert_eq!(
            predict(&target, samples(&source, &labels)),
            (
                Ok([100.0, 140.0, 180.0]),
                Some((Tier::CodecResolution, 145.0))
            )
        );
    }

    #[test]
    fn splitting_a_key_into_six_repeats_cannot_shift_the_tenth_percentile() {
        let source = input(VideoCodec::Hevc, 1920, 1080);
        let peers = ["b", "c", "d", "e", "f", "g", "h", "i", "j"].map(|id| (id, 2));
        let repeats = [("a", 1); 6];
        let (candidate, _) = predict(
            &source,
            samples(&source, &repeats).chain(samples(&source, &peers)),
        );
        assert_eq!(candidate, Ok([1.0, 2.0, 2.0]));
    }

    #[test]
    fn repeats_share_one_keys_weight_while_the_comparator_uses_raw_samples() {
        let source = input(VideoCodec::Hevc, 1920, 1080);
        let peers = [("a", 1), ("b", 1), ("c", 1), ("d", 1)];
        let repeats = [("repeat", 4); 7];
        assert_eq!(
            predict(
                &source,
                samples(&source, &peers).chain(samples(&source, &repeats))
            ),
            (Ok([1.0, 1.0, 4.0]), Some((Tier::CodecResolution, 4.0)))
        );
    }

    #[test]
    fn splitting_a_keys_weight_preserves_the_relative_weights_of_its_samples() {
        let mut key = KeyRates::default();
        key.insert(
            WeightedRate {
                ratio: 1.0,
                weight: 1.0,
            },
            true,
        );
        key.insert(
            WeightedRate {
                ratio: 2.0,
                weight: 0.25,
            },
            false,
        );
        let weights: Vec<_> = key.capped_rates().map(|rate| rate.weight).collect();
        assert_eq!(weights, [0.8, 0.2]);
    }

    #[test]
    fn requires_five_distinct_matching_keys_even_with_cross_codec_evidence() {
        let source = input(VideoCodec::Hevc, 1920, 1080);
        let other = input(VideoCodec::H264, 1920, 1080);
        let peers = [("a", 1), ("b", 1), ("c", 1), ("d", 1), ("a", 1)];
        let cross_codec = [("e", 1), ("f", 1), ("g", 1), ("h", 1), ("i", 1)];
        assert_eq!(
            predict(
                &source,
                samples(&source, &peers).chain(samples(&other, &cross_codec))
            ),
            (
                Err(Abstention::InsufficientMatchingKeys),
                Some((Tier::CodecResolution, 1.0))
            )
        );
    }

    #[test]
    fn requires_five_effective_keys() {
        let target = input(VideoCodec::Hevc, 100, 100);
        let smaller = input(VideoCodec::Hevc, 60, 100);
        let peers = [("a", 1), ("b", 1), ("c", 1), ("d", 1), ("e", 1)];
        assert_eq!(
            predict(
                &target,
                samples(&target, &peers)
                    .take(4)
                    .chain(samples(&smaller, &[("e", 1)]))
            ),
            (
                Err(Abstention::LowEffectiveSupport),
                Some((Tier::CodecResolution, 1.0))
            )
        );
        assert_eq!(
            predict(&target, samples(&smaller, &peers)),
            (Ok([1.0; 3]), Some((Tier::CodecResolution, 1.0)))
        );
    }

    #[test]
    fn weights_cross_codec_neighbors_and_excludes_double_pixel_count() {
        let source = input(VideoCodec::Hevc, 100, 100);
        let other = input(VideoCodec::H264, 100, 100);
        let larger = input(VideoCodec::Hevc, 200, 100);
        let peers = [("a", 1), ("b", 1), ("c", 1), ("d", 1), ("e", 1)];
        let cross_codec = [("f", 2), ("g", 2), ("h", 2), ("i", 2), ("j", 2)];
        let far = [("k", 8), ("l", 8), ("m", 8), ("n", 8), ("o", 8)];
        assert_eq!(
            predict(
                &source,
                samples(&source, &peers)
                    .chain(samples(&other, &cross_codec))
                    .chain(samples(&larger, &far)),
            ),
            (Ok([1.0, 1.0, 2.0]), Some((Tier::CodecResolution, 4.5)))
        );
    }

    #[test]
    fn rejects_a_ratio_interval_wider_than_fourfold() {
        let source = input(VideoCodec::Hevc, 1920, 1080);
        let target = Input {
            carried: 100,
            ..input(VideoCodec::Hevc, 1920, 1080)
        };
        let peers = [("a", 1), ("b", 1), ("c", 1), ("d", 1), ("e", 5)];
        assert_eq!(
            predict(&target, samples(&source, &peers)),
            (
                Err(Abstention::WideInterval),
                Some((Tier::CodecResolution, 101.0))
            )
        );
    }
}

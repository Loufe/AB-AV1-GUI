//! Three-sample median rate comparator shared by the offline evaluation and core tests.

use std::collections::BTreeMap;

use serde::Serialize;

use super::VideoCodec;

/// A group answers only once it holds this many rate samples; sparser groups
/// defer to the next ladder tier. A median needs far less support than an
/// interpolated spread did, so this sits below V2's five.
const MIN_GROUP_SAMPLES: usize = 3;

const UHD_4K_MIN_PIXELS: u64 = 8_294_400;
const QHD_1440_MIN_PIXELS: u64 = 3_686_400;
const FHD_1080_MIN_PIXELS: u64 = 2_073_600;
const HD_720_MIN_PIXELS: u64 = 921_600;

/// Resolution class by pixel count, so anamorphic and cropped variants group
/// with the class they cost like. The product is rotation-invariant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ResolutionBucket {
    Sd,
    Hd720,
    Hd1080,
    Qhd1440,
    Uhd4k,
}

impl ResolutionBucket {
    /// `None` when either dimension is unknown (zero): such samples still
    /// feed the codec and global tiers, they just never form a resolution
    /// group.
    #[must_use]
    pub(super) fn from_dimensions(width: u32, height: u32) -> Option<Self> {
        let pixels = u64::from(width).saturating_mul(u64::from(height));
        if pixels == 0 {
            return None;
        }
        Some(if pixels >= UHD_4K_MIN_PIXELS {
            Self::Uhd4k
        } else if pixels >= QHD_1440_MIN_PIXELS {
            Self::Qhd1440
        } else if pixels >= FHD_1080_MIN_PIXELS {
            Self::Hd1080
        } else if pixels >= HD_720_MIN_PIXELS {
            Self::Hd720
        } else {
            Self::Sd
        })
    }
}

/// Middle value of `values`, averaging the two middles at even counts.
/// `None` when `values` is empty. Input order does not matter.
pub(super) fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    let upper = *sorted.get(middle)?;
    if sorted.len() % 2 == 1 {
        return Some(upper);
    }
    let lower = *sorted.get(middle - 1)?;
    Some(f64::midpoint(lower, upper))
}

/// Which ladder tier answered a historical estimate, most specific first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Tier {
    CodecResolution,
    Codec,
    Global,
}

#[derive(Debug, Clone, Default)]
pub(super) struct GroupedRates {
    by_codec_and_bucket: BTreeMap<VideoCodec, BTreeMap<ResolutionBucket, Vec<f64>>>,
    pub(super) by_codec: BTreeMap<VideoCodec, Vec<f64>>,
    pub(super) all: Vec<f64>,
}

impl GroupedRates {
    pub(super) fn insert(
        &mut self,
        codec: &VideoCodec,
        bucket: Option<ResolutionBucket>,
        rate: f64,
    ) {
        if let Some(bucket) = bucket {
            self.by_codec_and_bucket
                .entry(codec.clone())
                .or_default()
                .entry(bucket)
                .or_default()
                .push(rate);
        }
        self.by_codec.entry(codec.clone()).or_default().push(rate);
        self.all.push(rate);
    }

    pub(super) fn estimate(
        &self,
        codec: &VideoCodec,
        bucket: Option<ResolutionBucket>,
    ) -> Option<(Tier, f64)> {
        let (tier, rates) = self.lookup(codec, bucket)?;
        Some((tier, median(rates)?))
    }

    fn lookup(
        &self,
        codec: &VideoCodec,
        bucket: Option<ResolutionBucket>,
    ) -> Option<(Tier, &[f64])> {
        if let Some(bucket) = bucket
            && let Some(rates) = self
                .by_codec_and_bucket
                .get(codec)
                .and_then(|buckets| buckets.get(&bucket))
            && rates.len() >= MIN_GROUP_SAMPLES
        {
            return Some((Tier::CodecResolution, rates));
        }
        if let Some(rates) = self.by_codec.get(codec)
            && rates.len() >= MIN_GROUP_SAMPLES
        {
            return Some((Tier::Codec, rates));
        }
        if self.all.len() >= MIN_GROUP_SAMPLES {
            return Some((Tier::Global, &self.all));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_buckets_match_the_pixel_cutoffs() {
        let bucket = |width, height| ResolutionBucket::from_dimensions(width, height);
        assert_eq!(bucket(3840, 2160), Some(ResolutionBucket::Uhd4k));
        assert_eq!(bucket(2560, 1440), Some(ResolutionBucket::Qhd1440));
        assert_eq!(bucket(1920, 1080), Some(ResolutionBucket::Hd1080));
        assert_eq!(bucket(1280, 720), Some(ResolutionBucket::Hd720));
        assert_eq!(bucket(720, 480), Some(ResolutionBucket::Sd));
        // Rotation-invariant: the product decides, not the orientation.
        assert_eq!(bucket(1080, 1920), Some(ResolutionBucket::Hd1080));
        assert_eq!(bucket(0, 1080), None);
    }

    #[test]
    fn median_takes_the_middle_and_averages_an_even_pair() {
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0, 5.0]), Some(3.0));
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0]), Some(2.5));
        assert_eq!(median(&[10.0, 20.0]), Some(15.0));
        assert_eq!(median(&[7.0]), Some(7.0));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn median_ignores_input_order_and_outliers() {
        assert_eq!(
            median(&[5.0, 1.0, 4.0, 2.0, 3.0]),
            median(&[1.0, 2.0, 3.0, 4.0, 5.0])
        );
        // The point of a median over a mean: one wild sample moves nothing.
        assert_eq!(median(&[1.0, 2.0, 3.0, 4.0, 10_000.0]), Some(3.0));
    }
}

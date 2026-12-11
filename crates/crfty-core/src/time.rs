//! Wall-clock instants and monotonic durations use milliseconds. Filesystem
//! modification times preserve nanoseconds as decimal strings in storage.

use serde::{Deserialize, Serialize};

/// A wall-clock instant in milliseconds since the Unix epoch. Stamped by the
/// engine (core has no clock) and delivered inside command payloads.
/// Readings may move backward; elapsed durations use a monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct UnixMillis(pub u64);

/// A duration in milliseconds, measured engine-side with a monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DurationMs(pub u64);

/// A filesystem modification time in nanoseconds since the Unix epoch.
/// The journal stores this value as an exact decimal string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FileTimeNs(pub u64);

impl Serialize for FileTimeNs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for FileTimeNs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse::<u64>()
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::{DurationMs, FileTimeNs, UnixMillis};

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn file_time_round_trips_through_a_json_string() {
        // Above 2^53: survives only because the wire representation is text.
        let original = FileTimeNs(1_752_871_234_567_890_123);
        let encoded = serde_json::to_string(&original).expect("serialize file time");
        assert_eq!(encoded, "\"1752871234567890123\"");
        let decoded: FileTimeNs = serde_json::from_str(&encoded).expect("deserialize file time");
        assert_eq!(decoded, original);
    }

    #[test]
    fn file_time_rejects_non_numeric_text() {
        assert!(serde_json::from_str::<FileTimeNs>("\"not-a-number\"").is_err());
        assert!(serde_json::from_str::<FileTimeNs>("12345").is_err());
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn millisecond_newtypes_stay_plain_numbers_on_the_wire() {
        assert_eq!(
            serde_json::to_string(&UnixMillis(1_752_871_234_567)).expect("serialize instant"),
            "1752871234567"
        );
        assert_eq!(
            serde_json::to_string(&DurationMs(65_000)).expect("serialize duration"),
            "65000"
        );
    }
}

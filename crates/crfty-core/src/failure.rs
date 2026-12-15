use serde::{Deserialize, Serialize};

use crate::{AnalysisAttempt, DecodeMode, QualityMetric, SourceAssessment};

/// Durable byte bound for diagnostic tails, enforced at construction and deserialization.
pub const DIAGNOSTIC_TAIL_MAX_BYTES: usize = 4096;

/// Bounded diagnostic text journaled with a failure — typically the tail of a
/// process's stderr. Producers must substitute run paths with placeholders
/// before construction; the durable model never sees a real path here.
///
/// Deliberately no `Display` impl: the tail is payload for inspection surfaces,
/// not prose to be interpolated into messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct DiagnosticTail(String);

impl DiagnosticTail {
    /// Keeps the trailing bytes of `text` within the durable bound, advancing
    /// the cut to a character boundary so the result stays valid UTF-8.
    #[must_use]
    pub fn truncated(text: &str) -> Self {
        if text.len() <= DIAGNOSTIC_TAIL_MAX_BYTES {
            return Self(text.to_owned());
        }
        let mut start = text.len() - DIAGNOSTIC_TAIL_MAX_BYTES;
        while !text.is_char_boundary(start) {
            start += 1;
        }
        Self(text.get(start..).unwrap_or_default().to_owned())
    }

    #[must_use]
    pub fn empty() -> Self {
        Self(String::new())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DiagnosticTail {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.len() > DIAGNOSTIC_TAIL_MAX_BYTES {
            return Err("failure diagnostic exceeds the durable byte bound");
        }
        Ok(Self(text))
    }
}

/// Which class of work failed. One variant per production failure site class
/// in the engine coordinator; `Internal` covers protocol and channel errors —
/// there is no open-ended escape variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureKind {
    SearchStart,
    SearchRun,
    EncodeStart,
    EncodeRun,
    RemuxStart,
    RemuxRun,
    AdapterPanicked { cleanup_failed: bool },
    LibraryAccess,
    OutputPrepare,
    OutputPromote,
    OutputConflict,
    SourceConflict { assessment: crate::SourceAssessment },
    RemoteUnsettled { run_id: crate::RunId },
    Internal,
}

impl FailureKind {
    pub(crate) const fn is_reservation_only(self) -> bool {
        matches!(self, Self::LibraryAccess | Self::RemoteUnsettled { .. })
    }

    pub(crate) fn validate_search(
        self,
        unqualified_search: Option<&UnqualifiedSearch>,
    ) -> Result<(), &'static str> {
        match self {
            Self::SourceConflict {
                assessment: SourceAssessment::Matched,
            } => {
                return Err("source-conflict failure requires a failed assessment");
            }
            Self::SourceConflict { .. } => {}
            _ if unqualified_search.is_some() => {
                return Err("unqualified search requires a source conflict");
            }
            _ => {}
        }
        unqualified_search.map_or(Ok(()), UnqualifiedSearch::validate)
    }
}

/// Attempt evidence from a search interval that failed source assessment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnqualifiedSearch {
    pub metric: QualityMetric,
    pub decode: DecodeMode,
    pub attempts: Vec<AnalysisAttempt>,
}

impl UnqualifiedSearch {
    fn validate(&self) -> Result<(), &'static str> {
        if self.attempts.is_empty()
            || !self
                .attempts
                .is_sorted_by(|earlier, later| earlier.target > later.target)
        {
            return Err("unqualified search requires descending attempt targets");
        }
        for attempt in &self.attempts {
            self.metric.validate_target(attempt.target)?;
            if let Some(measurement) = &attempt.last_measurement {
                measurement.validate(self.metric)?;
            }
        }
        Ok(())
    }
}

/// The durable description of a failed run: a stable kind for policy and
/// display grouping, a user-facing message, and a bounded diagnostic tail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureFacts {
    pub kind: FailureKind,
    pub message: String,
    pub diagnostic: DiagnosticTail,
    pub unqualified_search: Option<Box<UnqualifiedSearch>>,
}

impl FailureFacts {
    #[must_use]
    pub fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            diagnostic: DiagnosticTail::empty(),
            unqualified_search: None,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        self.kind
            .validate_search(self.unqualified_search.as_deref())
    }

    #[must_use]
    pub fn with_diagnostic(mut self, diagnostic: DiagnosticTail) -> Self {
        self.diagnostic = diagnostic;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::{DIAGNOSTIC_TAIL_MAX_BYTES, DiagnosticTail};

    #[test]
    fn unqualified_attempts_must_descend_strictly() {
        let valid = |targets: &[u8]| {
            super::UnqualifiedSearch {
                metric: crate::QualityMetric::Vmaf,
                decode: crate::DecodeMode::Software,
                attempts: targets
                    .iter()
                    .map(|&target| crate::AnalysisAttempt {
                        target: crate::QualityTarget(target),
                        last_measurement: None,
                    })
                    .collect(),
            }
            .validate()
            .is_ok()
        };
        assert!(valid(&[95]));
        assert!(valid(&[95, 94, 93]));
        assert!(!valid(&[]));
        assert!(!valid(&[95, 94, 94]));
        assert!(!valid(&[95, 93, 94]));
    }

    #[test]
    fn truncation_keeps_the_tail_within_the_bound() {
        let text = "a".repeat(DIAGNOSTIC_TAIL_MAX_BYTES + 10);
        let tail = DiagnosticTail::truncated(&text);
        assert_eq!(tail.as_str().len(), DIAGNOSTIC_TAIL_MAX_BYTES);
    }

    #[test]
    fn truncation_lands_on_a_char_boundary() {
        // é is two bytes; an odd prefix forces the cut inside a character.
        let text = format!("x{}", "é".repeat(DIAGNOSTIC_TAIL_MAX_BYTES / 2));
        let tail = DiagnosticTail::truncated(&text);
        assert!(tail.as_str().len() <= DIAGNOSTIC_TAIL_MAX_BYTES);
        assert!(tail.as_str().chars().all(|character| character == 'é'));
    }

    #[test]
    fn truncation_preserves_short_text_verbatim() {
        let tail = DiagnosticTail::truncated("stderr: boom");
        assert_eq!(tail.as_str(), "stderr: boom");
    }

    #[test]
    fn deserialization_preserves_a_tail_at_the_byte_limit() -> Result<(), serde_json::Error> {
        let text = "é".repeat(DIAGNOSTIC_TAIL_MAX_BYTES / 2);
        let encoded = serde_json::to_string(&text)?;
        let tail: DiagnosticTail = serde_json::from_str(&encoded)?;
        assert_eq!(tail.as_str(), text);
        assert_eq!(serde_json::to_string(&tail)?, encoded);
        Ok(())
    }

    #[test]
    fn deserialization_rejects_an_oversized_tail() -> Result<(), serde_json::Error> {
        let text = format!("a{}", "é".repeat(DIAGNOSTIC_TAIL_MAX_BYTES / 2));
        let encoded = serde_json::to_string(&text)?;
        assert!(serde_json::from_str::<DiagnosticTail>(&encoded).is_err());
        Ok(())
    }
}

//! Skip reasons track the facts available at each lifecycle stage.

use serde::{Deserialize, Serialize};

use crate::{AnalysisQueueExclusion, RunId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaSkipReason {
    LowResolution { pixels: u64, minimum: u64 },
    AlreadyAv1Matroska,
}

/// Reasons selected when preparing a job and previewed by Analysis rows.
/// A normal queue add can also reach these decisions from a fresh binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicySkipReason {
    /// A standing verdict says a search found no worthwhile result.
    NotWorthwhile { source_run: RunId },
    /// The matched content has already been converted or remuxed.
    ProbableDuplicate { source_run: RunId },
    #[serde(untagged)]
    Media(MediaSkipReason),
}

/// Checks shared by direct adds and adds from the Analysis workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAdmissionSkipReason {
    AlreadyQueued,
    PathNotPersistable,
}

/// Exclusions in a direct queue add, before a queue item exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueAddSkipReason {
    /// Exact file identity matches the settled replace-mode output.
    AlreadyConverted {
        source_run: RunId,
    },
    Admission(QueueAdmissionSkipReason),
    Policy(PolicySkipReason),
}

impl From<QueueAdmissionSkipReason> for QueueAddSkipReason {
    fn from(reason: QueueAdmissionSkipReason) -> Self {
        Self::Admission(reason)
    }
}

/// A claimed job can end with its prepared policy decision or an output
/// collision detected before opening an output transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalSkipReason {
    OutputExists,
    // The journal stores the deciding policy's reason directly.
    #[serde(untagged)]
    Policy(PolicySkipReason),
}

/// Payload-free grouping for direct and Analysis add summaries. Different
/// run IDs or pixel counts belong to the same bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    LowResolution,
    AlreadyAv1Matroska,
    AlreadyConverted,
    NotWorthwhile,
    ProbableDuplicate,
    AlreadyQueued,
    PathNotPersistable,
    Folder,
    DuplicateIdentity,
    ScanFailed,
}

impl From<&SkipKind> for SkipKind {
    fn from(kind: &SkipKind) -> Self {
        *kind
    }
}

impl From<&PolicySkipReason> for SkipKind {
    fn from(reason: &PolicySkipReason) -> Self {
        match reason {
            PolicySkipReason::Media(MediaSkipReason::LowResolution { .. }) => Self::LowResolution,
            PolicySkipReason::Media(MediaSkipReason::AlreadyAv1Matroska) => {
                Self::AlreadyAv1Matroska
            }
            PolicySkipReason::NotWorthwhile { .. } => Self::NotWorthwhile,
            PolicySkipReason::ProbableDuplicate { .. } => Self::ProbableDuplicate,
        }
    }
}

impl From<&QueueAdmissionSkipReason> for SkipKind {
    fn from(reason: &QueueAdmissionSkipReason) -> Self {
        match reason {
            QueueAdmissionSkipReason::AlreadyQueued => Self::AlreadyQueued,
            QueueAdmissionSkipReason::PathNotPersistable => Self::PathNotPersistable,
        }
    }
}

impl From<&QueueAddSkipReason> for SkipKind {
    fn from(reason: &QueueAddSkipReason) -> Self {
        match reason {
            QueueAddSkipReason::Admission(reason) => reason.into(),
            QueueAddSkipReason::AlreadyConverted { .. } => Self::AlreadyConverted,
            QueueAddSkipReason::Policy(reason) => reason.into(),
        }
    }
}

impl From<&AnalysisQueueExclusion> for SkipKind {
    fn from(exclusion: &AnalysisQueueExclusion) -> Self {
        match exclusion {
            AnalysisQueueExclusion::Folder => Self::Folder,
            AnalysisQueueExclusion::DuplicateIdentity => Self::DuplicateIdentity,
            AnalysisQueueExclusion::ScanFailed => Self::ScanFailed,
            AnalysisQueueExclusion::Admission { reason } => reason.into(),
            AnalysisQueueExclusion::Policy { reason } => reason.into(),
        }
    }
}

/// Keep the first entry of each kind as the representative for the bucket.
pub(crate) fn tally<T>(buckets: &mut Vec<(T, u32)>, entry: T, count: u32)
where
    for<'a> SkipKind: From<&'a T>,
{
    let wanted = SkipKind::from(&entry);
    if let Some((_, existing)) = buckets
        .iter_mut()
        .find(|(seen, _)| SkipKind::from(seen) == wanted)
    {
        *existing = existing.saturating_add(count);
    } else {
        buckets.push((entry, count));
    }
}

pub(crate) mod recovery;

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    ConversionRun, DurableState, FileTimeNs, JobAction, QueueItemState, RunId, SourceAssessment,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContentKey(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileSystemId {
    Unix {
        device: u64,
        inode: u64,
    },
    WindowsLowResolution {
        volume_serial: u32,
        file_index: u64,
    },
    WindowsHighResolution {
        volume_serial: u64,
        // Preserve ReFS 128-bit file IDs as exact decimal strings in storage.
        #[serde(with = "u128_string")]
        file_id: u128,
    },
}

mod u128_string {
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(value: &u128, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<u128, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse::<u128>().map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestructiveIdentity {
    pub file_id: FileSystemId,
    pub size: u64,
    pub modified_ns: Option<FileTimeNs>,
}

impl DestructiveIdentity {
    #[must_use]
    pub fn assess_source(&self, actual: &Self) -> SourceAssessment {
        if self.file_id != actual.file_id {
            return SourceAssessment::IdentityDiffers;
        }
        if self.size != actual.size {
            return SourceAssessment::PropertiesChanged;
        }
        match (self.modified_ns, actual.modified_ns) {
            (Some(expected), Some(current)) if expected == current => SourceAssessment::Matched,
            (Some(_), Some(_)) => SourceAssessment::PropertiesChanged,
            _ => SourceAssessment::Unassessable,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactIdentity {
    pub content_key: ContentKey,
    pub destructive: DestructiveIdentity,
}

impl ArtifactIdentity {
    fn validate(&self) -> Result<(), &'static str> {
        if self.content_key.0.is_empty() || self.destructive.size == 0 {
            return Err("verified output identity is incomplete");
        }
        Ok(())
    }

    #[must_use]
    pub fn matches_promoted(&self, final_identity: &Self) -> bool {
        self.content_key == final_identity.content_key
            && self.destructive.file_id == final_identity.destructive.file_id
            && self.destructive.size == final_identity.destructive.size
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DestructiveObservation {
    Absent,
    Present(DestructiveIdentity),
}

impl DestructiveObservation {
    #[must_use]
    pub fn assess_source(&self, expected: &DestructiveIdentity) -> SourceAssessment {
        match self {
            Self::Absent => SourceAssessment::Absent,
            Self::Present(actual) => expected.assess_source(actual),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetainedLocation {
    Staging,
    Destination,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetainedArtifact {
    pub location: RetainedLocation,
    pub identity: ArtifactIdentity,
    pub assessment: SourceAssessment,
}

impl RetainedArtifact {
    fn validate(&self) -> Result<(), &'static str> {
        self.identity.validate()?;
        if self.assessment == SourceAssessment::Matched {
            return Err("retained output requires a failed source assessment");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Replacement {
    KeepOriginal,
    ReplaceInPlace,
    RetireOriginal,
}

/// Why an output transaction settled as a conflict. `IdentityMismatch` means
/// observed files no longer match the ledger; `InspectionFailed` means the
/// filesystem could not be inspected or acted on to find out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictKind {
    IdentityMismatch,
    InspectionFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputTransaction {
    pub run_id: RunId,
    pub input: PathBuf,
    pub input_identity: DestructiveIdentity,
    pub staging: PathBuf,
    pub final_path: PathBuf,
    pub final_preimage: Option<DestructiveIdentity>,
    pub replacement: Replacement,
    pub state: OutputState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputState {
    Started,
    StagingCreated {
        initial: DestructiveIdentity,
    },
    Ready {
        staging_identity: ArtifactIdentity,
    },
    Committed {
        final_identity: ArtifactIdentity,
    },
    RetireIntent {
        final_identity: ArtifactIdentity,
    },
    Retired {
        final_identity: ArtifactIdentity,
    },
    AbandonIntent {
        staging_identity: DestructiveIdentity,
    },
    RetryIntent {
        staging_identity: Option<DestructiveIdentity>,
        next_path: PathBuf,
    },
    Abandoned,
    Retained {
        artifact: RetainedArtifact,
    },
    Conflict {
        kind: ConflictKind,
        detail: String,
    },
}

impl OutputTransaction {
    pub fn validate_replacement(&self) -> Result<(), &'static str> {
        match self.replacement {
            Replacement::ReplaceInPlace => {
                if self.input != self.final_path
                    || self.final_preimage.as_ref() != Some(&self.input_identity)
                {
                    return Err("the in-place destination must be the observed original");
                }
            }
            Replacement::KeepOriginal | Replacement::RetireOriginal => {
                if self.input == self.final_path
                    || self.final_preimage.as_ref().is_some_and(|destination| {
                        destination.file_id == self.input_identity.file_id
                    })
                {
                    return Err("a separate destination cannot refer to the original");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_run(&self, run: &ConversionRun) -> Result<(), &'static str> {
        if run.spec.slot.is_remote() && self.replacement != Replacement::KeepOriginal {
            return Err("remote output must preserve the original");
        }
        let source_matches = run.spec.source.as_ref().is_some_and(|source| {
            self.input == run.spec.input
                && source.identity.assess_source(&self.input_identity) == SourceAssessment::Matched
        });
        if self.run_id != run.spec.run_id || !source_matches {
            return Err("output transaction disagrees with its prepared source");
        }
        match run.spec.action {
            JobAction::Encode { .. } if run.analysis.is_some() => {}
            JobAction::Remux if run.analysis.is_none() => {}
            _ => return Err("run has no qualified output operation"),
        }
        self.validate_replacement()
    }

    pub(crate) fn validate_retained_state(&self) -> Result<(), &'static str> {
        match &self.state {
            OutputState::Ready { staging_identity } => staging_identity.validate(),
            OutputState::Committed { final_identity } => final_identity.validate(),
            OutputState::RetireIntent { final_identity }
            | OutputState::Retired { final_identity } => {
                self.validate_retirement()?;
                final_identity.validate()
            }
            OutputState::Retained { artifact } => artifact.validate(),
            _ => Ok(()),
        }
    }

    fn validate_retirement(&self) -> Result<(), &'static str> {
        if self.replacement != Replacement::RetireOriginal {
            return Err("retirement requires a separate replacement destination");
        }
        Ok(())
    }

    /// Ready staging is immutable; partial staging may grow, but cannot
    /// change ownership before abandonment is authorized.
    #[must_use]
    pub fn can_abandon_staging(&self, observed: &DestructiveIdentity) -> bool {
        match &self.state {
            OutputState::StagingCreated { initial } => initial.file_id == observed.file_id,
            OutputState::Ready { staging_identity } => &staging_identity.destructive == observed,
            _ => false,
        }
    }

    /// The final artifact identity of a transaction that settled successfully.
    /// Which terminal state means "settled" depends on the replacement mode:
    /// `KeepOriginal` finishes at `Committed`, `RetireOriginal` only once the
    /// original is `Retired`. Every other pairing, `RetireOriginal` sitting at
    /// `Committed` or `RetireIntent` included, is still in flight and has no
    /// settled artifact to answer for.
    ///
    /// This is the sole encoding of that pairing: verdicts, content keys, and
    /// terminal outcomes all read it, so none of them can drift apart.
    #[must_use]
    pub fn settled_identity(&self) -> Option<&ArtifactIdentity> {
        match (&self.replacement, &self.state) {
            (
                Replacement::KeepOriginal | Replacement::ReplaceInPlace,
                OutputState::Committed { final_identity },
            )
            | (Replacement::RetireOriginal, OutputState::Retired { final_identity }) => {
                Some(final_identity)
            }
            _ => None,
        }
    }

    /// The final artifact identity of a transaction whose artifact has been
    /// promoted to its final path, whether or not the transaction has settled.
    ///
    /// Deliberately wider than [`Self::settled_identity`]: it also answers for
    /// `RetireIntent` (and for `RetireOriginal` at `Committed`), because the
    /// encode is committed and the file is on disk while only the original's
    /// retirement is outstanding. Size projections use this so a verdict does
    /// not blank its output size during that window. Decisions about whether a
    /// run succeeded, and which content key it produced, use the settled
    /// accessor instead. Promotion is a property of the state alone, so unlike
    /// settlement it does not consult the replacement mode.
    #[must_use]
    pub fn promoted_identity(&self) -> Option<&ArtifactIdentity> {
        match &self.state {
            OutputState::Committed { final_identity }
            | OutputState::RetireIntent { final_identity }
            | OutputState::Retired { final_identity } => Some(final_identity),
            _ => None,
        }
    }

    #[must_use]
    pub fn retained_path(&self) -> Option<&std::path::Path> {
        let OutputState::Retained { artifact } = &self.state else {
            return None;
        };
        Some(match artifact.location {
            RetainedLocation::Staging => &self.staging,
            RetainedLocation::Destination => &self.final_path,
        })
    }

    #[must_use]
    pub fn is_settled(&self) -> bool {
        matches!(
            self.state,
            OutputState::Conflict { .. } | OutputState::Abandoned | OutputState::Retained { .. }
        ) || self.settled_identity().is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OutputDelta {
    OutputStarted {
        transaction: Box<OutputTransaction>,
    },
    StagingCreated {
        run_id: RunId,
        initial: DestructiveIdentity,
    },
    OutputReady {
        run_id: RunId,
        staging_identity: ArtifactIdentity,
        assessment: SourceAssessment,
    },
    OutputCommitted {
        run_id: RunId,
        final_identity: ArtifactIdentity,
    },
    RetireOriginalIntent {
        run_id: RunId,
    },
    OriginalRetired {
        run_id: RunId,
    },
    AbandonStagingIntent {
        run_id: RunId,
        staging_identity: DestructiveIdentity,
    },
    RetryStaging {
        run_id: RunId,
        staging_identity: Option<DestructiveIdentity>,
        next_path: PathBuf,
    },
    StagingDiscarded {
        run_id: RunId,
    },
    Abandoned {
        run_id: RunId,
    },
    Retained {
        run_id: RunId,
        artifact: RetainedArtifact,
    },
    Conflict {
        run_id: RunId,
        kind: ConflictKind,
        detail: String,
    },
}

impl OutputDelta {
    pub(crate) fn run_id(&self) -> RunId {
        match self {
            Self::OutputStarted { transaction } => transaction.run_id,
            Self::StagingCreated { run_id, .. }
            | Self::OutputReady { run_id, .. }
            | Self::OutputCommitted { run_id, .. }
            | Self::RetireOriginalIntent { run_id }
            | Self::OriginalRetired { run_id }
            | Self::AbandonStagingIntent { run_id, .. }
            | Self::RetryStaging { run_id, .. }
            | Self::StagingDiscarded { run_id }
            | Self::Abandoned { run_id }
            | Self::Retained { run_id, .. }
            | Self::Conflict { run_id, .. } => *run_id,
        }
    }

    pub(crate) fn fold_into(&self, outputs: &mut BTreeMap<RunId, OutputTransaction>) {
        if let Self::OutputStarted { transaction } = self {
            outputs.insert(transaction.run_id, transaction.as_ref().clone());
        } else if let Some(transaction) = outputs.get_mut(&self.run_id()) {
            transaction.fold_delta(self);
        }
    }
}

impl OutputTransaction {
    /// Apply a previously validated event to an existing transaction.
    pub fn fold_delta(&mut self, delta: &OutputDelta) {
        debug_assert_eq!(self.run_id, delta.run_id());
        self.state = match delta {
            OutputDelta::StagingCreated { initial, .. } => OutputState::StagingCreated {
                initial: initial.clone(),
            },
            OutputDelta::OutputReady {
                staging_identity, ..
            } => OutputState::Ready {
                staging_identity: staging_identity.clone(),
            },
            OutputDelta::OutputCommitted { final_identity, .. } => OutputState::Committed {
                final_identity: final_identity.clone(),
            },
            OutputDelta::RetireOriginalIntent { .. } => {
                let OutputState::Committed { final_identity } = &self.state else {
                    return;
                };
                OutputState::RetireIntent {
                    final_identity: final_identity.clone(),
                }
            }
            OutputDelta::OriginalRetired { .. } => {
                let OutputState::RetireIntent { final_identity } = &self.state else {
                    return;
                };
                OutputState::Retired {
                    final_identity: final_identity.clone(),
                }
            }
            OutputDelta::AbandonStagingIntent {
                staging_identity, ..
            } => OutputState::AbandonIntent {
                staging_identity: staging_identity.clone(),
            },
            OutputDelta::RetryStaging {
                staging_identity,
                next_path,
                ..
            } => OutputState::RetryIntent {
                staging_identity: staging_identity.clone(),
                next_path: next_path.clone(),
            },
            OutputDelta::StagingDiscarded { .. } => {
                let OutputState::RetryIntent { next_path, .. } = &self.state else {
                    return;
                };
                self.staging = next_path.clone();
                OutputState::Started
            }
            OutputDelta::Abandoned { .. } => OutputState::Abandoned,
            OutputDelta::Retained { artifact, .. } => OutputState::Retained {
                artifact: artifact.clone(),
            },
            OutputDelta::Conflict { kind, detail, .. } => OutputState::Conflict {
                kind: *kind,
                detail: detail.clone(),
            },
            OutputDelta::OutputStarted { .. } => return,
        };
    }
}

pub(crate) fn validate_output_delta(
    state: &DurableState,
    delta: &OutputDelta,
) -> Result<(), &'static str> {
    let run_id = delta.run_id();
    let active = state.queue.iter().any(|item| {
        matches!(
            item.state,
            QueueItemState::Claimed { run_id: current, .. }
                | QueueItemState::Running { run_id: current, .. }
            if current == run_id
        )
    });
    if !active {
        return Err("output event does not belong to the active run");
    }
    if matches!(delta, OutputDelta::OutputReady { .. }) && state.remote_holds.contains(&run_id) {
        return Err("remote output cannot be published before worker settlement");
    }
    let current = state.outputs.get(&run_id);
    match (current, delta) {
        (None, OutputDelta::OutputStarted { transaction })
            if transaction.state == OutputState::Started =>
        {
            let run = state
                .conversion_runs
                .get(&run_id)
                .ok_or("output run does not exist")?;
            transaction.validate_run(run)
        }
        (None, OutputDelta::OutputStarted { .. }) => {
            Err("new output transaction must begin in started state")
        }
        (None, _) => Err("output transaction has not started"),
        (Some(_), OutputDelta::OutputStarted { .. }) => {
            Err("output transaction has already started")
        }
        (Some(transaction), OutputDelta::StagingCreated { .. })
            if transaction.state == OutputState::Started =>
        {
            Ok(())
        }
        (
            Some(transaction),
            OutputDelta::RetryStaging {
                staging_identity,
                next_path,
                ..
            },
        ) if matches!(transaction.state, OutputState::StagingCreated { .. })
            && staging_identity
                .as_ref()
                .is_none_or(|identity| transaction.can_abandon_staging(identity))
            && next_path.parent() == transaction.final_path.parent()
            && next_path.file_name().is_some()
            && *next_path != transaction.input
            && *next_path != transaction.final_path
            && *next_path != transaction.staging =>
        {
            Ok(())
        }
        (Some(transaction), OutputDelta::StagingDiscarded { .. })
            if matches!(transaction.state, OutputState::RetryIntent { .. }) =>
        {
            Ok(())
        }
        (
            Some(transaction),
            OutputDelta::OutputReady {
                staging_identity,
                assessment: SourceAssessment::Matched,
                ..
            },
        ) if matches!(
            &transaction.state,
            OutputState::StagingCreated { initial }
                if staging_identity.destructive.file_id == initial.file_id
        ) =>
        {
            staging_identity.validate()
        }
        (Some(transaction), OutputDelta::OutputCommitted { final_identity, .. }) => {
            match &transaction.state {
                OutputState::Ready { staging_identity }
                    if staging_identity.matches_promoted(final_identity) =>
                {
                    final_identity.validate()
                }
                OutputState::Ready { .. } => {
                    Err("committed output does not match the ready staging artifact")
                }
                _ => Err("output is not ready for commit"),
            }
        }
        (Some(transaction), OutputDelta::RetireOriginalIntent { .. })
            if matches!(transaction.state, OutputState::Committed { .. }) =>
        {
            transaction.validate_retirement()
        }
        (Some(transaction), OutputDelta::OriginalRetired { .. })
            if matches!(transaction.state, OutputState::RetireIntent { .. }) =>
        {
            Ok(())
        }
        (
            Some(transaction),
            OutputDelta::AbandonStagingIntent {
                staging_identity, ..
            },
        ) if transaction.can_abandon_staging(staging_identity) => Ok(()),
        (Some(transaction), OutputDelta::Abandoned { .. })
            if matches!(
                transaction.state,
                OutputState::Started
                    | OutputState::StagingCreated { .. }
                    | OutputState::AbandonIntent { .. }
            ) =>
        {
            Ok(())
        }
        (Some(transaction), OutputDelta::Retained { artifact, .. })
            if can_retain(transaction, artifact) =>
        {
            artifact.validate()
        }
        (Some(transaction), OutputDelta::Conflict { .. }) if !transaction.is_settled() => Ok(()),
        (Some(_), _) => Err("output event is invalid for the current ledger state"),
    }
}

fn can_retain(transaction: &OutputTransaction, artifact: &RetainedArtifact) -> bool {
    match (artifact.location, &transaction.state) {
        (RetainedLocation::Staging, OutputState::StagingCreated { initial }) => {
            artifact.identity.destructive.file_id == initial.file_id
        }
        (RetainedLocation::Staging, OutputState::Ready { staging_identity }) => {
            &artifact.identity == staging_identity
        }
        (RetainedLocation::Destination, OutputState::Ready { staging_identity }) => {
            staging_identity.matches_promoted(&artifact.identity)
        }
        (
            RetainedLocation::Destination,
            OutputState::Committed { final_identity }
            | OutputState::RetireIntent { final_identity },
        ) => transaction.validate_retirement().is_ok() && &artifact.identity == final_identity,
        _ => false,
    }
}

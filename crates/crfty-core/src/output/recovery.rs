use std::path::PathBuf;

use crate::SourceAssessment;

use super::{
    ArtifactIdentity, ConflictKind, DestructiveIdentity, DestructiveObservation, OutputDelta,
    OutputState, OutputTransaction, Replacement, RetainedArtifact, RetainedLocation,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSystemFacts {
    pub staging: DestructiveObservation,
    pub final_path: Option<DestructiveObservation>,
    pub original: Option<DestructiveObservation>,
    pub staging_artifact: Option<ArtifactIdentity>,
    pub final_artifact: Option<ArtifactIdentity>,
}

impl FileSystemFacts {
    fn assess_original(&self, expected: &DestructiveIdentity) -> SourceAssessment {
        self.original
            .as_ref()
            .map_or(SourceAssessment::Unassessable, |original| {
                original.assess_source(expected)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryConflict {
    pub kind: ConflictKind,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputRecoveryAction {
    None,
    Append(OutputDelta),
    DeleteStaging {
        path: PathBuf,
        expected: DestructiveIdentity,
        completion: OutputDelta,
        published: Option<DestructiveIdentity>,
    },
    Promote {
        staging: PathBuf,
        final_path: PathBuf,
        expected_staging: ArtifactIdentity,
        expected_final: Option<DestructiveIdentity>,
    },
    DeleteOriginal {
        path: PathBuf,
        expected_original: DestructiveIdentity,
        expected_final: DestructiveIdentity,
    },
    Conflict(RecoveryConflict),
}

#[must_use]
pub fn recover_output(
    transaction: &OutputTransaction,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    match &transaction.state {
        OutputState::Retired { .. }
        | OutputState::Abandoned
        | OutputState::Retained { .. }
        | OutputState::Conflict { .. } => OutputRecoveryAction::None,
        OutputState::Ready { staging_identity } => {
            recover_ready(transaction, staging_identity, facts)
        }
        _ if facts.final_path.is_none() => final_inspection_conflict(),
        OutputState::Started => recover_started(transaction, facts),
        OutputState::StagingCreated { initial } => {
            recover_staging_created(transaction, initial, facts)
        }
        OutputState::Committed { final_identity } => {
            recover_committed(transaction, final_identity, facts)
        }
        OutputState::RetireIntent { final_identity } => {
            recover_retire_intent(transaction, final_identity, facts)
        }
        OutputState::AbandonIntent { staging_identity } => recover_discard(
            transaction,
            Some(staging_identity),
            facts,
            OutputDelta::Abandoned {
                run_id: transaction.run_id,
            },
        ),
        OutputState::RetryIntent {
            staging_identity, ..
        } => recover_discard(
            transaction,
            staging_identity.as_ref(),
            facts,
            OutputDelta::StagingDiscarded {
                run_id: transaction.run_id,
            },
        ),
    }
}

fn recover_discard(
    transaction: &OutputTransaction,
    staging_identity: Option<&DestructiveIdentity>,
    facts: &FileSystemFacts,
    completion: OutputDelta,
) -> OutputRecoveryAction {
    match &facts.staging {
        DestructiveObservation::Absent => OutputRecoveryAction::Append(completion),
        DestructiveObservation::Present(actual) if Some(actual) == staging_identity => {
            OutputRecoveryAction::DeleteStaging {
                path: transaction.staging.clone(),
                expected: actual.clone(),
                completion,
                published: None,
            }
        }
        DestructiveObservation::Present(_) => conflict("staging changed after discard intent"),
    }
}

fn recover_started(
    transaction: &OutputTransaction,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    match &facts.staging {
        DestructiveObservation::Absent => OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: transaction.run_id,
        }),
        DestructiveObservation::Present(_) => conflict("staging file has no recorded owner"),
    }
}

fn recover_staging_created(
    transaction: &OutputTransaction,
    initial: &DestructiveIdentity,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    match &facts.staging {
        DestructiveObservation::Absent => OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: transaction.run_id,
        }),
        DestructiveObservation::Present(identity) if identity.file_id == initial.file_id => {
            OutputRecoveryAction::Append(OutputDelta::AbandonStagingIntent {
                run_id: transaction.run_id,
                staging_identity: identity.clone(),
            })
        }
        DestructiveObservation::Present(_) => conflict("uncommitted staging identity changed"),
    }
}

fn recover_ready(
    transaction: &OutputTransaction,
    staging_identity: &ArtifactIdentity,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    // A no-clobber publication may link the destination before unlinking staging.
    if transaction.final_preimage.is_none()
        && facts.staging_artifact.as_ref() == Some(staging_identity)
        && facts.staging == DestructiveObservation::Present(staging_identity.destructive.clone())
        && facts.final_path.as_ref() == Some(&facts.staging)
    {
        let assessment = facts.assess_original(&transaction.input_identity);
        if assessment != SourceAssessment::Matched {
            return retain(
                transaction,
                RetainedLocation::Destination,
                staging_identity,
                assessment,
            );
        }
        return OutputRecoveryAction::DeleteStaging {
            path: transaction.staging.clone(),
            expected: staging_identity.destructive.clone(),
            published: Some(staging_identity.destructive.clone()),
            completion: OutputDelta::OutputCommitted {
                run_id: transaction.run_id,
                final_identity: staging_identity.clone(),
            },
        };
    }
    match (&facts.staging, &facts.final_path, &facts.final_artifact) {
        (
            DestructiveObservation::Absent,
            Some(DestructiveObservation::Present(final_destructive)),
            Some(final_identity),
        ) if staging_identity.matches_promoted(final_identity)
            && &final_identity.destructive == final_destructive =>
        {
            let expected_original = if transaction.replacement == Replacement::ReplaceInPlace {
                final_destructive
            } else {
                &transaction.input_identity
            };
            let assessment = facts.assess_original(expected_original);
            if assessment != SourceAssessment::Matched {
                return retain(
                    transaction,
                    RetainedLocation::Destination,
                    final_identity,
                    assessment,
                );
            }
            OutputRecoveryAction::Append(OutputDelta::OutputCommitted {
                run_id: transaction.run_id,
                final_identity: final_identity.clone(),
            })
        }
        (DestructiveObservation::Present(staging), final_observation, _)
            if staging == &staging_identity.destructive
                && facts.staging_artifact.as_ref() == Some(staging_identity) =>
        {
            let assessment = facts.assess_original(&transaction.input_identity);
            if assessment != SourceAssessment::Matched {
                return retain(
                    transaction,
                    RetainedLocation::Staging,
                    staging_identity,
                    assessment,
                );
            }
            let Some(final_observation) = final_observation else {
                return final_inspection_conflict();
            };
            if !observation_matches_preimage(final_observation, &transaction.final_preimage) {
                return conflict("destination changed before promotion");
            }
            OutputRecoveryAction::Promote {
                staging: transaction.staging.clone(),
                final_path: transaction.final_path.clone(),
                expected_staging: staging_identity.clone(),
                expected_final: transaction.final_preimage.clone(),
            }
        }
        (_, None, _) => final_inspection_conflict(),
        _ => conflict("output files do not match the recorded ready state"),
    }
}

fn recover_committed(
    transaction: &OutputTransaction,
    final_identity: &ArtifactIdentity,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    if facts.final_path.as_ref()
        != Some(&DestructiveObservation::Present(
            final_identity.destructive.clone(),
        ))
        || facts.final_artifact.as_ref() != Some(final_identity)
    {
        return conflict("committed output identity changed");
    }
    if transaction.replacement != Replacement::RetireOriginal {
        return OutputRecoveryAction::None;
    }
    let assessment = facts.assess_original(&transaction.input_identity);
    if assessment != SourceAssessment::Matched {
        return retain(
            transaction,
            RetainedLocation::Destination,
            final_identity,
            assessment,
        );
    }
    OutputRecoveryAction::Append(OutputDelta::RetireOriginalIntent {
        run_id: transaction.run_id,
    })
}

fn recover_retire_intent(
    transaction: &OutputTransaction,
    final_identity: &ArtifactIdentity,
    facts: &FileSystemFacts,
) -> OutputRecoveryAction {
    if facts.final_path.as_ref()
        != Some(&DestructiveObservation::Present(
            final_identity.destructive.clone(),
        ))
        || facts.final_artifact.as_ref() != Some(final_identity)
    {
        return conflict("output changed before original retirement");
    }
    match &facts.original {
        Some(DestructiveObservation::Absent) => {
            OutputRecoveryAction::Append(OutputDelta::OriginalRetired {
                run_id: transaction.run_id,
            })
        }
        Some(DestructiveObservation::Present(original)) => {
            let assessment = transaction.input_identity.assess_source(original);
            if assessment == SourceAssessment::Matched {
                OutputRecoveryAction::DeleteOriginal {
                    path: transaction.input.clone(),
                    expected_original: original.clone(),
                    expected_final: final_identity.destructive.clone(),
                }
            } else {
                retain(
                    transaction,
                    RetainedLocation::Destination,
                    final_identity,
                    assessment,
                )
            }
        }
        None => retain(
            transaction,
            RetainedLocation::Destination,
            final_identity,
            SourceAssessment::Unassessable,
        ),
    }
}

fn retain(
    transaction: &OutputTransaction,
    location: RetainedLocation,
    identity: &ArtifactIdentity,
    assessment: SourceAssessment,
) -> OutputRecoveryAction {
    OutputRecoveryAction::Append(OutputDelta::Retained {
        run_id: transaction.run_id,
        artifact: RetainedArtifact {
            location,
            identity: identity.clone(),
            assessment,
        },
    })
}

fn observation_matches_preimage(
    observation: &DestructiveObservation,
    preimage: &Option<DestructiveIdentity>,
) -> bool {
    match (observation, preimage) {
        (DestructiveObservation::Absent, None) => true,
        (DestructiveObservation::Present(actual), Some(expected)) => actual == expected,
        _ => false,
    }
}

fn conflict(detail: &str) -> OutputRecoveryAction {
    OutputRecoveryAction::Conflict(RecoveryConflict {
        kind: ConflictKind::IdentityMismatch,
        detail: detail.to_owned(),
    })
}

fn final_inspection_conflict() -> OutputRecoveryAction {
    OutputRecoveryAction::Conflict(RecoveryConflict {
        kind: ConflictKind::InspectionFailed,
        detail: "could not inspect the destination".to_owned(),
    })
}

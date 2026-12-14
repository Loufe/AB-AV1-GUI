use crate::test_support::{artifact_identity, destructive_identity, transaction};
use crate::{
    ConflictKind, DestructiveIdentity, DestructiveObservation, FileSystemFacts, FileTimeNs,
    OutputDelta, OutputRecoveryAction, OutputState, Replacement, recover_output,
};

#[test]
fn recovery_covers_every_destructive_boundary() {
    let started = transaction(OutputState::Started, Replacement::KeepOriginal);
    let started_facts = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive_identity("empty", 0)),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&started, &started_facts),
        OutputRecoveryAction::Conflict(_)
    ));
    let changed_partial = FileSystemFacts {
        staging: DestructiveObservation::Present(DestructiveIdentity {
            size: 123,
            modified_ns: Some(FileTimeNs(456)),
            ..destructive_identity("empty", 0)
        }),
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&started, &changed_partial),
        OutputRecoveryAction::Conflict(_)
    ));
    let absent_staging = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&started, &absent_staging),
        OutputRecoveryAction::Append(OutputDelta::Abandoned { .. })
    ));

    let staging_created = transaction(
        OutputState::StagingCreated {
            initial: destructive_identity("empty", 0),
        },
        Replacement::KeepOriginal,
    );
    assert!(matches!(
        recover_output(&staging_created, &changed_partial),
        OutputRecoveryAction::Append(OutputDelta::AbandonStagingIntent { .. })
    ));
    assert!(matches!(
        recover_output(&staging_created, &absent_staging),
        OutputRecoveryAction::Append(OutputDelta::Abandoned { .. })
    ));
    let foreign_staging = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive_identity("foreign", 5)),
        ..started_facts.clone()
    };
    assert!(matches!(
        recover_output(&staging_created, &foreign_staging),
        OutputRecoveryAction::Conflict(_)
    ));

    let ready_identity = artifact_identity("encoded", 7);
    let ready = transaction(
        OutputState::Ready {
            staging_identity: ready_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    let before_rename = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: Some(ready_identity.clone()),
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&ready, &before_rename),
        OutputRecoveryAction::Promote { .. }
    ));
    let after_rename = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            ready_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: Some(ready_identity.clone()),
    };
    assert!(matches!(
        recover_output(&ready, &after_rename),
        OutputRecoveryAction::Append(OutputDelta::OutputCommitted { .. })
    ));

    let retire = transaction(
        OutputState::RetireIntent {
            final_identity: ready_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert!(matches!(
        recover_output(&retire, &after_rename),
        OutputRecoveryAction::DeleteOriginal { .. }
    ));
    let after_delete = FileSystemFacts {
        original: Some(DestructiveObservation::Absent),
        ..after_rename
    };
    assert!(matches!(
        recover_output(&retire, &after_delete),
        OutputRecoveryAction::Append(OutputDelta::OriginalRetired { .. })
    ));
}

fn expect_conflict(action: OutputRecoveryAction, detail: &str) {
    let OutputRecoveryAction::Conflict(conflict) = action else {
        panic!("expected a recovery conflict, got {action:?}");
    };
    assert_eq!(conflict.detail, detail);
}

#[test]
fn recover_abandon_intent_deletes_staging_or_conflicts() {
    let staging_identity = destructive_identity("encoded", 7);
    let abandon = transaction(
        OutputState::AbandonIntent {
            staging_identity: staging_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    let base = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: None,
    };

    // Staging already removed: the abandonment is complete.
    assert_eq!(
        recover_output(&abandon, &base),
        OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: abandon.run_id,
        })
    );

    // Staging still present and unchanged: delete the recorded staging file.
    let staging_present = FileSystemFacts {
        staging: DestructiveObservation::Present(staging_identity.clone()),
        ..base.clone()
    };
    assert!(matches!(
        recover_output(&abandon, &staging_present),
        OutputRecoveryAction::DeleteStaging { .. }
    ));

    // Staging path now holds a different file: refuse to delete it.
    let staging_changed = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive_identity("stranger", 3)),
        ..base
    };
    expect_conflict(
        recover_output(&abandon, &staging_changed),
        "staging changed after discard intent",
    );
}

#[test]
fn recover_committed_branches_on_replacement_and_guards_identity() {
    let final_identity = artifact_identity("encoded", 7);
    let committed_facts = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            final_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: Some(final_identity.clone()),
    };

    // Keep-original conversions are done once the output is committed.
    let keep = transaction(
        OutputState::Committed {
            final_identity: final_identity.clone(),
        },
        Replacement::KeepOriginal,
    );
    assert_eq!(
        recover_output(&keep, &committed_facts),
        OutputRecoveryAction::None
    );

    // Retire-original conversions still owe the original's retirement.
    let retire = transaction(
        OutputState::Committed {
            final_identity: final_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    assert_eq!(
        recover_output(&retire, &committed_facts),
        OutputRecoveryAction::Append(OutputDelta::RetireOriginalIntent {
            run_id: retire.run_id,
        })
    );

    // The committed final file was replaced by something else after commit.
    let changed_final = FileSystemFacts {
        final_artifact: None,
        ..committed_facts
    };
    expect_conflict(
        recover_output(&keep, &changed_final),
        "committed output identity changed",
    );
}

#[test]
fn recover_ready_promotes_commits_or_conflicts_on_mismatch() {
    let ready_identity = artifact_identity("encoded", 7);
    let ready = transaction(
        OutputState::Ready {
            staging_identity: ready_identity.clone(),
        },
        Replacement::KeepOriginal,
    );

    // Crash before the rename: staging is the recorded artifact, promote it.
    let before_rename = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: Some(ready_identity.clone()),
        final_artifact: None,
    };
    assert!(matches!(
        recover_output(&ready, &before_rename),
        OutputRecoveryAction::Promote { .. }
    ));

    // Crash after the rename: the final file is the artifact, record commit.
    let after_rename = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            ready_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: Some(ready_identity.clone()),
    };
    assert!(matches!(
        recover_output(&ready, &after_rename),
        OutputRecoveryAction::Append(OutputDelta::OutputCommitted { .. })
    ));

    // Neither the staging artifact nor a committed final file is present:
    // the on-disk world does not match the recorded ready state.
    let neither = FileSystemFacts {
        staging: DestructiveObservation::Present(ready_identity.destructive.clone()),
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: None,
    };
    expect_conflict(
        recover_output(&ready, &neither),
        "output files do not match the recorded ready state",
    );
}

#[test]
fn recover_retire_intent_deletes_original_or_conflicts() {
    let final_identity = artifact_identity("encoded", 7);
    let retire = transaction(
        OutputState::RetireIntent {
            final_identity: final_identity.clone(),
        },
        Replacement::RetireOriginal,
    );
    let with_final = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Present(
            final_identity.destructive.clone(),
        )),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: Some(final_identity.clone()),
    };

    // Original still present and unchanged: it is safe to delete.
    assert!(matches!(
        recover_output(&retire, &with_final),
        OutputRecoveryAction::DeleteOriginal { .. }
    ));

    // Original already gone: record the retirement.
    let original_gone = FileSystemFacts {
        original: Some(DestructiveObservation::Absent),
        ..with_final.clone()
    };
    assert_eq!(
        recover_output(&retire, &original_gone),
        OutputRecoveryAction::Append(OutputDelta::OriginalRetired {
            run_id: retire.run_id,
        })
    );

    // The final output changed out from under the retirement intent.
    let final_changed = FileSystemFacts {
        final_artifact: None,
        ..with_final.clone()
    };
    expect_conflict(
        recover_output(&retire, &final_changed),
        "output changed before original retirement",
    );

    // A different file now occupies the original's path: do not delete it.
    let original_changed = FileSystemFacts {
        original: Some(DestructiveObservation::Present(destructive_identity(
            "replaced", 42,
        ))),
        ..with_final
    };
    assert!(matches!(
        recover_output(&retire, &original_changed),
        OutputRecoveryAction::Append(OutputDelta::Retained {
            artifact: crate::RetainedArtifact {
                assessment: crate::SourceAssessment::IdentityDiffers,
                location: crate::RetainedLocation::Destination,
                ..
            },
            ..
        })
    ));
}

#[test]
fn recover_settled_states_take_no_action() {
    let facts = FileSystemFacts {
        staging: DestructiveObservation::Present(destructive_identity("anything", 1)),
        final_path: Some(DestructiveObservation::Present(destructive_identity(
            "anything", 1,
        ))),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: Some(artifact_identity("anything", 1)),
        final_artifact: Some(artifact_identity("anything", 1)),
    };
    for state in [
        OutputState::Retired {
            final_identity: artifact_identity("encoded", 7),
        },
        OutputState::Abandoned,
        OutputState::Conflict {
            kind: ConflictKind::IdentityMismatch,
            detail: "already conflicted".to_owned(),
        },
    ] {
        let settled = transaction(state, Replacement::RetireOriginal);
        assert_eq!(
            recover_output(&settled, &facts),
            OutputRecoveryAction::None,
            "settled state must not schedule further recovery work"
        );
    }
}

#[test]
fn recover_started_refuses_to_delete_a_file_without_an_owner() {
    let started = transaction(OutputState::Started, Replacement::KeepOriginal);
    let base = FileSystemFacts {
        staging: DestructiveObservation::Absent,
        final_path: Some(DestructiveObservation::Absent),
        original: Some(DestructiveObservation::Present(destructive_identity(
            "input", 10,
        ))),
        staging_artifact: None,
        final_artifact: None,
    };

    // Staging never appeared: nothing was written, so the run is abandoned.
    assert_eq!(
        recover_output(&started, &base),
        OutputRecoveryAction::Append(OutputDelta::Abandoned {
            run_id: started.run_id,
        })
    );

    for occupant in [
        DestructiveIdentity {
            size: 123,
            modified_ns: Some(FileTimeNs(456)),
            ..destructive_identity("empty", 0)
        },
        destructive_identity("hijack", 5),
    ] {
        let present = FileSystemFacts {
            staging: DestructiveObservation::Present(occupant),
            ..base.clone()
        };
        assert!(matches!(
            recover_output(&started, &present),
            OutputRecoveryAction::Conflict(_)
        ));
    }
}

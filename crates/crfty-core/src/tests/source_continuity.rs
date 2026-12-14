use std::path::PathBuf;

use crate::test_support::{
    add_request, apply_ok, artifact_identity, assert_live_and_replay_agree, destructive_identity,
    prepared_video, reserve_and_prepare_observed, start_session, verified_analysis,
    verified_execution,
};
use crate::{
    AnalysisAttempt, AppState, ArtifactIdentity, ClaimId, Command, DestructiveIdentity,
    DestructiveObservation, DurableDelta, EncodeCompletion, FailureFacts, FailureKind,
    FileSystemFacts, FileTimeNs, HistoryBrowseFacts, HistoryOutcome, ItemOutcome, MediaContainer,
    MediaObservation, Observation, ObservedOutcome, OutputDelta, OutputRecoveryAction, OutputState,
    OutputTarget, OutputTransaction, Preparation, QueueCommand, QueueItemId, QueueItemState,
    RemuxCompletion, Replacement, RetainedArtifact, RetainedLocation, RunId, SourceAssessment,
    SuccessReply, UnixMillis, UnqualifiedSearch, VideoCodec, WorkerCommand, observations,
    recover_output,
};

const ITEM: QueueItemId = QueueItemId(1);
const CLAIM: ClaimId = ClaimId(1);
const RUN: RunId = RunId(2);

fn modes() -> [(OutputTarget, &'static str, &'static str, Replacement); 4] {
    [
        (
            OutputTarget::Suffix {
                suffix: "-av1".into(),
            },
            "input.mkv",
            "input-av1.mkv",
            Replacement::KeepOriginal,
        ),
        (
            OutputTarget::SeparateFolder {
                directory: "output".into(),
                source_root: None,
            },
            "input.mkv",
            "output/input.mkv",
            Replacement::KeepOriginal,
        ),
        (
            OutputTarget::Replace,
            "input.mkv",
            "input.mkv",
            Replacement::ReplaceInPlace,
        ),
        (
            OutputTarget::Replace,
            "input.mp4",
            "input.mkv",
            Replacement::RetireOriginal,
        ),
    ]
}

fn source_cases(
    expected: &DestructiveIdentity,
) -> [(Option<DestructiveObservation>, SourceAssessment); 7] {
    use DestructiveObservation::Present;
    use SourceAssessment::{Absent, IdentityDiffers, Matched, PropertiesChanged, Unassessable};

    [
        (Some(Present(expected.clone())), Matched),
        (
            Some(Present(DestructiveIdentity {
                file_id: destructive_identity("replacement", expected.size).file_id,
                ..expected.clone()
            })),
            IdentityDiffers,
        ),
        (
            Some(Present(DestructiveIdentity {
                size: expected.size + 1,
                ..expected.clone()
            })),
            PropertiesChanged,
        ),
        (
            Some(Present(DestructiveIdentity {
                modified_ns: Some(FileTimeNs(999)),
                ..expected.clone()
            })),
            PropertiesChanged,
        ),
        (Some(DestructiveObservation::Absent), Absent),
        (
            Some(Present(DestructiveIdentity {
                modified_ns: None,
                ..expected.clone()
            })),
            Unassessable,
        ),
        (None, Unassessable),
    ]
}

fn active(target: OutputTarget, input: &str, source: &MediaObservation) -> AppState {
    let mut state = AppState::default();
    let mut request = add_request(input);
    request.output_target = target;
    apply_ok(
        &mut state,
        Command::Queue(QueueCommand::AddMany {
            requests: vec![request],
        }),
    );
    start_session(&mut state);
    let claimed = reserve_and_prepare_observed(&mut state, Some(source.clone()));
    assert!(matches!(
        claimed.reply,
        SuccessReply::Prepared(Preparation::Claimed(Some(_)))
    ));
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Started {
            item_id: ITEM,
            claim_id: CLAIM,
            run_id: RUN,
            at: UnixMillis(1),
        }),
    );
    state
}

fn plan(
    input: &str,
    destination: &str,
    replacement: Replacement,
    source: &MediaObservation,
) -> OutputTransaction {
    let final_path = PathBuf::from(destination);
    let input_identity = source.binding.identity.clone();
    OutputTransaction {
        run_id: RUN,
        input: input.into(),
        staging: final_path.with_extension("part"),
        final_path,
        final_preimage: (replacement == Replacement::ReplaceInPlace)
            .then(|| input_identity.clone()),
        input_identity,
        replacement,
        state: OutputState::Started,
    }
}

fn record_search(
    state: &mut AppState,
    assessment: SourceAssessment,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let result = Box::new(verified_analysis());
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            at: crate::UnixMillis(20),
            item_id: ITEM,
            claim_id: CLAIM,
            run_id: RUN,
            result: result.clone(),
            assessment,
        }),
        DurableDelta::AnalysisRecorded {
            at: crate::UnixMillis(20),
            run_id: RUN,
            result,
            assessment,
        },
        accepted,
    )
}

fn output(
    state: &mut AppState,
    delta: OutputDelta,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Output(delta.clone())),
        DurableDelta::Output(delta),
        accepted,
    )
}

fn terminal(
    state: &mut AppState,
    outcome: ItemOutcome,
    accepted: bool,
) -> Result<(), serde_json::Error> {
    let at = UnixMillis(2);
    assert_live_and_replay_agree(
        state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: ITEM,
            claim_id: CLAIM,
            run_id: RUN,
            outcome: outcome.clone(),
            at,
            phase_spans: Vec::new(),
            final_telemetry: None,
        }),
        DurableDelta::ItemFinished {
            item_id: ITEM,
            claim_id: CLAIM,
            run_id: RUN,
            outcome,
            at,
            phase_spans: Vec::new(),
        },
        accepted,
    )
}

fn source_failure(assessment: SourceAssessment) -> FailureFacts {
    FailureFacts::new(
        FailureKind::SourceConflict { assessment },
        "source conflict",
    )
}

#[test]
fn search_assessment_controls_analysis_reuse_and_not_worthwhile() -> Result<(), serde_json::Error> {
    let source = prepared_video();
    let result = verified_analysis();
    let attempts = vec![AnalysisAttempt {
        target: result.requested_target,
        last_measurement: Some(result.measurement),
    }];
    for (target, input, _, _) in modes() {
        let prepared = active(target, input, &source);
        for (_, assessment) in source_cases(&source.binding.identity) {
            let matched = assessment == SourceAssessment::Matched;
            let mut declined = prepared.clone();
            terminal(
                &mut declined,
                ItemOutcome::NotWorthwhile {
                    attempts: attempts.clone(),
                    assessment,
                },
                matched,
            )?;
            assert!(
                declined
                    .durable
                    .records
                    .get(&source.binding.content_key)
                    .is_some_and(|record| record.verdict.is_some() == matched)
            );

            let mut searched = prepared.clone();
            record_search(&mut searched, assessment, matched)?;
            assert!(
                searched
                    .durable
                    .records
                    .get(&source.binding.content_key)
                    .is_some_and(|record| {
                        crate::policy::select_analysis(record, &verified_execution()).as_ref()
                            == matched.then_some(&result)
                    })
            );
            if !matched {
                let mut failure = source_failure(assessment);
                failure.unqualified_search = Some(Box::new(UnqualifiedSearch {
                    metric: result.profile.metric,
                    decode: result.profile.decode_mode,
                    attempts: attempts.clone(),
                }));
                terminal(&mut searched, ItemOutcome::Failed(failure.clone()), true)?;
                assert!(
                    matches!(observations(&searched.durable).as_slice(), [native]
                    if native.outcome == ObservedOutcome::Failed { kind: failure.kind, unqualified_search: failure.unqualified_search })
                );
            }
        }
    }
    Ok(())
}

#[test]
fn output_plans_require_the_prepared_source_and_known_modification_time()
-> Result<(), serde_json::Error> {
    for (target, input, destination, replacement) in modes() {
        let mut source = prepared_video();
        source.metadata.codec = VideoCodec::Av1;
        source.metadata.container = MediaContainer::Other("mp4".into());
        for required_time in [source.binding.identity.modified_ns, None] {
            source.binding.identity.modified_ns = required_time;
            let state = active(target.clone(), input, &source);
            for (observed, assessment) in source_cases(&source.binding.identity) {
                let Some(DestructiveObservation::Present(identity)) = observed else {
                    continue;
                };
                let mut plan = plan(input, destination, replacement, &source);
                plan.input_identity = identity;
                if replacement == Replacement::ReplaceInPlace {
                    plan.final_preimage = Some(plan.input_identity.clone());
                }
                output(
                    &mut state.clone(),
                    OutputDelta::OutputStarted {
                        transaction: Box::new(plan),
                    },
                    required_time.is_some() && assessment == SourceAssessment::Matched,
                )?;
            }
        }
    }
    Ok(())
}

fn stage(
    state: &mut AppState,
    plan: &OutputTransaction,
    artifact: &ArtifactIdentity,
) -> Result<(), serde_json::Error> {
    output(
        state,
        OutputDelta::OutputStarted {
            transaction: Box::new(plan.clone()),
        },
        true,
    )?;
    output(
        state,
        OutputDelta::StagingCreated {
            run_id: RUN,
            initial: DestructiveIdentity {
                size: 0,
                ..artifact.destructive.clone()
            },
        },
        true,
    )
}

fn assert_retained(
    mut state: AppState,
    artifact: RetainedArtifact,
    success: ItemOutcome,
) -> Result<AppState, serde_json::Error> {
    output(
        &mut state,
        OutputDelta::Retained {
            run_id: RUN,
            artifact: artifact.clone(),
        },
        true,
    )?;
    let Some(plan) = state.durable.outputs.get(&RUN) else {
        panic!("expected retained output");
    };
    let path = match artifact.location {
        RetainedLocation::Staging => &plan.staging,
        RetainedLocation::Destination => &plan.final_path,
    };
    assert_eq!(plan.retained_path(), Some(path.as_path()));
    assert_eq!(plan.settled_identity(), None);
    assert_eq!(
        plan.state,
        OutputState::Retained {
            artifact: artifact.clone()
        }
    );
    terminal(&mut state, success, false)?;
    let failure = ItemOutcome::Failed(source_failure(artifact.assessment));
    terminal(&mut state, failure.clone(), true)?;
    assert!(
        matches!(state.durable.queue.as_slice(), [item] if item.state == QueueItemState::Finished(failure))
    );
    Ok(state)
}

#[test]
fn encode_and_remux_conflicts_retain_verified_staging_and_preserve_qualified_search()
-> Result<(), serde_json::Error> {
    let artifact = artifact_identity("encoded", 7);
    for (target, input, destination, replacement) in modes() {
        for remux in [false, true] {
            let mut source = prepared_video();
            if remux {
                source.metadata.codec = VideoCodec::Av1;
                source.metadata.container = MediaContainer::Other("mp4".into());
            }
            let mut state = active(target.clone(), input, &source);
            if !remux {
                record_search(&mut state, SourceAssessment::Matched, true)?;
            }
            stage(
                &mut state,
                &plan(input, destination, replacement, &source),
                &artifact,
            )?;
            for (_, assessment) in source_cases(&source.binding.identity) {
                let mut state = state.clone();
                let matched = assessment == SourceAssessment::Matched;
                output(
                    &mut state,
                    OutputDelta::OutputReady {
                        run_id: RUN,
                        staging_identity: artifact.clone(),
                        assessment,
                    },
                    matched,
                )?;
                if !matched {
                    let success = if remux {
                        ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup)
                    } else {
                        ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup)
                    };
                    let state = assert_retained(
                        state,
                        RetainedArtifact {
                            identity: artifact.clone(),
                            assessment,
                            location: RetainedLocation::Staging,
                        },
                        success,
                    )?;
                    let source_key = &source.binding.content_key;
                    assert!(state.durable.conversion_runs.get(&RUN).is_some_and(|run| {
                        run.spec.content_key() == Some(source_key)
                            && run.search_assessment
                                == (!remux).then_some(SourceAssessment::Matched)
                    }));
                    assert!(state.durable.records.get(source_key).is_some_and(|record| {
                        record.verdict.is_none()
                            && crate::policy::select_analysis(record, &verified_execution())
                                == (!remux).then(verified_analysis)
                    }));
                    assert_unmeasured(&state, source.metadata.size_bytes);
                }
            }
        }
    }
    Ok(())
}

fn assert_unmeasured(state: &AppState, observed_size: u64) {
    let found = observations(&state.durable);
    let [native] = found.as_slice() else {
        panic!("expected one failed observation");
    };
    assert_eq!(
        native.source.as_ref().map(|facts| facts.size_bytes),
        Some(observed_size)
    );
    let observation = Observation::Native(Box::new(native.clone()));
    let facts = HistoryBrowseFacts::of(&observation);
    assert_eq!(
        (facts.before, facts.after, facts.change),
        (None, None, None)
    );
    assert_eq!(observation.decisive_fact(), None);
    assert_eq!(observation.statistics_fact(), None);
    assert_eq!(observation.prediction_pair(), None);
    assert_eq!(HistoryOutcome::of(&observation), HistoryOutcome::Failed);
    assert_eq!(
        (
            state.aggregates.completed,
            state.aggregates.remuxed,
            state.aggregates.failed
        ),
        (0, 0, 1)
    );
}

#[test]
fn recovery_rechecks_the_source_until_settlement() -> Result<(), serde_json::Error> {
    use DestructiveObservation::{Absent, Present};
    use OutputRecoveryAction::{Append, DeleteOriginal, Promote};

    let source = prepared_video();
    let artifact = artifact_identity("encoded", 7);
    for (target, input, destination, replacement) in modes() {
        let plan = plan(input, destination, replacement, &source);
        let mut ready = active(target, input, &source);
        record_search(&mut ready, SourceAssessment::Matched, true)?;
        stage(&mut ready, &plan, &artifact)?;
        output(
            &mut ready,
            OutputDelta::OutputReady {
                run_id: RUN,
                staging_identity: artifact.clone(),
                assessment: SourceAssessment::Matched,
            },
            true,
        )?;

        let staged = FileSystemFacts {
            staging: Present(artifact.destructive.clone()),
            final_path: Some(plan.final_preimage.clone().map_or(Absent, Present)),
            original: Some(Present(plan.input_identity.clone())),
            staging_artifact: Some(artifact.clone()),
            final_artifact: None,
        };
        check_recovery(
            &ready,
            staged,
            RetainedLocation::Staging,
            &artifact,
            Promote {
                staging: plan.staging.clone(),
                final_path: plan.final_path.clone(),
                expected_staging: artifact.clone(),
                expected_final: plan.final_preimage.clone(),
            },
        )?;

        let commit = OutputDelta::OutputCommitted {
            run_id: RUN,
            final_identity: artifact.clone(),
        };
        let published = FileSystemFacts {
            staging: Absent,
            final_path: Some(Present(artifact.destructive.clone())),
            original: Some(Present(if replacement == Replacement::ReplaceInPlace {
                artifact.destructive.clone()
            } else {
                plan.input_identity.clone()
            })),
            staging_artifact: None,
            final_artifact: Some(artifact.clone()),
        };
        check_recovery(
            &ready,
            published.clone(),
            RetainedLocation::Destination,
            &artifact,
            Append(commit.clone()),
        )?;
        output(&mut ready, commit, true)?;

        if replacement == Replacement::RetireOriginal {
            let intent = OutputDelta::RetireOriginalIntent { run_id: RUN };
            check_recovery(
                &ready,
                published.clone(),
                RetainedLocation::Destination,
                &artifact,
                Append(intent.clone()),
            )?;
            output(&mut ready, intent, true)?;
            check_recovery(
                &ready,
                published,
                RetainedLocation::Destination,
                &artifact,
                DeleteOriginal {
                    path: plan.input.clone(),
                    expected_original: plan.input_identity.clone(),
                    expected_final: artifact.destructive.clone(),
                },
            )?;
            output(
                &mut ready,
                OutputDelta::OriginalRetired { run_id: RUN },
                true,
            )?;
        }
        terminal(
            &mut ready,
            ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            true,
        )?;
    }
    Ok(())
}

fn check_recovery(
    state: &AppState,
    mut facts: FileSystemFacts,
    location: RetainedLocation,
    identity: &ArtifactIdentity,
    matched: OutputRecoveryAction,
) -> Result<(), serde_json::Error> {
    use OutputRecoveryAction::Append;

    let Some(plan) = state.durable.outputs.get(&RUN) else {
        panic!("recovery must start from a journaled output");
    };
    let Some(DestructiveObservation::Present(expected)) = facts.original.take() else {
        panic!("fixture must start with a matching original");
    };
    if plan.replacement == Replacement::ReplaceInPlace && location == RetainedLocation::Destination
    {
        let unverified = FileSystemFacts {
            final_path: None,
            final_artifact: None,
            ..facts.clone()
        };
        assert!(matches!(
            recover_output(plan, &unverified),
            OutputRecoveryAction::Conflict(crate::RecoveryConflict {
                kind: crate::ConflictKind::InspectionFailed,
                ..
            })
        ));
    }
    for (original, assessment) in source_cases(&expected) {
        facts.original = original;
        let action = recover_output(plan, &facts);
        match assessment {
            SourceAssessment::Matched => assert_eq!(action, matched),
            SourceAssessment::Absent if matches!(plan.state, OutputState::RetireIntent { .. }) => {
                assert_eq!(action, Append(OutputDelta::OriginalRetired { run_id: RUN }));
            }
            _ => {
                let artifact = RetainedArtifact {
                    identity: identity.clone(),
                    assessment,
                    location,
                };
                assert_eq!(
                    action,
                    Append(OutputDelta::Retained {
                        run_id: RUN,
                        artifact: artifact.clone()
                    })
                );
                assert_retained(
                    state.clone(),
                    artifact,
                    ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
                )?;
            }
        }
    }
    Ok(())
}

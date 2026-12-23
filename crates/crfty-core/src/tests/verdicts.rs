use std::path::PathBuf;

use crate::policy::{Eligibility, evaluate_eligibility};
use crate::test_support::{
    artifact_identity, converted_verdict, destructive_identity, media_observation,
    not_worthwhile_verdict, transaction, verified_analysis, verified_execution,
};
use crate::{
    AnalysisIntent, ClaimId, ContentKey, Crf, DecodeMode, DestructiveIdentity, DurableDelta,
    DurationMs, EncodeCompletion, FailureFacts, FailureKind, FileRecord, FileTimeNs, ItemOutcome,
    JobAction, JobPhase, MediaContainer, MediaSkipReason, Operation, OutputDelta, OutputState,
    OutputTarget, PhaseSpan, PolicySkipReason, QualityMetric, QualityScore, QualityTarget,
    QueueItemId, RemuxCompletion, Replacement, RunId, UnixMillis, VideoCodec, select_job_action,
};

#[test]
fn policy_uses_post_rotation_pixel_floor_and_typed_av1_decisions() {
    let mut metadata = media_observation("policy").metadata;
    metadata.width = 640;
    metadata.height = 1_000;
    metadata.rotation_degrees = 90;
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Skip(MediaSkipReason::LowResolution {
            pixels: 640_000,
            minimum: crate::policy::MIN_VIDEO_PIXELS,
        })
    );

    metadata.width = 1_280;
    metadata.height = 720;
    metadata.codec = VideoCodec::Av1;
    metadata.container = MediaContainer::Matroska;
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Skip(MediaSkipReason::AlreadyAv1Matroska)
    );
    metadata.container = MediaContainer::Other("mov,mp4".to_owned());
    assert_eq!(
        evaluate_eligibility(&metadata, Operation::Convert),
        Eligibility::Remux
    );
    let record = FileRecord::new(metadata.clone(), crate::UnixMillis(10));
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution()
        ),
        JobAction::Remux
    );
    assert!(matches!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution()
        ),
        JobAction::Analyze { .. }
    ));
}

/// Fold-level verdict fixture: media observed, run prepared against the
/// content, and an output transaction inserted directly in the given state
/// (the structural fold does not validate transitions).
fn verdict_fixture(
    run: u64,
    key: Option<&str>,
    output: Option<OutputState>,
) -> crate::DurableState {
    let mut state = crate::DurableState::default();
    let deltas = [
        Some(DurableDelta::MediaObserved {
            observation: Box::new(media_observation("verdict-content")),
        }),
        Some(DurableDelta::ItemPrepared {
            observation: None,
            spec: Box::new(crate::JobSpec {
                slot: crate::ExecutionSlotId::LOCAL,
                remote_platform: None,
                background_cores: None,
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id: RunId(run),
                input: PathBuf::from("video.mkv"),
                source: key.map(|key| crate::PreparedSource::from(&media_observation(key))),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: crate::OverwriteDecision::FollowSettings,
                },
                execution: verified_execution(),
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            }),
        }),
        output.map(|state| {
            let mut transaction = transaction(state, Replacement::KeepOriginal);
            transaction.run_id = RunId(run);
            DurableDelta::Output(OutputDelta::OutputStarted {
                transaction: Box::new(transaction),
            })
        }),
    ];
    for delta in deltas.into_iter().flatten() {
        crate::fold(&mut state, &delta);
    }
    state
}

fn fold_finished(state: &mut crate::DurableState, run: u64, outcome: ItemOutcome, at: u64) {
    crate::fold(
        state,
        &DurableDelta::ItemFinished {
            stage: crate::TerminalStage::Prepared,
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(run),
            outcome,
            at: UnixMillis(at),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        },
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn decisive_outcomes_upsert_the_record_verdict() {
    let key = "verdict-content";
    let record_verdict = |state: &crate::DurableState| {
        state
            .records
            .get(&ContentKey(key.to_owned()))
            .expect("content record")
            .verdict
            .clone()
    };

    // A settled success names its output content and decides the record.
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: artifact_identity("ck-out", 20),
        }),
    );
    fold_finished(
        &mut state,
        3,
        ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        5_000,
    );
    assert_eq!(
        record_verdict(&state),
        Some(crate::Verdict {
            kind: crate::VerdictKind::Converted {
                output_content_key: ContentKey("ck-out".to_owned()),
                input_size: None,
                output_size: None,
                encoding_time: None,
                crf: None,
                metric: QualityMetric::Vmaf,
                score: None,
                target: None,
            },
            source_run: RunId(3),
            decided_at: UnixMillis(5_000),
        })
    );

    // An unsettled success cannot name its artifact: no verdict.
    let mut unsettled = verdict_fixture(3, Some(key), Some(OutputState::Started));
    fold_finished(
        &mut unsettled,
        3,
        ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        5_000,
    );
    assert_eq!(record_verdict(&unsettled), None);

    // Not-worthwhile records the summary targets from the run's execution.
    let mut skipped = verdict_fixture(3, Some(key), None);
    fold_finished(
        &mut skipped,
        3,
        ItemOutcome::NotWorthwhile {
            attempts: Vec::new(),
        },
        6_000,
    );
    assert_eq!(
        record_verdict(&skipped),
        Some(crate::Verdict {
            kind: crate::VerdictKind::NotWorthwhile {
                best_prediction: None,
                metric: QualityMetric::Vmaf,
                fallback: verified_execution().fallback,
            },
            source_run: RunId(3),
            decided_at: UnixMillis(6_000),
        })
    );

    // Indecisive outcomes leave the standing verdict untouched.
    fold_finished(
        &mut skipped,
        3,
        ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
        7_000,
    );
    assert_eq!(
        record_verdict(&skipped).map(|verdict| verdict.decided_at),
        Some(UnixMillis(6_000))
    );

    // Without a content key there is nothing to decide about.
    let mut keyless = verdict_fixture(3, None, None);
    fold_finished(
        &mut keyless,
        3,
        ItemOutcome::NotWorthwhile {
            attempts: Vec::new(),
        },
        6_000,
    );
    assert_eq!(record_verdict(&keyless), None);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn latest_decisive_run_wins_the_verdict() {
    let key = "verdict-content";
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: artifact_identity("ck-out", 20),
        }),
    );
    fold_finished(
        &mut state,
        3,
        ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        5_000,
    );
    // A later run against the same content re-decides it.
    crate::fold(
        &mut state,
        &DurableDelta::ItemPrepared {
            observation: None,
            spec: Box::new(crate::JobSpec {
                slot: crate::ExecutionSlotId::LOCAL,
                remote_platform: None,
                background_cores: None,
                item_id: QueueItemId(2),
                claim_id: ClaimId(8),
                run_id: RunId(9),
                input: PathBuf::from("video.mkv"),
                source: Some(crate::PreparedSource::from(&media_observation(key))),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: crate::OverwriteDecision::FollowSettings,
                },
                execution: verified_execution(),
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            }),
        },
    );
    crate::fold(
        &mut state,
        &DurableDelta::ItemFinished {
            stage: crate::TerminalStage::Prepared,
            item_id: QueueItemId(2),
            claim_id: ClaimId(8),
            run_id: RunId(9),
            outcome: ItemOutcome::NotWorthwhile {
                attempts: Vec::new(),
            },
            at: UnixMillis(9_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        },
    );
    let verdict = state
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(verdict.source_run, RunId(9));
    assert!(matches!(
        verdict.kind,
        crate::VerdictKind::NotWorthwhile { .. }
    ));
}

#[test]
fn verdict_freshness_is_a_full_identity_match_against_the_settled_output() {
    let converted = crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: None,
            output_size: None,
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: RunId(3),
        decided_at: UnixMillis(5_000),
    };
    let settled = destructive_identity("out", 42);
    assert!(crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&settled),
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&settled),
        crate::TimestampReliability::CoarseOrRecent,
    ));
    // Changed size or modification time: the file is no longer the output.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            size: 43,
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            modified_ns: Some(FileTimeNs(7)),
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    // One side missing its modification time is not a match.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        Some(&DestructiveIdentity {
            modified_ns: None,
            ..settled.clone()
        }),
        crate::TimestampReliability::Reliable,
    ));
    // Even full file-id/size equality is conservative when mtime is unknown.
    let unstamped = DestructiveIdentity {
        modified_ns: None,
        ..destructive_identity("out", 42)
    };
    assert!(!crate::verdict_applies(
        &converted,
        Some(&unstamped),
        Some(&unstamped),
        crate::TimestampReliability::Reliable,
    ));
    // Missing file or pruned/unsettled transaction: no answer, not fresh.
    assert!(!crate::verdict_applies(
        &converted,
        Some(&settled),
        None,
        crate::TimestampReliability::Reliable,
    ));
    assert!(!crate::verdict_applies(
        &converted,
        None,
        Some(&settled),
        crate::TimestampReliability::Reliable,
    ));

    // Not-worthwhile is content-keyed; path state is irrelevant.
    let not_worthwhile = crate::Verdict {
        kind: crate::VerdictKind::NotWorthwhile {
            best_prediction: None,
            metric: QualityMetric::Vmaf,
            fallback: Default::default(),
        },
        source_run: RunId(3),
        decided_at: UnixMillis(5_000),
    };
    assert!(crate::verdict_applies(
        &not_worthwhile,
        None,
        None,
        crate::TimestampReliability::Unknown,
    ));
}

#[test]
fn claim_short_circuits_content_with_a_decisive_verdict() {
    let metadata = media_observation("claim-content").metadata;
    let mut record = FileRecord::new(metadata.clone(), crate::UnixMillis(10));
    record.verdict = Some(converted_verdict(RunId(4)));

    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution(),
        ),
        JobAction::Skip {
            reason: PolicySkipReason::ProbableDuplicate {
                source_run: RunId(4),
            },
        }
    );
    // Refresh and Analyze both proceed past the verdict.
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::Refresh,
            &verified_execution(),
        ),
        JobAction::Encode {
            selected_analysis: None,
        }
    );
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution(),
        ),
        JobAction::Analyze {
            selected_analysis: None,
        }
    );
    // A media-fact skip outranks the verdict.
    let mut small = metadata.clone();
    small.width = 640;
    small.height = 480;
    assert_eq!(
        select_job_action(
            Some(&small),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution(),
        ),
        JobAction::Skip {
            reason: PolicySkipReason::Media(MediaSkipReason::LowResolution {
                pixels: 640 * 480,
                minimum: crate::policy::MIN_VIDEO_PIXELS,
            }),
        }
    );
    // The verdict outranks the remux branch: re-remuxing already-processed
    // content is still duplicate work.
    let mut av1_mp4 = metadata.clone();
    av1_mp4.codec = VideoCodec::Av1;
    av1_mp4.container = MediaContainer::Other("mp4".to_owned());
    assert_eq!(
        select_job_action(
            Some(&av1_mp4),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution(),
        ),
        JobAction::Skip {
            reason: PolicySkipReason::ProbableDuplicate {
                source_run: RunId(4),
            },
        }
    );
    record.verdict = None;
    assert_eq!(
        select_job_action(
            Some(&av1_mp4),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &verified_execution(),
        ),
        JobAction::Remux
    );
}

#[test]
fn claim_not_worthwhile_skip_respects_the_fallback_floor() {
    let metadata = media_observation("claim-floor").metadata;
    let mut record = FileRecord::new(metadata.clone(), crate::UnixMillis(10));
    record.verdict = Some(not_worthwhile_verdict(RunId(4)));
    let execution = verified_execution();
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &execution,
        ),
        JobAction::Skip {
            reason: PolicySkipReason::NotWorthwhile {
                source_run: RunId(4),
            },
        }
    );
    // A ladder reaching below the decided floor is untried ground.
    let mut deeper = execution.clone();
    deeper.fallback = crate::test_support::range(95, 89, 1);
    assert_eq!(
        select_job_action(
            Some(&metadata),
            Some(&record),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            &deeper,
        ),
        JobAction::Encode {
            selected_analysis: None,
        }
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn finished_verdict_absorbs_the_measured_summary() {
    let key = "verdict-content";
    let mut state = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: artifact_identity("ck-out", 20),
        }),
    );
    crate::fold(
        &mut state,
        &DurableDelta::AnalysisRecorded {
            other_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            result: Box::new(verified_analysis()),
        },
    );
    crate::fold(
        &mut state,
        &DurableDelta::ItemFinished {
            stage: crate::TerminalStage::Prepared,
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            outcome: ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                input_size: 10_000,
                output_size: 4_000,
                encode_decode: DecodeMode::Software,
            }),
            at: UnixMillis(5_000),
            phase_spans: vec![
                PhaseSpan {
                    phase: JobPhase::Analyzing,
                    duration: DurationMs(30_000),
                },
                PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(100_000),
                },
                PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(20_000),
                },
                PhaseSpan {
                    phase: JobPhase::Verifying,
                    duration: DurationMs(5_000),
                },
            ],
            searches: Vec::new(),
        },
    );
    let verdict = state
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::Converted {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: Some(10_000),
            output_size: Some(4_000),
            encoding_time: Some(DurationMs(120_000)),
            crf: Some(Crf(30_000)),
            metric: QualityMetric::Vmaf,
            score: Some(QualityScore(9_500)),
            target: Some(QualityTarget(95)),
        }
    );

    // A remux carries its sizes and nothing analysis-shaped.
    let mut remuxed = verdict_fixture(
        3,
        Some(key),
        Some(OutputState::Committed {
            final_identity: artifact_identity("ck-out", 20),
        }),
    );
    crate::fold(
        &mut remuxed,
        &DurableDelta::ItemFinished {
            stage: crate::TerminalStage::Prepared,
            item_id: QueueItemId(1),
            claim_id: ClaimId(2),
            run_id: RunId(3),
            outcome: ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size: 10_000,
                output_size: 9_800,
            }),
            at: UnixMillis(5_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        },
    );
    let verdict = remuxed
        .records
        .get(&ContentKey(key.to_owned()))
        .expect("content record")
        .verdict
        .clone()
        .expect("standing verdict");
    assert_eq!(
        verdict.kind,
        crate::VerdictKind::Remuxed {
            output_content_key: ContentKey("ck-out".to_owned()),
            input_size: Some(10_000),
            output_size: Some(9_800),
        }
    );
}

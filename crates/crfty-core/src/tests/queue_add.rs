use std::path::PathBuf;

use crate::test_support::{
    active_state, add_command, add_request, added_without_skips, apply_ok, apply_rejected,
    artifact_identity, basic_scan_state, converted_verdict, destructive_identity,
    media_observation, not_worthwhile_verdict, transaction,
};
use crate::{
    AnalysisIntent, AppState, Command, ContentKey, DestructiveIdentity, DurableDelta, ItemOutcome,
    MediaContainer, MediaSkipReason, Operation, OutputState, OutputTarget, PathHash,
    PolicySkipReason, QueueAddRequest, QueueAddSkipReason, QueueAdmissionSkipReason, QueueItemId,
    QueueItemState, Replacement, RunId, SessionState, SuccessReply, VideoCodec,
};

#[test]
fn rejection_after_a_valid_queue_request_preserves_all_application_state() {
    let mut state = basic_scan_state();
    let before = state.clone();
    let mut invalid = add_request("second.mkv");
    invalid.parameters.output_target = OutputTarget::Suffix {
        suffix: String::new(),
    };
    let rejection = apply_rejected(
        &mut state,
        Command::AddToQueue {
            requests: vec![add_request("first.mkv"), invalid],
        },
    );
    assert_eq!(rejection.reason, "output suffix cannot be empty");
    assert_eq!(state, before);
}

/// A durable state with one observed path/record, optionally carrying a
/// standing verdict. Returns the bound path hash and its full destructive
/// identity (the "file is unchanged" probe).
#[expect(clippy::expect_used, reason = "fixture setup")]
fn enqueue_fixture(
    verdict: Option<crate::Verdict>,
) -> (crate::DurableState, PathHash, DestructiveIdentity) {
    let observation = media_observation("enqueue-content");
    let path_hash = observation.path_hash.clone();
    let identity = observation.binding.identity.clone();
    let content_key = observation.binding.content_key.clone();
    let mut durable = crate::DurableState::default();
    crate::fold(
        &mut durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation),
        },
    );
    if let Some(verdict) = verdict {
        durable
            .records
            .get_mut(&content_key)
            .expect("observed record")
            .verdict = Some(verdict);
    }
    (durable, path_hash, identity)
}

#[test]
fn enqueue_disposition_is_verdict_aware_and_identity_gated() {
    // Unknown path: nothing cached, nothing to skip on.
    assert_eq!(
        crate::evaluate_enqueue(
            &crate::DurableState::default(),
            &PathHash("path-unknown".to_owned()),
            None,
            crate::TimestampReliability::Unknown,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );

    let (durable, path_hash, identity) = enqueue_fixture(Some(not_worthwhile_verdict(RunId(9))));
    let cases: [(
        Option<&DestructiveIdentity>,
        Operation,
        AnalysisIntent,
        Option<QueueAddSkipReason>,
    ); 4] = [
        (
            Some(&identity),
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
            Some(QueueAddSkipReason::Policy(
                PolicySkipReason::NotWorthwhile {
                    source_run: RunId(9),
                },
            )),
        ),
        // Analyze adds are never verdict-filtered.
        (
            Some(&identity),
            Operation::Analyze,
            AnalysisIntent::ReuseIfFresh,
            None,
        ),
        // Refresh is the explicit escape hatch.
        (
            Some(&identity),
            Operation::Convert,
            AnalysisIntent::Refresh,
            None,
        ),
        // A missing identity cannot establish the binding still describes the
        // file, so no verdict-based skip fires.
        (None, Operation::Convert, AnalysisIntent::ReuseIfFresh, None),
    ];
    for (identity, operation, intent, expected) in cases {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                identity,
                crate::TimestampReliability::Reliable,
                operation,
                intent,
            ),
            expected,
            "operation {operation:?} intent {intent:?}"
        );
    }

    // A changed file at the known path (stale identity) is re-queueable.
    let changed = DestructiveIdentity {
        size: identity.size + 1,
        ..identity.clone()
    };
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&changed),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );

    // Fresh binding + Converted verdict: the content itself was already
    // processed, so re-converting is duplicate work.
    let (durable, path_hash, identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(QueueAddSkipReason::Policy(
            PolicySkipReason::ProbableDuplicate {
                source_run: RunId(9),
            }
        ))
    );
    for reliability in [
        crate::TimestampReliability::Unknown,
        crate::TimestampReliability::CoarseOrRecent,
    ] {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                Some(&identity),
                reliability,
                Operation::Convert,
                AnalysisIntent::ReuseIfFresh,
            ),
            None
        );
    }
}

#[test]
fn enqueue_recognizes_the_replace_mode_output_without_a_fresh_binding() {
    // Replace-mode aftermath: the binding still names the ORIGINAL content
    // (source identity size 10_000), but the file now at the path is the settled output of
    // run 9 (size 42). Recognition rides on the output identity alone.
    let (mut durable, path_hash, _identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    durable.outputs.insert(
        RunId(9),
        transaction(
            OutputState::Retired {
                final_identity: artifact_identity("out", 42),
            },
            Replacement::RetireOriginal,
        ),
    );
    let output_identity = destructive_identity("out", 42);
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(QueueAddSkipReason::AlreadyConverted {
            source_run: RunId(9),
        })
    );
    for reliability in [
        crate::TimestampReliability::Unknown,
        crate::TimestampReliability::CoarseOrRecent,
    ] {
        assert_eq!(
            crate::evaluate_enqueue(
                &durable,
                &path_hash,
                Some(&output_identity),
                reliability,
                Operation::Convert,
                AnalysisIntent::ReuseIfFresh,
            ),
            None
        );
    }
    // Refresh bypasses even output recognition.
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::Refresh,
        ),
        None
    );
    // A file that matches neither the output nor the original binding is new
    // content at a known path: accept.
    let unrelated = destructive_identity("unrelated", 43);
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&unrelated),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
    // An unsettled or pruned transaction has no artifact to answer for.
    durable.outputs.insert(
        RunId(9),
        transaction(
            OutputState::Ready {
                staging_identity: artifact_identity("out", 42),
            },
            Replacement::RetireOriginal,
        ),
    );
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&output_identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn enqueue_filters_ineligible_cached_metadata_only_when_fresh() {
    let (mut durable, path_hash, identity) = enqueue_fixture(None);
    {
        let record = durable
            .records
            .get_mut(&ContentKey("enqueue-content".to_owned()))
            .expect("observed record");
        record.metadata.codec = VideoCodec::Av1;
        record.metadata.container = MediaContainer::Matroska;
    }
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        Some(QueueAddSkipReason::Policy(PolicySkipReason::Media(
            MediaSkipReason::AlreadyAv1Matroska
        )))
    );
    // Media-fact skips ignore intent: refreshing cannot make a file eligible.
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::Refresh,
        ),
        Some(QueueAddSkipReason::Policy(PolicySkipReason::Media(
            MediaSkipReason::AlreadyAv1Matroska
        )))
    );
    // Stale identity: the cached metadata no longer answers for the file.
    let changed = DestructiveIdentity {
        size: identity.size + 1,
        ..identity.clone()
    };
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&changed),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
    // Av1 outside Matroska is remux-eligible work, not a skip.
    {
        let record = durable
            .records
            .get_mut(&ContentKey("enqueue-content".to_owned()))
            .expect("observed record");
        record.metadata.container = MediaContainer::Other("mp4".to_owned());
    }
    assert_eq!(
        crate::evaluate_enqueue(
            &durable,
            &path_hash,
            Some(&identity),
            crate::TimestampReliability::Reliable,
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        ),
        None
    );
}

#[test]
fn add_many_judges_each_request_and_reports_one_summary() {
    // A fresh-bound path whose content carries a Converted verdict — the
    // enqueue tier's ProbableDuplicate case.
    let (durable, path_hash, identity) = enqueue_fixture(Some(converted_verdict(RunId(9))));
    let mut state = AppState {
        durable,
        ..AppState::default()
    };
    let mut refresh = add_request("known-again.mkv");
    refresh.parameters.intent = AnalysisIntent::Refresh;
    let batch = Command::AddToQueue {
        requests: vec![
            // Fresh binding + decisive verdict: filtered at add.
            QueueAddRequest {
                path_hash: Some(path_hash.clone()),
                identity: Some(identity.clone()),
                timestamp_reliability: crate::TimestampReliability::Reliable,
                ..add_request("known.mkv")
            },
            // No enqueue facts: fails open and enqueues.
            add_request("new.mkv"),
            // Same path as a request accepted earlier in this batch.
            add_request("new.mkv"),
            // Refresh bypasses the verdict skip even on the known content.
            QueueAddRequest {
                path_hash: Some(path_hash),
                identity: Some(identity),
                timestamp_reliability: crate::TimestampReliability::Reliable,
                ..refresh
            },
        ],
    };
    let applied = apply_ok(&mut state, batch);
    let added_ids: Vec<QueueItemId> = state.durable.queue.iter().map(|item| item.id).collect();
    assert_eq!(added_ids, vec![QueueItemId(1), QueueItemId(2)]);
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 2,
            skipped: vec![
                (
                    QueueAddSkipReason::Policy(PolicySkipReason::ProbableDuplicate {
                        source_run: RunId(9)
                    }),
                    1
                ),
                (
                    QueueAddSkipReason::Admission(QueueAdmissionSkipReason::AlreadyQueued),
                    1
                ),
            ],
        })
    );
}

#[test]
fn add_summary_buckets_skips_by_kind_in_first_seen_order() {
    let mut state = AppState::default();
    let mut requests = Vec::new();
    for (content, codec, width) in [
        ("narrow", VideoCodec::H264, 640),
        ("av1", VideoCodec::Av1, 1_280),
        ("narrower", VideoCodec::H264, 320),
    ] {
        let mut observation = media_observation(content);
        observation.metadata.codec = codec;
        observation.metadata.width = width;
        requests.push(QueueAddRequest {
            path_hash: Some(observation.path_hash.clone()),
            identity: Some(observation.binding.identity.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
            ..add_request(format!("{content}.mkv"))
        });
        crate::fold(
            &mut state.durable,
            &DurableDelta::MediaObserved {
                observation: Box::new(observation),
            },
        );
    }
    requests.extend([add_request("fresh.mkv"), add_request("fresh.mkv")]);
    let applied = apply_ok(&mut state, Command::AddToQueue { requests });
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 1,
            skipped: vec![
                (
                    QueueAddSkipReason::Policy(PolicySkipReason::Media(
                        MediaSkipReason::LowResolution {
                            pixels: 640 * 720,
                            minimum: 921_600,
                        }
                    )),
                    2
                ),
                (
                    QueueAddSkipReason::Policy(PolicySkipReason::Media(
                        MediaSkipReason::AlreadyAv1Matroska
                    )),
                    1
                ),
                (
                    QueueAddSkipReason::Admission(QueueAdmissionSkipReason::AlreadyQueued),
                    1
                ),
            ],
        })
    );
}

#[cfg(any(unix, windows))]
#[test]
fn unpersistable_paths_are_skipped_on_add_and_rejected_on_edit_and_retry() {
    #[cfg(unix)]
    let unsupported = {
        use std::os::unix::ffi::OsStringExt;
        std::ffi::OsString::from_vec(vec![0xff])
    };
    #[cfg(windows)]
    let unsupported = {
        use std::os::windows::ffi::OsStringExt;
        std::ffi::OsString::from_wide(&[0xd800])
    };
    let mut unsupported_output = add_request("video.mkv");
    unsupported_output.parameters.output_target = OutputTarget::SeparateFolder {
        directory: PathBuf::from("output"),
        source_root: Some(PathBuf::from(unsupported.clone())),
    };
    let patch = crate::QueueItemEdit::from(unsupported_output.parameters.clone());
    let mut state = AppState::default();
    let applied = apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![
                add_request(unsupported),
                unsupported_output,
                add_request("other.mkv"),
            ],
        },
    );
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 1,
            skipped: vec![(
                QueueAddSkipReason::Admission(QueueAdmissionSkipReason::PathNotPersistable),
                2
            )],
        })
    );
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(1)]
    );
    let item_id = QueueItemId(1);
    let before = state.clone();
    apply_rejected(
        &mut state,
        Command::Queue(crate::QueueCommand::Edit {
            item_id,
            patch: patch.clone(),
        }),
    );
    assert_eq!(state, before);
    if let [item] = state.durable.queue.as_mut_slice() {
        item.state = crate::QueueItemState::Finished(ItemOutcome::Stopped);
    }
    let before = state.clone();
    let rejection = apply_rejected(
        &mut state,
        Command::Queue(crate::QueueCommand::Retry {
            item_id,
            patch: Some(patch),
        }),
    );
    assert!(rejection.reason.contains("cannot be stored"));
    assert_eq!(state, before);
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn add_many_skips_a_queued_path_until_it_finishes() {
    let mut state = AppState::default();
    let first = apply_ok(&mut state, add_command("video.mkv"));
    assert_eq!(first.reply, added_without_skips(1));
    // The path is pending: a re-add counts into the summary and adds nothing.
    let readd = apply_ok(&mut state, add_command("video.mkv"));
    assert!(readd.durable.is_none());
    assert_eq!(
        readd.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 0,
            skipped: vec![(
                QueueAddSkipReason::Admission(QueueAdmissionSkipReason::AlreadyQueued),
                1
            )],
        })
    );
    // Once the standing item is finished, the same path enqueues again.
    state.durable.queue.first_mut().expect("queued item").state =
        QueueItemState::Finished(ItemOutcome::Stopped);
    let after_finish = apply_ok(&mut state, add_command("video.mkv"));
    assert!(after_finish.durable.is_some());
    assert_eq!(state.durable.queue.len(), 2);
}

#[test]
fn add_many_allocates_ids_only_for_accepted_requests() {
    let mut state = AppState::default();
    let _first = apply_ok(&mut state, add_command("one.mkv"));
    let applied = apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![
                add_request("one.mkv"),
                add_request("two.mkv"),
                add_request("two.mkv"),
                add_request("three.mkv"),
            ],
        },
    );
    assert_eq!(
        applied.reply,
        SuccessReply::QueueAdded(crate::QueueAddSummary {
            added: 2,
            skipped: vec![(
                QueueAddSkipReason::Admission(QueueAdmissionSkipReason::AlreadyQueued),
                2
            )]
        })
    );
    assert_eq!(
        state
            .durable
            .queue
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![QueueItemId(1), QueueItemId(2), QueueItemId(3)]
    );
    assert_eq!(state.durable.queue_item_id_high_water, 3);
}

#[test]
fn add_many_is_allowed_while_a_session_runs() {
    let mut state = active_state();
    assert_eq!(state.session, SessionState::Running);
    let applied = apply_ok(&mut state, add_command("late.mkv"));
    assert_eq!(applied.reply, added_without_skips(1));
    assert!(applied.durable.is_some());
}

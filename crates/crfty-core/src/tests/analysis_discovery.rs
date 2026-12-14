use crate::test_support::{
    analysis_display, apply_ok, apply_rejected, discovered_entry, verified_tools,
};
use crate::{
    AnalysisActivity, AnalysisCommand, AnalysisDelta, AnalysisDirectoryFailure, AnalysisFileScan,
    AnalysisGenerationId, AnalysisRowEntry, AnalysisRowId, AppState, Applied, Command,
    DiscoveredKind, DiscoveryOrigin, EphemeralDelta, SuccessReply,
};

fn discover_root(state: &mut AppState, root: &str, generation: AnalysisGenerationId) {
    let started = apply_ok(
        state,
        Command::Analysis(AnalysisCommand::Begin {
            roots: vec![analysis_display(root)],
        }),
    );
    assert_eq!(started.reply, SuccessReply::AnalysisStarted { generation });
    let discovered = apply_ok(
        state,
        Command::Analysis(AnalysisCommand::DiscoverEntries {
            generation,
            entries: vec![discovered_entry(1, DiscoveryOrigin::Root, root, root)],
        }),
    );
    assert!(matches!(
        discovered.ephemeral.as_slice(),
        [EphemeralDelta::Analysis(AnalysisDelta::RowsUpserted { rows, .. })]
            if matches!(rows.as_slice(), [row] if row.entry == AnalysisRowEntry::Folder { failure: None })
    ));
}

#[test]
fn discovery_only_adds_new_entries_with_known_folder_parents() {
    let mut state = AppState::default();
    let generation = AnalysisGenerationId(1);
    discover_root(&mut state, "root", generation);
    let file = |id, parent| {
        discovered_entry(
            id,
            DiscoveryOrigin::Child {
                parent: AnalysisRowId(parent),
                kind: DiscoveredKind::File,
            },
            "movie.mkv",
            "root/movie.mkv",
        )
    };
    let discovered = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::DiscoverEntries {
            generation,
            entries: vec![file(2, 1)],
        }),
    );
    assert!(matches!(
        discovered.ephemeral.as_slice(),
        [EphemeralDelta::Analysis(AnalysisDelta::RowsUpserted { rows, .. })]
            if matches!(rows.as_slice(), [row] if row.entry == AnalysisRowEntry::File { scan: AnalysisFileScan::Discovered })
    ));

    let before = state.clone();
    for (entries, reason) in [
        (vec![file(2, 1)], "Analysis discovery row IDs must increase"),
        (
            vec![file(3, 1), file(3, 1)],
            "Analysis discovery row IDs must increase",
        ),
        (vec![file(3, 9)], "Analysis discovery parent does not exist"),
        (
            vec![file(3, 2)],
            "Analysis discovery parent is not a folder",
        ),
    ] {
        let rejected = apply_rejected(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation,
                entries,
            }),
        );
        assert_eq!(rejected.reason, reason);
        assert_eq!(state, before);
    }
}

#[test]
fn directory_failure_updates_only_an_existing_folder_and_keeps_discovery_live() {
    let mut state = AppState::default();
    let generation = AnalysisGenerationId(1);
    discover_root(&mut state, "root", generation);
    let _ = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::DiscoverEntries {
            generation,
            entries: vec![discovered_entry(
                2,
                DiscoveryOrigin::Child {
                    parent: AnalysisRowId(1),
                    kind: DiscoveredKind::File,
                },
                "movie.mkv",
                "root/movie.mkv",
            )],
        }),
    );
    let fail = |id| {
        Command::Analysis(AnalysisCommand::FailDirectory {
            generation,
            row_id: AnalysisRowId(id),
            failure: AnalysisDirectoryFailure::EntriesUnavailable {
                count: 1,
                detail: "directory entry was unreadable".to_owned(),
            },
        })
    };
    let before = state.clone();
    for id in [2, 3] {
        let _ = apply_rejected(&mut state, fail(id));
        assert_eq!(state, before);
    }

    let failed = apply_ok(&mut state, fail(1));
    assert!(matches!(
        failed.ephemeral.as_slice(),
        [EphemeralDelta::Analysis(AnalysisDelta::RowsUpserted { rows, .. })]
            if matches!(rows.as_slice(), [row] if row.id == AnalysisRowId(1)
                && row.display_name == analysis_display("root")
                && row.display_path == analysis_display("root")
                && matches!(row.entry, AnalysisRowEntry::Folder {
                    failure: Some(AnalysisDirectoryFailure::EntriesUnavailable { count: 1, .. }),
                }))
    ));
    let before = state.clone();
    let _ = apply_rejected(&mut state, fail(1));
    let _ = apply_rejected(
        &mut state,
        Command::Analysis(AnalysisCommand::DiscoverEntries {
            generation,
            entries: vec![discovered_entry(
                3,
                DiscoveryOrigin::Child {
                    parent: AnalysisRowId(1),
                    kind: DiscoveredKind::File,
                },
                "late.mkv",
                "root/late.mkv",
            )],
        }),
    );
    assert_eq!(state, before);
    assert_eq!(
        state
            .analysis
            .current
            .as_ref()
            .map(|current| &current.activity),
        Some(&AnalysisActivity::Discovering)
    );
    let _ = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::FinishDiscovery { generation }),
    );
}

#[test]
fn activity_follows_stage_commands_and_rejects_stale_or_wrong_stage_work() {
    let mut state = AppState {
        tools: verified_tools(),
        ..AppState::default()
    };
    discover_root(&mut state, "first", AnalysisGenerationId(1));
    let generation = AnalysisGenerationId(2);
    discover_root(&mut state, "current", generation);
    let stale = AnalysisCommand::FinishDiscovery {
        generation: AnalysisGenerationId(1),
    };
    let discover = AnalysisCommand::DiscoverEntries {
        generation,
        entries: vec![discovered_entry(
            2,
            DiscoveryOrigin::Child {
                parent: AnalysisRowId(1),
                kind: DiscoveredKind::File,
            },
            "movie.mkv",
            "current/movie.mkv",
        )],
    };
    let fail_directory = AnalysisCommand::FailDirectory {
        generation,
        row_id: AnalysisRowId(1),
        failure: AnalysisDirectoryFailure::PermissionDenied,
    };
    let finish_discovery = AnalysisCommand::FinishDiscovery { generation };
    let begin_scan = AnalysisCommand::BeginBasicScan { generation };
    let finish_scan = AnalysisCommand::FinishBasicScan { generation };
    let fail_discovery = AnalysisCommand::FailDiscovery {
        generation,
        detail: "discovery exhausted".to_owned(),
    };
    let fail_scan = AnalysisCommand::FailBasicScan {
        generation,
        detail: "scan pool failed".to_owned(),
    };
    let cancel = AnalysisCommand::Cancel { generation };
    let steps = [
        (
            AnalysisActivity::Discovering,
            &finish_discovery,
            vec![&stale, &begin_scan, &finish_scan, &fail_scan],
            vec![&cancel, &fail_discovery],
        ),
        (
            AnalysisActivity::Discovered,
            &begin_scan,
            vec![
                &discover,
                &fail_directory,
                &finish_discovery,
                &finish_scan,
                &fail_discovery,
                &fail_scan,
            ],
            vec![&cancel],
        ),
        (
            AnalysisActivity::BasicScanning,
            &finish_scan,
            vec![
                &discover,
                &fail_directory,
                &finish_discovery,
                &begin_scan,
                &fail_discovery,
            ],
            vec![&cancel, &fail_scan],
        ),
        (
            AnalysisActivity::Ready,
            &begin_scan,
            vec![
                &discover,
                &fail_directory,
                &finish_discovery,
                &finish_scan,
                &fail_discovery,
                &fail_scan,
            ],
            vec![&cancel],
        ),
    ];
    for (activity, advance, rejected, endings) in steps {
        assert_eq!(
            state
                .analysis
                .current
                .as_ref()
                .map(|current| &current.activity),
            Some(&activity)
        );
        let before = state.clone();
        for command in rejected {
            let _ = apply_rejected(&mut state, Command::Analysis(command.clone()));
            assert_eq!(state, before);
        }
        for ending in endings {
            let mut ended = state.clone();
            let applied = apply_ok(&mut ended, Command::Analysis(ending.clone()));
            let expected = match ending {
                AnalysisCommand::FailDiscovery { detail, .. }
                | AnalysisCommand::FailBasicScan { detail, .. } => AnalysisActivity::Failed {
                    detail: detail.clone(),
                },
                _ => AnalysisActivity::Cancelled,
            };
            assert_eq!(
                applied.ephemeral,
                [EphemeralDelta::Analysis(AnalysisDelta::ActivityChanged {
                    generation,
                    activity: expected.clone(),
                })]
            );
            let before = ended.clone();
            for command in [
                &discover,
                &fail_directory,
                &finish_discovery,
                &begin_scan,
                &finish_scan,
                &fail_discovery,
                &fail_scan,
            ] {
                let _ = apply_rejected(&mut ended, Command::Analysis(command.clone()));
                assert_eq!(ended, before);
            }
            let repeated_cancel = Command::Analysis(cancel.clone());
            if expected == AnalysisActivity::Cancelled {
                assert_eq!(apply_ok(&mut ended, repeated_cancel), Applied::accepted());
            } else {
                let _ = apply_rejected(&mut ended, repeated_cancel);
            }
            assert_eq!(ended, before);
        }
        let _ = apply_ok(&mut state, Command::Analysis(advance.clone()));
    }
    assert_eq!(
        state
            .analysis
            .current
            .as_ref()
            .map(|current| &current.activity),
        Some(&AnalysisActivity::BasicScanning)
    );
}

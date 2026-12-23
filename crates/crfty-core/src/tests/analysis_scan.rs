mod benchmark;

use std::path::PathBuf;

use crate::test_support::{
    add_command, add_request, apply_ok, apply_rejected, artifact_identity, basic_scan_state,
    basic_scan_state_with_files, located_tools, media_observation, observe_row,
    reserve_and_prepare_observed, start_session, tool_revisions, transaction, verified_analysis,
    verified_execution, verified_tools, verified_tools_with_decoders,
};
use crate::{
    AnalysisCommand, AnalysisFileScan, AnalysisGenerationId, AnalysisIntent, AnalysisProfile,
    AnalysisResult, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisScanFailure, AppState,
    BasicScanDisposition, ClaimId, Command, ContentKey, ConversionRun, Crf, CurrentFileIdentity,
    DurableDelta, EphemeralDelta, ExecutionSettings, FileTimeNs, ItemOutcome, JobAction,
    MediaObservation, MediaSkipReason, Operation, OutputState, OutputTarget, PathBinding, PathHash,
    PolicySkipReason, Preparation, QualityMetric, QualityScore, QueueItemId, Replacement, RunId,
    SettingsCommand, SuccessReply, SystemCommand, ToolAvailability, ToolVerification, UnixMillis,
    VideoCodec, WorkerCommand,
};

#[test]
fn basic_scan_cache_hit_has_no_durable_write_and_stale_work_is_rejected() {
    let mut state = basic_scan_state();
    let observation = media_observation("cached");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(observation.clone()),
        },
    );
    let applied = apply_ok(
        &mut state,
        Command::InspectAnalysisFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(2),
            path_hash: observation.path_hash.clone(),
            current: CurrentFileIdentity::Present(observation.binding.identity.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
        },
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    assert!(applied.durable.is_none());
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(2)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned { content_key, .. }
        }) if content_key == &ContentKey("cached".to_owned())
    ));

    let _stale = apply_rejected(
        &mut state,
        Command::InspectAnalysisFile {
            generation: AnalysisGenerationId(2),
            row_id: AnalysisRowId(2),
            path_hash: observation.path_hash,
            current: CurrentFileIdentity::Present(observation.binding.identity),
            timestamp_reliability: crate::TimestampReliability::Reliable,
        },
    );
}

#[expect(clippy::expect_used, reason = "fixture inserted the source record")]
fn install_settled_output(
    state: &mut AppState,
) -> (MediaObservation, crate::ArtifactIdentity, RunId) {
    let source = media_observation("source-content");
    crate::fold(
        &mut state.durable,
        &DurableDelta::MediaObserved {
            observation: Box::new(source.clone()),
        },
    );
    let output = artifact_identity("output-content", 4_000);
    let run_id = RunId(9);
    state
        .durable
        .records
        .get_mut(&source.binding.content_key)
        .expect("source record")
        .verdict = Some(crate::Verdict {
        kind: crate::VerdictKind::Converted {
            output_content_key: output.content_key.clone(),
            input_size: Some(source.metadata.size_bytes),
            output_size: Some(output.destructive.size),
            encoding_time: None,
            crf: None,
            metric: QualityMetric::Vmaf,
            score: None,
            target: None,
        },
        source_run: run_id,
        decided_at: UnixMillis(1_000),
    });
    state.durable.conversion_runs.insert(
        run_id,
        ConversionRun {
            spec: crate::JobSpec {
                slot: crate::ExecutionSlotId::LOCAL,
                remote_platform: None,
                background_cores: None,
                item_id: QueueItemId(1),
                claim_id: ClaimId(2),
                run_id,
                input: PathBuf::from("movie.mkv"),
                source: Some(crate::PreparedSource::from(&source)),
                parameters: crate::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target: OutputTarget::Replace,
                    overwrite: crate::OverwriteDecision::FollowSettings,
                },
                execution: verified_execution(),
                action: JobAction::Skip {
                    reason: PolicySkipReason::Media(MediaSkipReason::AlreadyAv1Matroska),
                },
            },
            analysis: None,
            stage: crate::RunStage::Claimed,
        },
    );
    let mut settled = transaction(OutputState::Started, Replacement::RetireOriginal);
    settled.run_id = run_id;
    settled.state = OutputState::Retired {
        final_identity: output.clone(),
    };
    state.durable.outputs.insert(run_id, settled);

    (source, output, run_id)
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn basic_scan_recognizes_reliable_settled_output_before_stale_source_binding() {
    let mut state = basic_scan_state();
    let (source, output, run_id) = install_settled_output(&mut state);
    let applied = apply_ok(
        &mut state,
        Command::InspectAnalysisFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(2),
            path_hash: source.path_hash,
            current: CurrentFileIdentity::Present(output.destructive.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
        },
    );
    assert_eq!(
        applied.reply,
        SuccessReply::BasicScan(BasicScanDisposition::Complete)
    );
    assert!(applied.durable.is_none());
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(2)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::SettledOutput {
                source_content_key,
                output_content_key,
                metadata: None,
                ..
            }
        }) if source_content_key == &source.binding.content_key
            && output_content_key == &output.content_key
    ));

    let mut output_metadata = source.metadata.clone();
    output_metadata.codec = VideoCodec::Av1;
    output_metadata.size_bytes = output.destructive.size;
    let observed_output = MediaObservation {
        observed_at: crate::UnixMillis(10),
        changed_ns: None,
        path_hash: PathHash("replace-path".to_owned()),
        binding: PathBinding {
            identity: output.destructive,
            content_key: output.content_key.clone(),
        },
        metadata: output_metadata,
    };
    let applied = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(2),
            observation: Box::new(observed_output),
        }),
    );
    assert_eq!(applied.reply, SuccessReply::Accepted);
    assert!(matches!(
        applied.durable.as_slice(),
        [DurableDelta::MediaObserved { .. }]
    ));
    assert_no_status_corrections(&mut state, applied);
    let source_record = state
        .durable
        .records
        .get(&source.binding.content_key)
        .expect("source record after output observation");
    assert_eq!(
        source_record
            .verdict
            .as_ref()
            .map(|verdict| verdict.source_run),
        Some(run_id)
    );
    assert!(
        state
            .durable
            .records
            .get(&output.content_key)
            .is_some_and(|record| record.metadata.codec == VideoCodec::Av1)
    );
}

#[test]
fn basic_scan_refresh_failure_keeps_the_previous_success() {
    let mut state = basic_scan_state();
    let observation = media_observation("stable");
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: AnalysisGenerationId(1),
                row_id: AnalysisRowId(2),
                observation: Box::new(observation.clone()),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    let failed = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::FailFile {
            generation: AnalysisGenerationId(1),
            row_id: AnalysisRowId(2),
            failure: AnalysisScanFailure::ChangedDuringSampling,
        }),
    );
    assert_eq!(failed.reply, SuccessReply::Accepted);
    assert!(matches!(
        state
            .analysis
            .current
            .as_ref()
            .and_then(|current| current.rows.get(&AnalysisRowId(2)))
            .map(|row| &row.entry),
        Some(AnalysisRowEntry::File {
            scan: AnalysisFileScan::Scanned {
                content_key,
                refresh_failure: Some(failure),
                ..
            }
        }) if content_key == &observation.binding.content_key
            && failure.as_ref() == &AnalysisScanFailure::ChangedDuringSampling
    ));
}

fn analysis_rows_in(applied: &crate::Applied) -> Vec<&Vec<AnalysisRow>> {
    applied
        .ephemeral
        .iter()
        .filter_map(|delta| match delta {
            EphemeralDelta::Analysis(crate::AnalysisDelta::RowsUpserted { rows, .. }) => Some(rows),
            _ => None,
        })
        .collect()
}

fn published_ids(applied: &crate::Applied) -> Vec<AnalysisRowId> {
    analysis_rows_in(applied)
        .into_iter()
        .flatten()
        .map(|row| row.id)
        .collect()
}

fn row_status(state: &AppState, row_id: u64) -> Option<crate::AnalysisRowStatus> {
    let row = state
        .analysis
        .current
        .as_ref()
        .and_then(|current| current.rows.get(&AnalysisRowId(row_id)))?;
    match &row.entry {
        AnalysisRowEntry::File {
            scan:
                AnalysisFileScan::Scanned { status, .. }
                | AnalysisFileScan::SettledOutput { status, .. },
        } => Some(status.as_ref().clone()),
        AnalysisRowEntry::File { .. } | AnalysisRowEntry::Folder { .. } => None,
    }
}

#[test]
fn basic_scan_and_claim_record_the_same_observation_changes() {
    let initial = media_observation("content");
    let mut new_binding = initial.clone();
    new_binding.binding.identity.modified_ns = Some(FileTimeNs(2));
    let mut new_metadata = initial.clone();
    new_metadata.metadata.duration_ms += 1;
    let mut new_change_time = initial.clone();
    new_change_time.changed_ns = Some(FileTimeNs(2));

    for (previous, emits_observation) in [
        (None, true),
        (Some(initial.clone()), false),
        (Some(new_binding), true),
        (Some(new_metadata), true),
        (Some(new_change_time), false),
    ] {
        let mut scan_state = basic_scan_state();
        if let Some(previous) = previous {
            observe_row(&mut scan_state, 2, &previous);
        }
        let mut worker_state = scan_state.clone();
        let scanned = observe_row(&mut scan_state, 2, &initial);
        let _ = apply_ok(&mut worker_state, add_command("movie.mkv"));
        let _ = start_session(&mut worker_state);
        let prepared = reserve_and_prepare_observed(&mut worker_state, Some(initial.clone()));
        assert!(matches!(
            prepared.reply,
            SuccessReply::Prepared(Preparation::Claimed(_))
        ));

        let expected = emits_observation.then(|| Box::new(initial.clone()));
        assert_eq!(
            scanned.durable,
            expected
                .clone()
                .map(|observation| DurableDelta::MediaObserved { observation })
        );
        let Some(DurableDelta::ItemPrepared { observation, .. }) = prepared.durable else {
            panic!("expected preparation");
        };
        assert_eq!(observation, expected);
        assert_eq!(worker_state.durable.paths, scan_state.durable.paths);
        assert_eq!(worker_state.durable.records, scan_state.durable.records);
    }
}

#[test]
fn basic_scan_commands_reject_a_folder_without_mutating_state() {
    let mut state = basic_scan_state();
    let generation = AnalysisGenerationId(1);
    let row_id = AnalysisRowId(1);
    let before = state.clone();
    let observation = media_observation("content");
    for command in [
        Command::InspectAnalysisFile {
            generation,
            row_id,
            path_hash: observation.path_hash.clone(),
            current: CurrentFileIdentity::Present(observation.binding.identity.clone()),
            timestamp_reliability: crate::TimestampReliability::Reliable,
        },
        Command::Analysis(AnalysisCommand::ObserveFile {
            generation,
            row_id,
            observation: Box::new(observation),
        }),
        Command::Analysis(AnalysisCommand::FailFile {
            generation,
            row_id,
            failure: AnalysisScanFailure::Missing,
        }),
    ] {
        let rejection = apply_rejected(&mut state, command);
        assert_eq!(rejection.reason, "Basic Scan row is not a file");
        assert_eq!(state, before);
    }
}

fn assert_no_status_corrections(state: &mut AppState, mut published: crate::Applied) {
    published.ephemeral.clear();
    let all = crate::refresh_scope(state, &published, true);
    crate::refresh_analysis_rows(state, &mut published, &all);
    assert!(published.ephemeral.is_empty());
}

#[test]
fn observing_a_copy_keeps_row_local_metadata_and_failed_refreshes() {
    let mut state = basic_scan_state_with_files(["movie.mkv", "copy.mkv", "other.mkv"]);
    let mut observation = media_observation("content");
    for id in 2..=4 {
        observe_row(&mut state, id, &observation);
    }
    let generation = AnalysisGenerationId(1);
    apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::FailFile {
            generation,
            row_id: AnalysisRowId(4),
            failure: AnalysisScanFailure::Missing,
        }),
    );
    let mut mirrored = state.analysis.clone();
    observation.metadata.codec = VideoCodec::Av1;
    observation.path_hash = PathHash("path-copy".into());
    let published = observe_row(&mut state, 3, &observation);
    assert!(matches!(
        published.durable,
        Some(DurableDelta::MediaObserved { .. })
    ));
    assert_ne!(row_status(&state, 2), row_status(&state, 3));
    assert_eq!(published_ids(&published), [AnalysisRowId(3)]);
    for delta in &published.ephemeral {
        if let EphemeralDelta::Analysis(delta) = delta {
            crate::fold_analysis(&mut mirrored, delta);
        }
    }
    assert_eq!(mirrored, state.analysis);

    assert_no_status_corrections(&mut state, published);
}

#[test]
fn late_observations_cannot_write_after_cancel_or_generation_replacement() {
    let mut state = basic_scan_state();
    let generation = AnalysisGenerationId(1);
    for command in [
        Command::Analysis(AnalysisCommand::Cancel { generation }),
        Command::BeginAnalysis {
            roots: vec![crate::test_support::analysis_display("replacement")],
        },
    ] {
        apply_ok(&mut state, command);
        let before = state.clone();
        apply_rejected(
            &mut state,
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation,
                row_id: AnalysisRowId(2),
                observation: Box::new(media_observation("late")),
            }),
        );
        assert_eq!(state, before);
    }
}

#[test]
fn scanned_rows_refresh_when_the_toolchain_is_verified() {
    let mut state = basic_scan_state();
    state.tools = ToolAvailability::Located {
        tools: located_tools(),
        verification: ToolVerification::Pending,
    };
    let observation = media_observation("content");
    let scanned = observe_row(&mut state, 2, &observation);
    assert_eq!(analysis_rows_in(&scanned).len(), 1);
    assert_eq!(
        row_status(&state, 2).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::ToolchainUnverified {
                reason: crate::ExecutionUnavailable::ToolsPending,
            },
        })
    );
    assert_eq!(
        row_status(&state, 2).map(|status| status.convert),
        Some(crate::RowEligibility::Eligible)
    );

    let probed = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsProbed {
            tools: located_tools(),
            verification: ToolVerification::Verified {
                revisions: tool_revisions(),
                hardware_decoders: std::collections::BTreeSet::new(),
            },
        }),
    );
    assert!(matches!(
        probed.ephemeral.as_slice(),
        [
            EphemeralDelta::ToolsChanged(_),
            EphemeralDelta::Analysis(crate::AnalysisDelta::RowsUpserted { rows, .. })
        ] if rows.len() == 1
    ));
    assert_eq!(
        row_status(&state, 2).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Unanalyzed,
        })
    );

    // Verification that changes nothing about the rows publishes no rows.
    let unchanged = state.tools.clone();
    let repeated = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: unchanged,
        }),
    );
    assert!(repeated.ephemeral.is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn a_recorded_analysis_refreshes_all_copies_in_discovery_order() {
    let mut state = basic_scan_state_with_files(["movie.mkv", "copy.mkv"]);
    let observation = media_observation("content");
    observe_row(
        &mut state,
        3,
        &MediaObservation {
            path_hash: PathHash("path-copy".into()),
            ..observation.clone()
        },
    );
    observe_row(&mut state, 2, &observation);
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::FinishBasicScan {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let mut request = add_request("movie.mkv");
    request.parameters.operation = Operation::Analyze;
    let _added = apply_ok(
        &mut state,
        Command::AddToQueue {
            requests: vec![request],
        },
    );
    let _started = start_session(&mut state);
    let prepared = reserve_and_prepare_observed(&mut state, Some(observation));
    assert!(matches!(
        prepared.reply,
        SuccessReply::Prepared(Preparation::Claimed(_))
    ));
    assert!(analysis_rows_in(&prepared).is_empty());
    assert_eq!(
        apply_ok(
            &mut state,
            Command::Worker(WorkerCommand::Started {
                item_id: QueueItemId(1),
                claim_id: ClaimId(1),
                run_id: RunId(2),
                at: UnixMillis(500),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );

    let recorded = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::RecordAnalysis {
            worker_probes: Default::default(),
            at: crate::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            result: Box::new(verified_analysis()),
        }),
    );
    assert_eq!(recorded.reply, SuccessReply::Accepted);
    assert_eq!(recorded.ephemeral.len(), 1);
    assert_eq!(
        published_ids(&recorded),
        [AnalysisRowId(2), AnalysisRowId(3)]
    );
    assert_eq!(row_status(&state, 2), row_status(&state, 3));
    let status = row_status(&state, 2).expect("scanned row");
    assert_eq!(
        status.applicable,
        crate::ApplicableLevel::Analyzed {
            prediction: crate::SearchPrediction {
                metric: QualityMetric::Vmaf,
                crf: Crf(30_000),
                score: QualityScore(9_500),
                predicted_size: 1_000,
                predicted_percent_basis_points: 5_000,
                predicted_duration_ms: Some(60_000),
                requested_target: verified_execution().fallback.requested(),
                successful_target: verified_execution().fallback.requested(),
            },
        }
    );
    assert_eq!(status.historical, crate::HistoricalLevel::Analyzed);

    // The terminal outcome touches the same content but changes no status.
    let finished = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Analyzed,
            at: UnixMillis(1_000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(finished.reply, SuccessReply::Accepted);
    assert!(analysis_rows_in(&finished).is_empty());
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn base_execution_and_hardware_decode_changes_refresh_every_row() {
    let mut state = basic_scan_state();
    state.tools = verified_tools_with_decoders(&[crate::HardwareDecoder::H264Cuvid]);
    let observation = media_observation("content");
    observe_row(&mut state, 2, &observation);
    let software = verified_execution();
    let mut preset = software.clone();
    preset.profile.preset = 4;
    state
        .durable
        .records
        .get_mut(&observation.binding.content_key)
        .expect("record")
        .record_analysis(
            AnalysisResult {
                profile: preset.profile.clone(),
                ..verified_analysis()
            },
            &Default::default(),
        );
    // The record changed behind the row; only a command refreshes it.
    assert_eq!(
        row_status(&state, 2).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Unanalyzed,
        })
    );

    // Hardware decode is on and probed, so the composed profile decodes in
    // hardware: preset alone does not make the software result reusable.
    let configured = apply_ok(
        &mut state,
        Command::System(SystemCommand::ConfigureExecution {
            base: ExecutionSettings {
                profile: AnalysisProfile {
                    preset: 4,
                    ..AnalysisProfile::production()
                },
                ..ExecutionSettings::default()
            },
        }),
    );
    assert_eq!(configured.reply, SuccessReply::Accepted);
    assert!(matches!(
        analysis_rows_in(&configured).as_slice(),
        [rows] if rows.len() == 1
    ));
    assert_eq!(
        row_status(&state, 2).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::Inapplicable,
        })
    );

    let mut settings = state.settings.clone();
    settings.hardware_decode = false;
    let changed = apply_ok(
        &mut state,
        Command::Settings(SettingsCommand::Set { settings }),
    );
    assert_eq!(changed.reply, SuccessReply::Accepted);
    assert!(matches!(
        analysis_rows_in(&changed).as_slice(),
        [rows] if rows.len() == 1
    ));
    assert!(matches!(
        row_status(&state, 2).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Analyzed { .. })
    ));
}

#[test]
fn whole_generation_refreshes_are_batched_and_skip_ended_generations() {
    let files = 2..=131;
    let mut state = basic_scan_state_with_files(files.clone().map(|id| format!("movie-{id}.mkv")));
    for id in files {
        observe_row(&mut state, id, &media_observation(&format!("content-{id}")));
    }
    let _ = apply_ok(
        &mut state,
        Command::Analysis(AnalysisCommand::FinishBasicScan {
            generation: AnalysisGenerationId(1),
        }),
    );

    let missing = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: ToolAvailability::Missing {
                failures: Vec::new(),
            },
        }),
    );
    let batches = analysis_rows_in(&missing);
    assert_eq!(
        batches.iter().map(|rows| rows.len()).collect::<Vec<_>>(),
        vec![crate::ANALYSIS_REFRESH_BATCH_ROWS, 2]
    );
    assert_eq!(
        row_status(&state, 131).map(|status| status.applicable),
        Some(crate::ApplicableLevel::Scanned {
            reuse: crate::ReuseStanding::ToolchainUnverified {
                reason: crate::ExecutionUnavailable::ToolsMissing,
            },
        })
    );

    assert_eq!(
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::Cancel {
                generation: AnalysisGenerationId(1),
            }),
        )
        .reply,
        SuccessReply::Accepted
    );
    let relocated = apply_ok(
        &mut state,
        Command::System(SystemCommand::ToolsDiscovered {
            availability: verified_tools(),
        }),
    );
    assert!(analysis_rows_in(&relocated).is_empty());
}

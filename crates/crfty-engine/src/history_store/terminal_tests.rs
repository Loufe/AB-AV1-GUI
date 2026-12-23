use std::{error::Error, path::PathBuf};

use crfty_core::{
    AnalysisAttempt, AnalysisResult, ArtifactIdentity, ClaimId, ContentKey, Crf, DecodeMode,
    DurableDelta, DurationMs, EncodeCompletion, FailureFacts, FailureKind, FileSystemId,
    ItemOutcome, JobAction, JobPhase, JournalSequence, MediaContainer, Observation, ObservationId,
    Operation, OutputDelta, OutputState, OutputTransaction, PhaseSpan, PreparedSource,
    QualityScore, QueueItemId, RemuxCompletion, Replacement, RetainedArtifact, RetainedLocation,
    RunId, SearchMeasurement, SessionState, SourceAssessment, TerminalSkipReason, UnixMillis,
    Verdict, VerdictKind, VideoCodec,
};
use crfty_core::{encode_snapshot, fold};

use super::{
    Direction, HistoryStore, OperationalState, Order, OutcomeClass, PageRequest, StoreError,
};
use super::{history, media, prepared_source, ready, stopped, store};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const RUN_ID: RunId = RunId(2);
const SOURCE_CHANGED: SourceAssessment = SourceAssessment::PropertiesChanged;
const INPUT_BYTES: u64 = 1000;
const OUTPUT_BYTES: u64 = 600;
const PREDICTED_BYTES: u64 = 550;
const ENCODE_DURATION: DurationMs = DurationMs(750);
const PREDICTED_DURATION: u64 = 950;

fn terminal(outcome: ItemOutcome) -> DurableDelta {
    DurableDelta::ItemFinished {
        stage: crfty_core::TerminalStage::Prepared,
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RUN_ID,
        outcome,
        at: UnixMillis(50),
        phase_spans: vec![PhaseSpan {
            phase: JobPhase::Encoding,
            duration: ENCODE_DURATION,
        }],
        searches: Vec::new(),
    }
}

fn setup(outcome: &ItemOutcome, retained: bool) -> Result<Vec<DurableDelta>> {
    let mut deltas = prepared_source();
    let mut observation = media(0);
    let mut analysis = None;
    if let Some(DurableDelta::ItemPrepared { spec, .. }) = deltas.last_mut() {
        if matches!(outcome, ItemOutcome::Analyzed) {
            spec.parameters.operation = Operation::Analyze;
            spec.action = JobAction::Analyze {
                selected_analysis: None,
            };
        }
        if matches!(outcome, ItemOutcome::Remuxed(_)) {
            observation.metadata.codec = VideoCodec::Av1;
            observation.metadata.container = MediaContainer::Other("mov,mp4".to_owned());
            spec.action = JobAction::Remux;
            spec.source = Some(PreparedSource::from(&observation));
        }
        if matches!(outcome, ItemOutcome::Converted(_) | ItemOutcome::Analyzed) || retained {
            let execution = &spec.execution;
            analysis = Some(AnalysisResult {
                profile: execution.profile.clone(),
                fallback: execution.fallback,

                successful_target: execution.fallback.requested(),
                failed_attempts: Vec::new(),
                measurement: SearchMeasurement {
                    crf: Crf(30_000),
                    score: QualityScore(9_600),
                    predicted_size: PREDICTED_BYTES,
                    predicted_percent_basis_points: 5500,
                    predicted_duration_ms: PREDICTED_DURATION,
                    background_cores: None,
                    from_cache: false,
                },
            });
        }
    } else {
        return Err("missing fixture preparation".into());
    }
    for delta in &mut deltas {
        match delta {
            DurableDelta::QueueAdded { items } if matches!(outcome, ItemOutcome::Analyzed) => {
                for item in items {
                    item.parameters.operation = Operation::Analyze;
                }
            }
            DurableDelta::ItemReserved { job } if matches!(outcome, ItemOutcome::Analyzed) => {
                job.parameters.operation = Operation::Analyze;
            }
            DurableDelta::ItemPrepared {
                observation: Some(stored),
                ..
            } => {
                stored.as_mut().clone_from(&observation);
            }
            _ => {}
        }
    }
    deltas.push(DurableDelta::ItemRunning {
        item_id: QueueItemId(1),
        claim_id: ClaimId(1),
        run_id: RUN_ID,
        at: UnixMillis(5),
    });
    if let Some(result) = analysis {
        deltas.push(DurableDelta::AnalysisRecorded {
            other_probes: Default::default(),
            at: crfty_core::UnixMillis(20),
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RUN_ID,
            result: Box::new(result),
        });
    }
    if matches!(outcome, ItemOutcome::Converted(_) | ItemOutcome::Remuxed(_)) || retained {
        let mut generated = observation.binding.identity.clone();
        generated.file_id = FileSystemId::Unix {
            device: 1,
            inode: 2,
        };
        generated.size = 0;
        let mut output = generated.clone();
        output.size = OUTPUT_BYTES;
        let artifact = ArtifactIdentity {
            content_key: ContentKey("synthetic-output-key".to_owned()),
            destructive: output,
        };
        let output = OutputTransaction {
            run_id: RUN_ID,
            input: PathBuf::from("synthetic.mkv"),
            input_identity: observation.binding.identity,
            staging: PathBuf::from("synthetic.av1.part"),
            final_path: PathBuf::from("synthetic.av1.mkv"),
            final_preimage: None,
            replacement: Replacement::KeepOriginal,
            state: OutputState::Started,
        };
        deltas.extend([
            DurableDelta::Output(OutputDelta::OutputStarted {
                transaction: Box::new(output),
            }),
            DurableDelta::Output(OutputDelta::StagingCreated {
                run_id: RUN_ID,
                initial: generated,
            }),
        ]);
        if retained {
            deltas.push(DurableDelta::Output(OutputDelta::Retained {
                run_id: RUN_ID,
                artifact: RetainedArtifact {
                    location: RetainedLocation::Staging,
                    identity: artifact,
                    assessment: SOURCE_CHANGED,
                },
            }));
        } else {
            deltas.extend([
                DurableDelta::Output(OutputDelta::OutputReady {
                    run_id: RUN_ID,
                    staging_identity: artifact.clone(),
                }),
                DurableDelta::Output(OutputDelta::OutputCommitted {
                    run_id: RUN_ID,
                    final_identity: artifact,
                }),
            ]);
        }
    }
    Ok(deltas)
}

#[test]
fn native_terminals_commit_with_their_observations_through_restart_and_compaction() -> Result<()> {
    let scenarios = [
        (
            ItemOutcome::Converted(EncodeCompletion::LiveEncode {
                input_size: INPUT_BYTES,
                output_size: OUTPUT_BYTES,
                encode_decode: DecodeMode::Software,
            }),
            OutcomeClass::Converted,
            false,
        ),
        (
            ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
            OutcomeClass::Converted,
            false,
        ),
        (
            ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
                input_size: INPUT_BYTES,
                output_size: OUTPUT_BYTES,
            }),
            OutcomeClass::Remuxed,
            false,
        ),
        (ItemOutcome::Analyzed, OutcomeClass::Analyzed, false),
        (
            ItemOutcome::NotWorthwhile {
                attempts: vec![AnalysisAttempt {
                    target: crfty_core::DEFAULT_VMAF_TARGET,
                    last_measurement: None,
                }],
            },
            OutcomeClass::NotWorthwhile,
            false,
        ),
        (
            ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "synthetic failure",
            )),
            OutcomeClass::Failed,
            false,
        ),
        (ItemOutcome::Stopped, OutcomeClass::Stopped, false),
        (ItemOutcome::Incomplete, OutcomeClass::Incomplete, false),
        (
            ItemOutcome::Failed(FailureFacts::new(
                FailureKind::SourceConflict {
                    assessment: SOURCE_CHANGED,
                },
                "synthetic source change",
            )),
            OutcomeClass::Failed,
            true,
        ),
    ];
    for (outcome, class, retained) in scenarios {
        let deltas = setup(&outcome, retained)?;
        let mut terminal = terminal(outcome.clone());
        if matches!(
            outcome,
            ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup)
        ) && let DurableDelta::ItemFinished { phase_spans, .. } = &mut terminal
        {
            phase_spans.clear();
        }
        let (directory, mut store) = history()?;
        store.append_operations(&deltas, true)?;
        let id = ObservationId::Native(RUN_ID);
        assert_eq!(store::metadata(&store.database, "revision")?, 0);
        assert!(
            store
                .append_operations_at(std::slice::from_ref(&terminal), true, |_| {
                    Err(StoreError("injected failure before commit".to_owned()))
                })
                .is_err()
        );
        drop(store);
        let mut store = HistoryStore::open(directory.path())?;
        let before = ready(&mut store)?;
        assert_eq!(before.state.runtime_id_high_water, RUN_ID.0);
        assert!(
            before
                .state
                .conversion_runs
                .get(&RUN_ID)
                .is_some_and(|run| run.finished().is_none())
        );
        assert!(store.detail(&id)?.is_none());
        assert_eq!(store::metadata(&store.database, "revision")?, 0);

        store.append_operations(std::slice::from_ref(&terminal), true)?;
        let committed = ready(&mut store)?;
        assert_eq!(
            committed
                .state
                .conversion_runs
                .get(&RUN_ID)
                .and_then(crfty_core::ConversionRun::outcome),
            Some(&outcome)
        );
        let entry = store.detail(&id)?.ok_or("missing native observation")?;
        assert_eq!(entry.seq, 1);
        let Observation::Native(native) = &entry.observation else {
            return Err("expected native observation".into());
        };
        assert_eq!(
            crfty_core::observations(&committed.state).as_slice(),
            [native.as_ref().clone()]
        );
        assert!(store.append_operations(&[terminal], true).is_err());
        store.compact_operations(SessionState::Idle, UnixMillis(100))?;
        drop(store);

        let mut reopened = HistoryStore::open(directory.path())?;
        let loaded = ready(&mut reopened)?;
        assert_eq!(loaded.state, committed.state);
        assert_eq!(loaded.next_sequence, committed.next_sequence);
        assert_eq!(loaded.delta_bytes, 0);
        let record = loaded
            .state
            .records
            .values()
            .next()
            .ok_or("missing content record")?;
        let updated = if record.verdict.is_some() {
            50
        } else if retained || matches!(outcome, ItemOutcome::Analyzed) {
            20
        } else {
            10
        };
        assert_eq!(
            (record.first_observed, record.last_updated),
            (UnixMillis(10), UnixMillis(updated))
        );
        let visible = reopened.page(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: None,
            search: None,
            after: None,
            limit: 10,
        })?;
        let excluded = matches!(
            class,
            OutcomeClass::Stopped | OutcomeClass::Failed | OutcomeClass::Incomplete
        );
        assert_eq!(visible.ids.is_empty(), excluded);
        if excluded {
            assert!(entry.observation.statistics_fact().is_none());
        }
        assert_eq!(reopened.detail(&id)?, Some(entry.clone()));
        let page = reopened.page(PageRequest {
            order: Order::Recorded,
            direction: Direction::Ascending,
            outcomes: Some([class].into_iter().collect()),
            search: None,
            after: None,
            limit: 10,
        })?;
        assert_eq!((page.revision, page.matched), (1, 1));
        assert_eq!(page.ids.as_slice(), std::slice::from_ref(&id));
        assert_eq!(
            retained,
            loaded
                .state
                .outputs
                .get(&RUN_ID)
                .is_some_and(|output| { matches!(output.state, OutputState::Retained { .. }) })
        );
        let pairs = reopened.pairs(None, 10)?;
        if matches!(
            outcome,
            ItemOutcome::Converted(EncodeCompletion::LiveEncode { .. })
        ) {
            assert_eq!(pairs.ids, [id]);
            let pair = entry
                .observation
                .prediction_pair()
                .ok_or("missing prediction pair")?;
            assert_eq!(
                (pair.predicted.predicted_size, pair.measured.output),
                (PREDICTED_BYTES, OUTPUT_BYTES)
            );
            assert_eq!(
                (pair.predicted.predicted_duration_ms, pair.encoding),
                (PREDICTED_DURATION, ENCODE_DURATION)
            );
        } else {
            assert!(pairs.ids.is_empty());
        }
    }
    Ok(())
}

#[test]
fn invalid_media_and_verdicts_preserve_the_committed_generation_and_history() -> Result<()> {
    let (directory, mut store) = history()?;
    let mut deltas = prepared_source();
    deltas.push(stopped());
    let mut mismatched = deltas.clone();
    for delta in &mut mismatched {
        if let DurableDelta::ItemPrepared { spec, observation } = delta {
            if let Some(observation) = observation {
                observation.metadata.size_bytes += 1;
            }
            if let Some(source) = &mut spec.source {
                source.facts.size_bytes += 1;
            }
        }
    }
    assert!(store.append_operations(&mismatched, true).is_err());
    assert_eq!(ready(&mut store)?.next_sequence, JournalSequence(0));
    assert!(store.detail(&ObservationId::Native(RUN_ID))?.is_none());
    store.append_operations(&deltas, true)?;
    let generation = ready(&mut store)?;
    let entry = store
        .detail(&ObservationId::Native(RUN_ID))?
        .ok_or("missing committed terminal")?;
    let mut invalid = generation.state.clone();
    let mut incomplete = media(0);
    incomplete.metadata.width = 0;
    fold(
        &mut invalid,
        &DurableDelta::MediaObserved {
            observation: Box::new(incomplete),
        },
    );

    // The writer must verify the proposed snapshot before retiring the log.
    let mut invalid_generation = generation.clone();
    invalid_generation.state = invalid.clone();
    store.operations = Some(Box::new(invalid_generation));
    assert!(
        store
            .compact_operations(SessionState::Idle, UnixMillis(100))
            .is_err()
    );
    drop(store);
    let mut reopened = HistoryStore::open(directory.path())?;
    assert_eq!(ready(&mut reopened)?, generation);
    assert_eq!(
        reopened.detail(&ObservationId::Native(RUN_ID))?,
        Some(entry.clone())
    );

    reopened.compact_operations(SessionState::Idle, UnixMillis(100))?;
    let mut invalid_verdict = generation.state.clone();
    for record in invalid_verdict.records.values_mut() {
        record.verdict = Some(Verdict {
            kind: VerdictKind::Remuxed {
                output_content_key: ContentKey("synthetic-output-key".to_owned()),
                input_size: None,
                output_size: None,
            },
            source_run: RUN_ID,
            decided_at: UnixMillis(100),
        });
    }
    for state in [invalid, invalid_verdict] {
        let snapshot = encode_snapshot("test", UnixMillis(100), generation.next_sequence, &state)?;
        reopened.database.execute(
            "UPDATE operational_snapshot SET record=?",
            &[rusqlite::types::Value::Blob(snapshot)],
        )?;
        drop(reopened);
        reopened = HistoryStore::open(directory.path())?;
        assert!(matches!(
            reopened.operations()?,
            OperationalState::Unavailable {
                runtime_high_water: 2,
                ..
            }
        ));
        assert!(reopened.append_operations(&[], false).is_err());
        assert_eq!(
            reopened.detail(&ObservationId::Native(RUN_ID))?,
            Some(entry.clone())
        );
    }
    Ok(())
}

#[test]
fn skips_survive_compaction_without_observations_or_revision_changes() -> Result<()> {
    use crfty_core::{MediaSkipReason, PolicySkipReason, TerminalStage};

    for reason in [
        TerminalSkipReason::OutputExists,
        TerminalSkipReason::Policy(PolicySkipReason::Media(MediaSkipReason::AlreadyAv1Matroska)),
    ] {
        let (directory, mut store) = history()?;
        let mut preparation = prepared_source();
        if let TerminalSkipReason::Policy(policy) = reason {
            let Some(DurableDelta::ItemPrepared {
                observation: Some(observation),
                spec,
            }) = preparation.last_mut()
            else {
                return Err("missing fixture preparation".into());
            };
            observation.metadata.codec = VideoCodec::Av1;
            observation.metadata.container = MediaContainer::Matroska;
            spec.source = Some(PreparedSource::from(observation.as_ref()));
            spec.action = JobAction::Skip { reason: policy };
        }
        let outcome = ItemOutcome::Skipped { reason };
        preparation.push(DurableDelta::ItemFinished {
            stage: TerminalStage::Prepared,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RUN_ID,
            outcome: outcome.clone(),
            at: UnixMillis(50),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        });
        store.append_operations(&preparation, true)?;
        assert_eq!(store::metadata(&store.database, "skipped_runs")?, 1);
        store.compact_operations(SessionState::Idle, UnixMillis(100))?;
        drop(store);

        let mut reopened = HistoryStore::open(directory.path())?;
        assert_eq!(store::metadata(&reopened.database, "revision")?, 0);
        assert_eq!(
            store::metadata(&reopened.database, "recording_high_water")?,
            0
        );
        assert!(reopened.detail(&ObservationId::Native(RUN_ID))?.is_none());
        assert_eq!(
            ready(&mut reopened)?
                .state
                .conversion_runs
                .get(&RUN_ID)
                .and_then(crfty_core::ConversionRun::outcome),
            Some(&outcome)
        );
        assert_eq!(store::metadata(&reopened.database, "skipped_runs")?, 1);
    }
    Ok(())
}

#[test]
fn durable_skip_count_can_exceed_the_statistics_display_range() -> Result<()> {
    let (directory, mut store) = history()?;
    let prior = u64::from(u32::MAX);
    store.database.execute(
        "UPDATE history_meta SET skipped_runs=?",
        &[rusqlite::types::Value::Blob(prior.to_be_bytes().to_vec())],
    )?;
    let mut deltas = prepared_source();
    deltas.push(terminal(ItemOutcome::Skipped {
        reason: TerminalSkipReason::OutputExists,
    }));
    store.append_operations(&deltas, false)?;
    assert_eq!(store::metadata(&store.database, "skipped_runs")?, prior + 1);
    let report =
        crate::history_store::statistics::read(&directory.path().join(store::DATABASE_FILE), 0)?;
    assert_eq!(report.native.runs.skipped, u32::MAX);
    Ok(())
}

#[path = "retention_tests.rs"]
mod retention_tests;

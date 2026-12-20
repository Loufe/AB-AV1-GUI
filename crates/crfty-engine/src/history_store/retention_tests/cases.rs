use super::*;
use crate::history_store::HistoryReadError;

#[test]
fn statistics_keep_decisive_files_separate_from_retry_counts() -> Result<()> {
    let (directory, mut store) = history()?;
    let converted = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: INPUT_BYTES,
        output_size: OUTPUT_BYTES,
        encode_decode: DecodeMode::Software,
    });
    let mut events = series(1, 1, converted.clone(), false)?;
    for event in &mut events {
        match event {
            DurableDelta::ItemPrepared {
                spec,
                observation: Some(source),
            } => {
                source.metadata.codec = VideoCodec::Other("mpeg2video".to_owned());
                spec.source = Some(PreparedSource::from(source.as_ref()));
            }
            DurableDelta::ItemFinished { phase_spans, .. } => phase_spans.insert(
                0,
                PhaseSpan {
                    phase: JobPhase::Analyzing,
                    duration: DurationMs(125),
                },
            ),
            _ => {}
        }
    }

    let remux = ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
        input_size: INPUT_BYTES,
        output_size: OUTPUT_BYTES,
    });
    let recovered = ItemOutcome::Remuxed(RemuxCompletion::RecoveredAtStartup);
    let rejected = ItemOutcome::NotWorthwhile {
        attempts: vec![AnalysisAttempt {
            target: crfty_core::DEFAULT_VMAF_TARGET,
            last_measurement: None,
        }],
    };
    for (id, key, outcome) in [
        (2, 2, remux),
        (3, 3, recovered),
        (4, 4, converted),
        (5, 4, rejected),
        (6, 4, ItemOutcome::Analyzed),
        (7, 4, ItemOutcome::Stopped),
        (8, 4, ItemOutcome::Incomplete),
    ] {
        events.extend(series(id, key, outcome, false)?);
    }
    store.append_operations(&events, false)?;
    let expected = from_ledger(&ready(&mut store)?.state)?;
    assert_eq!(expected.runs.converted, 2);
    assert_eq!(expected.converted_files, 1);
    assert_eq!(expected.not_worthwhile_files, 1);
    assert_eq!(expected.remuxed_files, 2);
    assert_eq!(expected.total_time_ms, ENCODE_DURATION.0 + 125);
    assert_eq!(
        *statistics::read(&directory.path().join(DATABASE_FILE), -300)?.native,
        expected
    );
    Ok(())
}

#[test]
fn latest_run_wins_even_when_recorded_first_without_sizes() -> Result<()> {
    let (directory, mut store) = history()?;
    let mut latest: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../../../crfty-core/tests/fixtures/observations/native/valid/converted_recovered_without_sizes.json"
    ))?;
    let mut older: crfty_core::NativeObservation = serde_json::from_str(include_str!(
        "../../../../crfty-core/tests/fixtures/observations/native/valid/converted_recovered_with_promoted_sizes.json"
    ))?;
    latest.run_id = RunId(u64::MAX);
    let source = latest.source.as_mut().ok_or("missing source")?;
    source.duration_ms = 0;
    older.source = latest.source.clone();
    let imported = serde_json::from_str(include_str!(
        "../../../../crfty-core/tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
    ))?;
    for observation in [
        Observation::Native(Box::new(latest)),
        Observation::Native(Box::new(older)),
        Observation::Translated(imported),
    ] {
        store.record(observation, None, false)?;
    }

    let report = statistics::read(&directory.path().join(DATABASE_FILE), -300)?;
    assert_eq!(report.imported.ok_or("missing import")?.converted_files, 1);
    let stats = report.native;
    assert_eq!(stats.runs.converted, 2);
    assert_eq!(stats.converted_files, 1);
    assert_eq!(stats.sized_converted_files, 0);
    assert_eq!(stats.total_time_ms, 0);
    Ok(())
}

#[test]
fn statistics_hold_one_read_snapshot_across_writer_commits() -> Result<()> {
    let (directory, mut store) = history()?;
    let path = directory.path().join(DATABASE_FILE);
    let mut reader = Database::open_reader(&path)?;
    let tx = reader.transaction(false)?;
    let original = statistics::aggregate(&tx, 0)?;
    assert_eq!(original.native.runs, crfty_core::RunTotals::default());
    assert!(original.imported.is_none());

    populate(&mut store, 1)?;
    let imported = serde_json::from_str(include_str!(
        "../../../../crfty-core/tests/fixtures/observations/translated/valid/converted_with_sizes_and_quality.json"
    ))?;
    store.record(Observation::Translated(imported), None, false)?;
    assert_eq!(statistics::aggregate(&tx, 0)?, original);
    tx.commit()?;

    let current = statistics::read(&path, 0)?;
    assert_eq!(current.native.runs.skipped, 1);
    assert_eq!(current.native.runs.converted, 3);
    assert_eq!(current.imported.ok_or("missing import")?.converted_files, 1);
    Ok(())
}

#[test]
fn measurements_are_independent_of_browse_keys_but_invalid_scores_fail_the_read() -> Result<()> {
    let (directory, mut store) = history()?;
    populate(&mut store, 1)?;
    let path = directory.path().join(DATABASE_FILE);
    let expected = statistics::read(&path, 0)?;
    store.database.batch(
        "UPDATE observations SET outcome='Failed', dated=NULL, before_size=NULL,
         after_size=NULL, quality=NULL, took=NULL",
    )?;
    assert_eq!(statistics::read(&path, 0)?, expected);
    store.database.batch(
        "UPDATE observations SET fact_native_outcome_converted_search_analysis_measurement_score=x'0000000000002711'
         WHERE fact_native_outcome_tag='Converted'",
    )?;
    assert!(matches!(
        statistics::read(&path, 0),
        Err(HistoryReadError::Storage(_))
    ));
    Ok(())
}

#[test]
fn degraded_startup_keeps_native_statistics_and_skipped_runs() -> Result<()> {
    use crate::coordinator::{EngineConfig, EngineRuntime, ToolsConfig};

    let (directory, mut store) = history()?;
    populate(&mut store, 1)?;
    let expected = from_ledger(&ready(&mut store)?.state)?;
    store
        .database
        .batch("UPDATE operational_log SET record=x'ff'")?;
    drop(store);

    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_owned(),
        config_path: directory.path().join("settings.json"),
        tools: ToolsConfig::Discover(Default::default()),
        execution: crfty_core::ExecutionSettings::default(),
    })?;
    assert!(
        engine
            .commands
            .submit_session(crfty_core::SessionCommand::Start)
            .is_err()
    );
    assert_eq!(*engine.commands.read_statistics(-300)?.native, expected);
    engine.shutdown()?;
    Ok(())
}

#[test]
fn statistics_checks_the_requested_offset_before_reading() -> Result<()> {
    let (directory, _store) = history()?;
    let path = directory.path().join(DATABASE_FILE);
    for offset in [i32::MIN, -1_441, 1_441, i32::MAX] {
        assert!(matches!(
            statistics::read(&directory.path().join("missing.db"), offset),
            Err(HistoryReadError::InvalidUtcOffset)
        ));
    }
    for offset in [-1_440, 0, 60, 1_440] {
        let report = statistics::read(&path, offset)?;
        assert_eq!(report.native.utc_offset_minutes, offset);
        assert_eq!(report.native.runs, crfty_core::RunTotals::default());
        assert!(report.imported.is_none());
    }
    Ok(())
}

#[test]
fn only_the_terminal_invalidates_statistics_and_a_skip_leaves_browse_current() -> Result<()> {
    let mut model = crate::driver::read_model::ReadModel::default();
    let converted = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: INPUT_BYTES,
        output_size: OUTPUT_BYTES,
        encode_decode: DecodeMode::Software,
    });
    for delta in series(1, 1, converted, false)? {
        let terminal = matches!(delta, DurableDelta::ItemFinished { .. });
        let changes = model.apply(DriverEvent::Durable(delta));
        assert_eq!(changes.statistics(), terminal);
        assert_eq!(changes.history, terminal);
    }
    let skip = ItemOutcome::Skipped {
        reason: TerminalSkipReason::OutputExists,
    };
    for delta in series(2, 2, skip, false)? {
        let terminal = matches!(delta, DurableDelta::ItemFinished { .. });
        let changes = model.apply(DriverEvent::Durable(delta));
        assert_eq!(changes.statistics(), terminal);
        assert!(!changes.history);
    }
    Ok(())
}

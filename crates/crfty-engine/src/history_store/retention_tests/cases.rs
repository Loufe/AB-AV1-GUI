use super::*;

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
    drop(store);

    let driver = DriverHandle::start(directory.path(), directory.path().join("settings.json"))?;
    let expected = driver.commands.request_statistics(-300)?;
    driver.shutdown()?;
    assert_eq!(expected.runs.converted, 2);
    assert_eq!(expected.converted_files, 1);
    assert_eq!(expected.not_worthwhile_files, 1);
    assert_eq!(expected.remuxed_files, 2);
    assert_eq!(expected.total_time_ms, ENCODE_DURATION.0 + 125);
    assert_eq!(candidate(directory.path(), 0)?, *expected);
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

    let stats = candidate(directory.path(), 0)?;
    assert_eq!(stats.runs.converted, 2);
    assert_eq!(stats.converted_files, 1);
    assert_eq!(stats.sized_converted_files, 0);
    assert_eq!(stats.total_time_ms, 0);
    Ok(())
}

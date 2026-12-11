#![cfg(feature = "contract-test-fixture")]

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisAttempt, ContentKey, DurationMs, EncodeMeasurement, ExecutionSettings, ImportCandidate,
    NativeObservation, Observation, ObservationId, ObservationPaths, ObservedOutcome, QualityScore,
    QualityTarget, RecordKey, RemuxMeasurement, RunId, SearchEvidence, SourceAssessment,
    SourceFacts, TranslatedObservation, TranslatedOutcome, UnixMillis, VideoCodec,
};
use crfty_engine::{
    coordinator::{EngineConfig, EngineRuntime, ToolsConfig},
    history_store::{Direction, HistoryStore, Order, PageRequest},
    tools::discovery::DiscoveryEnvironment,
};
use tempfile::TempDir;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const NATIVE: u64 = 35_000;
const TRANSLATED: u64 = 15_000;
const BROWSE_MATCHES: u64 = 44_750;
const EPOCH: u64 = 1_758_153_600_000;
const READ_TRIALS: usize = 21;
const WRITE_TRIALS: usize = 3;

struct Corpus {
    native: [NativeObservation; 7],
    translated: [TranslatedObservation; 3],
}

impl Corpus {
    fn load() -> Result<Self> {
        macro_rules! fixture {
            ($origin:literal, $name:literal) => {
                serde_json::from_str(include_str!(concat!(
                    "../../crfty-core/tests/fixtures/observations/",
                    $origin,
                    "/valid/",
                    $name,
                    ".json"
                )))?
            };
        }
        Ok(Self {
            native: [
                fixture!("native", "converted_live_after_fallback_and_decode_retry"),
                fixture!("native", "analyzed_with_reused_analysis"),
                fixture!("native", "not_worthwhile_after_fallback"),
                fixture!("native", "remuxed_live"),
                fixture!("native", "failed_before_source_identified"),
                fixture!("native", "stopped"),
                fixture!("native", "incomplete_decided_at_recovery"),
            ],
            translated: [
                fixture!("translated", "converted_with_sizes_and_quality"),
                fixture!("translated", "not_worthwhile_without_targets"),
                fixture!(
                    "translated",
                    "analyzed_from_an_anonymized_record_with_only_crf"
                ),
            ],
        })
    }

    fn native(&self, index: u64) -> (Observation, Option<ObservationPaths>) {
        let [
            converted,
            analyzed,
            not_worthwhile,
            remuxed,
            failed,
            stopped,
            incomplete,
        ] = &self.native;
        let mut record = match index * 37 % 100 {
            0..55 => converted,
            55..70 => analyzed,
            70..80 => not_worthwhile,
            80..85 => remuxed,
            85..93 => failed,
            93..97 => stopped,
            _ => incomplete,
        }
        .clone();
        // Each group has seven singleton keys and three keys reused 2, 11, and 20 times.
        let key = index / 40 * 10
            + match index % 40 {
                singleton @ 0..7 => singleton,
                7..9 => 7,
                9..20 => 8,
                _ => 9,
            };
        let input = 8_000_000 + key * 98_765;
        let output = input * (30 + index % 90) / 100;
        let started = instant(index);
        record.run_id = RunId(index + 1);
        record.source = Some(SourceFacts {
            content_key: ContentKey(format!("blake2b:{key:016x}")),
            codec: if key.is_multiple_of(3) {
                VideoCodec::Av1
            } else {
                VideoCodec::H264
            },
            width: 1920,
            height: 1080,
            duration_ms: 60_000 + key * 415,
            size_bytes: input,
        });
        record.started_at = Some(started);
        record.finished_at = Some(UnixMillis(started.0 + 500 + index % 731 * 359));
        let has_output = match &mut record.outcome {
            ObservedOutcome::Analyzed { search } => {
                vary_search(search, index, input);
                false
            }
            ObservedOutcome::Converted { search, encode } => {
                vary_search(search, index, input);
                encode.duration = Some(DurationMs(6_000 + index % 313 * 631));
                encode.assessment = search.assessment;
                if let EncodeMeasurement::Live { sizes, .. } = &mut encode.measurement {
                    sizes.input = input;
                    sizes.output = output;
                }
                true
            }
            ObservedOutcome::Remuxed { remux } => {
                remux.assessment = None;
                if let RemuxMeasurement::Live { sizes } = &mut remux.measurement {
                    sizes.input = input;
                    sizes.output = input - 1_000;
                }
                true
            }
            ObservedOutcome::NotWorthwhile {
                attempts,
                requested,
                floor,
                ..
            } => {
                *requested = QualityTarget(100);
                *floor = QualityTarget(90);
                let measurement = attempts.first().and_then(|a| a.last_measurement.clone());
                *attempts = (0..=(index % 11) as u8)
                    .map(|offset| AnalysisAttempt {
                        target: QualityTarget(100 - offset),
                        last_measurement: measurement.clone(),
                    })
                    .collect();
                false
            }
            ObservedOutcome::Failed { .. }
            | ObservedOutcome::Stopped
            | ObservedOutcome::Incomplete => false,
        };
        let paths = (!index.is_multiple_of(20)).then(|| ObservationPaths {
            source: synthetic_path(index),
            output: has_output
                .then(|| synthetic_path(index).with_file_name(format!("encoded-{index:05}.mkv"))),
        });
        (Observation::Native(Box::new(record)), paths)
    }

    fn translated(&self, index: u64) -> Result<ImportCandidate> {
        let [converted, not_worthwhile, analyzed] = &self.translated;
        let mut observation = match index * 37 % 100 {
            0..70 => converted,
            70..90 => not_worthwhile,
            _ => analyzed,
        }
        .clone();
        observation.record_key = RecordKey::new(format!("{index:016x}"))?;
        observation.updated_at = (!index.is_multiple_of(10)).then(|| instant(index + NATIVE));
        let size = 5_000_000 + index * 123_123;
        let sparse = index % 10 < 3;
        observation.source.size_bytes = (!sparse).then_some(size);
        if let TranslatedOutcome::Converted {
            quality,
            output_size,
            encode_duration,
        } = &mut observation.outcome
        {
            quality.score = Some(QualityScore(9_000 + (index % 1_001) as u16));
            *output_size = (!sparse).then_some(size * (25 + index % 80) / 100);
            *encode_duration = Some(DurationMs(5_000 + index % 719 * 231));
        }
        Ok(ImportCandidate {
            observation,
            path: (!index.is_multiple_of(5)).then(|| synthetic_path(index + NATIVE)),
        })
    }
}

fn vary_search(search: &mut SearchEvidence, index: u64, input: u64) {
    let fallback_count = (index % 6) as u8;
    search.analysis.successful_target = QualityTarget(95 - fallback_count);
    search.analysis.measurement.score =
        QualityScore(u16::from(95 - fallback_count) * 100 + (index % 100) as u16);
    search.analysis.measurement.predicted_size = input * (30 + index % 60) / 100;
    let measurement = search.analysis.measurement.clone();
    search.analysis.failed_attempts = (0..fallback_count)
        .map(|offset| AnalysisAttempt {
            target: QualityTarget(95 - offset),
            last_measurement: Some(measurement.clone()),
        })
        .collect();
    search.assessment = (index / 100 % 5 < 3).then_some(SourceAssessment::Matched);
}

fn instant(index: u64) -> UnixMillis {
    UnixMillis(EPOCH + index * 1_723_445)
}

fn synthetic_path(index: u64) -> PathBuf {
    let batch = index * 37 % 101;
    PathBuf::from(format!(
        "synthetic/batch-{batch:02}/batch-{batch:02}-clip-{index:05}.mkv"
    ))
}

fn page_request() -> PageRequest<'static> {
    PageRequest {
        order: Order::Date,
        direction: Direction::Descending,
        outcomes: None,
        search: None,
        after: None,
        limit: 100,
    }
}

fn measure<T>(samples: &mut Vec<Duration>, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let result = operation()?;
    samples.push(start.elapsed());
    Ok(result)
}

fn report(label: &str, mut samples: Vec<Duration>) {
    samples.sort_unstable();
    let p95 = samples
        .len()
        .saturating_mul(95)
        .div_ceil(100)
        .saturating_sub(1);
    let (Some(median), Some(p95)) = (samples.get(samples.len() / 2), samples.get(p95)) else {
        panic!("no measurements for {label}");
    };
    println!(
        "{label:<29} median {:>10.3} ms   p95 {:>10.3} ms   n={}",
        median.as_secs_f64() * 1_000.0,
        p95.as_secs_f64() * 1_000.0,
        samples.len(),
    );
}

fn repeated(label: &str, count: usize, mut operation: impl FnMut() -> Result<()>) -> Result<()> {
    let mut samples = Vec::with_capacity(count);
    for _ in 0..count {
        measure(&mut samples, &mut operation)?;
    }
    report(label, samples);
    Ok(())
}

// Copy a closed fixture together with any remaining journal sidecars.
fn copy_corpus(directory: &Path) -> Result<TempDir> {
    let copy = tempfile::tempdir()?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        fs::copy(entry.path(), copy.path().join(entry.file_name()))?;
    }
    Ok(copy)
}

fn import(
    store: &mut HistoryStore,
    batch: Vec<ImportCandidate>,
) -> Result<crfty_core::ImportReport> {
    store
        .import(batch, true)
        .map_err(|error| format!("{error:?}").into())
}

fn workload() -> Result<()> {
    println!(
        "
at {NATIVE} native + {TRANSLATED} translated"
    );
    let corpus = Corpus::load()?;
    let native = tempfile::tempdir()?;
    let mut store = HistoryStore::open(native.path())?;
    let mut expected_pairs = 0;
    store.seed_workload((0..NATIVE).map(|index| {
        let (observation, paths) = corpus.native(index);
        expected_pairs += usize::from(observation.prediction_pair().is_some());
        (observation, paths)
    }))?;
    assert_eq!(expected_pairs, 11_550);
    drop(store);

    let batch: Vec<_> = (0..TRANSLATED)
        .map(|index| corpus.translated(index))
        .collect::<Result<_>>()?;
    let mut conflicting = batch.clone();
    for incoming in conflicting.iter_mut().step_by(100) {
        incoming.observation.updated_at = Some(UnixMillis(1));
    }
    let mut insert = Vec::new();
    let mut reimport = Vec::new();
    let mut conflicts = Vec::new();
    let mut populated = Vec::new();
    for _ in 0..WRITE_TRIALS {
        let directory = copy_corpus(native.path())?;
        let mut store = HistoryStore::open(directory.path())?;
        let entries = batch.clone();
        let result = measure(&mut insert, || import(&mut store, entries))?;
        assert_eq!(result.inserted as u64, TRANSLATED);
        let entries = batch.clone();
        let result = measure(&mut reimport, || import(&mut store, entries))?;
        assert_eq!((result.inserted, result.duplicates as u64), (0, TRANSLATED));
        let entries = conflicting.clone();
        let result = measure(&mut conflicts, || import(&mut store, entries))?;
        assert_eq!(
            (result.inserted, result.duplicates, result.conflicts.len()),
            (0, 14_850, 150)
        );
        drop(store);
        populated.push(directory);
    }
    report("Import", insert);
    report("Re-import", reimport);
    report("Import with 150 conflicts", conflicts);

    let directory = populated.first().ok_or("missing populated store")?;
    repeated("Reopen and first page", READ_TRIALS, || {
        let mut store = HistoryStore::open(directory.path())?;
        let page = store.page(page_request())?;
        assert_eq!(page.matched, BROWSE_MATCHES);
        assert_eq!(page.ids.len(), 100);
        Ok(())
    })?;
    let engine = EngineRuntime::start(EngineConfig {
        data_dir: directory.path().to_path_buf(),
        config_path: directory.path().join("config.json"),
        tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
        execution: ExecutionSettings::default(),
    })?;
    let reader = engine.history_reader();
    repeated("Desktop first page with details", READ_TRIALS, || {
        let page = reader.browse(PageRequest {
            limit: 50,
            ..page_request()
        })?;
        assert_eq!(page.matched, BROWSE_MATCHES);
        assert_eq!(page.entries.len(), 50);
        Ok(())
    })?;
    drop((reader, engine));
    let size = fs::metadata(directory.path().join("history.db"))?.len();
    let wal_size = match fs::metadata(directory.path().join("history.db-wal")) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    println!("Closed store has {size} database bytes and {wal_size} WAL bytes");
    let mut store = HistoryStore::open(directory.path())?;
    for order in [
        Order::Date,
        Order::File,
        Order::Before,
        Order::After,
        Order::Change,
        Order::Quality,
        Order::Took,
        Order::Recorded,
    ] {
        for direction in [Direction::Ascending, Direction::Descending] {
            repeated(&format!("{order:?} {direction:?}"), READ_TRIALS, || {
                let page = store.page(PageRequest {
                    order,
                    direction,
                    ..page_request()
                })?;
                assert_eq!(page.ids.len(), 100);
                Ok(())
            })?;
        }
    }
    let mut cursor = None;
    for _ in 0..399 {
        let page = store.page(PageRequest {
            after: cursor.as_ref(),
            ..page_request()
        })?;
        assert_eq!(page.ids.len(), 100);
        cursor = Some(
            page.next
                .ok_or("expected continuation before the 400th page")?,
        );
    }
    repeated("400th page via cursors", READ_TRIALS, || {
        let page = store.page(PageRequest {
            after: cursor.as_ref(),
            ..page_request()
        })?;
        assert_eq!(page.ids.len(), 100);
        Ok(())
    })?;
    repeated("Search about 1% of rows", READ_TRIALS, || {
        let page = store.page(PageRequest {
            search: Some("batch-01".to_owned()),
            ..page_request()
        })?;
        assert!((350..=500).contains(&page.matched), "{}", page.matched);
        Ok(())
    })?;
    for (label, id) in [
        ("Native detail", ObservationId::Native(RunId(12_345))),
        (
            "Translated detail",
            ObservationId::Translated(corpus.translated(12_345)?.observation.id()),
        ),
    ] {
        repeated(label, READ_TRIALS, || {
            assert!(store.detail(&id)?.is_some());
            Ok(())
        })?;
    }
    repeated("Read all prediction pairs", READ_TRIALS, || {
        let mut after = None;
        let mut count = 0;
        loop {
            let page = store.pairs(after, 500)?;
            count += page.ids.len();
            let Some(next) = page.next else {
                break;
            };
            after = Some(next);
        }
        assert_eq!(count, expected_pairs);
        Ok(())
    })?;
    drop(store);

    let translated_id = ObservationId::Translated(corpus.translated(1)?.observation.id());
    let mut record = Vec::new();
    let mut scrub = Vec::new();
    for directory in populated {
        let mut store = HistoryStore::open(directory.path())?;
        let (observation, paths) = corpus.native(NATIVE);
        let id = observation.id();
        measure(&mut record, || {
            Ok(store.record(observation, paths, false)?)
        })?;
        assert!(store.detail(&id)?.is_some());
        assert!(
            store
                .detail(&translated_id)?
                .is_some_and(|entry| entry.paths.is_some())
        );
        measure(&mut scrub, || Ok(store.scrub()?))?;
        assert!(
            store
                .detail(&translated_id)?
                .is_some_and(|entry| entry.paths.is_none())
        );
    }
    report("Durable terminal record", record);
    report("Scrub all paths", scrub);
    Ok(())
}

#[test]
#[ignore = "representative History storage workload"]
fn rusqlite_workload() -> Result<()> {
    workload()
}

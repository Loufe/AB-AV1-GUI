//! Deterministic observations for the storage and desktop History workloads.

pub mod upgrade;

use std::{error::Error, path::PathBuf, time::Duration};

use crfty_core::{
    AnalysisAttempt, AttemptTerminal, AttemptTrials, ContentKey, Crf, DecodeMode, DurationMs,
    EncodeMeasurement, ImportCandidate, NativeObservation, Observation, ObservationPaths,
    ObservedOutcome, QualityMetric, QualityScore, QualityTarget, RecordKey, RemuxMeasurement,
    RunId, RunTrials, SearchEvidence, SearchMeasurement, SourceFacts, TranslatedObservation,
    TranslatedOutcome, UnixMillis, VideoCodec,
};

/// Completed trials per search attempt. The mean, 4.75, is that of the 20
/// searches with 95 trials in the content-evidence corpus.
const TRIAL_COUNTS: [u32; 8] = [4, 2, 6, 5, 3, 9, 4, 5];

const STOPPED_TRIAL: SearchMeasurement = SearchMeasurement {
    crf: Crf(31_250),
    score: QualityScore(9_440),
    predicted_size: 4_200_000,
    predicted_percent_basis_points: 4_100,
    predicted_duration_ms: 95_000,
    background_cores: None,
    from_cache: false,
};

type Conclude = fn(&[Option<SearchMeasurement>]) -> AttemptTerminal;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const READ_TRIALS: usize = 21;
pub const NATIVE: u64 = 35_000;
pub const TRANSLATED: u64 = 15_000;
pub const BROWSE_MATCHES: u64 = 44_750;
const EPOCH: u64 = 1_758_153_600_000;

const FUTURE_SNAPSHOT: &[u8] = b"{\"schema_version\":999,\"record\":{\"FutureSnapshot\":{}}}\n";

/// Leave a second page of scrubbed History behind an unsupported queue snapshot.
pub fn seed_degraded_history(directory: &std::path::Path) -> Result<()> {
    let mut store = seed_future_journal(directory)?;
    if store.scrub()?.observations_scrubbed == 0 {
        return Err("expected paths to scrub".into());
    }
    Ok(())
}

pub fn seed_degraded_history_with_paths(directory: &std::path::Path) -> Result<()> {
    seed_future_journal(directory).map(drop)
}

fn seed_future_journal(directory: &std::path::Path) -> Result<super::HistoryStore> {
    let corpus = Corpus::load()?;
    let records = (0..=crfty_core::DISPLAY_PAGE_SIZE)
        .map(|index| corpus.translated(index))
        .collect::<Result<Vec<_>>>()?;
    let mut store = super::HistoryStore::open(directory)?;
    store
        .import(records, true)
        .map_err(|e| format!("seed History: {e:?}"))?;
    store
        .database
        .batch("UPDATE history_meta SET journal_version=999")?;
    store.database.execute(
        "INSERT INTO operational_snapshot(singleton,record) VALUES(1,?)",
        &[rusqlite::types::Value::Blob(FUTURE_SNAPSHOT.to_vec())],
    )?;
    Ok(store)
}

pub fn verify_degraded_history(directory: &std::path::Path) -> Result<()> {
    let mut store = super::HistoryStore::open(directory)?;
    let snapshot = store
        .database
        .one("SELECT record FROM operational_snapshot", &[], |row| {
            Ok(row.get::<_, Vec<u8>>(0)?)
        })?;
    if snapshot != FUTURE_SNAPSHOT
        || !matches!(
            store.operations()?,
            super::OperationalState::Unavailable {
                reason: super::JournalProblem::Newer {
                    version: 999,
                    settled: true
                },
                ..
            }
        )
    {
        return Err("unsupported operational snapshot changed".into());
    }
    let corpus = Corpus::load()?;
    for index in 0..=crfty_core::DISPLAY_PAGE_SIZE {
        let expected = corpus.translated(index)?.observation;
        let id = crfty_core::ObservationId::Translated(expected.id());
        let record = store.detail(&id)?.ok_or("missing scrubbed record")?;
        if record.paths.is_some()
            || record.seq != index + 1
            || record.observation != Observation::Translated(Box::new(expected))
        {
            return Err(format!("scrubbed record {index} changed").into());
        }
    }
    Ok(())
}

pub fn report_durability_settings(store: &super::HistoryStore) -> super::Result<()> {
    println!("SQLite {}", rusqlite::version());
    for pragma in [
        "user_version",
        "journal_mode",
        "synchronous",
        "foreign_keys",
        "page_size",
        "wal_autocheckpoint",
    ] {
        let value = store
            .database
            .one(&format!("PRAGMA {pragma}"), &[], |row| {
                if pragma == "journal_mode" {
                    Ok(row.get::<_, String>(pragma)?)
                } else {
                    Ok(row.get::<_, i64>(pragma)?.to_string())
                }
            })?;
        println!("{pragma}={value}");
    }
    Ok(())
}

pub struct Corpus {
    native: [NativeObservation; 7],
    translated: [TranslatedObservation; 3],
}

impl Corpus {
    pub fn load() -> Result<Self> {
        macro_rules! fixture {
            ($origin:literal, $name:literal) => {
                serde_json::from_str(include_str!(concat!(
                    "../../../crfty-core/tests/fixtures/observations/",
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

    /// One native recording: the observation, its paths and its searches.
    pub fn native(&self, index: u64) -> (Observation, Option<ObservationPaths>, Option<RunTrials>) {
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
            audio: vec![crfty_core::AudioStreamMeta {
                codec: Some(crfty_core::AudioCodec::Aac),
                channels: Some(2),
                sample_rate_hz: Some(48_000),
                bitrate_bps: (!key.is_multiple_of(3)).then_some(128_000),
                language: None,
            }],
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
                if let EncodeMeasurement::Live { sizes, .. } = &mut encode.measurement {
                    sizes.input = input;
                    sizes.output = output;
                }
                true
            }
            ObservedOutcome::Remuxed { remux } => {
                if let RemuxMeasurement::Live { sizes } = &mut remux.measurement {
                    sizes.input = input;
                    sizes.output = input - 1_000;
                }
                true
            }
            ObservedOutcome::NotWorthwhile {
                attempts, fallback, ..
            } => {
                *fallback =
                    crfty_core::FallbackRange::new(QualityTarget(100), QualityTarget(90), 1)
                        .unwrap_or_else(|error| panic!("invalid workload range: {error}"));
                let measurement = attempts.first().and_then(|a| a.last_measurement);
                *attempts = (0..=(index % 11) as u8)
                    .map(|offset| AnalysisAttempt {
                        target: QualityTarget(100 - offset),
                        last_measurement: measurement,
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
        let trials = searches(&record, index);
        (Observation::Native(Box::new(record)), paths, trials)
    }

    pub fn translated(&self, index: u64) -> Result<ImportCandidate> {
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
    let measurement = search.analysis.measurement;
    search.analysis.failed_attempts = (0..fallback_count)
        .map(|offset| AnalysisAttempt {
            target: QualityTarget(95 - offset),
            last_measurement: Some(measurement),
        })
        .collect();
}

/// The trials behind each search the observation reports, ending with the one
/// it kept. A stopped run was interrupted in its first attempt.
fn searches(record: &NativeObservation, index: u64) -> Option<RunTrials> {
    let attempt = |position: usize, attempt: &AnalysisAttempt, decode, conclude: Conclude| {
        let count = TRIAL_COUNTS
            .iter()
            .cycle()
            .nth((index as usize + position) % TRIAL_COUNTS.len())
            .copied()
            .unwrap_or(1);
        let trials: Vec<_> = (0..count)
            .rev()
            .map(|remaining| {
                attempt.last_measurement.map(|last| SearchMeasurement {
                    crf: Crf(last.crf.0 + remaining * 1_250),
                    score: QualityScore(last.score.0.saturating_sub(remaining as u16 * 85)),
                    predicted_size: last.predicted_size / u64::from(remaining + 1),
                    ..last
                })
            })
            .collect();
        AttemptTrials {
            target: attempt.target,
            decode,
            terminal: conclude(&trials),
            trials,
        }
    };
    let unsuitable: Conclude = |_| AttemptTerminal::NoSuitableCrf;
    match &record.outcome {
        ObservedOutcome::Analyzed { search } | ObservedOutcome::Converted { search, .. } => {
            search.duration?;
            let analysis = &search.analysis;
            let decode = analysis.profile.decode_mode;
            let mut attempts: Vec<_> = analysis
                .failed_attempts
                .iter()
                .enumerate()
                .map(|(position, failed)| attempt(position, failed, decode, unsuitable))
                .collect();
            attempts.push(attempt(
                attempts.len(),
                &AnalysisAttempt {
                    target: analysis.successful_target,
                    last_measurement: Some(analysis.measurement),
                },
                decode,
                |trials| match trials.last() {
                    Some(Some(last)) => AttemptTerminal::selecting(trials, last),
                    _ => AttemptTerminal::NoTerminal,
                },
            ));
            Some(RunTrials {
                metric: analysis.profile.metric,
                attempts,
            })
        }
        ObservedOutcome::NotWorthwhile {
            metric, attempts, ..
        } => Some(RunTrials {
            metric: *metric,
            attempts: attempts
                .iter()
                .enumerate()
                .map(|(position, failed)| {
                    attempt(position, failed, DecodeMode::Software, unsuitable)
                })
                .collect(),
        }),
        ObservedOutcome::Stopped => Some(RunTrials {
            metric: QualityMetric::Vmaf,
            attempts: vec![attempt(
                0,
                &AnalysisAttempt {
                    target: QualityTarget(95),
                    last_measurement: Some(STOPPED_TRIAL),
                },
                DecodeMode::Software,
                |_| AttemptTerminal::NoTerminal,
            )],
        }),
        ObservedOutcome::Remuxed { .. }
        | ObservedOutcome::Failed { .. }
        | ObservedOutcome::Incomplete => None,
    }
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

pub fn report(label: &str, mut samples: Vec<Duration>) {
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

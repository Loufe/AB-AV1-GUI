//! Strict parsing of the versioned History exchange file in
//! `docs/HISTORY_IMPORT.md`. The standalone converter interprets V2 history;
//! the reader validates every record before the engine can plan an import.

use std::{
    fs::{self, File},
    io::{self, Read},
    marker::PhantomData,
    path::{Path, PathBuf},
};

use crfty_core::{
    Crf, DurationMs, ImportCandidate, ImportOrigin, QualityScore, QualityTarget, RecordKey,
    TranslatedObservation, TranslatedOutcome, TranslatedQuality, TranslatedSource, UnixMillis,
};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor, value::MapAccessDeserializer},
};

pub(crate) const IMPORT_SCHEMA_VERSION: u32 = 2;
pub(crate) const MAX_IMPORT_BYTES: u64 = 256 * 1024 * 1024;

const CONVERTER_HINT: &str =
    "produce the file with the bundled converter script (tools/export_history_v3.py)";

#[derive(Debug, PartialEq, Eq)]
pub enum ImportError {
    Unreadable { detail: String },
    TooLarge { size: u64 },
    UnsupportedVersion { found: u32 },
    Malformed { detail: String },
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable { detail } => {
                write!(formatter, "failed to read the import file: {detail}")
            }
            Self::TooLarge { size } => write!(
                formatter,
                "import file contains at least {size} bytes, above the {MAX_IMPORT_BYTES}-byte limit"
            ),
            Self::UnsupportedVersion { found } => write!(
                formatter,
                "unsupported import file version {found} (this build reads version \
                 {IMPORT_SCHEMA_VERSION}); {CONVERTER_HINT}"
            ),
            Self::Malformed { detail } => {
                write!(
                    formatter,
                    "malformed import file: {detail}; {CONVERTER_HINT}"
                )
            }
        }
    }
}

impl std::error::Error for ImportError {}

pub fn load_import_file(path: &Path) -> Result<Vec<ImportCandidate>, ImportError> {
    load_import_file_capped(path, MAX_IMPORT_BYTES)
}

fn load_import_file_capped(path: &Path, cap: u64) -> Result<Vec<ImportCandidate>, ImportError> {
    let metadata = fs::metadata(path).map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(ImportError::Unreadable {
            detail: "the import path must identify a file".to_owned(),
        });
    }
    if metadata.len() > cap {
        return Err(ImportError::TooLarge {
            size: metadata.len(),
        });
    }
    read_import(File::open(path).map_err(unreadable)?, cap)
}

fn read_import(reader: impl Read, cap: u64) -> Result<Vec<ImportCandidate>, ImportError> {
    let mut bytes = Vec::new();
    // The size can change after the metadata check.
    let size = reader
        .take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(unreadable)? as u64;
    if size > cap {
        return Err(ImportError::TooLarge { size });
    }
    parse_import(&bytes)
}

fn unreadable(error: io::Error) -> ImportError {
    ImportError::Unreadable {
        detail: error.kind().to_string(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportFile {
    import_version: u32,
    records: Vec<Object<ImportRecord>>,
}

#[derive(Deserialize)]
#[serde(transparent, bound(deserialize = "T: Deserialize<'de>"))]
struct Object<T>(#[serde(deserialize_with = "object")] T);

fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<T, D::Error> {
    struct ObjectVisitor<T>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an exchange object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(ObjectVisitor(PhantomData))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportAudio {
    #[serde(default, deserialize_with = "present")]
    codec: Option<String>,
    #[serde(default, deserialize_with = "present")]
    channels: Option<u16>,
    #[serde(default, deserialize_with = "present")]
    language: Option<String>,
    #[serde(default, deserialize_with = "present")]
    sample_rate_hz: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    bitrate_bps: Option<u64>,
}

impl From<Object<ImportAudio>> for crfty_core::AudioStreamMeta {
    fn from(Object(audio): Object<ImportAudio>) -> Self {
        Self {
            codec: audio.codec.as_deref().map(crate::media::audio_codec),
            channels: audio.channels,
            language: audio.language,
            sample_rate_hz: audio.sample_rate_hz,
            bitrate_bps: audio.bitrate_bps,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportRecord {
    #[serde(default, deserialize_with = "present")]
    audio: Option<Vec<Object<ImportAudio>>>,
    #[serde(default, deserialize_with = "present")]
    bitrate_bps: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    first_seen_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    search_time_ms: Option<u64>,
    record_key: RecordKey,
    status: ImportStatus,
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    size: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    video_codec: Option<String>,
    #[serde(default, deserialize_with = "present")]
    width: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    height: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    duration_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    output_size: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    encoding_time_ms: Option<u64>,
    #[serde(default, deserialize_with = "present")]
    crf_thousandths: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    vmaf_hundredths: Option<u16>,
    #[serde(default, deserialize_with = "present")]
    target: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    requested_target: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    floor_target: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    updated_at_ms: Option<u64>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
enum ImportStatus {
    Analyzed,
    NotWorthwhile,
    Converted,
}

impl TryFrom<String> for ImportStatus {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "analyzed" => Ok(Self::Analyzed),
            "not_worthwhile" => Ok(Self::NotWorthwhile),
            "converted" => Ok(Self::Converted),
            _ => Err("invalid import status"),
        }
    }
}

fn parse_import(bytes: &[u8]) -> Result<Vec<ImportCandidate>, ImportError> {
    let Object(file): Object<ImportFile> = serde_json::from_slice(bytes).map_err(|error| {
        // Serde's message can quote an arbitrary field name or value.
        ImportError::Malformed {
            detail: format!(
                "invalid JSON or exchange field at line {}, column {}",
                error.line(),
                error.column()
            ),
        }
    })?;
    if file.import_version != IMPORT_SCHEMA_VERSION {
        return Err(ImportError::UnsupportedVersion {
            found: file.import_version,
        });
    }
    file.records
        .into_iter()
        .enumerate()
        .map(|(index, Object(record))| {
            record
                .into_candidate()
                .map_err(|reason| ImportError::Malformed {
                    detail: format!("record {}: {reason}", index + 1),
                })
        })
        .collect()
}

impl ImportRecord {
    fn into_candidate(self) -> Result<ImportCandidate, &'static str> {
        if self
            .path
            .as_ref()
            .is_some_and(|path| path.trim().is_empty() || path.contains('\0'))
        {
            return Err("source path must contain a nonblank name and no null bytes");
        }
        if self.status != ImportStatus::Converted
            && (self.output_size.is_some() || self.encoding_time_ms.is_some())
        {
            return Err("output facts require converted status");
        }
        if self.status != ImportStatus::NotWorthwhile
            && (self.requested_target.is_some() || self.floor_target.is_some())
        {
            return Err("fallback targets require not_worthwhile status");
        }
        let quality = TranslatedQuality {
            crf: self.crf_thousandths.map(Crf),
            score: self.vmaf_hundredths.map(QualityScore),
            target: self.target.map(QualityTarget),
        };
        let outcome = match self.status {
            ImportStatus::Analyzed => TranslatedOutcome::Analyzed { quality },
            ImportStatus::Converted => TranslatedOutcome::Converted {
                quality,
                output_size: self.output_size,
                encode_duration: self.encoding_time_ms.map(DurationMs),
            },
            ImportStatus::NotWorthwhile => {
                if quality.crf.is_some() || quality.score.is_some() || quality.target.is_some() {
                    return Err("achieved quality requires converted or analyzed status");
                }
                TranslatedOutcome::NotWorthwhile {
                    requested: self.requested_target.map(QualityTarget),
                    floor: self.floor_target.map(QualityTarget),
                }
            }
        };
        let observation = TranslatedObservation {
            first_seen: self.first_seen_ms.map(UnixMillis),
            search_duration: self.search_time_ms.map(DurationMs),
            origin: ImportOrigin::V2History,
            record_key: self.record_key,
            source: TranslatedSource {
                audio: self
                    .audio
                    .map(|streams| streams.into_iter().map(Into::into).collect()),
                bitrate_bps: self.bitrate_bps,
                codec: self.video_codec.as_deref().map(crate::media::video_codec),
                width: self.width,
                height: self.height,
                duration_ms: self.duration_ms,
                size_bytes: self.size,
            },
            outcome,
            updated_at: self.updated_at_ms.map(UnixMillis),
        };
        observation.validate()?;
        Ok(ImportCandidate {
            observation,
            path: self.path.map(PathBuf::from),
        })
    }
}

#[cfg(test)]
mod tests {
    use crfty_core::{VideoCodec, plan_import};
    use serde_json::{Value, json};

    use super::*;

    fn file(records: Vec<Value>) -> Vec<u8> {
        json!({ "import_version": 2, "records": records })
            .to_string()
            .into_bytes()
    }

    #[test]
    fn parses_full_and_pathless_records_without_filling_absent_facts()
    -> Result<(), Box<dyn std::error::Error>> {
        let records = parse_import(&file(vec![
            json!({
                "record_key": "0123456789abcdef",
                "path": r"C:\Synthetic\Movie.mkv",
                "status": "converted",
                "size": u64::MAX,
                "first_seen_ms": 1000,
                "search_time_ms": 123,
                "bitrate_bps": 6000000,
                "audio": [{"codec":"aac","channels":2,"sample_rate_hz":48000,"bitrate_bps":128000,"language":"eng"},{}],
                "video_codec": "MPEG2VIDEO",
                "width": 1920,
                "height": 1080,
                "duration_ms": 120_000,
                "output_size": 1_000_000,
                "encoding_time_ms": 88_000,
                "crf_thousandths": 30_000,
                "vmaf_hundredths": 9550,
                "target": 95,
                "updated_at_ms": 1_700_000_000_000_u64,
            }),
            json!({ "record_key": "abcdef0123456789", "status": "analyzed" }),
        ]))?;
        let [full, sparse] = records.as_slice() else {
            return Err("expected two candidates".into());
        };
        assert_eq!(
            full.path.as_deref(),
            Some(Path::new(r"C:\Synthetic\Movie.mkv"))
        );
        assert_eq!(full.observation.record_key.as_str(), "0123456789abcdef");
        assert_eq!(full.observation.first_seen, Some(UnixMillis(1000)));
        assert_eq!(full.observation.search_duration, Some(DurationMs(123)));
        assert_eq!(full.observation.origin, ImportOrigin::V2History);
        assert_eq!(
            full.observation.source,
            TranslatedSource {
                bitrate_bps: Some(6000000),
                audio: Some(vec![
                    crfty_core::AudioStreamMeta {
                        codec: Some(crfty_core::AudioCodec::Aac),
                        channels: Some(2),
                        sample_rate_hz: Some(48000),
                        bitrate_bps: Some(128000),
                        language: Some("eng".into())
                    },
                    Default::default()
                ]),
                size_bytes: Some(u64::MAX),
                codec: Some(VideoCodec::Other("mpeg2video".to_owned())),
                width: Some(1920),
                height: Some(1080),
                duration_ms: Some(120_000),
            }
        );
        assert_eq!(
            full.observation.outcome,
            TranslatedOutcome::Converted {
                quality: TranslatedQuality {
                    crf: Some(Crf(30_000)),
                    score: Some(QualityScore(9550)),
                    target: Some(QualityTarget(95)),
                },
                output_size: Some(1_000_000),
                encode_duration: Some(DurationMs(88_000)),
            }
        );
        assert_eq!(
            full.observation.updated_at,
            Some(UnixMillis(1_700_000_000_000))
        );
        assert_eq!(sparse.path, None);
        assert_eq!(sparse.observation.updated_at, None);
        assert_eq!(sparse.observation.source.size_bytes, None);
        assert_eq!(
            sparse.observation.outcome,
            TranslatedOutcome::Analyzed {
                quality: TranslatedQuality {
                    crf: None,
                    score: None,
                    target: None
                },
            }
        );
        Ok(())
    }

    #[test]
    fn recognizes_the_hevc_codec_alias_case_insensitively() -> Result<(), ImportError> {
        let records = parse_import(&file(vec![json!({
            "record_key": "0123456789abcdef",
            "status": "analyzed",
            "video_codec": "H265",
        })]))?;
        assert_eq!(
            records
                .first()
                .and_then(|record| record.observation.source.codec.as_ref()),
            Some(&VideoCodec::Hevc)
        );
        Ok(())
    }

    #[test]
    fn preserves_file_order_and_leaves_duplicates_and_conflicts_to_the_planner()
    -> Result<(), Box<dyn std::error::Error>> {
        let records = parse_import(&file(vec![
            json!({"record_key": "f000000000000000", "status": "analyzed"}),
            json!({"record_key": "0000000000000001", "status": "not_worthwhile", "floor_target": 90}),
            json!({"record_key": "f000000000000000", "status": "analyzed", "path": "/synthetic/name.mkv"}),
            json!({"record_key": "f000000000000000", "status": "analyzed", "size": 1024}),
        ]))?;
        let Ok(plan) = plan_import(records, |_| None) else {
            return Err("expected valid import plan".into());
        };
        assert_eq!(plan.report.inserted, 2);
        assert_eq!(plan.report.duplicates, 1);
        assert_eq!(plan.report.conflicts.len(), 1);
        assert_eq!(
            plan.report
                .conflicts
                .first()
                .map(|id| id.record_key.as_str()),
            Some("f000000000000000")
        );
        assert!(
            plan.inserts
                .first()
                .is_some_and(|first| first.path.is_none())
        );
        assert!(
            plan.inserts
                .iter()
                .map(|candidate| candidate.observation.record_key.as_str())
                .eq(["f000000000000000", "0000000000000001"])
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_exchange_records_and_reports_no_readable_values() {
        for record in [
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[{"language":"/secret/raw.mkv"}]}),
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[{"title":"private"}]}),
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[{"codec":"/secret/raw.mkv"}]}),
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[{"bitrate_bps":0}]}),
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[{"channels":null}]}),
            json!({"record_key":"0123456789abcdef","status":"converted","audio":[[]]}),
            json!({"status": "converted", "path": "/secret/raw.mkv"}),
            json!({"record_key": "/secret/raw.mkv", "status": "analyzed"}),
            json!({"record_key": "ABCDEF0123456789", "status": "converted"}),
            json!({"record_key": "0123456789abcdef", "status": "scanned"}),
            json!({"record_key": "0123456789abcdef", "status": {"analyzed": null}}),
            json!({"record_key": "0123456789abcdef", "status": "/secret/raw.mkv"}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "/secret/raw.mkv": "value"}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "modified_ns": "1"}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "size": "/secret/raw.mkv"}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "path": null}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "path": " "}),
            json!({"record_key": "0123456789abcdef", "status": "analyzed", "output_size": 23}),
            json!({"record_key": "0123456789abcdef", "status": "converted", "floor_target": 90}),
            json!({"record_key": "0123456789abcdef", "status": "not_worthwhile", "target": 90}),
            json!({"record_key": "0123456789abcdef", "status": "not_worthwhile", "requested_target": 90, "floor_target": 95}),
            json!({"record_key": "0123456789abcdef", "status": "converted", "vmaf_hundredths": 10001}),
            json!({"record_key": "0123456789abcdef", "status": "converted", "target": 101}),
            json!({"record_key": "0123456789abcdef", "status": "converted", "size": 10.0}),
        ] {
            let bytes = file(vec![
                json!({"record_key": "0000000000000000", "status": "converted"}),
                record,
            ]);
            let Err(error @ ImportError::Malformed { .. }) = parse_import(&bytes) else {
                panic!("invalid record must reject the whole import");
            };
            assert!(!error.to_string().contains("/secret/raw.mkv"));
        }
    }

    #[test]
    fn rejects_unknown_versions_and_container_fields() {
        let error = parse_import(br#"{"import_version": 1, "records": []}"#);
        assert_eq!(error, Err(ImportError::UnsupportedVersion { found: 1 }));
        for bytes in [
            br#"{"import_version": 2, "records": [], "unknown": true}"#.as_slice(),
            br#"{"import_version": 2, "import_version": 2, "records": []}"#.as_slice(),
            br#"{"schema_version": 2, "records": []}"#.as_slice(),
            br#"[1, []]"#.as_slice(),
            br#"{"import_version": 2, "records": [["0123456789abcdef", "analyzed"]]}"#.as_slice(),
            b"not json".as_slice(),
        ] {
            assert!(matches!(
                parse_import(bytes),
                Err(ImportError::Malformed { .. })
            ));
        }
    }

    #[test]
    fn caps_file_and_stream_reads_and_reports_unreadable_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("synthetic.json");
        let bytes = file(vec![
            json!({"record_key": "0000000000000001", "status": "analyzed"}),
        ]);
        fs::write(&path, &bytes)?;
        assert_eq!(load_import_file(&path)?.len(), 1);
        assert_eq!(
            load_import_file_capped(&path, 4),
            Err(ImportError::TooLarge {
                size: bytes.len() as u64
            })
        );
        assert_eq!(
            read_import(bytes.as_slice(), 4),
            Err(ImportError::TooLarge { size: 5 })
        );
        assert!(matches!(
            load_import_file(directory.path()),
            Err(ImportError::Unreadable { .. })
        ));
        assert!(matches!(
            load_import_file(&path.with_extension("missing")),
            Err(ImportError::Unreadable { .. })
        ));
        Ok(())
    }
}

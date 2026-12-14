//! Media identity and metadata: the ffprobe inspection every claim, Basic
//! Scan row, and output verification runs, plus the sampled content key.
//!
//! Every ffprobe invocation here is supervised: bounded by a deadline,
//! reachable by a [`Cancellation`], and settled (complete process
//! group, both pipes drained) before the call returns. There is no
//! unsupervised probe path.

use std::{
    fmt,
    fs::{File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::Blake2b128;
use blake2::digest::{FixedOutput, Update};
use crfty_core::{
    ArtifactIdentity, AudioCodec, AudioStreamMeta, ContentKey, DestructiveIdentity, FileSystemId,
    FileTimeNs, HardwareDecoder, MediaContainer, MediaObservation, PathBinding, PathHash,
    TimestampReliability, VideoCodec, VideoMeta,
};
use serde::Deserialize;

use crate::job::Cancellation;
use crate::process_supervisor::{self, BoundedOutput, ProcessLimits, ProcessTerminal};

mod conversion;
pub use conversion::{Av1Verification, ExpectedAv1};

const CONTENT_KEY_SCHEMA: &[u8] = b"ck1";
const CONTENT_KEY_TEXT_PREFIX: &str = "ck1:";
const PATH_HASH_SCHEMA: &[u8] = b"ph2";
const PATH_HASH_TEXT_PREFIX: &str = "ph2:";
const SAMPLE_ALIGNMENT_BYTES: u64 = 4 * 1024;
const WHOLE_FILE_LIMIT: u64 = 4 * 1024 * 1024;
const EDGE_SAMPLE: usize = 256 * 1024;
const MIDDLE_SAMPLE: usize = 64 * 1024;
const QUARTER_SAMPLE_NUMERATORS: [u64; 3] = [1, 2, 3];
const SAMPLE_QUARTERS: u64 = 4;
const MILLISECONDS_PER_SECOND: f64 = 1_000.0;
const FULL_ROTATION_DEGREES: i16 = 360;
const NANOSECONDS_PER_SECOND: u64 = 1_000_000_000;
const RECENT_MTIME_WINDOW_NS: u64 = 2 * NANOSECONDS_PER_SECOND;
/// Deadline for one ffprobe or ffmpeg capability query. Header inspection
/// finishes in well under a second on local media; the bound exists so a
/// wedged tool or an unresponsive network mount cannot hold a job worker.
const TOOL_QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const PROBE_STDOUT_BYTES: usize = 1024 * 1024;
const DIAGNOSTIC_STDERR_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceObservation {
    pub destructive: DestructiveIdentity,
    /// Assessment evidence only. Inspection and destructive guards compare
    /// `destructive` alone: renames, permission changes, and link-count
    /// changes all move ctime without touching content.
    pub changed_ns: Option<FileTimeNs>,
}

/// Why a media inspection produced no observation. Process-side failures
/// carry the bounded stderr tail with the probed path and file name
/// scrubbed. `Io` covers the filesystem reads around the probe.
#[derive(Debug)]
pub enum MediaError {
    Cancelled,
    TimedOut {
        timeout: Duration,
        diagnostic: BoundedOutput,
    },
    Rejected {
        diagnostic: BoundedOutput,
    },
    InvalidOutput {
        detail: String,
        diagnostic: BoundedOutput,
    },
    Supervision {
        detail: String,
        diagnostic: BoundedOutput,
    },
    Io(io::Error),
    ChangedAfterProbe,
    ChangedDuringSampling,
    /// Output verification verdicts: the probe succeeded and the artifact is
    /// not an acceptable conversion output.
    OutputTooSmall {
        size_bytes: u64,
        minimum_bytes: u64,
    },
    OutputNotAv1 {
        codec: VideoCodec,
    },
    OutputDurationMismatch {
        expected_ms: u64,
        actual_ms: u64,
    },
    OutputStreamMismatch {
        stream: usize,
    },
    OutputStreamDurationMismatch {
        stream: usize,
    },
}

impl MediaError {
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled)
    }

    /// The bounded stderr tail of the failed tool run, when there was one.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&BoundedOutput> {
        match self {
            Self::TimedOut { diagnostic, .. }
            | Self::Rejected { diagnostic }
            | Self::InvalidOutput { diagnostic, .. }
            | Self::Supervision { diagnostic, .. } => Some(diagnostic),
            Self::Cancelled
            | Self::Io(_)
            | Self::ChangedAfterProbe
            | Self::ChangedDuringSampling
            | Self::OutputTooSmall { .. }
            | Self::OutputNotAv1 { .. }
            | Self::OutputDurationMismatch { .. }
            | Self::OutputStreamMismatch { .. }
            | Self::OutputStreamDurationMismatch { .. } => None,
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("media inspection was cancelled"),
            Self::TimedOut { timeout, .. } => write!(
                formatter,
                "ffprobe did not finish within {} seconds",
                timeout.as_secs()
            ),
            Self::Rejected { .. } => formatter.write_str("ffprobe rejected the media"),
            Self::InvalidOutput { detail, .. } => {
                write!(formatter, "ffprobe output is invalid: {detail}")
            }
            Self::Supervision { detail, .. } => {
                write!(formatter, "ffprobe supervision failed: {detail}")
            }
            Self::Io(error) => fmt::Display::fmt(error, formatter),
            Self::ChangedAfterProbe => formatter.write_str("media changed while it was probed"),
            Self::ChangedDuringSampling => {
                formatter.write_str("media changed while its identity was computed")
            }
            Self::OutputTooSmall {
                size_bytes,
                minimum_bytes,
            } => write!(
                formatter,
                "output is {size_bytes} bytes, below the {minimum_bytes}-byte minimum for a video"
            ),
            Self::OutputNotAv1 { codec } => write!(
                formatter,
                "output video codec is {}, not AV1",
                codec_header(codec)
            ),
            Self::OutputDurationMismatch {
                expected_ms,
                actual_ms,
            } => write!(
                formatter,
                "output duration is {actual_ms} ms, expected {expected_ms} ms"
            ),
            Self::OutputStreamMismatch { stream } => {
                write!(
                    formatter,
                    "output stream {stream} differs from the encode mapping"
                )
            }
            Self::OutputStreamDurationMismatch { stream } => {
                write!(
                    formatter,
                    "output stream {stream} has incomplete or changed packet timing"
                )
            }
        }
    }
}

impl std::error::Error for MediaError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for MediaError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Debug, Clone)]
pub struct MediaInspector {
    ffprobe: PathBuf,
    probe_timeout: Duration,
    packet_probe_timeout: Duration,
}

impl MediaInspector {
    #[must_use]
    pub fn new(ffprobe: PathBuf) -> Self {
        Self {
            ffprobe,
            probe_timeout: TOOL_QUERY_TIMEOUT,
            packet_probe_timeout: conversion::PACKET_QUERY_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self.packet_probe_timeout = timeout;
        self
    }

    pub fn observe(
        &self,
        path: &Path,
        cancellation: &Cancellation,
    ) -> Result<MediaObservation, MediaError> {
        let path_hash = path_hash(path)?;
        let (metadata, identity, changed_ns) = self.inspect(path, cancellation)?;
        Ok(MediaObservation {
            observed_at: crate::clock::now_millis(),
            path_hash,
            binding: PathBinding {
                identity: identity.destructive,
                content_key: identity.content_key,
            },
            changed_ns,
            metadata: metadata.video,
        })
    }

    pub fn inspect_artifact(
        &self,
        path: &Path,
        cancellation: &Cancellation,
    ) -> Result<ArtifactIdentity, MediaError> {
        self.inspect(path, cancellation)
            .map(|(_, identity, _)| identity)
    }

    pub fn verify_av1(
        &self,
        path: &Path,
        minimum_size: u64,
        cancellation: &Cancellation,
    ) -> Result<ArtifactIdentity, MediaError> {
        self.inspect_av1(path, minimum_size, cancellation)
            .map(|(_, identity)| identity)
    }

    fn inspect_av1(
        &self,
        path: &Path,
        minimum_size: u64,
        cancellation: &Cancellation,
    ) -> Result<(ProbeInspection, ArtifactIdentity), MediaError> {
        let size_bytes = destructive_identity(path)?.size;
        if size_bytes < minimum_size {
            return Err(MediaError::OutputTooSmall {
                size_bytes,
                minimum_bytes: minimum_size,
            });
        }
        let (inspection, identity, _) = self.inspect(path, cancellation)?;
        if inspection.video.codec != VideoCodec::Av1 {
            return Err(MediaError::OutputNotAv1 {
                codec: inspection.video.codec,
            });
        }
        if identity.destructive.size < minimum_size {
            return Err(MediaError::ChangedAfterProbe);
        }
        Ok((inspection, identity))
    }

    fn inspect(
        &self,
        path: &Path,
        cancellation: &Cancellation,
    ) -> Result<(ProbeInspection, ArtifactIdentity, Option<FileTimeNs>), MediaError> {
        let expected = destructive_identity(path)?;
        let metadata = self.probe(path, expected.size, cancellation)?;
        if destructive_identity(path)? != expected {
            return Err(MediaError::ChangedAfterProbe);
        }
        let (identity, changed_ns) =
            sampled_identity(path, &expected, &metadata.video, cancellation)?;
        Ok((metadata, identity, changed_ns))
    }

    fn probe(
        &self,
        path: &Path,
        size_bytes: u64,
        cancellation: &Cancellation,
    ) -> Result<ProbeInspection, MediaError> {
        let mut command = Command::new(&self.ffprobe);
        command
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=index,codec_type,codec_name,width,height,channels,sample_rate,bit_rate:stream_disposition=attached_pic:stream_tags=rotate,language:stream_side_data=rotation:format=duration,format_name",
                "-of",
                "json",
            ])
            .arg(path);
        let report = process_supervisor::run_streaming(
            &mut command,
            cancellation,
            ProcessLimits::new(
                Some(self.probe_timeout),
                PROBE_STDOUT_BYTES,
                DIAGNOSTIC_STDERR_BYTES,
            ),
            path_redactions(path),
            |_| Ok(()),
        );
        match report.terminal {
            ProcessTerminal::Success(_) if report.stdout.was_truncated() => {
                Err(MediaError::InvalidOutput {
                    detail: "ffprobe JSON exceeded the capture limit".to_owned(),
                    diagnostic: report.stderr_tail,
                })
            }
            ProcessTerminal::Success(_) => {
                parse_probe_document(size_bytes, report.stdout.as_bytes()).map_err(|error| {
                    MediaError::InvalidOutput {
                        detail: error.to_string(),
                        diagnostic: report.stderr_tail,
                    }
                })
            }
            ProcessTerminal::ToolFailed(_) => Err(MediaError::Rejected {
                diagnostic: report.stderr_tail,
            }),
            ProcessTerminal::Cancelled => Err(MediaError::Cancelled),
            ProcessTerminal::TimedOut => Err(MediaError::TimedOut {
                timeout: self.probe_timeout,
                diagnostic: report.stderr_tail,
            }),
            ProcessTerminal::SpawnFailed(failure)
            | ProcessTerminal::SupervisionFailed(failure)
            | ProcessTerminal::CleanupFailed(failure) => Err(MediaError::Supervision {
                detail: failure.message,
                diagnostic: report.stderr_tail,
            }),
        }
    }
}

// Scrub before retaining the tail so its leading edge cannot cut through a
// path and leave a recognizable fragment.
fn path_redactions(path: &Path) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut redactions = Vec::new();
    for value in [Some(path.as_os_str()), path.file_name()]
        .into_iter()
        .flatten()
    {
        let native = process_supervisor::native_diagnostic_bytes(value);
        let display = value.to_string_lossy();
        if native != display.as_bytes() {
            redactions.push((display.as_bytes().to_vec(), b"[input]".to_vec()));
        }
        redactions.push((native, b"[input]".to_vec()));
    }
    redactions
}

struct ProbeInspection {
    video: VideoMeta,
    streams: Vec<ProbeStream>,
}

fn parse_probe_document(size_bytes: u64, bytes: &[u8]) -> io::Result<ProbeInspection> {
    let probe: ProbeDocument = serde_json::from_slice(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // All streams arrive in one probe; classify by codec_type. The first
    // video stream matches the previous `-select_streams v:0` behavior.
    let mut video = None;
    let mut audio = Vec::new();
    let mut subtitle_count = 0_u32;
    for stream in &probe.streams {
        match stream.codec_type.as_str() {
            "video" if video.is_none() => video = Some(stream),
            "audio" => audio.push(AudioStreamMeta {
                codec: (!stream.codec_name.is_empty()).then(|| audio_codec(&stream.codec_name)),
                channels: (stream.channels > 0).then_some(stream.channels),
                bitrate_bps: stream
                    .bit_rate
                    .as_deref()
                    .and_then(|value| value.parse().ok())
                    .filter(|&value| value > 0),
                sample_rate_hz: stream
                    .sample_rate
                    .as_deref()
                    .and_then(|value| value.parse().ok())
                    .filter(|&value| value > 0),
                language: stream
                    .tags
                    .as_ref()
                    .and_then(|tags| tags.language.as_ref())
                    .map(|code| code.to_ascii_lowercase())
                    .filter(|code| AudioStreamMeta::valid_language(code)),
            }),
            "subtitle" => subtitle_count = subtitle_count.saturating_add(1),
            _ => {}
        }
    }
    let stream = video
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "media has no video stream"))?;
    let format = probe
        .format
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "media format is missing"))?;
    let duration = format
        .duration
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "duration is missing"))?
        .parse::<f64>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !duration.is_finite() || duration <= 0.0 || stream.width == 0 || stream.height == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media dimensions and duration must be positive and finite",
        ));
    }
    let rotation = stream
        .side_data_list
        .iter()
        .find_map(|data| data.rotation)
        .or_else(|| stream.tags.as_ref().and_then(|tags| tags.rotate))
        .unwrap_or_default()
        .rem_euclid(FULL_ROTATION_DEGREES);
    let codec_name = stream.codec_name.to_ascii_lowercase();
    let codec = match codec_name.as_str() {
        "av1" => VideoCodec::Av1,
        "h264" => VideoCodec::H264,
        "hevc" | "h265" => VideoCodec::Hevc,
        "vp9" => VideoCodec::Vp9,
        _ => VideoCodec::Other(codec_name),
    };
    let name = format.format_name;
    if name.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "media format name is empty",
        ));
    }
    let container = if name.split(',').any(|alias| alias == "matroska") {
        MediaContainer::Matroska
    } else {
        MediaContainer::Other(name)
    };
    Ok(ProbeInspection {
        video: VideoMeta {
            codec,
            container,
            width: stream.width,
            height: stream.height,
            rotation_degrees: rotation,
            duration_ms: (duration * MILLISECONDS_PER_SECOND).round() as u64,
            size_bytes,
            audio,
            subtitle_count,
        },
        streams: probe.streams,
    })
}

pub(crate) fn audio_codec(codec_name: &str) -> AudioCodec {
    let codec_name = codec_name.to_ascii_lowercase();
    match codec_name.as_str() {
        "aac" => AudioCodec::Aac,
        "ac3" => AudioCodec::Ac3,
        "eac3" => AudioCodec::Eac3,
        "dts" => AudioCodec::Dts,
        "opus" => AudioCodec::Opus,
        "flac" => AudioCodec::Flac,
        "mp3" => AudioCodec::Mp3,
        _ => AudioCodec::Other(codec_name),
    }
}

#[must_use]
pub const fn decoder_name(decoder: HardwareDecoder) -> &'static str {
    match decoder {
        HardwareDecoder::H264Cuvid => "h264_cuvid",
        HardwareDecoder::H264Qsv => "h264_qsv",
        HardwareDecoder::HevcCuvid => "hevc_cuvid",
        HardwareDecoder::HevcQsv => "hevc_qsv",
        HardwareDecoder::Vp9Cuvid => "vp9_cuvid",
        HardwareDecoder::Vp9Qsv => "vp9_qsv",
        HardwareDecoder::Av1Cuvid => "av1_cuvid",
        HardwareDecoder::Av1Qsv => "av1_qsv",
    }
}

pub(crate) fn destructive_identity(path: &Path) -> io::Result<DestructiveIdentity> {
    source_observation(path).map(|observation| observation.destructive)
}

/// One `stat` reads every Unix field from the same inode. Opening the path
/// instead would block on a FIFO and require read permission.
#[cfg(unix)]
pub fn source_observation(path: &Path) -> io::Result<SourceObservation> {
    Ok(unix_observation(&std::fs::metadata(path)?))
}

/// Stable `Metadata` carries no Windows file ID, so the ID query and the
/// metadata read share one zero-access handle instead of two path lookups.
#[cfg(windows)]
pub fn source_observation(path: &Path) -> io::Result<SourceObservation> {
    use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt as _};
    use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let file = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    observe_open_file(&file)
}

/// Conservative metadata-cache judgment. Missing timestamps are unknown;
/// exact-second values are treated as a coarse-filesystem signature; and a
/// timestamp within the write-race window (including a future timestamp) is
/// recent. False negatives only cause re-observation, never stale reuse.
pub(crate) fn timestamp_reliability(
    identity: &DestructiveIdentity,
    now: SystemTime,
) -> TimestampReliability {
    let Some(modified) = identity.modified_ns else {
        return TimestampReliability::Unknown;
    };
    let Some(now_ns) = now
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
    else {
        return TimestampReliability::Unknown;
    };
    if modified.0.is_multiple_of(NANOSECONDS_PER_SECOND)
        || modified.0 >= now_ns.saturating_sub(RECENT_MTIME_WINDOW_NS)
    {
        TimestampReliability::CoarseOrRecent
    } else {
        TimestampReliability::Reliable
    }
}

fn sampled_identity(
    path: &Path,
    expected: &DestructiveIdentity,
    header: &VideoMeta,
    cancellation: &Cancellation,
) -> Result<(ArtifactIdentity, Option<FileTimeNs>), MediaError> {
    if cancellation.is_cancelled() {
        return Err(MediaError::Cancelled);
    }
    let mut file = std::fs::File::open(path)?;
    if &observe_open_file(&file)?.destructive != expected {
        return Err(MediaError::ChangedDuringSampling);
    }
    let size = expected.size;
    let mut digest = Blake2b128::default();
    digest.update(CONTENT_KEY_SCHEMA);
    digest.update(&size.to_le_bytes());
    digest.update(&header.duration_ms.to_le_bytes());
    let codec = codec_header(&header.codec);
    digest.update(&(codec.len() as u64).to_le_bytes());
    digest.update(codec.as_bytes());
    digest.update(&header.width.to_le_bytes());
    digest.update(&header.height.to_le_bytes());

    if size <= WHOLE_FILE_LIMIT {
        let mut bytes = [0_u8; READ_BUFFER_BYTES];
        loop {
            if cancellation.is_cancelled() {
                return Err(MediaError::Cancelled);
            }
            let count = file.read(&mut bytes)?;
            if count == 0 {
                break;
            }
            if let Some(chunk) = bytes.get(..count) {
                digest.update(chunk);
            }
        }
    } else {
        hash_region(&mut digest, &mut file, 0, EDGE_SAMPLE, cancellation)?;
        for numerator in QUARTER_SAMPLE_NUMERATORS {
            let raw = size.saturating_mul(numerator) / SAMPLE_QUARTERS;
            let offset = raw / SAMPLE_ALIGNMENT_BYTES * SAMPLE_ALIGNMENT_BYTES;
            hash_region(&mut digest, &mut file, offset, MIDDLE_SAMPLE, cancellation)?;
        }
        hash_region(
            &mut digest,
            &mut file,
            size.saturating_sub(EDGE_SAMPLE as u64),
            EDGE_SAMPLE,
            cancellation,
        )?;
    }
    let after_handle = observe_open_file(&file)?;
    let after_path = source_observation(path)?;
    if &after_handle.destructive != expected || &after_path.destructive != expected {
        return Err(MediaError::ChangedDuringSampling);
    }
    let artifact = ArtifactIdentity {
        content_key: ContentKey(format!(
            "{CONTENT_KEY_TEXT_PREFIX}{:x}",
            digest.finalize_fixed()
        )),
        destructive: after_path.destructive,
    };
    Ok((artifact, after_path.changed_ns))
}

fn codec_header(codec: &VideoCodec) -> &str {
    match codec {
        VideoCodec::Av1 => "av1",
        VideoCodec::H264 => "h264",
        VideoCodec::Hevc => "hevc",
        VideoCodec::Vp9 => "vp9",
        VideoCodec::Other(name) => name,
    }
}

/// Hashes a canonical path's native representation. Display conversion and
/// case rewriting are deliberately absent: Unix hashes `OsStr` bytes and
/// Windows hashes wide units. Every `PathHash` in the system must come from
/// here so enqueue facts and claim-time observations agree.
pub fn path_hash(path: &Path) -> io::Result<PathHash> {
    let canonical = std::fs::canonicalize(path)?;
    Ok(hash_native_path(&canonical))
}

pub(crate) fn hash_native_path(path: &Path) -> PathHash {
    let mut digest = Blake2b128::default();
    digest.update(PATH_HASH_SCHEMA);
    update_native_path(&mut digest, path);
    PathHash(format!(
        "{PATH_HASH_TEXT_PREFIX}{:x}",
        digest.finalize_fixed()
    ))
}

#[cfg(unix)]
fn update_native_path(digest: &mut Blake2b128, path: &Path) {
    use std::os::unix::ffi::OsStrExt as _;

    digest.update(b"unix\0");
    digest.update(path.as_os_str().as_bytes());
}

#[cfg(windows)]
fn update_native_path(digest: &mut Blake2b128, path: &Path) {
    use std::os::windows::ffi::OsStrExt as _;

    digest.update(b"windows\0");
    for unit in path.as_os_str().encode_wide() {
        digest.update(&unit.to_le_bytes());
    }
}

#[cfg(not(any(unix, windows)))]
fn update_native_path(digest: &mut Blake2b128, path: &Path) {
    digest.update(b"other\0");
    digest.update(path.as_os_str().as_encoded_bytes());
}

const READ_BUFFER_BYTES: usize = 32 * 1024;

fn hash_region(
    digest: &mut Blake2b128,
    file: &mut std::fs::File,
    offset: u64,
    length: usize,
    cancellation: &Cancellation,
) -> Result<(), MediaError> {
    file.seek(SeekFrom::Start(offset))?;
    let mut remaining = length;
    let mut bytes = [0_u8; READ_BUFFER_BYTES];
    while remaining > 0 {
        if cancellation.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        let requested = remaining.min(bytes.len());
        let chunk = bytes
            .get_mut(..requested)
            .ok_or_else(|| io::Error::other("invalid hash buffer range"))?;
        file.read_exact(chunk)?;
        digest.update(chunk);
        remaining -= requested;
    }
    Ok(())
}

fn modified_ns(metadata: &Metadata) -> Option<FileTimeNs> {
    // Epoch-nanoseconds fit u64 until the year 2554; a clock past that (or
    // before the epoch) degrades to "no modification time" rather than lying.
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
        .map(FileTimeNs)
}

#[cfg(unix)]
pub(crate) fn observe_open_file(file: &File) -> io::Result<SourceObservation> {
    Ok(unix_observation(&file.metadata()?))
}

#[cfg(unix)]
pub(crate) fn unix_observation(metadata: &Metadata) -> SourceObservation {
    use std::os::unix::fs::MetadataExt as _;

    SourceObservation {
        destructive: DestructiveIdentity {
            file_id: FileSystemId::Unix {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            size: metadata.len(),
            modified_ns: modified_ns(metadata),
        },
        changed_ns: unix_changed_ns(metadata),
    }
}

#[cfg(windows)]
pub(crate) fn observe_open_file(file: &File) -> io::Result<SourceObservation> {
    let metadata = file.metadata()?;
    Ok(SourceObservation {
        destructive: DestructiveIdentity {
            file_id: windows_file_id(file)?,
            size: metadata.len(),
            modified_ns: modified_ns(&metadata),
        },
        // The safe handle query exposes no Windows ChangeTime.
        changed_ns: None,
    })
}

#[cfg(windows)]
fn windows_file_id(file: &File) -> io::Result<FileSystemId> {
    use windows::Win32::Foundation::{ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, WIN32_ERROR};

    // A permission or I/O failure must never downgrade the identity used for replacement.
    let id = file_id::get_high_res_file_id_from_file(file).or_else(|error| {
        match error.raw_os_error().map(|code| WIN32_ERROR(code as u32)) {
            Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED) => {
                file_id::get_low_res_file_id_from_file(file)
            }
            _ => Err(error),
        }
    })?;
    Ok(match id {
        file_id::FileId::LowRes {
            volume_serial_number,
            file_index,
        } => FileSystemId::WindowsLowResolution {
            volume_serial: volume_serial_number,
            file_index,
        },
        file_id::FileId::HighRes {
            volume_serial_number,
            file_id,
        } => FileSystemId::WindowsHighResolution {
            volume_serial: volume_serial_number,
            file_id,
        },
        file_id::FileId::Inode { .. } => {
            return Err(io::Error::other("Unix file ID returned on Windows"));
        }
    })
}

#[cfg(unix)]
fn unix_changed_ns(metadata: &Metadata) -> Option<FileTimeNs> {
    use std::os::unix::fs::MetadataExt as _;

    let seconds = u64::try_from(metadata.ctime()).ok()?;
    let nanos = u64::try_from(metadata.ctime_nsec()).ok()?;
    if nanos >= NANOSECONDS_PER_SECOND {
        return None;
    }
    seconds
        .checked_mul(NANOSECONDS_PER_SECOND)?
        .checked_add(nanos)
        .map(FileTimeNs)
}

#[derive(Deserialize)]
struct ProbeDocument {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(Deserialize)]
struct ProbeStream {
    index: Option<u32>,
    #[serde(default)]
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    channels: u16,
    bit_rate: Option<String>,
    sample_rate: Option<String>,
    #[serde(default)]
    disposition: ProbeDisposition,
    tags: Option<ProbeTags>,
    #[serde(default)]
    side_data_list: Vec<ProbeSideData>,
}

#[derive(Default, Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Deserialize)]
struct ProbeTags {
    language: Option<String>,
    #[serde(default, deserialize_with = "deserialize_optional_i16")]
    rotate: Option<i16>,
}

#[derive(Deserialize)]
struct ProbeSideData {
    rotation: Option<i16>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    format_name: String,
}

fn deserialize_optional_i16<'de, D>(deserializer: D) -> Result<Option<i16>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|text| text.parse::<i16>().map_err(serde::de::Error::custom))
        .transpose()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::{Duration, UNIX_EPOCH},
    };

    use crfty_core::{
        DestructiveIdentity, FileSystemId, FileTimeNs, MediaContainer, TimestampReliability,
        VideoCodec, VideoMeta,
    };

    #[cfg(unix)]
    use super::path_hash;
    use super::{hash_native_path, sampled_identity, timestamp_reliability};
    use crate::job::CancellationSource;

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn timestamped_identity(modified_ns: Option<u64>) -> DestructiveIdentity {
        DestructiveIdentity {
            file_id: FileSystemId::Unix {
                device: 1,
                inode: 2,
            },
            size: 3,
            modified_ns: modified_ns.map(FileTimeNs),
        }
    }

    #[test]
    fn timestamp_reliability_is_conservative_about_unknown_coarse_and_recent_values() {
        let now = UNIX_EPOCH + Duration::from_secs(10);
        assert_eq!(
            timestamp_reliability(&timestamped_identity(None), now),
            TimestampReliability::Unknown
        );
        assert_eq!(
            timestamp_reliability(&timestamped_identity(Some(7_000_000_000)), now),
            TimestampReliability::CoarseOrRecent
        );
        assert_eq!(
            timestamp_reliability(&timestamped_identity(Some(8_500_000_001)), now),
            TimestampReliability::CoarseOrRecent
        );
        assert_eq!(
            timestamp_reliability(&timestamped_identity(Some(11_000_000_001)), now),
            TimestampReliability::CoarseOrRecent
        );
        assert_eq!(
            timestamp_reliability(&timestamped_identity(Some(7_000_000_001)), now),
            TimestampReliability::Reliable
        );
    }

    #[cfg(unix)]
    #[test]
    fn ph2_distinguishes_non_unicode_paths_that_render_identically() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt as _, path::PathBuf};

        let first = PathBuf::from(OsString::from_vec(b"/videos/movie-\x80.mkv".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/videos/movie-\x81.mkv".to_vec()));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());

        let first_hash = hash_native_path(&first);
        let second_hash = hash_native_path(&second);
        assert!(first_hash.0.starts_with("ph2:"));
        assert_ne!(first_hash, second_hash);
    }

    #[cfg(unix)]
    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn path_hash_preserves_non_unicode_identity_and_canonicalizes_symlinks() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt as _, os::unix::fs::symlink};

        let directory = test_directory("ph2-native");
        let first = directory.join(OsString::from_vec(b"movie-\x80.mkv".to_vec()));
        let second = directory.join(OsString::from_vec(b"movie-\x81.mkv".to_vec()));
        fs::write(&first, b"first").expect("first non-Unicode file");
        fs::write(&second, b"second").expect("second non-Unicode file");
        let link = directory.join("movie-link.mkv");
        symlink(&first, &link).expect("file symlink");

        let first_hash = path_hash(&first).expect("first path hash");
        assert_ne!(first_hash, path_hash(&second).expect("second path hash"));
        assert_eq!(first_hash, path_hash(&link).expect("symlink path hash"));
        fs::remove_dir_all(directory).expect("remove fixture directory");
    }

    #[cfg(windows)]
    #[test]
    fn ph2_hashes_windows_wide_units_without_lossy_conversion() {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt as _, path::PathBuf};

        let first = PathBuf::from(OsString::from_wide(&[0x0043, 0x003a, 0x005c, 0xd800]));
        let second = PathBuf::from(OsString::from_wide(&[0x0043, 0x003a, 0x005c, 0xd801]));
        assert_eq!(first.to_string_lossy(), second.to_string_lossy());
        assert_ne!(hash_native_path(&first), hash_native_path(&second));
    }

    #[test]
    fn audio_streams_keep_order_and_omit_unusable_tags() -> std::io::Result<()> {
        let inspection=super::parse_probe_document(42,br#"{"streams":[
            {"codec_type":"video","codec_name":"h264","width":16,"height":9},
            {"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000","bit_rate":"128000","tags":{"language":"ENG","title":"private"}},
            {"codec_type":"audio","bit_rate":"N/A","sample_rate":"0","tags":{"language":"/private/name"}}],
            "format":{"duration":"1","format_name":"matroska"}}"#)?;
        assert_eq!(
            inspection.video.audio,
            vec![
                super::AudioStreamMeta {
                    codec: Some(super::AudioCodec::Aac),
                    channels: Some(2),
                    sample_rate_hz: Some(48000),
                    bitrate_bps: Some(128000),
                    language: Some("eng".into())
                },
                Default::default()
            ]
        );
        Ok(())
    }

    #[test]
    fn format_aliases_are_exact_and_required() -> std::io::Result<()> {
        let probe = |format| {
            let document = serde_json::json!({
                "streams": [{"codec_type":"video","codec_name":"av1","width":16,"height":9}],
                "format": format,
            });
            super::parse_probe_document(42, &serde_json::to_vec(&document)?)
                .map(|inspection| inspection.video)
        };
        for name in ["matroska", "webm,matroska"] {
            assert_eq!(
                probe(serde_json::json!({"duration":"1","format_name":name}))?.container,
                MediaContainer::Matroska
            );
        }
        assert_eq!(
            probe(serde_json::json!({"duration":"1","format_name":"notmatroska"}))?.container,
            MediaContainer::Other("notmatroska".into())
        );
        for format in [
            serde_json::json!({"duration":"1"}),
            serde_json::json!({"duration":"1","format_name":" "}),
        ] {
            assert!(probe(format).is_err());
        }
        Ok(())
    }

    #[test]
    fn sampling_rejects_a_different_file_at_the_probed_path() -> std::io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("video.mkv");
        fs::write(&path, b"video")?;
        let expected = super::destructive_identity(&path)?;
        fs::rename(&path, directory.path().join("original.mkv"))?;
        fs::write(&path, b"other")?;
        let header = super::parse_probe_document(
            expected.size,
            br#"{"streams":[{"codec_type":"video","codec_name":"av1","width":16,"height":9}],"format":{"duration":"1","format_name":"matroska,webm"}}"#,
        )?;
        assert!(matches!(
            sampled_identity(
                &path,
                &expected,
                &header.video,
                &CancellationSource::new().token()
            ),
            Err(super::MediaError::ChangedDuringSampling)
        ));
        Ok(())
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn ck1_matches_independent_golden_fixtures() {
        let directory = test_directory("ck1-golden");
        let small = directory.join("small.bin");
        fs::write(&small, b"test").expect("small fixture");
        let (small_identity, _) = sampled_identity(
            &small,
            &super::destructive_identity(&small).expect("fixture identity"),
            &VideoMeta {
                codec: VideoCodec::Av1,
                container: MediaContainer::Other(String::new()),
                width: 16,
                height: 9,
                rotation_degrees: 0,
                duration_ms: 1_000,
                size_bytes: 4,
                audio: Vec::new(),
                subtitle_count: 0,
            },
            &CancellationSource::new().token(),
        )
        .expect("small content key");
        assert_eq!(
            small_identity.content_key.0,
            "ck1:23ba2a7ea690c5618f0d5e2ef5413c3e"
        );

        let large = directory.join("large.bin");
        let bytes: Vec<_> = (0..(4 * 1024 * 1024 + 12_345))
            .map(|index| u8::try_from(index % 251).expect("bounded byte"))
            .collect();
        fs::write(&large, bytes).expect("large fixture");
        let (large_identity, _) = sampled_identity(
            &large,
            &super::destructive_identity(&large).expect("fixture identity"),
            &VideoMeta {
                codec: VideoCodec::H264,
                container: MediaContainer::Other(String::new()),
                width: 1_920,
                height: 1_080,
                rotation_degrees: 0,
                duration_ms: 98_765,
                size_bytes: 4 * 1024 * 1024 + 12_345,
                audio: Vec::new(),
                subtitle_count: 0,
            },
            &CancellationSource::new().token(),
        )
        .expect("large content key");
        assert_eq!(
            large_identity.content_key.0,
            "ck1:58736d4906c208fb16d7e4e3febba397"
        );
        fs::remove_dir_all(directory).expect("remove fixture directory");
    }

    #[expect(clippy::expect_used, reason = "fixture setup")]
    fn test_directory(label: &str) -> std::path::PathBuf {
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("crfty-{label}-{}-{sequence}", std::process::id()));
        fs::create_dir(&path).expect("fixture directory");
        path
    }
}

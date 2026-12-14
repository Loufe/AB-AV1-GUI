//! Source evidence for an encode that maps every stream except data and
//! transcodes only the first video stream.

use std::{
    collections::BTreeMap,
    io,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use crfty_core::{ArtifactIdentity, DestructiveIdentity};

use super::{
    DIAGNOSTIC_STDERR_BYTES, MILLISECONDS_PER_SECOND, MediaError, MediaInspector, ProbeInspection,
    ProbeStream, destructive_identity,
};
use crate::{
    job::Cancellation,
    process_supervisor::{self, ProcessLimits, ProcessTerminal},
    redaction::KnownPaths,
};

#[cfg(test)]
mod tests;

pub(super) const PACKET_QUERY_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const PACKET_LINE_BYTES: usize = 256;
const MIN_TIMING_DRIFT_SECONDS: f64 = 0.020;
const MAX_TIMING_DRIFT_SECONDS: f64 = 0.250;
const RELATIVE_TIMING_DRIFT: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Av1Verification {
    Headers,
    Packets,
}

/// Captured before encode against the authorized original identity. The
/// candidate can still be verified for retention if that source later changes.
#[derive(Debug)]
pub struct ExpectedAv1 {
    source: DestructiveIdentity,
    duration_ms: u64,
    streams: Vec<StreamSignature>,
    packets: Option<Vec<PacketSpan>>,
}

impl MediaInspector {
    pub fn expect_av1(
        &self,
        path: &Path,
        expected_source: &DestructiveIdentity,
        verification: Av1Verification,
        cancellation: &Cancellation,
    ) -> Result<ExpectedAv1, MediaError> {
        if &destructive_identity(path)? != expected_source {
            return Err(MediaError::ChangedAfterProbe);
        }
        let source = self.probe(path, expected_source.size, cancellation)?;
        let mut mapping = source
            .streams
            .iter()
            .filter(|s| s.codec_type != "data")
            .map(StreamSignature::from)
            .collect::<Vec<_>>();
        let primary = mapping
            .iter_mut()
            .find(|stream| stream.kind == "video")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no mapped video stream"))?;
        primary.codec = "av1".to_owned();
        let packets = if verification == Av1Verification::Packets {
            let packets = self.packet_spans(path, &source, true, cancellation)?;
            for (stream, packet) in mapping.iter().zip(&packets) {
                if matches!(stream.kind.as_str(), "video" | "audio")
                    && !stream.attached_picture
                    && packet.timing.is_none()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "source mapped audio or video stream has no packet timestamps",
                    )
                    .into());
                }
            }
            Some(packets)
        } else {
            None
        };
        if &destructive_identity(path)? != expected_source {
            return Err(MediaError::ChangedAfterProbe);
        }
        Ok(ExpectedAv1 {
            source: expected_source.clone(),
            duration_ms: source.video.duration_ms,
            streams: mapping,
            packets,
        })
    }

    pub fn verify_av1_conversion(
        &self,
        path: &Path,
        minimum_size: u64,
        expected: &ExpectedAv1,
        cancellation: &Cancellation,
    ) -> Result<ArtifactIdentity, MediaError> {
        let (actual, identity) = self.inspect_av1(path, minimum_size, cancellation)?;
        expected.check_headers(&actual)?;
        if let Some(expected_packets) = &expected.packets {
            let actual_packets = self.packet_spans(path, &actual, false, cancellation)?;
            if destructive_identity(path)? != identity.destructive {
                return Err(MediaError::ChangedAfterProbe);
            }
            for (index, (source, candidate)) in
                expected_packets.iter().zip(actual_packets).enumerate()
            {
                if !source.matches(candidate) {
                    return Err(MediaError::OutputStreamDurationMismatch { stream: index });
                }
            }
        }
        Ok(identity)
    }

    fn packet_spans(
        &self,
        path: &Path,
        header: &ProbeInspection,
        omit_data: bool,
        cancellation: &Cancellation,
    ) -> Result<Vec<PacketSpan>, MediaError> {
        let mut indexes = Vec::new();
        for stream in &header.streams {
            let index = stream.index.ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "probe stream index is missing")
            })?;
            if !omit_data || stream.codec_type != "data" {
                indexes.push(index);
            }
        }
        let scan = Arc::new(Mutex::new(PacketScan::new(&indexes)));
        let observer = scan.clone();
        let mut command = Command::new(&self.ffprobe);
        command
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=stream_index,pts_time,dts_time,duration_time,flags:packet_side_data=",
                "-of",
                "compact",
            ])
            .arg(path);
        // Stream packet summaries through the supervisor instead of capturing
        // one document proportional to the number of frames in the media.
        let report = process_supervisor::run_streaming(
            &mut command,
            cancellation,
            ProcessLimits::new(Some(self.packet_probe_timeout), 0, DIAGNOSTIC_STDERR_BYTES),
            KnownPaths::default().source(path),
            move |bytes| {
                observer
                    .lock()
                    .map_err(|_| "packet inspection was interrupted")?
                    .push(bytes)
            },
        );
        match report.terminal {
            ProcessTerminal::Success(_) if report.stderr_tail.total_bytes() == 0 => {
                let scan = scan
                    .lock()
                    .map_err(|_| io::Error::other("packet inspection was interrupted"))?;
                scan.finish(&indexes)
                    .map_err(|detail| MediaError::InvalidOutput {
                        detail,
                        diagnostic: report.stderr_tail,
                    })
            }
            ProcessTerminal::Success(_) | ProcessTerminal::ToolFailed(_) => {
                Err(MediaError::Rejected {
                    diagnostic: report.stderr_tail,
                })
            }
            ProcessTerminal::Cancelled => Err(MediaError::Cancelled),
            ProcessTerminal::TimedOut => Err(MediaError::TimedOut {
                timeout: self.packet_probe_timeout,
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

impl ExpectedAv1 {
    pub(crate) fn source_identity(&self) -> &DestructiveIdentity {
        &self.source
    }

    pub(crate) fn has_packet_evidence(&self) -> bool {
        self.packets.is_some()
    }

    fn check_headers(&self, actual: &ProbeInspection) -> Result<(), MediaError> {
        let actual_ms = actual.video.duration_ms;
        if !near(
            self.duration_ms as f64 / MILLISECONDS_PER_SECOND,
            actual_ms as f64 / MILLISECONDS_PER_SECOND,
        ) {
            return Err(MediaError::OutputDurationMismatch {
                expected_ms: self.duration_ms,
                actual_ms,
            });
        }
        for (index, (source, candidate)) in self.streams.iter().zip(&actual.streams).enumerate() {
            if *source != StreamSignature::from(candidate) {
                return Err(MediaError::OutputStreamMismatch { stream: index });
            }
        }
        if self.streams.len() != actual.streams.len() {
            return Err(MediaError::OutputStreamMismatch {
                stream: self.streams.len().min(actual.streams.len()),
            });
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct StreamSignature {
    kind: String,
    codec: String,
    channels: u16,
    attached_picture: bool,
}

impl From<&ProbeStream> for StreamSignature {
    fn from(stream: &ProbeStream) -> Self {
        Self {
            kind: stream.codec_type.clone(),
            codec: stream.codec_name.to_ascii_lowercase(),
            channels: stream.channels,
            attached_picture: stream.disposition.attached_pic != 0,
        }
    }
}

fn near(expected: f64, observed: f64) -> bool {
    // Container time bases, audio padding and FFmpeg sync can move a few
    // timestamps. Bound the slack for short clips and long recordings alike.
    let tolerance = (expected * RELATIVE_TIMING_DRIFT)
        .clamp(MIN_TIMING_DRIFT_SECONDS, MAX_TIMING_DRIFT_SECONDS);
    (expected - observed).abs() <= tolerance
}

#[derive(Debug, Default, Clone, Copy)]
struct PacketSpan {
    saw_packet: bool,
    timing: Option<(f64, f64)>,
}

impl PacketSpan {
    fn record(&mut self, start: Option<f64>, duration: Option<f64>) {
        self.saw_packet = true;
        if let Some(start) = start {
            let end = start + duration.unwrap_or_default().max(0.0);
            self.timing = Some(self.timing.map_or((start, end), |(first, last)| {
                (first.min(start), last.max(end))
            }));
        }
    }

    fn matches(self, other: Self) -> bool {
        self.saw_packet == other.saw_packet
            && match (self.timing, other.timing) {
                (Some((first, last)), Some((other_first, other_last))) => {
                    near(last - first, other_last - other_first)
                }
                (None, None) => true,
                _ => false,
            }
    }
}

#[derive(Debug)]
struct PacketScan {
    pending: Vec<u8>,
    spans: BTreeMap<u32, PacketSpan>,
}

impl PacketScan {
    fn new(indexes: &[u32]) -> Self {
        Self {
            pending: Vec::new(),
            spans: indexes
                .iter()
                .map(|index| (*index, PacketSpan::default()))
                .collect(),
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), String> {
        for piece in bytes.split_inclusive(|&byte| byte == b'\n') {
            if self.pending.len() + piece.len() > PACKET_LINE_BYTES {
                return Err("ffprobe packet line exceeded the capture limit".into());
            }
            self.pending.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                let line = std::str::from_utf8(&self.pending)
                    .map_err(|_| "ffprobe packet text is invalid")?
                    .trim_end();
                record_packet(&mut self.spans, line)?;
                self.pending.clear();
            }
        }
        Ok(())
    }

    fn finish(&self, indexes: &[u32]) -> Result<Vec<PacketSpan>, String> {
        if !self.pending.is_empty() {
            return Err("ffprobe packet stream ended mid-line".into());
        }
        indexes
            .iter()
            .map(|index| {
                self.spans
                    .get(index)
                    .copied()
                    .ok_or_else(|| "ffprobe packet stream index is missing".into())
            })
            .collect()
    }
}

fn record_packet(spans: &mut BTreeMap<u32, PacketSpan>, line: &str) -> Result<(), String> {
    if line.is_empty() {
        return Ok(());
    }
    let mut fields = line.split('|');
    if fields.next() != Some("packet") {
        return Err("unknown ffprobe packet section".into());
    }
    let mut index = None;
    let mut pts = None;
    let mut dts = None;
    let mut duration = None;
    let mut corrupt = false;
    for (key, value) in fields.filter_map(|field| field.split_once('=')) {
        match key {
            "stream_index" => index = Some(value.parse().map_err(|_| "invalid packet index")?),
            "pts_time" => pts = packet_time(value)?,
            "dts_time" => dts = packet_time(value)?,
            "duration_time" => duration = packet_time(value)?,
            "flags" => corrupt = value.contains('C'),
            _ => {}
        }
    }
    let index = index.ok_or_else(|| "ffprobe packet has no stream index".to_owned())?;
    if let Some(span) = spans.get_mut(&index) {
        if corrupt {
            return Err("ffprobe reported a corrupt mapped packet".into());
        }
        span.record(pts.or(dts), duration);
    }
    Ok(())
}

fn packet_time(value: &str) -> Result<Option<f64>, String> {
    if value == "N/A" {
        return Ok(None);
    }
    let value: f64 = value.parse().map_err(|_| "invalid packet timestamp")?;
    if !value.is_finite() {
        return Err("non-finite packet timestamp".into());
    }
    Ok(Some(value))
}

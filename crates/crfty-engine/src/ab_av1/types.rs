use std::{fmt, path::PathBuf, time::Duration};

use crfty_core::{DecodeMode, DiagnosticTail};

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub background_cores: Option<std::num::NonZeroU16>,
    pub scratch: PathBuf,
    pub input: PathBuf,
    pub target_vmaf: f32,
    pub max_encoded_percent: f32,
    pub preset: u8,
    pub samples: Option<u64>,
    pub sample_duration: Duration,
    pub thorough: bool,
    pub decode_mode: DecodeMode,
}

#[derive(Debug, Clone)]
pub struct EncodeRequest {
    pub input: PathBuf,
    pub output: PathBuf,
    pub crf: f32,
    pub preset: u8,
    pub decode_mode: DecodeMode,
}

/// The progress a search handle publishes: its completed trials.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchTelemetry {
    pub completed_trials: usize,
    pub last: SearchOutcome,
}

/// The progress an encode handle publishes, from FFmpeg's machine protocol.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EncodeTelemetry {
    pub frame: u64,
    pub fps: f32,
    pub position: Duration,
}

/// One ab-av1 result. The NDJSON protocol is its only production source and
/// admits only finite values: CRF within the encoder range, a VMAF score
/// within its scale, a non-negative percentage and a persistable duration.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchOutcome {
    pub crf: f32,
    pub vmaf: f32,
    pub predicted_size: u64,
    pub predicted_percent: f64,
    pub predicted_duration: Duration,
    pub from_cache: bool,
}

/// How a search job settled. The trials it completed survive every terminal,
/// so a cancelled or failed search still reports what it measured.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchReport {
    pub terminal: JobTerminal<SearchOutcome>,
    /// In completion order.
    pub trials: Vec<SearchOutcome>,
}

impl From<JobTerminal<SearchOutcome>> for SearchReport {
    /// A search that settled before its tool ran.
    fn from(terminal: JobTerminal<SearchOutcome>) -> Self {
        Self {
            terminal,
            trials: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessFailureKind {
    Unavailable,
    TimedOut,
    Rejected { code: Option<i32> },
    Supervision,
    Cleanup,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobFailureKind {
    NoGoodCrf { last: SearchOutcome },
    Process { kind: ProcessFailureKind },
    Other,
}

impl JobFailureKind {
    pub(crate) fn cleanup_failed(&self) -> bool {
        matches!(
            self,
            Self::Process {
                kind: ProcessFailureKind::Cleanup
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobFailure {
    pub kind: JobFailureKind,
    pub message: String,
    pub diagnostic: DiagnosticTail,
}

impl JobFailure {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            kind: JobFailureKind::Other,
            message: message.into(),
            diagnostic: DiagnosticTail::empty(),
        }
    }

    pub(crate) fn no_good_crf(last: SearchOutcome) -> Self {
        Self {
            kind: JobFailureKind::NoGoodCrf { last },
            message: "failed to find a suitable CRF".to_owned(),
            diagnostic: DiagnosticTail::empty(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobTerminal<T> {
    Completed(T),
    Failed(JobFailure),
    Cancelled,
    Panicked { cleanup_failure: Option<String> },
}

macro_rules! message_error {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name(pub(crate) String);

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(&self.0)
            }
        }

        impl std::error::Error for $name {}
    };
}

message_error!(RuntimeStartError);
message_error!(ShutdownError);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartJobError {
    Busy,
    ShuttingDown,
    InvalidTool { name: &'static str, path: PathBuf },
    InvalidRequest { reason: String },
}

impl fmt::Display for StartJobError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("an ab-av1 job is already active"),
            Self::ShuttingDown => formatter.write_str("the ab-av1 runtime is shutting down"),
            Self::InvalidTool { name, path } => {
                write!(
                    formatter,
                    "{name} is not an absolute executable file: {}",
                    path.display()
                )
            }
            Self::InvalidRequest { reason } => {
                write!(formatter, "invalid ab-av1 request: {reason}")
            }
        }
    }
}

impl std::error::Error for StartJobError {}

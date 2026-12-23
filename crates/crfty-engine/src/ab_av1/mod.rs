//! Official ab-av1 CLI search and directly supervised FFmpeg encoding.

pub(crate) const MAX_CRF: u32 = 70;

pub mod attempt;
pub(crate) mod operation;
mod protocol;
mod runtime;
mod tool_path;
mod types;

pub use attempt::scratch::Scratch;
pub use runtime::AbAv1Runtime;
#[cfg(feature = "contract-test-fixture")]
pub use runtime::FaultInjection;
pub use types::{
    EncodeRequest, EncodeTelemetry, JobFailure, JobFailureKind, JobTerminal, ProcessFailureKind,
    RuntimeStartError, SearchOutcome, SearchReport, SearchRequest, SearchTelemetry, ShutdownError,
    StartJobError,
};

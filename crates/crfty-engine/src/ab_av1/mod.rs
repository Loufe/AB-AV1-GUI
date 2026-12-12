//! Official ab-av1 CLI search and directly supervised FFmpeg encoding.

pub mod attempt;
pub(crate) mod operation;
mod protocol;
mod runtime;
mod tool_path;
mod types;

pub use runtime::AbAv1Runtime;
#[cfg(feature = "contract-test-fixture")]
pub use runtime::FaultInjection;
pub use types::{
    EncodeRequest, EncodeTelemetry, JobFailure, JobFailureKind, JobTerminal, ProcessFailureKind,
    RuntimeStartError, SearchOutcome, SearchRequest, SearchTelemetry, ShutdownError, StartJobError,
    Telemetry,
};

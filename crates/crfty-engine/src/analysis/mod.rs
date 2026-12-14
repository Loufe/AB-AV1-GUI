//! Generation-scoped Analysis discovery and Basic Scan execution.
//!
//! One dedicated worker owns traversal order. New requests replace any
//! pending request and cancel the active one, while the core reducer remains
//! the final stale-generation gate. The desktop receives path display text for Analysis rows.

mod basic_scan;
mod discovery;
mod runtime;

pub(crate) use self::runtime::AnalysisGenerationRegistry;
pub(crate) use self::runtime::AnalysisRuntime;

use std::{fmt, path::PathBuf};

use crfty_core::DiscoveredKind;

use crate::driver::{CommandError, SubmitError};

#[derive(Debug)]
pub enum AnalysisError {
    EmptyRoots,
    MissingTools,
    ShuttingDown,
    Submit(SubmitError),
    Rejected(String),
    /// The driver may have persisted part of the command before stopping.
    DurabilityUnknown(String),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRoots => {
                formatter.write_str("Analysis discovery requires at least one root")
            }
            Self::MissingTools => formatter.write_str("ffprobe is unavailable"),
            Self::ShuttingDown => formatter.write_str("Analysis runtime is shutting down"),
            Self::Submit(error) => write!(formatter, "failed to submit Analysis command: {error}"),
            Self::Rejected(reason) | Self::DurabilityUnknown(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for AnalysisError {}

impl From<SubmitError> for AnalysisError {
    fn from(error: SubmitError) -> Self {
        Self::Submit(error)
    }
}

impl From<CommandError> for AnalysisError {
    fn from(error: CommandError) -> Self {
        match error {
            CommandError::Rejected { reason } => Self::Rejected(reason),
            CommandError::DurabilityUnknown { reason } => Self::DurabilityUnknown(reason),
            CommandError::Submit(error) => Self::Submit(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnalysisNativeRow {
    pub(crate) path: PathBuf,
    pub(crate) source_root: PathBuf,
    pub(crate) kind: DiscoveredKind,
}

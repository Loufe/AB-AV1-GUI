//! SQLite storage for immutable History and the operational record log.

mod database;
mod estimation;
mod mapping;
mod number;
mod operational;
mod query;
mod records;
mod schema;
mod statistics;
mod store;
#[cfg(test)]
mod tests;
mod trials;
#[cfg(feature = "contract-test-fixture")]
pub mod workload;

pub use estimation::read_estimation_snapshot;
pub use operational::{JournalProblem, OperationalState};
pub use query::{Cursor, Direction, Order, OutcomeClass, Page, PageRequest};
pub use statistics::Statistics;
pub use store::{
    BrowsePage, Entry, HistoryReader, HistoryStore, ImportError, PairPage, ScrubReport,
};

use std::fmt;

#[derive(Debug)]
pub struct StoreError(String);

impl StoreError {
    pub(crate) fn context(context: &str, error: impl fmt::Display) -> Self {
        Self(format!("{context}: {error}"))
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StoreError {}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug)]
pub enum HistoryReadError {
    ForeignCursor,
    InvalidLimit,
    InvalidUtcOffset,
    EngineStopped,
    Storage(StoreError),
}

impl From<StoreError> for HistoryReadError {
    fn from(error: StoreError) -> Self {
        Self::Storage(error)
    }
}

impl fmt::Display for HistoryReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ForeignCursor => "History cursor belongs to a different query.",
            Self::InvalidLimit => "History page limit must be in 1..=200.",
            Self::InvalidUtcOffset => "UTC offset is outside a plausible range.",
            Self::EngineStopped => "The engine has stopped.",
            Self::Storage(_) => "Could not read History.",
        })
    }
}

impl std::error::Error for HistoryReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

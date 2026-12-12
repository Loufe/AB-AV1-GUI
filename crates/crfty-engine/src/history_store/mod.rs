//! SQLite storage for immutable History and the operational record log.

mod database;
mod mapping;
mod number;
mod operational;
mod query;
mod schema;
mod store;
#[cfg(test)]
mod tests;
#[cfg(feature = "contract-test-fixture")]
pub mod workload;

pub use operational::OperationalState;
pub use query::{Cursor, Direction, Order, OutcomeClass, Page, PageRequest};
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

/// Proof that a durable operational batch committed.
#[derive(Debug)]
pub struct DurabilityToken(());

impl DurabilityToken {
    pub(crate) fn new() -> Self {
        Self(())
    }
}

//! Pathless reads from the recent History horizon for estimation evaluation.

use std::{collections::BTreeSet, path::Path};

use crfty_core::Observation;
use rusqlite::types::Value;

use super::{
    Result, StoreError,
    database::Database,
    number, records, schema,
    store::{DATABASE_FILE, metadata},
};

const HORIZON: u64 = 10_000;
const MAX_PAGE: usize = 500;

/// Read the requested raw observations in descending recording order.
///
/// The directory must contain an existing, closed History database on the
/// current schema. Every sequence must exist in its newest 10,000 raw records.
/// Facts and child rows are read only for requested sequences in one read
/// transaction, without loading paths or replaying the operational log.
/// SQLite may use WAL sidecars in the database directory during the read.
pub fn read_estimation_snapshot(
    directory: &Path,
    sequences: &BTreeSet<u64>,
) -> Result<Vec<(u64, Observation)>> {
    let mut database = Database::open_reader(&directory.join(DATABASE_FILE))?;
    let transaction = database.transaction(false)?;
    let database = transaction.database;
    schema::require_current(database)?;
    let (preceding, through) = horizon(database)?;
    if sequences
        .first()
        .is_some_and(|sequence| *sequence <= preceding)
        || sequences.last().is_some_and(|sequence| *sequence > through)
    {
        return Err(StoreError(format!(
            "requested History sequence is outside the newest {HORIZON} records"
        )));
    }

    let mut pending = sequences.iter().rev();
    let mut observations = Vec::with_capacity(sequences.len());
    loop {
        let parameters: Vec<_> = pending
            .by_ref()
            .take(MAX_PAGE)
            .map(|&sequence| Value::Blob(number::unsigned(sequence)))
            .collect();
        if parameters.is_empty() {
            break;
        }
        let placeholders = vec!["?"; parameters.len()].join(",");
        let rows = records::read(
            database,
            &format!("seq IN ({placeholders}) ORDER BY seq DESC"),
            &parameters,
        )?;
        if rows.len() != parameters.len() {
            return Err(StoreError(
                "requested History sequence is missing".to_owned(),
            ));
        }
        observations.extend(rows);
    }
    transaction.commit()?;
    Ok(observations)
}

fn horizon(database: &Database) -> Result<(u64, u64)> {
    let through = metadata(database, "recording_high_water")?;
    Ok((through.saturating_sub(HORIZON), through))
}

#[cfg(test)]
#[path = "estimation_tests.rs"]
mod tests;

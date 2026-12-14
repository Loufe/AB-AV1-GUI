//! Pathless reads from the recent History horizon for estimation evaluation.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use crfty_core::Observation;

use super::{
    Result, StoreError,
    database::{Database, Value},
    mapping::{self, Children},
    number, schema,
    store::{DATABASE_FILE, metadata, parse_identity, read_children},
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

    let columns: Vec<_> = mapping::columns(false).into_keys().collect();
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
        let sql = select_sql(
            &columns,
            &format!("seq IN ({placeholders}) ORDER BY seq DESC"),
        );
        let rows = database.query(&sql, &parameters)?;
        if rows.len() != parameters.len() {
            return Err(StoreError(
                "requested History sequence is missing".to_owned(),
            ));
        }
        let children = read_children(database, &parameters)?;
        observations.extend(unpack_rows(rows, &columns, children)?);
    }
    transaction.commit()?;
    Ok(observations)
}

fn horizon(database: &Database) -> Result<(u64, u64)> {
    let through = metadata(database, "recording_high_water")?;
    Ok((through.saturating_sub(HORIZON), through))
}

fn select_sql(columns: &[String], selection: &str) -> String {
    format!(
        "SELECT seq,identity,{} FROM observations WHERE {selection}",
        columns.join(",")
    )
}

fn unpack_rows(
    rows: Vec<Vec<Value>>,
    columns: &[String],
    mut children: BTreeMap<u64, Children>,
) -> Result<Vec<(u64, Observation)>> {
    rows.into_iter()
        .map(|row| {
            let mut values = row.into_iter();
            let (Some(Value::Blob(sequence)), Some(Value::Text(identity))) =
                (values.next(), values.next())
            else {
                return Err(StoreError("invalid History estimation row".to_owned()));
            };
            let sequence = number::read_unsigned(&sequence)?;
            let facts = columns.iter().cloned().zip(values).collect();
            let observation =
                mapping::unpack(&facts, &children.remove(&sequence).unwrap_or_default())?;
            if observation.id() != parse_identity(&identity)? {
                return Err(StoreError(
                    "History identity disagrees with its facts".to_owned(),
                ));
            }
            Ok((sequence, observation))
        })
        .collect()
}

#[cfg(test)]
#[path = "estimation_tests.rs"]
mod tests;

//! Storage proof for the pathless, recent-observation horizon used by estimation.

use std::collections::BTreeMap;

use crfty_core::{Observation, Operation};

use super::{
    Children, Database, HistoryReader, Result, StoreError, Value, mapping, metadata, number,
    parse_identity,
};

const HORIZON: u64 = 10_000;
const MAX_PAGE: usize = 500;

#[derive(Clone, Copy)]
struct Cursor {
    preceding: u64,
    through: u64,
}

struct Page {
    observations: Vec<(u64, Observation)>,
    next: Option<Cursor>,
}

/// The cursor bounds raw records, so pages that contain no eligible evidence
/// still advance. Immutable facts make the horizon independent of later writes
/// and path scrubs.
fn read_page(reader: &HistoryReader, after: Option<Cursor>, limit: usize) -> Result<Page> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(StoreError(format!(
            "estimation page limit must be in 1..={MAX_PAGE}"
        )));
    }
    let mut database = Database::open_reader(&reader.database_path)?;
    let transaction = database.transaction(false)?;
    let database = transaction.database;
    let cursor = match after {
        Some(cursor) => cursor,
        None => {
            let through = metadata(database, "recording_high_water")?;
            Cursor {
                preceding: through.saturating_sub(HORIZON),
                through,
            }
        }
    };
    let columns: Vec<_> = mapping::columns(false).into_keys().collect();
    let rows = database.query(&select_sql(&columns), &cursor.parameters(limit)?)?;
    let mut page = Page {
        observations: Vec::new(),
        next: None,
    };
    if let Some(last) = rows.last() {
        let Some(Value::Blob(seq)) = last.first() else {
            return Err(StoreError("invalid History estimation sequence".to_owned()));
        };
        let through = number::read_unsigned(seq)?.saturating_sub(1);
        page.next = (through > cursor.preceding).then_some(Cursor { through, ..cursor });
        let mut children = read_attempts(database, through, cursor.through)?;
        for row in rows {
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
            if admits(&observation) {
                page.observations.push((sequence, observation));
            }
        }
    }
    transaction.commit()?;
    Ok(page)
}

fn admits(observation: &Observation) -> bool {
    observation.rate_sample(Operation::Analyze).is_some()
        || observation.rate_sample(Operation::Convert).is_some()
        || observation.reduction_fact().is_some()
        || observation.prediction_pair().is_some()
        || observation.imported_fact().is_some()
}

fn select_sql(columns: &[String]) -> String {
    format!(
        "SELECT seq,identity,{} FROM observations WHERE seq>? AND seq<=? ORDER BY seq DESC LIMIT ?",
        columns.join(",")
    )
}

fn attempts_sql(columns: &[String]) -> String {
    format!(
        "SELECT owner,list,ordinal,{} FROM history_attempts
         WHERE owner>? AND owner<=? ORDER BY owner,list,ordinal",
        columns.join(",")
    )
}

fn read_attempts(
    database: &Database,
    preceding: u64,
    through: u64,
) -> Result<BTreeMap<u64, Children>> {
    let columns: Vec<_> = mapping::columns(true).into_keys().collect();
    let rows = database.query(
        &attempts_sql(&columns),
        &range_parameters(preceding, through),
    )?;
    let mut children = BTreeMap::<u64, Children>::new();
    for row in rows {
        let mut values = row.into_iter();
        let (Some(Value::Blob(sequence)), Some(Value::Text(list)), Some(Value::Integer(ordinal))) =
            (values.next(), values.next(), values.next())
        else {
            return Err(StoreError("invalid History attempt position".to_owned()));
        };
        let attempts = children
            .entry(number::read_unsigned(&sequence)?)
            .or_default()
            .entry(list)
            .or_default();
        if usize::try_from(ordinal).ok() != Some(attempts.len()) {
            return Err(StoreError("History attempt list has a gap".to_owned()));
        }
        attempts.push(columns.iter().cloned().zip(values).collect());
    }
    Ok(children)
}

fn range_parameters(preceding: u64, through: u64) -> [Value; 2] {
    [
        Value::Blob(number::unsigned(preceding)),
        Value::Blob(number::unsigned(through)),
    ]
}

impl Cursor {
    fn parameters(self, limit: usize) -> Result<[Value; 3]> {
        let [preceding, through] = range_parameters(self.preceding, self.through);
        Ok([
            preceding,
            through,
            Value::Integer(
                i64::try_from(limit)
                    .map_err(|error| StoreError::context("estimation limit", error))?,
            ),
        ])
    }
}

#[path = "estimation_tests.rs"]
mod tests;

//! Quality-search trials in their own tables. Observation reads never touch
//! them, so page and estimation costs do not depend on how long searches ran.

use crfty_core::RunTrials;
use rusqlite::types::Value;

use super::{
    Result, StoreError,
    database::Database,
    mapping::{self, Facts, PackedAttempt, PackedTrials, SearchTable},
    number, records,
    store::insert_facts,
};

pub(super) fn insert(database: &Database, owner: u64, attempts: Vec<PackedAttempt>) -> Result<()> {
    let owner = Value::Blob(number::unsigned(owner));
    for (attempt, PackedAttempt { mut facts, trials }) in attempts.into_iter().enumerate() {
        let attempt = ordinal(attempt)?;
        facts.insert("owner".to_owned(), owner.clone());
        facts.insert("ordinal".to_owned(), attempt.clone());
        insert_facts(database, "search_attempts", &facts)?;
        for (trial, mut facts) in trials.into_iter().enumerate() {
            facts.insert("owner".to_owned(), owner.clone());
            facts.insert("attempt".to_owned(), attempt.clone());
            facts.insert("ordinal".to_owned(), ordinal(trial)?);
            insert_facts(database, "search_trials", &facts)?;
        }
    }
    Ok(())
}

/// The searches of the one observation `selection` matches, if any.
pub(super) fn read(
    database: &Database,
    selection: &str,
    parameter: &Value,
) -> Result<Option<RunTrials>> {
    let columns = names(SearchTable::Summary);
    let mut selected = database.query(
        &format!("SELECT seq,{columns} FROM observations WHERE {selection}"),
        std::slice::from_ref(parameter),
        |row| Ok((row.get::<_, Value>("seq")?, records::facts(row)?)),
    )?;
    let Some((owner, summary)) = selected.pop() else {
        return Ok(None);
    };
    let attempts = ordered(
        database,
        &format!(
            "SELECT ordinal,{} FROM search_attempts WHERE owner=? ORDER BY ordinal",
            names(SearchTable::Attempts)
        ),
        std::slice::from_ref(&owner),
    )?;
    let trials = format!(
        "SELECT ordinal,{} FROM search_trials WHERE owner=? AND attempt=? ORDER BY ordinal",
        names(SearchTable::Trials)
    );
    let attempts = attempts
        .into_iter()
        .enumerate()
        .map(|(attempt, facts)| {
            let trials = ordered(database, &trials, &[owner.clone(), ordinal(attempt)?])?;
            Ok(PackedAttempt { facts, trials })
        })
        .collect::<Result<Vec<_>>>()?;
    mapping::unpack_trials(PackedTrials { summary, attempts })
}

fn ordered(database: &Database, sql: &str, parameters: &[Value]) -> Result<Vec<Facts>> {
    let rows = database.query(sql, parameters, |row| {
        Ok((row.get::<_, i64>("ordinal")?, records::facts(row)?))
    })?;
    rows.into_iter()
        .enumerate()
        .map(|(index, (ordinal, facts))| {
            if usize::try_from(ordinal).ok() == Some(index) {
                Ok(facts)
            } else {
                Err(StoreError("search evidence has a gap".to_owned()))
            }
        })
        .collect()
}

fn names(table: SearchTable) -> String {
    table.columns().into_keys().collect::<Vec<_>>().join(",")
}

fn ordinal(index: usize) -> Result<Value> {
    i64::try_from(index)
        .map(Value::Integer)
        .map_err(|error| StoreError::context("search ordinal", error))
}

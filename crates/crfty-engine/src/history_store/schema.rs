use std::collections::BTreeMap;

use rusqlite::types::Value;

use super::{
    Result, StoreError,
    database::Database,
    mapping::{self, SearchTable},
    number,
};

pub(super) const HISTORY_SCHEMA_VERSION: i64 = 13;

pub(super) fn require_current(database: &Database) -> Result<()> {
    if version(database)? == HISTORY_SCHEMA_VERSION {
        Ok(())
    } else {
        Err(unsupported())
    }
}

pub(super) fn version(database: &Database) -> Result<i64> {
    database.one("PRAGMA user_version", &[], |row| {
        Ok(row.get("user_version")?)
    })
}

fn unsupported() -> StoreError {
    StoreError("unsupported History schema".to_owned())
}

pub(super) fn initialize(writer: &mut Database) -> Result<()> {
    match version(writer)? {
        HISTORY_SCHEMA_VERSION => return writer.configure_writer(),
        0 if writer.one(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema) AS is_empty",
            &[],
            |row| Ok(row.get::<_, bool>("is_empty")?),
        )? => {}
        _ => return Err(unsupported()),
    }
    writer.configure_writer()?;
    let transaction = writer.transaction(true)?;
    let database = transaction.database;
    create_observations(database)?;
    let children = columns(mapping::columns(true));
    let attempts = columns(SearchTable::Attempts.columns());
    let trials = columns(SearchTable::Trials.columns());
    database.batch(&format!(
        "CREATE TABLE history_meta (
            singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
            recording_high_water BLOB NOT NULL CHECK(length(recording_high_water) = 8),
            revision BLOB NOT NULL CHECK(length(revision) = 8),
            skipped_runs BLOB NOT NULL CHECK(length(skipped_runs) = 8),
            runtime_high_water BLOB NOT NULL CHECK(length(runtime_high_water) = 8),
            operation_next_sequence BLOB NOT NULL CHECK(length(operation_next_sequence) = 8),
            journal_version INTEGER NOT NULL CHECK(typeof(journal_version)='integer' AND journal_version BETWEEN 0 AND 4294967295),
            journal_settled INTEGER NOT NULL CHECK(journal_settled IN (0,1))
        );
        CREATE TABLE history_children (
            owner BLOB NOT NULL REFERENCES observations(seq),
            list TEXT NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            {children},
            PRIMARY KEY(owner,list,ordinal),
            {}
        );
        CREATE TABLE search_attempts (
            owner BLOB NOT NULL REFERENCES observations(seq),
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            {attempts},
            PRIMARY KEY(owner,ordinal),
            {}
        ) WITHOUT ROWID;
        CREATE TABLE search_trials (
            owner BLOB NOT NULL,
            attempt INTEGER NOT NULL,
            ordinal INTEGER NOT NULL CHECK(ordinal >= 0),
            {trials},
            PRIMARY KEY(owner,attempt,ordinal),
            FOREIGN KEY(owner,attempt) REFERENCES search_attempts(owner,ordinal),
            {}
        ) WITHOUT ROWID;
        CREATE TABLE observation_paths (
            owner BLOB PRIMARY KEY NOT NULL REFERENCES observations(seq),
            source BLOB NOT NULL, output BLOB, file_name TEXT
        );
        CREATE TABLE operational_log (
            seq BLOB PRIMARY KEY NOT NULL CHECK(length(seq)=8),
            record BLOB NOT NULL
        );
        CREATE TABLE operational_snapshot (
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            record BLOB NOT NULL
        );
        CREATE INDEX history_file ON observation_paths(file_name,owner DESC);",
        mapping::shape_checks(true),
        SearchTable::Attempts.checks(),
        SearchTable::Trials.checks(),
    ))?;
    database.execute(
        "INSERT INTO history_meta(singleton,recording_high_water,revision,skipped_runs,runtime_high_water,operation_next_sequence,journal_version,journal_settled)
         VALUES(1,?1,?1,?1,?1,?1,?2,1)",
        &[Value::Blob(number::unsigned(0)), Value::from(crfty_core::JOURNAL_SCHEMA_VERSION)],
    )?;
    database.batch(&format!("PRAGMA user_version={HISTORY_SCHEMA_VERSION}"))?;
    transaction.commit()
}

pub(super) fn create_observations(database: &Database) -> Result<()> {
    let facts = columns(mapping::columns(false));
    let searches = columns(SearchTable::Summary.columns());
    database.batch(&format!(
        "CREATE TABLE observations (
            seq BLOB PRIMARY KEY NOT NULL CHECK(length(seq) = 8),
            identity TEXT NOT NULL UNIQUE,
            outcome TEXT NOT NULL,
            dated BLOB, before_size BLOB, after_size BLOB,
            change BLOB, quality BLOB, took BLOB,
            pair_eligible INTEGER NOT NULL CHECK(pair_eligible IN (0,1)),
            {facts},
            {searches},
            {},
            {}
        );
        CREATE INDEX history_pairs ON observations(pair_eligible,seq);
        CREATE INDEX history_translated ON observations(seq) WHERE fact_tag='Translated';",
        mapping::shape_checks(false),
        SearchTable::Summary.checks(),
    ))?;
    for column in [
        "dated",
        "before_size",
        "after_size",
        "change",
        "quality",
        "took",
    ] {
        for direction in ["ASC", "DESC"] {
            database.batch(&format!(
                "CREATE INDEX history_{column}_{direction}
                 ON observations(({column} IS NULL),{column} {direction},seq DESC)"
            ))?;
        }
    }
    Ok(())
}

fn columns(columns: BTreeMap<String, &'static str>) -> String {
    columns
        .into_iter()
        .map(|(name, kind)| format!("{name} {kind}"))
        .collect::<Vec<_>>()
        .join(",")
}

use std::path::Path;

use super::{Result, StoreError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Value {
    Null,
    Integer(i64),
    Text(String),
    Blob(Vec<u8>),
}

pub(super) struct Database(rusqlite::Connection);

impl Database {
    pub(super) fn open(path: &Path) -> Result<Self> {
        rusqlite::Connection::open(path)
            .map(Self)
            .map_err(|error| StoreError::context("open SQLite History store", error))
    }

    pub(super) fn configure_writer(&self) -> Result<()> {
        self.query("PRAGMA journal_mode=WAL", &[])?;
        self.query("PRAGMA synchronous=FULL", &[])?;
        self.query("PRAGMA foreign_keys=ON", &[])?;
        for (pragma, expected) in [
            ("synchronous", Value::Integer(2)),
            ("foreign_keys", Value::Integer(1)),
            ("journal_mode", Value::Text("wal".to_owned())),
        ] {
            let rows = self.query(&format!("PRAGMA {pragma}"), &[])?;
            if rows.first().and_then(|row| row.first()) != Some(&expected) {
                return Err(StoreError(format!(
                    "History durability setting {pragma} was not applied"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn open_reader(path: &Path) -> Result<Self> {
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map(Self)
            .map_err(|error| StoreError::context("open SQLite History reader", error))
    }

    pub(super) fn batch(&self, sql: &str) -> Result<()> {
        self.0
            .execute_batch(sql)
            .map_err(|error| StoreError::context("execute SQLite batch", error))
    }

    pub(super) fn execute(&self, sql: &str, parameters: &[Value]) -> Result<u64> {
        let changed = self
            .0
            .execute(
                sql,
                rusqlite::params_from_iter(parameters.iter().map(sqlite_value)),
            )
            .map_err(|error| StoreError::context("execute SQLite statement", error))?;
        u64::try_from(changed).map_err(|error| StoreError::context("SQLite change count", error))
    }

    pub(super) fn query(&self, sql: &str, parameters: &[Value]) -> Result<Vec<Vec<Value>>> {
        let mut statement = self
            .0
            .prepare(sql)
            .map_err(|error| StoreError::context("prepare SQLite query", error))?;
        let columns = statement.column_count();
        let mut rows = statement
            .query(rusqlite::params_from_iter(
                parameters.iter().map(sqlite_value),
            ))
            .map_err(|error| StoreError::context("query SQLite store", error))?;
        let mut result = Vec::new();
        while let Some(row) = rows
            .next()
            .map_err(|error| StoreError::context("read SQLite row", error))?
        {
            let mut values = Vec::new();
            for column in 0..columns {
                let value: rusqlite::types::Value = row
                    .get(column)
                    .map_err(|error| StoreError::context("read SQLite value", error))?;
                values.push(match value {
                    rusqlite::types::Value::Null => Value::Null,
                    rusqlite::types::Value::Integer(value) => Value::Integer(value),
                    rusqlite::types::Value::Text(value) => Value::Text(value),
                    rusqlite::types::Value::Blob(value) => Value::Blob(value),
                    rusqlite::types::Value::Real(_) => {
                        return Err(StoreError(
                            "unexpected floating-point History fact".to_owned(),
                        ));
                    }
                });
            }
            result.push(values);
        }
        Ok(result)
    }

    pub(super) fn transaction(&mut self, write: bool) -> Result<Transaction<'_>> {
        self.batch(if write { "BEGIN IMMEDIATE" } else { "BEGIN" })?;
        Ok(Transaction {
            database: self,
            committed: false,
        })
    }
}

pub(super) struct Transaction<'a> {
    pub(super) database: &'a Database,
    committed: bool,
}

impl Transaction<'_> {
    pub(super) fn commit(mut self) -> Result<()> {
        self.database.batch("COMMIT")?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Err(error) = self.database.batch("ROLLBACK")
        {
            tracing::error!("rollback History transaction failed: {error}");
        }
    }
}

fn sqlite_value(value: &Value) -> rusqlite::types::Value {
    match value {
        Value::Null => rusqlite::types::Value::Null,
        Value::Integer(value) => rusqlite::types::Value::Integer(*value),
        Value::Text(value) => rusqlite::types::Value::Text(value.clone()),
        Value::Blob(value) => rusqlite::types::Value::Blob(value.clone()),
    }
}

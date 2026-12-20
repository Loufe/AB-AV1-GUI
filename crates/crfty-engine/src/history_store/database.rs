use std::path::Path;

use rusqlite::{CachedStatement, Connection, Row, params_from_iter, types::Value};

use super::{Result, StoreError};

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::context("read SQLite History row", error)
    }
}

pub(super) struct Database {
    connection: Connection,
    #[cfg(test)]
    queries: std::cell::Cell<usize>,
}

impl Database {
    fn new(connection: Connection) -> Self {
        Self {
            connection,
            #[cfg(test)]
            queries: std::cell::Cell::new(0),
        }
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        Connection::open(path)
            .map(Self::new)
            .map_err(|error| StoreError::context("open SQLite History store", error))
    }

    pub(super) fn configure_writer(&self) -> Result<()> {
        let mode: String = self.one("PRAGMA journal_mode=WAL", &[], |row| {
            Ok(row.get("journal_mode")?)
        })?;
        if mode != "wal" {
            return Err(StoreError("History journal mode must be WAL".to_owned()));
        }
        self.batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON")?;
        for (pragma, expected) in [("synchronous", 2_i64), ("foreign_keys", 1)] {
            let actual: i64 =
                self.one(&format!("PRAGMA {pragma}"), &[], |row| Ok(row.get(pragma)?))?;
            if actual != expected {
                return Err(StoreError(format!(
                    "History durability setting {pragma} was not applied"
                )));
            }
        }
        Ok(())
    }

    pub(super) fn open_existing(path: &Path) -> Result<Self> {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map(Self::new)
            .map_err(|error| StoreError::context("open existing SQLite History store", error))
    }

    pub(super) fn open_reader(path: &Path) -> Result<Self> {
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map(Self::new)
            .map_err(|error| StoreError::context("open SQLite History reader", error))
    }

    pub(super) fn batch(&self, sql: &str) -> Result<()> {
        self.connection
            .execute_batch(sql)
            .map_err(|error| StoreError::context("execute SQLite batch", error))
    }

    pub(super) fn execute<'a>(
        &self,
        sql: &str,
        parameters: impl IntoIterator<Item = &'a Value>,
    ) -> Result<u64> {
        let changed = self
            .connection
            .prepare_cached(sql)
            .map_err(|error| StoreError::context("prepare SQLite statement", error))?
            .execute(params_from_iter(parameters))
            .map_err(|error| StoreError::context("execute SQLite statement", error))?;
        u64::try_from(changed).map_err(|error| StoreError::context("SQLite change count", error))
    }

    #[cfg(test)]
    pub(super) fn query_count(&self) -> usize {
        self.queries.get()
    }

    pub(super) fn read(&self, sql: &str) -> Result<CachedStatement<'_>> {
        #[cfg(test)]
        self.queries.set(self.queries.get() + 1);
        self.connection
            .prepare_cached(sql)
            .map_err(|error| StoreError::context("prepare SQLite query", error))
    }

    pub(super) fn query<T>(
        &self,
        sql: &str,
        parameters: &[Value],
        decode: impl FnMut(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.read(sql)?
            .query_and_then(params_from_iter(parameters), decode)?
            .collect()
    }

    pub(super) fn one<T>(
        &self,
        sql: &str,
        parameters: &[Value],
        decode: impl FnOnce(&Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.read(sql)?
            .query_one(params_from_iter(parameters), |row| Ok(decode(row)))?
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singleton_queries_require_one_row_and_rebind_cached_parameters() -> Result<()> {
        let database = Database::open(Path::new(":memory:"))?;
        let read = |limit| {
            database.one(
                "SELECT ? AS amount UNION ALL SELECT -1 LIMIT ?",
                &[Value::Integer(limit), Value::Integer(limit)],
                |row| Ok(row.get::<_, i64>("amount")?),
            )
        };
        assert!(read(0).is_err());
        assert!(read(2).is_err());
        assert_eq!(read(1)?, 1);
        assert_eq!(database.query_count(), 3);
        Ok(())
    }
}

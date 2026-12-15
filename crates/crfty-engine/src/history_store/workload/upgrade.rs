//! Disposable predecessor schemas for exercising the released History contract.
//! Neither synthetic version is recognized by application startup.

use std::path::Path;

use crate::{
    history_store::{HistoryStore, database::Database, schema, store::DATABASE_FILE},
    lock::DataLock,
};

use super::Result;

#[derive(Clone, Copy, Debug)]
pub enum Change {
    Throttling,
    Metric,
}

impl Change {
    fn version(self) -> i64 {
        match self {
            Self::Throttling => 71001,
            Self::Metric => 71002,
        }
    }

    fn additions(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Throttling => &[(
                "fact_native_throttled",
                "CASE WHEN fact_tag='Native' THEN 0 END",
            )],
            Self::Metric => &[
                (
                    "fact_native_outcome_analyzed_search_analysis_profile_metric_tag",
                    "CASE WHEN fact_native_outcome_tag='Analyzed' THEN 'Vmaf' END",
                ),
                (
                    "fact_native_outcome_converted_search_analysis_profile_metric_tag",
                    "CASE WHEN fact_native_outcome_tag='Converted' THEN 'Vmaf' END",
                ),
                (
                    "fact_native_outcome_notworthwhile_metric_tag",
                    "CASE WHEN fact_native_outcome_tag='NotWorthwhile' THEN 'Vmaf' END",
                ),
                (
                    "fact_native_outcome_failed_unqualified_search_metric_tag",
                    "CASE WHEN fact_native_outcome_failed_unqualified_search_present=1 THEN 'Vmaf' END",
                ),
            ],
        }
    }

    /// Consume the locked fixture so no writer can reuse its altered connection.
    pub fn stage(self, mut store: HistoryStore) -> Result<()> {
        let fields = columns(&store.database)?;
        let retained = fields
            .iter()
            .filter(|field| !self.additions().iter().any(|(name, _)| name == field))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(fields.len() - retained.len(), self.additions().len());
        if matches!(self, Self::Throttling) {
            let throttled: i64 = store.database.one(
                "SELECT COUNT(*) FROM observations WHERE fact_native_throttled=1",
                &[],
                |row| Ok(row.get(0)?),
            )?;
            assert_eq!(throttled, 0, "the predecessor predates throttled runs");
        }
        store.database.batch("PRAGMA foreign_keys=OFF")?;
        let transaction = store.database.transaction(true)?;
        transaction.database.batch(&format!(
            "CREATE TABLE predecessor AS SELECT {} FROM observations;
             DROP TABLE observations;
             ALTER TABLE predecessor RENAME TO observations;
             CREATE UNIQUE INDEX predecessor_key ON observations(seq);
             PRAGMA user_version={};",
            retained.join(","),
            self.version()
        ))?;
        check_references(transaction.database)?;
        transaction.commit()?;
        Ok(())
    }
}

fn columns(database: &Database) -> Result<Vec<String>> {
    let fields = database.query(
        "SELECT name FROM pragma_table_info('observations') ORDER BY cid",
        &[],
        |row| Ok(row.get::<_, String>(0)?),
    )?;
    if fields
        .iter()
        .any(|name| !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'))
    {
        return Err("unexpected fixture column name".into());
    }
    Ok(fields)
}

fn check_references(database: &Database) -> Result<()> {
    let broken: i64 = database.one(
        "SELECT COUNT(*) FROM pragma_foreign_key_check",
        &[],
        |row| Ok(row.get(0)?),
    )?;
    assert_eq!(broken, 0);
    Ok(())
}

/// Rebuild under the normal data lock. Only this private connection suspends
/// reference enforcement while the parent table is absent.
pub fn migrate(directory: &Path, boundary: impl Fn(&str)) -> Result<()> {
    let _lock = DataLock::acquire(directory)?;
    let mut writer = Database::open(&directory.join(DATABASE_FILE))?;
    let change = match schema::version(&writer)? {
        version if version == Change::Throttling.version() => Change::Throttling,
        version if version == Change::Metric.version() => Change::Metric,
        _ => return Err("expected a synthetic predecessor".into()),
    };
    writer.configure_writer()?;
    writer.batch("PRAGMA foreign_keys=OFF")?;
    boundary("before");
    let transaction = writer.transaction(true)?;
    let database = transaction.database;
    let fields = columns(database)?.join(",");
    database.batch(
        "CREATE TEMP TABLE prior AS SELECT * FROM observations;
         DROP TABLE observations;",
    )?;
    boundary("during");
    schema::create_observations(database)?;
    let (names, values): (Vec<_>, Vec<_>) = change.additions().iter().copied().unzip();
    database.batch(&format!(
        "INSERT INTO observations({fields},{}) SELECT {fields},{} FROM prior;
         PRAGMA user_version={};",
        names.join(","),
        values.join(","),
        schema::HISTORY_SCHEMA_VERSION,
    ))?;
    check_references(database)?;
    boundary("prepared");
    transaction.commit()?;
    boundary("after");
    Ok(())
}

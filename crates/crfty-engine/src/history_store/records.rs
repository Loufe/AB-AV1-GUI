//! Decode a bounded observation selection and its ordered child lists inside
//! the caller's read transaction. Paths are kept out of evidence reads.

use std::collections::BTreeMap;

use crfty_core::Observation;
use rusqlite::{Row, types::Value};

use super::{
    Result, StoreError,
    database::Database,
    mapping::{self, Children, Facts},
    number,
    store::parse_identity,
};

pub(super) fn read(
    database: &Database,
    selection: &str,
    parameters: &[Value],
) -> Result<Vec<(u64, Observation)>> {
    let rows = database.query(&select_sql(selection), parameters, |row| {
        let sequence = u64::from_be_bytes(row.get("seq")?);
        let identity = parse_identity(&row.get::<_, String>("identity")?)?;
        Ok((sequence, identity, facts(row)?))
    })?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let owners: Vec<_> = rows
        .iter()
        .map(|(seq, _, _)| Value::Blob(number::unsigned(*seq)))
        .collect();
    let mut children = read_children(database, &owners)?;
    rows.into_iter()
        .map(|(seq, identity, facts)| {
            let observation = mapping::unpack(&facts, children.remove(&seq).unwrap_or_default())?;
            if observation.id() != identity {
                return Err(StoreError(
                    "History identity disagrees with its facts".to_owned(),
                ));
            }
            Ok((seq, observation))
        })
        .collect()
}

pub(super) fn select_sql(selection: &str) -> String {
    let columns = mapping::columns(false)
        .into_keys()
        .collect::<Vec<_>>()
        .join(",");
    format!("SELECT seq,identity,{columns} FROM observations WHERE {selection}")
}

pub(super) fn children_sql(count: usize) -> String {
    let columns = mapping::columns(true)
        .into_keys()
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; count].join(",");
    format!(
        "SELECT owner,list,ordinal,{columns} FROM history_children
         WHERE owner IN ({placeholders}) ORDER BY owner,list,ordinal"
    )
}

fn read_children(database: &Database, owners: &[Value]) -> Result<BTreeMap<u64, Children>> {
    let rows = database.query(&children_sql(owners.len()), owners, |row| {
        let owner = u64::from_be_bytes(row.get("owner")?);
        let list = row.get::<_, String>("list")?;
        let ordinal = row.get::<_, i64>("ordinal")?;
        Ok((owner, list, ordinal, facts(row)?))
    })?;
    let mut children = BTreeMap::<u64, Children>::new();
    for (owner, list, ordinal, facts) in rows {
        let entries = children.entry(owner).or_default().entry(list).or_default();
        if usize::try_from(ordinal).ok() != Some(entries.len()) {
            return Err(StoreError("History child list has a gap".to_owned()));
        }
        entries.push(facts);
    }
    Ok(children)
}

// The shape spans every outcome. Walk SQLite's names once per row to avoid
// a linear name lookup for each leaf and only retain the active variant.
pub(super) fn facts(row: &Row<'_>) -> Result<Facts> {
    let mut facts = Facts::new();
    for (index, name) in row.as_ref().column_names().enumerate() {
        if matches!(
            name,
            "seq" | "identity" | "owner" | "list" | "attempt" | "ordinal"
        ) {
            continue;
        }
        match row.get(index)? {
            Value::Null => {}
            Value::Real(_) => {
                return Err(StoreError(
                    "unexpected floating-point History fact".to_owned(),
                ));
            }
            value => {
                facts.insert(name.to_owned(), value);
            }
        }
    }
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fact_names_are_independent_of_column_order_and_inactive_variants() -> Result<()> {
        let database = Database::open(std::path::Path::new(":memory:"))?;
        let shuffled = database.one(
            "SELECT 'Native' AS fact_tag, X'0102' AS seq, NULL AS fact_translated_record_key,
             X'0000000000000007' AS fact_native_run_id, 'id' AS identity",
            &[],
            facts,
        )?;
        assert_eq!(
            shuffled,
            Facts::from([
                ("fact_tag".to_owned(), Value::Text("Native".to_owned())),
                (
                    "fact_native_run_id".to_owned(),
                    Value::Blob(number::unsigned(7))
                ),
            ])
        );
        assert!(
            database
                .one("SELECT 0.5 AS fact_native_run_id", &[], facts)
                .is_err()
        );
        Ok(())
    }
}

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crfty_core::{
    HistoryBrowseFacts, ImportCandidate, ImportRejection, ImportReport, Observation, ObservationId,
    ObservationPaths, plan_import,
};

use crate::lock::DataLock;

use super::{
    HistoryReadError, Page, PageRequest, Result, StoreError,
    database::{Database, Value},
    mapping::{self, Children, Facts},
    number,
    query::{OutcomeClass, SqlQuery, outcome_text},
    schema,
};

/// The store owns its connection and the exclusive data-directory lock.
/// Connection fields drop before the lock, including on failed startup.
pub struct HistoryStore {
    pub(super) database: Database,
    pub(super) operations: Option<Box<crfty_core::JournalReplay>>,
    _lock: Arc<DataLock>,
}

/// Access to the active database. The calling worker owns its connection.
pub struct HistoryReader {
    database_path: PathBuf,
    _lock: Arc<DataLock>,
}

impl HistoryReader {
    pub(crate) fn new(directory: &Path, lock: Arc<DataLock>) -> Self {
        Self {
            database_path: directory.join(DATABASE_FILE),
            _lock: lock,
        }
    }

    /// Keep one read revision across all batches without loading paths or
    /// blocking the operational writer while the desktop aggregates facts.
    pub(crate) fn imported_statistics(
        &self,
        offset: i32,
    ) -> Result<Option<Box<crfty_core::StatisticsPayload>>> {
        let mut database = Database::open_reader(&self.database_path)?;
        let transaction = database.transaction(false)?;
        let columns: Vec<_> = mapping::columns(false).into_keys().collect();
        let sql = format!(
            "SELECT seq,identity,{} FROM observations
            WHERE fact_tag='Translated' AND seq>? ORDER BY seq LIMIT 200",
            columns.join(",")
        );
        let mut totals = crfty_core::ImportedStatistics::new(offset);
        let mut after = number::unsigned(0);
        loop {
            let rows = transaction
                .database
                .query(&sql, &[Value::Blob(after.clone())])?;
            if rows.is_empty() {
                break;
            }
            let owners = rows
                .iter()
                .map(|row| {
                    row.first()
                        .cloned()
                        .ok_or_else(|| StoreError("missing imported sequence".to_owned()))
                })
                .collect::<Result<Vec<_>>>()?;
            let mut children = read_children(transaction.database, &owners)?;
            for row in rows {
                let mut values = row.into_iter();
                let (Some(Value::Blob(seq)), Some(Value::Text(identity))) =
                    (values.next(), values.next())
                else {
                    return Err(StoreError(
                        "Invalid translated observation identity".to_owned(),
                    ));
                };
                after = seq;
                let facts = columns.iter().cloned().zip(values).collect();
                let observation = mapping::unpack(
                    &facts,
                    &children
                        .remove(&number::read_unsigned(&after)?)
                        .unwrap_or_default(),
                )?;
                if observation.id() != parse_identity(&identity)? {
                    return Err(StoreError(
                        "History identity disagrees with its facts".to_owned(),
                    ));
                }
                let fact = observation
                    .imported_fact()
                    .ok_or_else(|| StoreError("Expected a translated observation".to_owned()))?;
                totals.add(&fact);
            }
        }
        transaction.commit()?;
        Ok(totals.finish().map(Box::new))
    }

    /// The rows and their path details must agree with the page revision,
    /// including when a scrub commits while the page is being read.
    pub fn browse(
        &self,
        request: PageRequest<'_>,
    ) -> std::result::Result<BrowsePage, HistoryReadError> {
        let query = SqlQuery::build(request)?;
        let mut database = Database::open_reader(&self.database_path)?;
        let transaction = database.transaction(false)?;
        let page = select_page(transaction.database, query)?;
        let entries = page
            .ids
            .iter()
            .map(|id| {
                detail(transaction.database, id)?.ok_or_else(|| {
                    StoreError("History page references a missing observation".to_owned())
                })
            })
            .collect::<Result<Vec<_>>>()?;
        transaction.commit()?;
        Ok(BrowsePage {
            entries,
            matched: page.matched,
            revision: page.revision,
            next: page.next,
        })
    }
}

#[derive(Debug)]
pub struct BrowsePage {
    pub entries: Vec<Entry>,
    pub matched: u64,
    pub revision: u64,
    pub next: Option<super::Cursor>,
}

pub(super) const DATABASE_FILE: &str = "history.db";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub seq: u64,
    pub observation: Observation,
    pub paths: Option<ObservationPaths>,
}

#[derive(Debug)]
pub enum ImportError {
    Rejected(ImportRejection),
    Storage(StoreError),
}

impl From<StoreError> for ImportError {
    fn from(error: StoreError) -> Self {
        Self::Storage(error)
    }
}

#[derive(Debug)]
pub struct PairPage {
    pub ids: Vec<ObservationId>,
    pub next: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrubReport {
    pub observations_scrubbed: u64,
}

impl HistoryStore {
    pub fn open(directory: &Path) -> Result<Self> {
        let lock = DataLock::acquire(directory)
            .map_err(|error| StoreError::context("acquire History data lock", error))?;
        Self::open_locked(directory, Arc::new(lock))
    }

    pub(crate) fn open_locked(directory: &Path, lock: Arc<DataLock>) -> Result<Self> {
        let mut database = Database::open(&directory.join(DATABASE_FILE))?;
        schema::initialize(&mut database)?;
        Ok(Self {
            database,
            operations: None,
            _lock: lock,
        })
    }

    #[cfg(any(test, feature = "contract-test-fixture"))]
    /// Storage-only recording for the workload. Operational terminal batches
    /// use the same insert inside their larger transaction.
    pub fn record(
        &mut self,
        observation: Observation,
        paths: Option<ObservationPaths>,
        abort: bool,
    ) -> Result<()> {
        let packed = mapping::pack(&observation)?;
        let transaction = self.database.transaction(true)?;
        insert(transaction.database, &observation, paths.as_ref(), packed)?;
        advance_revision(transaction.database)?;
        if !abort {
            transaction.commit()?;
        }
        Ok(())
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn seed_workload(
        &mut self,
        records: impl IntoIterator<Item = (Observation, Option<ObservationPaths>)>,
    ) -> Result<()> {
        let transaction = self.database.transaction(true)?;
        for (observation, paths) in records {
            let packed = mapping::pack(&observation)?;
            insert(transaction.database, &observation, paths.as_ref(), packed)?;
            advance_revision(transaction.database)?;
        }
        transaction.commit()
    }

    pub fn import(
        &mut self,
        batch: Vec<ImportCandidate>,
        record_paths: bool,
    ) -> std::result::Result<ImportReport, ImportError> {
        self.import_at(batch, record_paths, || {})
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn import_with_commit_hook(
        &mut self,
        batch: Vec<ImportCandidate>,
        record_paths: bool,
        before_commit: impl FnOnce(),
    ) -> std::result::Result<ImportReport, ImportError> {
        self.import_at(batch, record_paths, before_commit)
    }

    fn import_at(
        &mut self,
        batch: Vec<ImportCandidate>,
        record_paths: bool,
        before_commit: impl FnOnce(),
    ) -> std::result::Result<ImportReport, ImportError> {
        // Validation precedes any reads or writes, including batch duplicates.
        crfty_core::validate_import(&batch).map_err(ImportError::Rejected)?;
        let transaction = self.database.transaction(true)?;
        let mut existing = BTreeMap::new();
        for candidate in &batch {
            let id = candidate.observation.id();
            if !existing.contains_key(&id)
                && let Some(entry) =
                    detail(transaction.database, &ObservationId::Translated(id.clone()))?
                && let Observation::Translated(observation) = entry.observation
            {
                existing.insert(id, *observation);
            }
        }
        let plan = plan_import(batch, |id| existing.get(id)).map_err(ImportError::Rejected)?;
        for candidate in plan.inserts {
            let observation = Observation::Translated(Box::new(candidate.observation));
            let packed = mapping::pack(&observation)?;
            let paths = candidate
                .path
                .filter(|_| record_paths)
                .map(|source| ObservationPaths {
                    source,
                    output: None,
                });
            insert(transaction.database, &observation, paths.as_ref(), packed)?;
        }
        if plan.report.inserted > 0 {
            advance_revision(transaction.database)?;
        }
        before_commit();
        transaction.commit()?;
        Ok(plan.report)
    }

    pub fn scrub(&mut self) -> Result<ScrubReport> {
        let transaction = self.database.transaction(true)?;
        let observations_scrubbed = transaction
            .database
            .execute("DELETE FROM observation_paths", &[])?;
        if observations_scrubbed > 0 {
            advance_revision(transaction.database)?;
        }
        transaction.commit()?;
        Ok(ScrubReport {
            observations_scrubbed,
        })
    }

    pub fn detail(&mut self, id: &ObservationId) -> Result<Option<Entry>> {
        read_detail(&mut self.database, id)
    }

    pub fn page(
        &mut self,
        request: PageRequest<'_>,
    ) -> std::result::Result<Page, HistoryReadError> {
        let query = SqlQuery::build(request)?;
        let transaction = self.database.transaction(false)?;
        let page = select_page(transaction.database, query)?;
        transaction.commit()?;
        Ok(page)
    }

    pub fn pairs(&mut self, after: Option<u64>, limit: usize) -> Result<PairPage> {
        if !(1..=500).contains(&limit) {
            return Err(StoreError(
                "prediction-pair limit must be in 1..=500".to_owned(),
            ));
        }
        let transaction = self.database.transaction(false)?;
        let rows = transaction.database.query(
            "SELECT identity,seq FROM observations WHERE pair_eligible=1 AND seq>? ORDER BY seq ASC LIMIT ?",
            &[Value::Blob(number::unsigned(after.unwrap_or(0))),Value::Integer(i64::try_from(limit+1).map_err(|error| StoreError::context("pair limit",error))?)])?;
        let more = rows.len() > limit;
        let mut ids = Vec::new();
        let mut next = None;
        for row in rows.into_iter().take(limit) {
            let [Value::Text(identity), Value::Blob(seq)] = row.as_slice() else {
                return Err(StoreError("invalid prediction-pair row".to_owned()));
            };
            ids.push(parse_identity(identity)?);
            next = more.then_some(number::read_unsigned(seq)?);
        }
        transaction.commit()?;
        Ok(PairPage { ids, next })
    }
}

pub(super) fn insert(
    database: &Database,
    observation: &Observation,
    paths: Option<&ObservationPaths>,
    packed: mapping::Packed,
) -> Result<()> {
    let seq = metadata(database, "recording_high_water")?
        .checked_add(1)
        .ok_or_else(|| StoreError("History recording sequence exhausted".to_owned()))?;
    let keys = HistoryBrowseFacts::of(observation);
    let mut facts = packed.facts;
    facts.extend([
        ("seq".to_owned(), Value::Blob(number::unsigned(seq))),
        (
            "identity".to_owned(),
            Value::Text(identity(&observation.id())?),
        ),
        (
            "outcome".to_owned(),
            Value::Text(outcome_text(OutcomeClass::of(observation)).to_owned()),
        ),
        (
            "dated".to_owned(),
            unsigned(observation.dated_at().map(|at| at.0)),
        ),
        ("before_size".to_owned(), unsigned(keys.before)),
        ("after_size".to_owned(), unsigned(keys.after)),
        (
            "change".to_owned(),
            keys.change
                .map_or(Value::Null, |change| Value::Blob(number::signed(change))),
        ),
        (
            "quality".to_owned(),
            unsigned(keys.crf.map(|crf| u64::from(crf.0))),
        ),
        ("took".to_owned(), unsigned(keys.took)),
        (
            "pair_eligible".to_owned(),
            Value::Integer(i64::from(observation.prediction_pair().is_some())),
        ),
    ]);
    insert_facts(database, "observations", &facts)?;
    for (list, entries) in packed.children {
        for (ordinal, mut entry) in entries.into_iter().enumerate() {
            entry.insert("owner".to_owned(), Value::Blob(number::unsigned(seq)));
            entry.insert("list".to_owned(), Value::Text(list.clone()));
            entry.insert(
                "ordinal".to_owned(),
                Value::Integer(
                    i64::try_from(ordinal)
                        .map_err(|error| StoreError::context("child ordinal", error))?,
                ),
            );
            insert_facts(database, "history_children", &entry)?;
        }
    }
    if let Some(paths) = paths {
        let source = paths.source.to_string_lossy();
        let file = source
            .rsplit(['/', '\\'])
            .next()
            .filter(|name| !name.is_empty())
            .map(str::to_ascii_lowercase);
        database.execute(
            "INSERT INTO observation_paths(owner,source,output,file_name) VALUES(?,?,?,?)",
            &[
                Value::Blob(number::unsigned(seq)),
                Value::Blob(encode_path(&paths.source)),
                paths
                    .output
                    .as_ref()
                    .map_or(Value::Null, |path| Value::Blob(encode_path(path))),
                file.map_or(Value::Null, Value::Text),
            ],
        )?;
    }
    database.execute(
        "UPDATE history_meta SET recording_high_water=? WHERE singleton=1",
        &[Value::Blob(number::unsigned(seq))],
    )?;
    Ok(())
}

fn insert_facts(database: &Database, table: &str, facts: &Facts) -> Result<()> {
    let columns = facts.keys().cloned().collect::<Vec<_>>().join(",");
    let placeholders = vec!["?"; facts.len()].join(",");
    database.execute(
        &format!("INSERT INTO {table}({columns}) VALUES({placeholders})"),
        &facts.values().cloned().collect::<Vec<_>>(),
    )?;
    Ok(())
}

fn read_detail(database: &mut Database, id: &ObservationId) -> Result<Option<Entry>> {
    let transaction = database.transaction(false)?;
    let entry = detail(transaction.database, id)?;
    transaction.commit()?;
    Ok(entry)
}

fn select_page(database: &Database, mut query: SqlQuery) -> Result<Page> {
    let revision = metadata(database, "revision")?;
    let path_join = "LEFT JOIN observation_paths p ON p.owner=o.seq";
    let count_join = if query.searches_files() {
        path_join
    } else {
        ""
    };
    let count = database.query(
        &format!(
            "SELECT COUNT(*) FROM observations o {count_join} WHERE {}",
            query.filter
        ),
        &query.parameters,
    )?;
    let matched = match count.first().and_then(|row| row.first()) {
        Some(Value::Integer(count)) => {
            u64::try_from(*count).map_err(|error| StoreError::context("History count", error))?
        }
        _ => return Err(StoreError("missing History count".to_owned())),
    };
    query.following_parameters.push(Value::Integer(
        i64::try_from(query.limit + 1).map_err(|error| StoreError::context("page limit", error))?,
    ));
    let row_join = if query.needs_paths() { path_join } else { "" };
    let mut rows = database.query(
        &format!(
            "SELECT o.identity,o.seq,{} FROM observations o {row_join}
             WHERE ({}) AND ({}) ORDER BY {} LIMIT ?",
            query.column, query.filter, query.following, query.ordering
        ),
        &query.following_parameters,
    )?;
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let mut ids = Vec::new();
    let mut next = None;
    for row in rows {
        let [Value::Text(identity), Value::Blob(seq_bytes), value] = row.as_slice() else {
            return Err(StoreError("invalid History page row".to_owned()));
        };
        ids.push(parse_identity(identity)?);
        let seq = number::read_unsigned(seq_bytes)?;
        if more && ids.len() == query.limit {
            next = Some(query.cursor(value.clone(), seq));
        }
    }
    Ok(Page {
        ids,
        matched,
        more,
        revision,
        next,
    })
}

pub(super) fn metadata(database: &Database, column: &str) -> Result<u64> {
    let rows = database.query(
        &format!("SELECT {column} FROM history_meta WHERE singleton=1"),
        &[],
    )?;
    match rows.first().and_then(|row| row.first()) {
        Some(Value::Blob(bytes)) => number::read_unsigned(bytes),
        _ => Err(StoreError(format!("missing History metadata {column}"))),
    }
}

pub(super) fn advance_revision(database: &Database) -> Result<()> {
    let next = metadata(database, "revision")?
        .checked_add(1)
        .ok_or_else(|| StoreError("History revision exhausted".to_owned()))?;
    database.execute(
        "UPDATE history_meta SET revision=? WHERE singleton=1",
        &[Value::Blob(number::unsigned(next))],
    )?;
    Ok(())
}

pub(super) fn read_children(
    database: &Database,
    owners: &[Value],
) -> Result<BTreeMap<u64, Children>> {
    let columns: Vec<_> = mapping::columns(true).into_keys().collect();
    let placeholders = vec!["?"; owners.len()].join(",");
    let sql = format!(
        "SELECT owner,list,ordinal,{} FROM history_children
         WHERE owner IN ({placeholders}) ORDER BY owner,list,ordinal",
        columns.join(",")
    );
    let rows = database.query(&sql, owners)?;
    decode_children(rows, &columns)
}

pub(super) fn decode_children(
    rows: Vec<Vec<Value>>,
    columns: &[String],
) -> Result<BTreeMap<u64, Children>> {
    let mut children = BTreeMap::<u64, Children>::new();
    for row in rows {
        let mut values = row.into_iter();
        let (Some(Value::Blob(sequence)), Some(Value::Text(list)), Some(Value::Integer(ordinal))) =
            (values.next(), values.next(), values.next())
        else {
            return Err(StoreError("invalid History child position".to_owned()));
        };
        let entries = children
            .entry(number::read_unsigned(&sequence)?)
            .or_default()
            .entry(list)
            .or_default();
        if usize::try_from(ordinal).ok() != Some(entries.len()) {
            return Err(StoreError("History child list has a gap".to_owned()));
        }
        entries.push(columns.iter().cloned().zip(values).collect());
    }
    Ok(children)
}

fn detail(database: &Database, id: &ObservationId) -> Result<Option<Entry>> {
    let observation_columns: Vec<_> = mapping::columns(false).into_keys().collect();
    let observation_rows = database.query(
        &format!(
            "SELECT seq,{} FROM observations WHERE identity=?",
            observation_columns.join(",")
        ),
        &[Value::Text(identity(id)?)],
    )?;
    let Some(observation_row) = observation_rows.into_iter().next() else {
        return Ok(None);
    };
    let mut observation_values = observation_row.into_iter();
    let Some(Value::Blob(seq_bytes)) = observation_values.next() else {
        return Err(StoreError("invalid History detail sequence".to_owned()));
    };
    let seq = number::read_unsigned(&seq_bytes)?;
    let facts = observation_columns
        .into_iter()
        .zip(observation_values)
        .collect();
    let children = read_children(database, &[Value::Blob(number::unsigned(seq))])?
        .remove(&seq)
        .unwrap_or_default();
    let observation = mapping::unpack(&facts, &children)?;
    if observation.id() != *id {
        return Err(StoreError(
            "History identity disagrees with its facts".to_owned(),
        ));
    }
    let path_rows = database.query(
        "SELECT source,output FROM observation_paths WHERE owner=?",
        &[Value::Blob(number::unsigned(seq))],
    )?;
    let paths = path_rows
        .first()
        .map(|row| match row.as_slice() {
            [Value::Blob(source), output] => Ok(ObservationPaths {
                source: decode_path(source)?,
                output: match output {
                    Value::Null => None,
                    Value::Blob(bytes) => Some(decode_path(bytes)?),
                    _ => return Err(StoreError("invalid output path".to_owned())),
                },
            }),
            _ => Err(StoreError("invalid History path row".to_owned())),
        })
        .transpose()?;
    Ok(Some(Entry {
        seq,
        observation,
        paths,
    }))
}

fn unsigned(value: Option<u64>) -> Value {
    value.map_or(Value::Null, |value| Value::Blob(number::unsigned(value)))
}

fn identity(id: &ObservationId) -> Result<String> {
    serde_json::to_string(id).map_err(|error| StoreError::context("encode History identity", error))
}

pub(super) fn parse_identity(text: &str) -> Result<ObservationId> {
    serde_json::from_str(text)
        .map_err(|error| StoreError::context("decode History identity", error))
}

#[cfg(unix)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut bytes = vec![1];
    bytes.extend_from_slice(path.as_os_str().as_bytes());
    bytes
}

#[cfg(unix)]
fn decode_path(bytes: &[u8]) -> Result<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let Some((1, bytes)) = bytes.split_first() else {
        return Err(StoreError(
            "History path has an unsupported platform encoding".to_owned(),
        ));
    };
    Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
}

#[cfg(windows)]
fn encode_path(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    let mut bytes = vec![2];
    bytes.extend(path.as_os_str().encode_wide().flat_map(u16::to_le_bytes));
    bytes
}

#[cfg(windows)]
fn decode_path(bytes: &[u8]) -> Result<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    Ok(PathBuf::from(OsString::from_wide(&decode_windows_units(
        bytes,
    )?)))
}

#[cfg(any(windows, test))]
pub(super) fn decode_windows_units(bytes: &[u8]) -> Result<Vec<u16>> {
    let Some((2, bytes)) = bytes.split_first() else {
        return Err(StoreError(
            "History path has an unsupported platform encoding".to_owned(),
        ));
    };
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(StoreError("invalid Windows path encoding".to_owned()));
    }
    Ok(pairs.iter().copied().map(u16::from_le_bytes).collect())
}

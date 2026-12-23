use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use crfty_core::{
    HistoryBrowseFacts, ImportCandidate, ImportRejection, ImportReport, Observation, ObservationId,
    ObservationPaths, RunTrials, plan_import,
};

use crate::lock::DataLock;
use rusqlite::types::Value;

use super::{
    HistoryReadError, Page, PageRequest, Result, StoreError,
    database::Database,
    mapping::{self, Facts},
    number,
    query::{MAX_PAGE_SIZE, OutcomeClass, SqlQuery, outcome_text},
    records, schema, trials,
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

    pub(crate) fn statistics(
        &self,
        offset: i32,
    ) -> std::result::Result<super::Statistics, HistoryReadError> {
        super::statistics::read(&self.database_path, offset)
    }

    /// The rows and their path details must agree with the page revision,
    /// including when a scrub commits while the page is being read.
    pub fn browse(
        &self,
        request: PageRequest<'_>,
    ) -> std::result::Result<BrowsePage, HistoryReadError> {
        let query = SqlQuery::build(request)?;
        let mut database = Database::open_reader(&self.database_path)?;
        Ok(browse(&mut database, query)?)
    }
}

pub(super) fn browse(database: &mut Database, query: SqlQuery) -> Result<BrowsePage> {
    let transaction = database.transaction(false)?;
    let page = select_page(transaction.database, query)?;
    let mut details = entries(transaction.database, &page.ids)?;
    // IN lookups have no ordering guarantee. Restore the keyset order, including ties.
    let entries = page
        .ids
        .iter()
        .map(|id| {
            details.remove(id).ok_or_else(|| {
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

    pub(crate) fn reset_offline(
        directory: &Path,
        confirm: impl FnOnce(&str) -> std::result::Result<bool, String>,
    ) -> Result<()> {
        let lock = DataLock::acquire(directory)
            .map_err(|error| StoreError::context("acquire History data lock", error))?;
        if directory
            .join("journal.jsonl")
            .try_exists()
            .map_err(|error| StoreError::context("inspect pre-release journal", error))?
        {
            return Err(StoreError(
                "Cannot reset a pre-release file journal".to_owned(),
            ));
        }
        let mut database = Database::open_existing(&directory.join(DATABASE_FILE))?;
        schema::require_current(&database)?;
        let transaction = database.transaction(false)?;
        let super::OperationalState::Unavailable { reason, .. } =
            super::operational::load(transaction.database)?
        else {
            return Err(StoreError("Cannot reset a readable journal".to_owned()));
        };
        transaction.commit()?;
        if !confirm(&reason.to_string()).map_err(StoreError)? {
            return Err(StoreError("Reset cancelled".to_owned()));
        }
        database.configure_writer()?;
        Self {
            database,
            operations: None,
            _lock: Arc::new(lock),
        }
        .reset_unavailable_journal(crate::clock::now_millis())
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
        self.record_searched(observation, paths, None, abort)
    }

    #[cfg(any(test, feature = "contract-test-fixture"))]
    pub fn record_searched(
        &mut self,
        observation: Observation,
        paths: Option<ObservationPaths>,
        trials: Option<RunTrials>,
        abort: bool,
    ) -> Result<()> {
        let packed = mapping::pack(&observation)?;
        let transaction = self.database.transaction(true)?;
        insert(
            transaction.database,
            &observation,
            paths.as_ref(),
            trials.as_ref(),
            packed,
        )?;
        advance_revision(transaction.database)?;
        if !abort {
            transaction.commit()?;
        }
        Ok(())
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn seed_workload(
        &mut self,
        records: impl IntoIterator<Item = (Observation, Option<ObservationPaths>, Option<RunTrials>)>,
    ) -> Result<()> {
        let transaction = self.database.transaction(true)?;
        for (observation, paths, trials) in records {
            let packed = mapping::pack(&observation)?;
            insert(
                transaction.database,
                &observation,
                paths.as_ref(),
                trials.as_ref(),
                packed,
            )?;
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
        for chunk in batch.chunks(MAX_PAGE_SIZE) {
            let ids = chunk
                .iter()
                .map(|candidate| ObservationId::Translated(candidate.observation.id()))
                .collect::<Vec<_>>();
            for (_, observation) in by_identity(transaction.database, &ids)? {
                let Observation::Translated(observation) = observation else {
                    return Err(StoreError("Expected a translated observation".to_owned()).into());
                };
                existing.insert(observation.id(), *observation);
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
            insert(
                transaction.database,
                &observation,
                paths.as_ref(),
                None,
                packed,
            )?;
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
        let transaction = self.database.transaction(false)?;
        let entry = entries(transaction.database, std::slice::from_ref(id))?.remove(id);
        transaction.commit()?;
        Ok(entry)
    }

    /// The quality searches this run performed. They are evidence for research
    /// and diagnostics: pages, Statistics and estimates read observations,
    /// which cannot carry a trial.
    pub fn trials(&mut self, id: &ObservationId) -> Result<Option<RunTrials>> {
        let transaction = self.database.transaction(false)?;
        let trials = trials::read(
            transaction.database,
            "identity=?",
            &Value::Text(identity(id)?),
        )?;
        transaction.commit()?;
        Ok(trials)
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

        let fetch =
            i64::try_from(limit + 1).map_err(|error| StoreError::context("pair limit", error))?;
        let rows = transaction.database.query(
            "SELECT identity,seq FROM observations WHERE pair_eligible=1 AND seq>? ORDER BY seq ASC LIMIT ?",
            &[
                Value::Blob(number::unsigned(after.unwrap_or(0))),
                Value::Integer(fetch),
            ],
            |row| {
                let id = parse_identity(&row.get::<_, String>("identity")?)?;
                Ok((id, u64::from_be_bytes(row.get("seq")?)))
            },
        )?;
        let more = rows.len() > limit;
        let mut ids = Vec::new();
        let mut next = None;
        for (id, seq) in rows.into_iter().take(limit) {
            ids.push(id);
            next = more.then_some(seq);
        }
        transaction.commit()?;
        Ok(PairPage { ids, next })
    }
}

pub(super) fn insert(
    database: &Database,
    observation: &Observation,
    paths: Option<&ObservationPaths>,
    trials: Option<&RunTrials>,
    packed: mapping::Packed,
) -> Result<()> {
    let seq = metadata(database, "recording_high_water")?
        .checked_add(1)
        .ok_or_else(|| StoreError("History recording sequence exhausted".to_owned()))?;
    let keys = HistoryBrowseFacts::of(observation);
    let trials = mapping::pack_trials(trials)?;
    let mut facts = packed.facts;
    facts.extend(trials.summary);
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
    trials::insert(database, seq, trials.attempts)?;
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

pub(super) fn insert_facts(database: &Database, table: &str, facts: &Facts) -> Result<()> {
    let columns = facts
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; facts.len()].join(",");
    database.execute(
        &format!("INSERT INTO {table}({columns}) VALUES({placeholders})"),
        facts.values(),
    )?;
    Ok(())
}

fn select_page(database: &Database, mut query: SqlQuery) -> Result<Page> {
    let revision = metadata(database, "revision")?;
    let path_join = "LEFT JOIN observation_paths p ON p.owner=o.seq";
    let count_join = if query.searches_files() {
        path_join
    } else {
        ""
    };
    let matched = database.one(
        &format!(
            "SELECT COUNT(*) AS matched FROM observations o {count_join} WHERE {}",
            query.filter
        ),
        &query.parameters,
        |row| {
            u64::try_from(row.get::<_, i64>("matched")?)
                .map_err(|error| StoreError::context("History count", error))
        },
    )?;
    query.following_parameters.push(Value::Integer(
        i64::try_from(query.limit + 1).map_err(|error| StoreError::context("page limit", error))?,
    ));
    let row_join = if query.needs_paths() { path_join } else { "" };
    let mut rows = database.query(
        &format!(
            "SELECT o.identity,o.seq,{} AS sort_value FROM observations o {row_join}
             WHERE ({}) AND ({}) ORDER BY {} LIMIT ?",
            query.column, query.filter, query.following, query.ordering
        ),
        &query.following_parameters,
        |row| {
            Ok((
                parse_identity(&row.get::<_, String>("identity")?)?,
                u64::from_be_bytes(row.get("seq")?),
                query.sort_value(row)?,
            ))
        },
    )?;
    let more = rows.len() > query.limit;
    rows.truncate(query.limit);
    let mut ids = Vec::new();
    let mut next = None;
    for (id, seq, value) in rows {
        ids.push(id);
        if more && ids.len() == query.limit {
            next = Some(query.cursor(value, seq));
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
    database.one(
        &format!("SELECT {column} FROM history_meta WHERE singleton=1"),
        &[],
        |row| Ok(u64::from_be_bytes(row.get(column)?)),
    )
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

fn by_identity(database: &Database, ids: &[ObservationId]) -> Result<Vec<(u64, Observation)>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; ids.len()].join(",");
    let parameters = ids
        .iter()
        .map(|id| identity(id).map(Value::Text))
        .collect::<Result<Vec<_>>>()?;
    records::read(
        database,
        &format!("identity IN ({placeholders})"),
        &parameters,
    )
}

fn entries(database: &Database, ids: &[ObservationId]) -> Result<BTreeMap<ObservationId, Entry>> {
    let observations = by_identity(database, ids)?;
    if observations.is_empty() {
        return Ok(BTreeMap::new());
    }
    let owners = observations
        .iter()
        .map(|(seq, _)| Value::Blob(number::unsigned(*seq)))
        .collect::<Vec<_>>();
    let mut paths = database
        .query(
            &format!(
                "SELECT owner,source,output FROM observation_paths WHERE owner IN ({})",
                vec!["?"; owners.len()].join(",")
            ),
            &owners,
            |row| {
                let owner = u64::from_be_bytes(row.get("owner")?);
                let source = decode_path(&row.get::<_, Vec<u8>>("source")?)?;
                let output = row
                    .get::<_, Option<Vec<u8>>>("output")?
                    .as_deref()
                    .map(decode_path)
                    .transpose()?;
                Ok((owner, ObservationPaths { source, output }))
            },
        )?
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    Ok(observations
        .into_iter()
        .map(|(seq, observation)| {
            (
                observation.id(),
                Entry {
                    seq,
                    observation,
                    paths: paths.remove(&seq),
                },
            )
        })
        .collect())
}

fn unsigned(value: Option<u64>) -> Value {
    value.map_or(Value::Null, |value| Value::Blob(number::unsigned(value)))
}

pub(super) fn identity(id: &ObservationId) -> Result<String> {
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

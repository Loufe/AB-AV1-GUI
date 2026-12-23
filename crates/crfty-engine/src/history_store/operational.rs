use rusqlite::types::{Value, ValueRef};

use crfty_core::{
    AppState, DurableDelta, DurableState, JOURNAL_SCHEMA_VERSION, JournalEnvelope, JournalReplay,
    JournalRow, JournalSequence, Observation, UnixMillis, apply_durable_transition,
    compaction_quiescent, encode_record, encode_snapshot, replay,
};

use crate::driver::DriverTransition;

use super::{HistoryStore, Result, StoreError, database::Database, mapping, number, store};

#[derive(Debug)]
pub enum OperationalState {
    Ready(Box<JournalReplay>),
    Unavailable {
        reason: JournalProblem,
        runtime_high_water: u64,
        next_sequence: JournalSequence,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalProblem {
    Older { version: u32, settled: bool },
    Newer { version: u32, settled: bool },
    Damaged(&'static str),
}

impl std::fmt::Display for JournalProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (direction, version, settled) = match self {
            Self::Older { version, settled } => ("older", version, settled),
            Self::Newer { version, settled } => ("newer", version, settled),
            Self::Damaged(reason) => {
                return write!(
                    f,
                    "The journal is damaged ({reason}). Unfinished work or retained files may need attention."
                );
            }
        };
        write!(
            f,
            "Journal version {version} is {direction} than this build supports. "
        )?;
        if *settled {
            f.write_str("No outstanding work or retained files were reported. Open it with a compatible version to keep your queue.")
        } else {
            f.write_str("Work or retained files need attention. Open it with a compatible version to finish recovery first.")
        }
    }
}

enum Pending<'a> {
    Direct(&'a DurableDelta, bool),
    Driver(DriverTransition<'a>),
}

impl HistoryStore {
    pub fn operations(&mut self) -> Result<OperationalState> {
        // An explicit inspection revalidates the rows on disk before any
        // subsequent append resumes from that generation.
        self.operations = None;
        let transaction = self.database.transaction(false)?;
        let state = load(transaction.database)?;
        transaction.commit()?;
        if let OperationalState::Ready(replay) = &state {
            self.operations = Some(replay.clone());
        }
        Ok(state)
    }

    pub(crate) fn operational_tail_bytes(&mut self) -> Result<u64> {
        if self.operations.is_none() {
            match self.operations()? {
                OperationalState::Ready(_) => {}
                OperationalState::Unavailable { reason, .. } => {
                    return Err(StoreError::context("measure operational log", reason));
                }
            }
        }
        Ok(self.operations.as_ref().map_or(0, |replay| {
            u64::try_from(replay.delta_bytes).unwrap_or(u64::MAX)
        }))
    }

    /// The writer replays once, then advances the in-memory fold after commit.
    /// A storage error discards that fold so the next append must replay.
    pub fn append_operations(&mut self, deltas: &[DurableDelta], record_paths: bool) -> Result<()> {
        self.append_operations_at(deltas, record_paths, |_| Ok(()))
    }

    #[cfg(any(test, feature = "contract-test-fixture"))]
    pub fn append_operations_with_commit_hook(
        &mut self,
        deltas: &[DurableDelta],
        record_paths: bool,
        before_commit: impl FnOnce(),
    ) -> Result<()> {
        self.append_operations_at(deltas, record_paths, |_| {
            before_commit();
            Ok(())
        })
    }

    pub(super) fn append_operations_at(
        &mut self,
        deltas: &[DurableDelta],
        record_paths: bool,
        before_commit: impl FnOnce(&Database) -> Result<()>,
    ) -> Result<()> {
        self.commit_operations(
            deltas
                .iter()
                .map(|delta| Pending::Direct(delta, record_paths)),
            before_commit,
        )
    }

    pub(crate) fn append_driver(
        &mut self,
        transitions: Vec<DriverTransition<'_>>,
        before_commit: impl FnOnce(),
    ) -> Result<()> {
        self.commit_operations(transitions.into_iter().map(Pending::Driver), |_| {
            before_commit();
            Ok(())
        })
    }

    fn commit_operations<'a>(
        &mut self,
        transitions: impl ExactSizeIterator<Item = Pending<'a>>,
        before_commit: impl FnOnce(&Database) -> Result<()>,
    ) -> Result<()> {
        let prior = self.operations.take();
        let transaction = self.database.transaction(true)?;
        let OperationalState::Ready(mut previous) = (match prior {
            Some(previous) => OperationalState::Ready(previous),
            None => load(transaction.database)?,
        }) else {
            return Err(StoreError(
                "operational payload is unavailable; writes are stopped".to_owned(),
            ));
        };
        if transitions.len() == 0 {
            transaction.commit()?;
            self.operations = Some(previous);
            return Ok(());
        }
        let mut inserted = false;
        let mut skipped = 0;
        for transition in transitions {
            let (delta, recording) = match transition {
                Pending::Direct(delta, record_paths) => {
                    let recording =
                        apply_durable_transition(&mut previous.state, delta, record_paths)
                            .map_err(|reason| {
                                StoreError::context("invalid operational transition", reason)
                            })?;
                    (delta, recording)
                }
                Pending::Driver(accepted) => {
                    // The driver already checked this transition against the preceding
                    // state and captured the recording before applying any later command.
                    let (delta, recording) = accepted.into_parts();
                    crfty_core::fold(&mut previous.state, delta);
                    (delta, recording.map(|value| *value))
                }
            };
            let sequence = previous.next_sequence;
            let next_sequence = sequence
                .0
                .checked_add(1)
                .ok_or_else(|| StoreError("operational sequence exhausted".to_owned()))?;
            let record = encode_record(&JournalEnvelope { sequence, delta })
                .map_err(|error| StoreError::context("encode operational transition", error))?;
            let record_len = record.len();
            transaction.database.execute(
                "INSERT INTO operational_log(seq,record) VALUES(?,?)",
                &[
                    Value::Blob(number::unsigned(sequence.0)),
                    Value::Blob(record),
                ],
            )?;
            if let Some(recording) = recording {
                let observation = Observation::Native(Box::new(recording.observation));
                let packed = mapping::pack(&observation)?;
                store::insert(
                    transaction.database,
                    &observation,
                    recording.paths.as_ref(),
                    recording.trials.as_ref(),
                    packed,
                )?;
                inserted = true;
            } else if delta.is_prepared_skip() {
                skipped += 1;
            }
            previous.next_sequence = crfty_core::JournalSequence(next_sequence);
            previous.valid_prefix_len = previous.valid_prefix_len.saturating_add(record_len);
            previous.delta_bytes = previous.delta_bytes.saturating_add(record_len);
        }
        if inserted {
            store::advance_revision(transaction.database)?;
        }
        // Skips count toward run totals but have no observation or browse revision.
        if skipped > 0 {
            let total = store::metadata(transaction.database, "skipped_runs")?
                .checked_add(skipped)
                .ok_or_else(|| StoreError("History skipped run count exhausted".to_owned()))?;
            transaction.database.execute(
                "UPDATE history_meta SET skipped_runs=? WHERE singleton=1",
                &[Value::Blob(number::unsigned(total))],
            )?;
        }
        stamp(transaction.database, &previous)?;
        before_commit(transaction.database)?;
        transaction.commit()?;
        self.operations = Some(previous);
        Ok(())
    }

    /// The driver supplies its session state at the writer barrier. History
    /// rows and runtime-ID metadata are outside the compacted payload.
    pub fn compact_operations(
        &mut self,
        session: crfty_core::SessionState,
        at: UnixMillis,
    ) -> Result<()> {
        self.compact_operations_at(session, at, || {})
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn compact_operations_with_commit_hook(
        &mut self,
        session: crfty_core::SessionState,
        at: UnixMillis,
        before_commit: impl FnOnce(),
    ) -> Result<()> {
        self.compact_operations_at(session, at, before_commit)
    }

    fn compact_operations_at(
        &mut self,
        session: crfty_core::SessionState,
        at: UnixMillis,
        before_commit: impl FnOnce(),
    ) -> Result<()> {
        let prior = self.operations.take();
        let transaction = self.database.transaction(true)?;
        let OperationalState::Ready(current) = (match prior {
            Some(current) => OperationalState::Ready(current),
            None => load(transaction.database)?,
        }) else {
            return Err(StoreError(
                "cannot compact unavailable operations".to_owned(),
            ));
        };
        let state = AppState {
            durable: current.state,
            session,
            ..AppState::default()
        };
        if !compaction_quiescent(&state) {
            return Err(StoreError(
                "operational compaction requires a quiescent writer".to_owned(),
            ));
        }
        let verified = replace_snapshot(
            transaction.database,
            &state.durable,
            current.next_sequence,
            at,
        )?;
        before_commit();
        transaction.commit()?;
        self.operations = Some(Box::new(verified));
        Ok(())
    }

    pub(crate) fn reset_unavailable_journal(&mut self, at: UnixMillis) -> Result<()> {
        self.reset_at(at, || {})
    }

    #[cfg(feature = "contract-test-fixture")]
    pub fn reset_unavailable_journal_with_commit_hook(
        &mut self,
        at: UnixMillis,
        before_commit: impl FnOnce(),
    ) -> Result<()> {
        self.reset_at(at, before_commit)
    }

    fn reset_at(&mut self, at: UnixMillis, before_commit: impl FnOnce()) -> Result<()> {
        self.operations = None;
        let transaction = self.database.transaction(true)?;
        let database = transaction.database;
        let OperationalState::Unavailable {
            runtime_high_water,
            next_sequence,
            ..
        } = load(database)?
        else {
            return Err(StoreError("Cannot reset a readable journal".to_owned()));
        };

        // Released reservations can exceed every recorded run. Conversely a
        // damaged counter must never cause an existing History ID to be reused.
        let greatest_run = database.one(
            "SELECT MAX(fact_native_run_id) FROM observations WHERE fact_tag='Native'",
            &[],
            |row| {
                Ok(row
                    .get::<_, Option<[u8; 8]>>(0)?
                    .map(u64::from_be_bytes)
                    .unwrap_or(0))
            },
        )?;
        let state = DurableState {
            runtime_id_high_water: runtime_high_water.max(greatest_run),
            ..DurableState::default()
        };
        let verified = replace_snapshot(database, &state, next_sequence, at)?;
        before_commit();
        transaction.commit()?;
        self.operations = Some(Box::new(verified));
        Ok(())
    }
}

fn stamp(database: &Database, journal: &JournalReplay) -> Result<()> {
    database.execute(
        "UPDATE history_meta SET runtime_high_water=?, operation_next_sequence=?,
         journal_version=?, journal_settled=? WHERE singleton=1",
        &[
            Value::Blob(number::unsigned(journal.state.runtime_id_high_water)),
            Value::Blob(number::unsigned(journal.next_sequence.0)),
            Value::from(JOURNAL_SCHEMA_VERSION),
            Value::from(journal.state.journal_settled()),
        ],
    )?;
    Ok(())
}

fn replace_snapshot(
    database: &Database,
    state: &DurableState,
    sequence: JournalSequence,
    at: UnixMillis,
) -> Result<JournalReplay> {
    let record = encode_snapshot(env!("CARGO_PKG_VERSION"), at, sequence, state)
        .map_err(|error| StoreError::context("encode operational snapshot", error))?;
    let verified = replay(&record);
    if let Some(corruption) = verified.corruption {
        return Err(StoreError::context(
            "validate operational snapshot",
            corruption.reason,
        ));
    }
    if verified.ignored_torn_tail || verified.next_sequence != sequence || &verified.state != state
    {
        return Err(StoreError(
            "operational snapshot changed the durable state".to_owned(),
        ));
    }
    database.execute(
        "INSERT INTO operational_snapshot(singleton,record) VALUES(1,?)
         ON CONFLICT(singleton) DO UPDATE SET record=excluded.record",
        &[Value::Blob(record)],
    )?;
    database.execute("DELETE FROM operational_log", &[])?;
    stamp(database, &verified)?;
    Ok(verified)
}

pub(super) fn load(database: &Database) -> Result<OperationalState> {
    let (version, settled, runtime_high_water, next_sequence) = database.one(
        "SELECT journal_version, journal_settled, runtime_high_water, operation_next_sequence
         FROM history_meta WHERE singleton=1",
        &[],
        |row| {
            Ok((
                row.get::<_, u32>("journal_version")?,
                row.get::<_, bool>("journal_settled")?,
                u64::from_be_bytes(row.get("runtime_high_water")?),
                u64::from_be_bytes(row.get("operation_next_sequence")?),
            ))
        },
    )?;
    let unavailable = |reason| OperationalState::Unavailable {
        reason,
        runtime_high_water,
        next_sequence: JournalSequence(next_sequence),
    };
    if version < JOURNAL_SCHEMA_VERSION {
        return Ok(unavailable(JournalProblem::Older { version, settled }));
    }
    if version > JOURNAL_SCHEMA_VERSION {
        return Ok(unavailable(JournalProblem::Newer { version, settled }));
    }

    // Only invalid records justify offering a reset. A failed SQLite read
    // must reach the caller as a storage error, even partway through replay.
    let mut replay = JournalReplay::empty();
    for sql in [
        "SELECT NULL AS seq,record FROM operational_snapshot WHERE singleton=1",
        "SELECT seq,record FROM operational_log ORDER BY seq ASC",
    ] {
        let mut statement = database.read(sql)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let key = match row.get_ref("seq")? {
                ValueRef::Null => JournalRow::Snapshot,
                ValueRef::Blob(seq) if let Ok(bytes) = seq.try_into() => {
                    JournalRow::Delta(JournalSequence(u64::from_be_bytes(bytes)))
                }
                _ => {
                    return Ok(unavailable(JournalProblem::Damaged(
                        "invalid operational sequence",
                    )));
                }
            };
            let Ok(record) = row.get_ref("record")?.as_blob() else {
                return Ok(unavailable(JournalProblem::Damaged(
                    "invalid operational row type",
                )));
            };
            if replay.push_row(key, record).is_err() {
                // A decoding error can quote untrusted payload text. Only log the key.
                tracing::error!(?key, "invalid operational record");
                return Ok(unavailable(JournalProblem::Damaged(
                    "invalid operational row",
                )));
            }
        }
    }
    let reason = if replay.state.runtime_id_high_water != runtime_high_water {
        "runtime-ID metadata disagrees with operational state"
    } else if replay.next_sequence.0 != next_sequence {
        "sequence metadata disagrees with operational state"
    } else if replay.state.journal_settled() != settled {
        "settlement metadata disagrees with operational state"
    } else {
        return Ok(OperationalState::Ready(Box::new(replay)));
    };
    // A complete current-format replay can prove a counter regressed,
    // including for reservations that never produced an observation.
    Ok(OperationalState::Unavailable {
        reason: JournalProblem::Damaged(reason),
        runtime_high_water: runtime_high_water.max(replay.state.runtime_id_high_water),
        next_sequence: JournalSequence(next_sequence.max(replay.next_sequence.0)),
    })
}

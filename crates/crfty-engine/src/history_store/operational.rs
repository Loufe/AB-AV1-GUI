use crfty_core::{
    AppState, DurableDelta, JOURNAL_SCHEMA_VERSION, JournalEnvelope, JournalReplay, Observation,
    UnixMillis, apply_durable_transition, compaction_quiescent, encode_record, encode_snapshot,
    replay,
};

use super::{
    HistoryStore, Result, StoreError,
    database::{Database, Value},
    mapping, number, store,
};

#[derive(Debug)]
pub enum OperationalState {
    Ready(Box<JournalReplay>),
    Unavailable {
        reason: String,
        runtime_high_water: u64,
    },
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
        if deltas.is_empty() {
            transaction.commit()?;
            self.operations = Some(previous);
            return Ok(());
        }
        let mut inserted = false;
        for delta in deltas {
            let sequence = previous.next_sequence;
            let next_sequence = sequence
                .0
                .checked_add(1)
                .ok_or_else(|| StoreError("operational sequence exhausted".to_owned()))?;
            let record = encode_record(&JournalEnvelope { sequence, delta })
                .map_err(|error| StoreError::context("encode operational transition", error))?;
            let recording = apply_durable_transition(&mut previous.state, delta, record_paths)
                .map_err(|reason| StoreError::context("invalid operational transition", reason))?;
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
                    packed,
                )?;
                inserted = true;
            }
            previous.next_sequence = crfty_core::JournalSequence(next_sequence);
            previous.valid_prefix_len = previous.valid_prefix_len.saturating_add(record_len);
            previous.delta_bytes = previous.delta_bytes.saturating_add(record_len);
        }
        if inserted {
            store::advance_revision(transaction.database)?;
        }
        transaction.database.execute(
            "UPDATE history_meta SET runtime_high_water=?, operation_next_sequence=? WHERE singleton=1",
            &[
                Value::Blob(number::unsigned(previous.state.runtime_id_high_water)),
                Value::Blob(number::unsigned(previous.next_sequence.0)),
            ],
        )?;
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
        let OperationalState::Ready(mut current) = (match prior {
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
        let record = encode_snapshot(
            env!("CARGO_PKG_VERSION"),
            at,
            current.next_sequence,
            &state.durable,
        )
        .map_err(|error| StoreError::context("encode operational snapshot", error))?;
        let verified = replay(&record);
        if let Some(corruption) = verified.corruption {
            return Err(StoreError::context(
                "validate operational snapshot",
                corruption.reason,
            ));
        }
        if verified.ignored_torn_tail
            || verified.next_sequence != current.next_sequence
            || verified.state != state.durable
        {
            return Err(StoreError(
                "operational snapshot changed the durable state".to_owned(),
            ));
        }
        let record_len = record.len();
        transaction.database.execute("INSERT INTO operational_snapshot(singleton,record) VALUES(1,?) ON CONFLICT(singleton) DO UPDATE SET record=excluded.record",&[Value::Blob(record)])?;
        transaction
            .database
            .execute("DELETE FROM operational_log", &[])?;
        before_commit();
        transaction.commit()?;
        current.state = state.durable;
        current.valid_prefix_len = record_len;
        current.delta_bytes = 0;
        self.operations = Some(current);
        Ok(())
    }
}

fn load(database: &Database) -> Result<OperationalState> {
    let high_water = store::metadata(database, "runtime_high_water")?;
    let next_sequence = store::metadata(database, "operation_next_sequence")?;
    let bytes = match read_records(database) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::error!(error = %error, "could not replay History operational rows");
            return Ok(OperationalState::Unavailable {
                reason: error.to_string(),
                runtime_high_water: high_water,
            });
        }
    };
    let replay = replay(&bytes);
    let reason = match &replay.corruption {
        Some(corruption) => Some(corruption.reason.clone()),
        None if replay.ignored_torn_tail => {
            Some("incomplete operational record in a committed SQL row".to_owned())
        }
        None if replay.state.runtime_id_high_water != high_water => {
            Some("runtime-ID metadata disagrees with operational state".to_owned())
        }
        None if replay.next_sequence.0 != next_sequence => {
            Some("sequence metadata disagrees with operational state".to_owned())
        }
        None => None,
    };
    Ok(match reason {
        Some(reason) => OperationalState::Unavailable {
            reason,
            runtime_high_water: high_water,
        },
        None => OperationalState::Ready(Box::new(replay)),
    })
}

fn read_records(database: &Database) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for row in database.query(
        "SELECT record FROM operational_snapshot WHERE singleton=1",
        &[],
    )? {
        let [Value::Blob(record)] = row.as_slice() else {
            return Err(StoreError("invalid operational snapshot row".to_owned()));
        };
        let json = record_body(record)?;
        if json
            .get("record")
            .and_then(|body| body.get("Snapshot"))
            .is_none()
        {
            return Err(StoreError(
                "operational snapshot row does not contain a snapshot".to_owned(),
            ));
        }
        bytes.extend_from_slice(record);
    }
    for row in database.query(
        "SELECT seq,record FROM operational_log ORDER BY seq ASC",
        &[],
    )? {
        let [Value::Blob(seq), Value::Blob(record)] = row.as_slice() else {
            return Err(StoreError("invalid operational log row".to_owned()));
        };
        let sequence = number::read_unsigned(seq)?;
        let json = record_body(record)?;
        let payload_sequence = json
            .get("record")
            .and_then(|body| body.get("Delta"))
            .and_then(|body| body.get("sequence"))
            .and_then(serde_json::Value::as_u64);
        if payload_sequence != Some(sequence) {
            return Err(StoreError(
                "operational row sequence disagrees with its payload".to_owned(),
            ));
        }
        bytes.extend_from_slice(record);
    }
    Ok(bytes)
}

// SQL row boundaries are authoritative: concatenation must not repair a
// partial row or admit several records as one committed transition.
fn record_body(record: &[u8]) -> Result<serde_json::Value> {
    let line = record
        .strip_suffix(b"\n")
        .filter(|line| !line.contains(&b'\n'))
        .ok_or_else(|| StoreError("operational row must contain one complete record".to_owned()))?;
    let json: serde_json::Value = serde_json::from_slice(line)
        .map_err(|error| StoreError::context("decode operational row identity", error))?;
    let version = json
        .get("schema_version")
        .and_then(serde_json::Value::as_u64)
        .and_then(|version| u32::try_from(version).ok())
        .ok_or_else(|| StoreError("invalid operational record schema".to_owned()))?;
    if version != JOURNAL_SCHEMA_VERSION {
        return Err(StoreError(format!("unsupported journal schema {version}")));
    }
    Ok(json)
}

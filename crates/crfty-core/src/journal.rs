use std::borrow::Borrow;

use serde::{Deserialize, Serialize};

use crate::{
    AppState, ContentKey, DurableDelta, DurableState, JournalSequence, QueueItemState, RunStage,
    SessionState, UnixMillis, Verdict,
    media::validate_media_size,
    observation::checked_terminal_observation,
    state::runtime_pair_matches,
    transition::{
        fold_durable_transition, validate_remote_outcome, validate_reservation,
        validate_terminal_evidence,
    },
};

pub const JOURNAL_SCHEMA_VERSION: u32 = 37;

/// Compaction fires at an idle writer barrier when the journal is both large
/// in absolute terms and dominated by dead upserts. The floor keeps
/// healthy small journals untouched; the ratio mirrors Redis AOF's
/// grown-relative-to-live-state rewrite trigger.
pub const COMPACTION_IDLE_MIN_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const COMPACTION_IDLE_MIN_RATIO: u64 = 4;
/// Hard ceiling: bounds startup replay cost even when the live state itself is
/// large enough that the ratio rule never trips.
pub(crate) const COMPACTION_HARD_LIMIT_BYTES: u64 = 256 * 1024 * 1024;

#[must_use]
pub fn compaction_due(journal_bytes: u64, live_state_bytes: u64) -> bool {
    if journal_bytes >= COMPACTION_HARD_LIMIT_BYTES {
        return true;
    }
    journal_bytes >= COMPACTION_IDLE_MIN_JOURNAL_BYTES
        && journal_bytes >= live_state_bytes.saturating_mul(COMPACTION_IDLE_MIN_RATIO)
}

/// Compaction is a writer barrier, never an interruption: it runs only while
/// no session is active and no queue item holds a reservation or claim:
/// a conversion already running is never interrupted.
#[must_use]
pub fn compaction_quiescent(state: &AppState) -> bool {
    state.session == SessionState::Idle
        && state.durable.queue.iter().all(|item| {
            matches!(
                item.state,
                QueueItemState::Queued | QueueItemState::Finished(_)
            )
        })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEnvelope<Delta = DurableDelta> {
    pub sequence: JournalSequence,
    pub delta: Delta,
}

/// The folded state a compaction wrote as the new journal's head line,
/// stamped so the surviving file records which schema and application
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct JournalSnapshot {
    pub app_version: String,
    pub compacted_at: UnixMillis,
    /// The sequence the first delta record after this snapshot must carry;
    /// numbering continues across compactions so recovery identity never resets.
    pub base_sequence: JournalSequence,
    pub state: DurableState,
}

/// One journal line, decoded after [`JournalLineVersion`] has already
/// verified the schema version at line level.
#[derive(Debug, Deserialize)]
struct JournalLine {
    record: JournalRecord,
}

/// First-stage decode: only the version, ignoring the record body. A line
/// from a different schema version has an unknown record shape, so the
/// version must be readable without decoding the record — that is what turns
/// a future format change into "unsupported journal schema" rather than a
/// parse error.
#[derive(Debug, Deserialize)]
struct JournalLineVersion {
    schema_version: u32,
}

#[derive(Debug, Deserialize)]
enum JournalRecord {
    Snapshot(Box<JournalSnapshot>),
    Delta(JournalEnvelope),
}

/// Borrowing mirror of [`JournalLine`]/[`JournalRecord`] so encoding never
/// clones the folded state. Variant names must match the owned decoder.
#[derive(Serialize)]
struct JournalLineRef<'a> {
    schema_version: u32,
    record: JournalRecordRef<'a>,
}

#[derive(Serialize)]
enum JournalRecordRef<'a> {
    Snapshot(JournalSnapshotRef<'a>),
    Delta(JournalEnvelope<&'a DurableDelta>),
}

/// Field-borrowing mirror of [`JournalSnapshot`] so compaction serializes the
/// live folded state without cloning it.
#[derive(Serialize)]
struct JournalSnapshotRef<'a> {
    app_version: &'a str,
    compacted_at: UnixMillis,
    base_sequence: JournalSequence,
    state: &'a DurableState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalCorruption {
    pub offset: usize,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalReplay {
    pub state: DurableState,
    pub next_sequence: JournalSequence,
    pub corruption: Option<JournalCorruption>,
    pub ignored_torn_tail: bool,
    /// Encoded bytes consumed while folding records into `state`.
    pub valid_prefix_len: usize,
    pub delta_bytes: usize,
}

pub fn encode_record(
    envelope: &JournalEnvelope<impl Borrow<DurableDelta>>,
) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&JournalLineRef {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record: JournalRecordRef::Delta(JournalEnvelope {
            sequence: envelope.sequence,
            delta: envelope.delta.borrow(),
        }),
    })
}

/// Encode the head line of a compacted journal. Sequence numbering continues:
/// the first delta record appended after this snapshot must carry
/// `base_sequence`.
pub fn encode_snapshot(
    app_version: &str,
    compacted_at: UnixMillis,
    base_sequence: JournalSequence,
    state: &DurableState,
) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&JournalLineRef {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record: JournalRecordRef::Snapshot(JournalSnapshotRef {
            app_version,
            compacted_at,
            base_sequence,
            state,
        }),
    })
}

fn encode_line(line: &JournalLineRef<'_>) -> Result<Vec<u8>, serde_json::Error> {
    let mut encoded = serde_json::to_vec(line)?;
    encoded.push(b'\n');
    Ok(encoded)
}

#[must_use]
pub fn replay(bytes: &[u8]) -> JournalReplay {
    let mut replay = JournalReplay::empty();
    for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !segment.ends_with(b"\n") {
            replay.ignored_torn_tail = true;
            break;
        }
        if let Err(reason) = replay.push(segment, None) {
            replay.corruption = Some(JournalCorruption {
                offset: replay.valid_prefix_len,
                reason,
            });
            break;
        }
    }
    replay
}

/// A committed row must contain one complete record matching its storage key.
/// Byte streams alone may end with an incomplete final line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JournalRow {
    Snapshot,
    Delta(JournalSequence),
}

impl JournalReplay {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            state: DurableState::default(),
            next_sequence: JournalSequence(0),
            corruption: None,
            ignored_torn_tail: false,
            valid_prefix_len: 0,
            delta_bytes: 0,
        }
    }

    pub fn push_row(&mut self, key: JournalRow, bytes: &[u8]) -> Result<(), String> {
        if self.corruption.is_some() || self.ignored_torn_tail {
            return Err("cannot continue an incomplete journal".to_owned());
        }
        self.push(bytes, Some(key))
    }

    fn push(&mut self, segment: &[u8], key: Option<JournalRow>) -> Result<(), String> {
        let line = segment
            .strip_suffix(b"\n")
            .filter(|line| !line.contains(&b'\n'))
            .ok_or("operational row must contain one complete record")?;
        if line.is_empty() {
            return Err("empty journal record".to_owned());
        }
        let invalid = |error| format!("invalid journal record: {error}");
        let probe: JournalLineVersion = serde_json::from_slice(line).map_err(invalid)?;
        if probe.schema_version != JOURNAL_SCHEMA_VERSION {
            return Err(format!(
                "unsupported journal schema {}",
                probe.schema_version
            ));
        }
        let parsed: JournalLine = serde_json::from_slice(line).map_err(invalid)?;
        match parsed.record {
            JournalRecord::Snapshot(snapshot) => {
                if matches!(key, Some(JournalRow::Delta(_))) {
                    return Err("operational log row contains a snapshot".to_owned());
                }
                if self.valid_prefix_len != 0 {
                    return Err("snapshot record after journal head".to_owned());
                }
                validate_snapshot(&snapshot.state)?;
                self.state = snapshot.state;
                self.next_sequence = snapshot.base_sequence;
            }
            JournalRecord::Delta(envelope) => {
                if key.is_some_and(|row| row != JournalRow::Delta(envelope.sequence)) {
                    return Err("operational row key disagrees with its payload".to_owned());
                }
                if envelope.sequence != self.next_sequence {
                    return Err(format!(
                        "expected journal sequence {}, found {}",
                        self.next_sequence.0, envelope.sequence.0
                    ));
                }
                let next = self
                    .next_sequence
                    .0
                    .checked_add(1)
                    .ok_or("journal sequence overflow")?;
                fold_durable_transition(&mut self.state, &envelope.delta)
                    .map_err(|reason| format!("invalid durable transition: {reason}"))?;
                self.next_sequence = JournalSequence(next);
                self.delta_bytes = self.delta_bytes.saturating_add(segment.len());
            }
        }
        self.valid_prefix_len = self.valid_prefix_len.saturating_add(segment.len());
        Ok(())
    }
}

fn validate_snapshot(state: &DurableState) -> Result<(), &'static str> {
    state.validate_runtime_ids()?;
    validate_retained_queue(state)?;
    for id in &state.remote_holds {
        let run = state
            .conversion_runs
            .get(id)
            .ok_or("remote hold has no run")?;
        if !run.spec.slot.is_remote() || state.held_source(&run.spec).is_some() {
            return Err("remote hold has no exclusive remote source");
        }
        if let Some(outcome) = run.outcome() {
            validate_remote_outcome(state, *id, outcome)?;
        }
    }
    for (path, binding) in &state.paths {
        binding.validate(path)?;
        let record = state
            .records
            .get(&binding.content_key)
            .ok_or("snapshot path has no media record")?;
        validate_media_size(binding.identity.size, record.metadata.size_bytes)?;
    }
    for (run_id, run) in &state.conversion_runs {
        run.spec.validate_prepared(*run_id)?;
        if let Some(source) = &run.spec.source {
            let record = state
                .records
                .get(&source.facts.content_key)
                .ok_or("snapshot run has no media record")?;
            validate_media_size(source.identity.size, record.metadata.size_bytes)?;
        }
        match &run.analysis {
            Some(result) => run.validate_analysis(result)?,
            None if run.spec.action.selected_analysis().is_none() => {}
            None => return Err("snapshot run lost its selected analysis"),
        }
        let output = state.outputs.get(run_id);
        if let Some(outcome) = run.outcome() {
            validate_terminal_evidence(run, output, outcome)?;
            checked_terminal_observation(state, run)?;
        }
    }
    for (run_id, output) in &state.outputs {
        let run = state
            .conversion_runs
            .get(run_id)
            .ok_or("snapshot output has no run")?;
        if state.remote_holds.contains(run_id)
            && matches!(
                output.state,
                crate::OutputState::Ready { .. } | crate::OutputState::Committed { .. }
            )
        {
            return Err("snapshot has publishable output before remote settlement");
        }
        output.validate_run(run)?;
        output.validate_retained_state()?;
    }
    for (key, record) in &state.records {
        if key.0.is_empty() || record.metadata.size_bytes == 0 {
            return Err("snapshot media identity is incomplete");
        }
        record.metadata.validate_complete()?;
        for (profile, targets) in &record.analyses {
            for (target, analysis) in targets {
                if &analysis.profile != profile || analysis.successful_target != *target {
                    return Err("snapshot analysis does not match its index");
                }
                analysis.validate_consistent()?;
            }
        }
        if let Some(verdict) = &record.verdict {
            validate_verdict(state, key, verdict)?;
        }
    }
    Ok(())
}

fn validate_retained_queue(state: &DurableState) -> Result<(), &'static str> {
    let mut dispatch_closed = false;
    let mut previous_run = None;
    let mut assignments: Vec<&crate::JobSpec> = Vec::new();
    for (index, item) in state.queue.iter().enumerate() {
        item.parameters.validate()?;
        let (claim_id, run_id, started) = match item.state {
            QueueItemState::Queued => {
                dispatch_closed = true;
                continue;
            }
            _ if dispatch_closed => {
                return Err("snapshot queue has work after its dispatch boundary");
            }
            QueueItemState::Finished(_) => continue,
            QueueItemState::Reserved {
                claim_id,
                run_id,
                pending_index,
            } => {
                if pending_index >= state.queue.len() - index {
                    return Err("snapshot reservation lies outside the pending queue");
                }
                (claim_id, run_id, None)
            }
            QueueItemState::Claimed { claim_id, run_id } => (claim_id, run_id, Some(false)),
            QueueItemState::Running { claim_id, run_id } => (claim_id, run_id, Some(true)),
        };
        if previous_run.is_some_and(|previous| run_id <= previous)
            || !runtime_pair_matches(claim_id, run_id)
        {
            return Err("snapshot queue has inconsistent active identities");
        }
        previous_run = Some(run_id);
        match started {
            None => {
                if run_id.0 != state.runtime_id_high_water {
                    return Err("snapshot reservation is not the latest allocation");
                }
                validate_reservation(state, item.id, claim_id, run_id)?;
                dispatch_closed = true;
            }
            Some(started) => {
                let run = state
                    .conversion_runs
                    .get(&run_id)
                    .ok_or("snapshot claim has no run")?;
                if item.last_run != Some(run_id)
                    || !run.spec.matches_queue_item(item)
                    || run.spec.claim_id != claim_id
                    || !matches!(
                        (started, &run.stage),
                        (false, RunStage::Claimed) | (true, RunStage::Running { .. })
                    )
                {
                    return Err("snapshot active run disagrees with its queue item");
                }
                if state.held_source(&run.spec).is_some() {
                    return Err("snapshot assignment conflicts with an unsettled remote process");
                }
                for other in &assignments {
                    run.spec.validate_distinct_assignment(other)?;
                }
                assignments.push(&run.spec);
            }
        }
    }
    for (run_id, run) in &state.conversion_runs {
        if run.finished().is_none()
            && !state.queue.iter().any(|item| {
                matches!(item.state,
                    QueueItemState::Claimed { run_id: active, .. }
                    | QueueItemState::Running { run_id: active, .. } if active == *run_id)
            })
        {
            return Err("snapshot unfinished run has no active queue item");
        }
    }
    Ok(())
}

fn validate_verdict(
    state: &DurableState,
    key: &ContentKey,
    verdict: &Verdict,
) -> Result<(), &'static str> {
    if state
        .conversion_runs
        .get(&verdict.source_run)
        .is_none_or(|run| {
            run.spec.content_key() != Some(key)
                || run.verdict(state.outputs.get(&verdict.source_run)).as_ref() != Some(verdict)
        })
    {
        return Err("verdict disagrees with its source run");
    }
    Ok(())
}

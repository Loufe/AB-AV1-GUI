use serde::{Deserialize, Serialize};

use crate::{
    AppState, ContentKey, ConversionRun, DurableDelta, DurableState, JournalSequence,
    NativeObservation, NativeRecording, QueueItemState, SessionState, UnixMillis, Verdict, fold,
    media::validate_media_size, observation::checked_terminal_observation,
    output::validate_output_delta, state::runtime_pair_matches,
};

pub const JOURNAL_SCHEMA_VERSION: u32 = 30;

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
pub struct JournalEnvelope<Deltas = Vec<DurableDelta>> {
    pub sequence: JournalSequence,
    pub deltas: Deltas,
}

pub struct DurableBatch {
    pub state: DurableState,
    pub recordings: Vec<NativeRecording>,
}

/// Recordings are captured after their terminal fold, before later deltas can
/// change related facts. A rejected batch leaves the caller's state intact.
pub fn apply_durable_batch(
    before: &DurableState,
    deltas: &[DurableDelta],
    capture_paths: bool,
) -> Result<DurableBatch, &'static str> {
    let mut recordings = Vec::new();
    let state = fold_batch(before, deltas, |state, run, observation| {
        recordings.push(NativeRecording::from_terminal(
            state,
            run,
            observation,
            capture_paths,
        ));
    })?;
    Ok(DurableBatch { state, recordings })
}

pub(crate) fn fold_durable_batch(
    before: &DurableState,
    deltas: &[DurableDelta],
) -> Result<DurableState, &'static str> {
    fold_batch(before, deltas, |_, _, _| {})
}

fn fold_batch(
    before: &DurableState,
    deltas: &[DurableDelta],
    mut record: impl FnMut(&DurableState, &ConversionRun, NativeObservation),
) -> Result<DurableState, &'static str> {
    let mut state = before.clone();
    for delta in deltas {
        validate_durable_delta(&state, delta)?;
        fold(&mut state, delta);
        // A validated reservation-only terminal has no prepared run.
        if let DurableDelta::ItemFinished { run_id, .. } = delta
            && let Some(run) = state.conversion_runs.get(run_id)
            && let Some(observation) = checked_terminal_observation(&state, run)?
        {
            record(&state, run, observation);
        }
    }
    Ok(state)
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
    Deltas(JournalEnvelope),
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
    Deltas(JournalEnvelope<&'a [DurableDelta]>),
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
    envelope: &JournalEnvelope<impl AsRef<[DurableDelta]>>,
) -> Result<Vec<u8>, serde_json::Error> {
    encode_line(&JournalLineRef {
        schema_version: JOURNAL_SCHEMA_VERSION,
        record: JournalRecordRef::Deltas(JournalEnvelope {
            sequence: envelope.sequence,
            deltas: envelope.deltas.as_ref(),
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
    let mut state = DurableState::default();
    let mut expected = 0_u64;
    let mut offset = 0_usize;
    let mut snapshot_bytes = 0;
    let mut corruption: Option<String> = None;
    let mut ignored_torn_tail = false;

    for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
        let complete = segment.last() == Some(&b'\n');
        if !complete {
            ignored_torn_tail = true;
            break;
        }
        let line = segment.strip_suffix(b"\n").unwrap_or(segment);
        if line.is_empty() {
            corruption = Some("empty journal record".to_owned());
            break;
        }
        match serde_json::from_slice::<JournalLineVersion>(line) {
            Ok(probe) if probe.schema_version != JOURNAL_SCHEMA_VERSION => {
                corruption = Some(format!(
                    "unsupported journal schema {}",
                    probe.schema_version
                ));
                break;
            }
            Ok(_current) => {}
            Err(error) => {
                corruption = Some(format!("invalid journal record: {error}"));
                break;
            }
        }
        let parsed = match serde_json::from_slice::<JournalLine>(line) {
            Ok(parsed) => parsed,
            Err(error) => {
                corruption = Some(format!("invalid journal record: {error}"));
                break;
            }
        };
        match parsed.record {
            JournalRecord::Snapshot(snapshot) => {
                // A snapshot is only ever written as the head of a freshly
                // compacted journal; one appearing later means the file was
                // spliced or overwritten mid-stream.
                if offset != 0 {
                    corruption = Some("snapshot record after journal head".to_owned());
                    break;
                }
                if let Err(reason) = validate_snapshot(&snapshot.state) {
                    corruption = Some(reason.to_owned());
                    break;
                }
                state = snapshot.state;
                expected = snapshot.base_sequence.0;
                snapshot_bytes = segment.len();
            }
            JournalRecord::Deltas(envelope) => {
                if envelope.sequence != JournalSequence(expected) {
                    corruption = Some(format!(
                        "expected journal sequence {expected}, found {}",
                        envelope.sequence.0
                    ));
                    break;
                }
                if envelope.deltas.is_empty() {
                    corruption = Some("empty journal batch".to_owned());
                    break;
                }
                let advanced = match fold_durable_batch(&state, &envelope.deltas) {
                    Ok(advanced) => advanced,
                    Err(reason) => {
                        corruption = Some(format!("invalid durable transition: {reason}"));
                        break;
                    }
                };
                expected = match expected.checked_add(1) {
                    Some(next) => next,
                    None => {
                        corruption = Some("journal sequence overflow".to_owned());
                        break;
                    }
                };
                state = advanced;
            }
        }
        offset += segment.len();
    }

    let corruption = corruption.map(|reason| JournalCorruption { offset, reason });

    JournalReplay {
        state,
        next_sequence: JournalSequence(expected),
        corruption,
        ignored_torn_tail,
        valid_prefix_len: offset,
        delta_bytes: offset.saturating_sub(snapshot_bytes),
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
        if let Some(outcome) = &run.outcome {
            crate::reducer::validate_remote_outcome(state, *id, outcome)?;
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
        match (&run.analysis, run.search_assessment) {
            (Some(result), Some(assessment)) => run.validate_analysis(result, assessment)?,
            (None, None) if run.spec.action.selected_analysis().is_none() => {}
            _ => return Err("snapshot run has inconsistent analysis evidence"),
        }
        if run.outcome.is_some() != run.finished_at.is_some() {
            return Err("snapshot run has inconsistent terminal timing");
        }
        let output = state.outputs.get(run_id);
        let expected_content_key = match run.outcome {
            Some(crate::ItemOutcome::Converted(_) | crate::ItemOutcome::Remuxed(_)) => output
                .and_then(crate::OutputTransaction::settled_identity)
                .map(|identity| &identity.content_key),
            _ => None,
        };
        if run.output_content_key.as_ref() != expected_content_key {
            return Err("snapshot run output key disagrees with its settlement");
        }
        if let Some(outcome) = &run.outcome {
            crate::reducer::validate_terminal_evidence(run, output, outcome)?;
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
    for item in &state.queue {
        item.output_target.validate()?;
        let (claim_id, run_id, started) = match item.state {
            QueueItemState::Queued => {
                dispatch_closed = true;
                continue;
            }
            _ if dispatch_closed => {
                return Err("snapshot queue has work after its dispatch boundary");
            }
            QueueItemState::Finished(_) => continue,
            QueueItemState::Reserved { claim_id, run_id } => (claim_id, run_id, None),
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
                crate::reducer::validate_reservation(state, item.id, claim_id, run_id)?;
                dispatch_closed = true;
            }
            Some(started) => {
                let run = state
                    .conversion_runs
                    .get(&run_id)
                    .ok_or("snapshot claim has no run")?;
                if !run.spec.matches_queue_item(item)
                    || run.spec.claim_id != claim_id
                    || run.outcome.is_some()
                    || started != run.started_at.is_some()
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
        if run.outcome.is_none()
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
            run.spec.content_key() != Some(key) || run.verdict().as_ref() != Some(verdict)
        })
    {
        return Err("verdict disagrees with its source run");
    }
    Ok(())
}

fn validate_durable_delta(state: &DurableState, delta: &DurableDelta) -> Result<(), &'static str> {
    match delta {
        DurableDelta::QueueAdded { items } => {
            if items.is_empty() {
                return Err("queue addition is empty");
            }
            let mut high_water = state.queue_item_id_high_water;
            for item in items {
                if item.id != crate::QueueItemId::next_after(high_water)? {
                    return Err("queue item id is not the next allocation");
                }
                if !matches!(item.state, QueueItemState::Queued) {
                    return Err("new queue item is not queued");
                }
                item.output_target.validate()?;
                high_water = item.id.0;
            }
        }
        DurableDelta::QueueItemsRemoved { item_ids } => {
            if item_ids.is_empty() {
                return Err("queue removal set is empty");
            }
            let distinct = item_ids
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>();
            if distinct.len() != item_ids.len() {
                return Err("queue removal set contains duplicate ids");
            }
            for item_id in item_ids {
                let removable = state.queue.iter().any(|item| {
                    item.id == *item_id
                        && matches!(
                            item.state,
                            QueueItemState::Queued | QueueItemState::Finished(_)
                        )
                });
                if !removable {
                    return Err("removed queue item does not exist or is active");
                }
            }
        }
        DurableDelta::QueueReordered { pending_order } => {
            crate::state::validate_pending_order(&state.queue, pending_order)?;
        }
        DurableDelta::QueueRetried {
            item_id,
            output_target,
            ..
        } => {
            let finished = state.queue.iter().any(|item| {
                item.id == *item_id && matches!(item.state, QueueItemState::Finished(_))
            });
            if !finished {
                return Err("retried item does not exist or is not finished");
            }
            output_target.validate()?;
        }
        DurableDelta::QueueEdited {
            item_id,
            output_target,
            ..
        } => {
            let queued = state
                .queue
                .iter()
                .any(|item| item.id == *item_id && matches!(item.state, QueueItemState::Queued));
            if !queued {
                return Err("edited item does not exist or is not queued");
            }
            output_target.validate()?;
        }
        DurableDelta::ItemReserved { job } => {
            if (job.claim_id, job.run_id) != state.next_runtime_ids()? {
                return Err("reservation does not use the next runtime identity pair");
            }
            let matches_item = state.next_reservable()?.is_some_and(|item| {
                item.id == job.item_id
                    && item.input == job.input
                    && item.operation == job.operation
                    && item.intent == job.intent
                    && item.output_target == job.output_target
            });
            if !matches_item {
                return Err("reservation does not match an available queue item");
            }
        }
        DurableDelta::MediaObserved { observation } => {
            observation.validate()?;
            if let Some(previous) = state.records.get(&observation.binding.content_key) {
                validate_media_size(
                    previous.metadata.size_bytes,
                    observation.metadata.size_bytes,
                )?;
            }
        }
        DurableDelta::RemoteSettled { run_id } => {
            if !state.remote_holds.contains(run_id) {
                return Err("no remote process awaiting settlement for this run");
            }
        }
        DurableDelta::ItemPrepared { spec } => {
            if state.held_source(spec).is_some() {
                return Err("assignment conflicts with an unsettled remote process");
            }
            spec.validate_prepared(spec.run_id)?;
            for id in state.active_run_ids() {
                if let Some(run) = state.conversion_runs.get(&id) {
                    spec.validate_distinct_assignment(&run.spec)?;
                }
            }
            let matches_item = state.queue.iter().any(|item| {
                spec.matches_queue_item(item)
                    && matches!(
                        item.state,
                        QueueItemState::Reserved {
                            claim_id,
                            run_id,
                        } if claim_id == spec.claim_id && run_id == spec.run_id
                    )
            });
            let record = spec.content_key().and_then(|key| state.records.get(key));
            let source_matches = match (&spec.source, record) {
                (Some(source), Some(record)) => {
                    source.facts
                        == crate::SourceFacts::from_media(
                            source.facts.content_key.clone(),
                            &record.metadata,
                        )
                        && state.paths.get(&source.path_hash).is_some_and(|binding| {
                            binding.identity == source.identity
                                && binding.content_key == source.facts.content_key
                        })
                }
                (None, None) => true,
                _ => false,
            };
            let expected_action = crate::select_job_action(
                record.map(|known| &known.metadata),
                record,
                spec.operation,
                spec.intent,
                &spec.execution,
            );
            if !matches_item
                || !source_matches
                || spec.action != expected_action
                || state.conversion_runs.contains_key(&spec.run_id)
            {
                return Err("prepared job does not match its reservation or media record");
            }
        }
        DurableDelta::ItemRunning {
            item_id,
            claim_id,
            run_id,
            ..
        } => {
            crate::reducer::validate_started(state, *item_id, *claim_id, *run_id)?;
        }
        DurableDelta::AnalysisRecorded {
            at: _,
            run_id,
            result,
            assessment,
        } => {
            let Some(run) = state.conversion_runs.get(run_id) else {
                return Err("analysis references a missing run");
            };
            crate::reducer::validate_analysis_recorded(
                state,
                run.spec.item_id,
                run.spec.claim_id,
                *run_id,
                result,
                *assessment,
            )?;
        }
        DurableDelta::ReservationReleased {
            item_id,
            claim_id,
            run_id,
        } => {
            crate::reducer::validate_reservation(state, *item_id, *claim_id, *run_id)?;
        }
        DurableDelta::ItemFinished {
            item_id,
            claim_id,
            run_id,
            outcome,
            ..
        } => {
            let reserved = state.queue.iter().any(|item| {
                item.id == *item_id
                    && matches!(
                        item.state,
                        QueueItemState::Reserved {
                            claim_id: current_claim,
                            run_id: current_run,
                        } if current_claim == *claim_id && current_run == *run_id
                    )
            });
            if reserved {
                crate::reducer::validate_reservation(state, *item_id, *claim_id, *run_id)?;
                crate::reducer::validate_reservation_outcome(outcome)?;
                return Ok(());
            }
            crate::reducer::validate_prepared_terminal(
                state, *item_id, *claim_id, *run_id, outcome,
            )?;
        }
        DurableDelta::Output(output) => {
            validate_output_delta(state, output)?;
        }
    }
    Ok(())
}

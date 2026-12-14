//! Checked durable transitions. Live application, the History store, and
//! journal replay all fold deltas through this one gate, so the three
//! boundaries accept exactly the same transitions.

use crate::{
    AnalysisResult, ClaimId, ConversionRun, DurableDelta, DurableState, ItemOutcome, JobAction,
    MeasuredSizes, NativeObservation, NativeRecording, PhaseSpan, QueueItemId, QueueItemState,
    RunId, UnixMillis, fold, media::validate_media_size, observation::checked_terminal_observation,
    output::validate_output_delta,
};

/// Recordings are captured after their terminal fold, before later deltas can
/// change related facts. A rejected batch leaves `state` unchanged.
pub fn apply_durable_batch(
    state: &mut DurableState,
    deltas: &[DurableDelta],
    capture_paths: bool,
) -> Result<Vec<NativeRecording>, &'static str> {
    let mut recordings = Vec::new();
    fold_batch(state, deltas, |state, run, observation| {
        recordings.push(NativeRecording::from_terminal(
            state,
            run,
            observation,
            capture_paths,
        ));
    })?;
    Ok(recordings)
}

pub(crate) fn fold_durable_batch(
    state: &mut DurableState,
    deltas: &[DurableDelta],
) -> Result<(), &'static str> {
    fold_batch(state, deltas, |_, _, _| {})
}

/// Every check on a delta runs before it folds, so a lone delta folds in
/// place. Each later delta validates against the state its predecessors
/// left, so a longer batch stages on a copy to stay all-or-nothing.
fn fold_batch(
    state: &mut DurableState,
    deltas: &[DurableDelta],
    mut record: impl FnMut(&DurableState, &ConversionRun, NativeObservation),
) -> Result<(), &'static str> {
    if let [delta] = deltas {
        return fold_checked(state, delta, &mut record);
    }
    let mut staged = state.clone();
    for delta in deltas {
        fold_checked(&mut staged, delta, &mut record)?;
    }
    *state = staged;
    Ok(())
}

fn fold_checked(
    state: &mut DurableState,
    delta: &DurableDelta,
    record: &mut impl FnMut(&DurableState, &ConversionRun, NativeObservation),
) -> Result<(), &'static str> {
    validate_durable_delta(state, delta)?;
    let observation = match delta {
        DurableDelta::ItemFinished {
            run_id,
            outcome,
            at,
            phase_spans,
            ..
        } => finished_observation(state, *run_id, outcome, *at, phase_spans)?,
        _ => None,
    };
    fold(state, delta);
    if let Some(observation) = observation
        && let Some(run) = state.conversion_runs.get(&observation.run_id)
    {
        record(state, run, observation);
    }
    Ok(())
}

/// The observation a prepared run's terminal reports, checked against the
/// run as the fold will leave it. A reservation-only terminal has no run.
fn finished_observation(
    state: &DurableState,
    run_id: RunId,
    outcome: &ItemOutcome,
    at: UnixMillis,
    phase_spans: &[PhaseSpan],
) -> Result<Option<NativeObservation>, &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Ok(None);
    };
    let mut finished = run.clone();
    finished.finish(state.outputs.get(&run_id), outcome, at, phase_spans);
    checked_terminal_observation(state, &finished)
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
            if state.next_reservation()?.as_ref() != Some(job.as_ref()) {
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
            validate_started(state, *item_id, *claim_id, *run_id)?;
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
            validate_analysis_recorded(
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
            validate_reservation(state, *item_id, *claim_id, *run_id)?;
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
                validate_reservation(state, *item_id, *claim_id, *run_id)?;
                validate_reservation_outcome(outcome)?;
                return Ok(());
            }
            validate_prepared_terminal(state, *item_id, *claim_id, *run_id, outcome)?;
        }
        DurableDelta::Output(output) => {
            validate_output_delta(state, output)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_terminal_evidence(
    run: &ConversionRun,
    output: Option<&crate::OutputTransaction>,
    outcome: &ItemOutcome,
) -> Result<(), &'static str> {
    if output.is_some_and(|transaction| !transaction.is_settled()) {
        return Err("output transaction is not settled");
    }
    if let Some(crate::OutputState::Retained { artifact }) =
        output.map(|transaction| &transaction.state)
        && !matches!(outcome, ItemOutcome::Failed(facts)
            if facts.kind == crate::FailureKind::SourceConflict { assessment: artifact.assessment })
    {
        return Err("retained output requires the matching source-conflict outcome");
    }
    match outcome {
        ItemOutcome::Analyzed => {
            if !matches!(run.spec.action, JobAction::Analyze { .. })
                || run.analysis.is_none()
                || output.is_some()
            {
                return Err("analyzed outcome is incompatible with the run state");
            }
        }
        ItemOutcome::Converted(_) => {
            if !matches!(run.spec.action, JobAction::Encode { .. }) || run.analysis.is_none() {
                return Err("converted outcome requires a converted run with durable analysis");
            }
            validate_completion(run, output, outcome.live_sizes())?;
        }
        ItemOutcome::Remuxed(_) => {
            if !matches!(run.spec.action, JobAction::Remux) || run.analysis.is_some() {
                return Err("remuxed outcome requires a remux run without analysis");
            }
            validate_completion(run, output, outcome.live_sizes())?;
        }
        ItemOutcome::NotWorthwhile {
            attempts,
            assessment,
        } => {
            if *assessment != crate::SourceAssessment::Matched || run.spec.source.is_none() {
                return Err("not-worthwhile outcome requires a matching source assessment");
            }
            if run.analysis.is_some() || output.is_some() {
                return Err("not-worthwhile outcome cannot retain analysis or output state");
            }
            let execution = &run.spec.execution;
            if attempts.is_empty()
                || attempts.iter().any(|attempt| {
                    attempt.target > execution.requested_target
                        || attempt.target < execution.fallback_floor
                        || attempt
                            .last_measurement
                            .as_ref()
                            .is_some_and(|measurement| {
                                measurement.validate(execution.profile.metric).is_err()
                            })
                })
            {
                return Err("not-worthwhile attempts are inconsistent with the claimed job");
            }
        }
        ItemOutcome::Skipped { reason } => match reason {
            crate::SkipReason::LowResolution { .. }
            | crate::SkipReason::AlreadyAv1Matroska
            | crate::SkipReason::NotWorthwhile { .. }
            | crate::SkipReason::ProbableDuplicate { .. } => {
                if !matches!(&run.spec.action, JobAction::Skip { reason: expected } if expected == reason)
                    || run.analysis.is_some()
                    || output.is_some()
                {
                    return Err("policy skip does not match the prepared job");
                }
            }
            crate::SkipReason::OutputExists => {
                if !run.spec.action.produces_output() || output.is_some() {
                    return Err("output-exists skip is incompatible with the run state");
                }
            }
            crate::SkipReason::AlreadyConverted { .. }
            | crate::SkipReason::AlreadyQueued
            | crate::SkipReason::PathNotPersistable => {
                return Err("enqueue-time skip reasons are never terminal outcomes");
            }
        },
        ItemOutcome::Failed(facts) => {
            if matches!(facts.kind, crate::FailureKind::RemoteUnsettled { .. }) {
                return Err("a remote hold blocks preparation before a run exists");
            }
            facts.validate()?;
            if facts.unqualified_search.is_some() && (run.analysis.is_some() || output.is_some()) {
                return Err(
                    "unqualified search cannot follow a qualified search or started output",
                );
            }
            if matches!(facts.kind, crate::FailureKind::OutputConflict)
                && !output.is_some_and(|transaction| {
                    matches!(transaction.state, crate::OutputState::Conflict { .. })
                })
            {
                return Err("output-conflict failure requires a conflicted output transaction");
            }
        }
        ItemOutcome::Stopped | ItemOutcome::Incomplete => {
            if output.is_some_and(|transaction| {
                !matches!(transaction.state, crate::OutputState::Abandoned)
            }) {
                return Err("interrupted outcome requires absent or abandoned output");
            }
        }
    }
    Ok(())
}

fn validate_completion(
    run: &ConversionRun,
    output: Option<&crate::OutputTransaction>,
    sizes: Option<MeasuredSizes>,
) -> Result<(), &'static str> {
    if run.started_at.is_none() {
        return Err("successful outcome requires a started run");
    }
    let transaction = output.ok_or("successful outcome requires a settled output")?;
    let artifact = transaction
        .settled_identity()
        .ok_or("successful outcome requires a settled output")?;
    if sizes.is_some_and(|sizes| {
        sizes.input != transaction.input_identity.size || sizes.output != artifact.destructive.size
    }) {
        return Err("completion measurements disagree with the settled output");
    }
    Ok(())
}

fn validate_started(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> Result<(), &'static str> {
    let matches_claim = state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(
                item.state,
                QueueItemState::Claimed {
                    claim_id: current_claim,
                    run_id: current_run,
                } if current_claim == claim_id && current_run == run_id
            )
    });
    let matches_run = state.conversion_runs.get(&run_id).is_some_and(|run| {
        run.spec.run_id == run_id
            && run.spec.item_id == item_id
            && run.spec.claim_id == claim_id
            && run.outcome.is_none()
            && run.started_at.is_none()
    });
    if !matches_claim || !matches_run {
        return Err("running transition has a stale claim");
    }
    Ok(())
}

pub(crate) fn validate_analysis_recorded(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    result: &AnalysisResult,
    assessment: crate::SourceAssessment,
) -> Result<(), &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("analysis references a missing run");
    };
    if !prepared_claim_is_active(state, item_id, claim_id, run_id)
        || run.spec.item_id != item_id
        || run.spec.claim_id != claim_id
        || run.spec.run_id != run_id
        || run.outcome.is_some()
    {
        return Err("analysis transition has a stale claim");
    }
    if run.analysis.is_some() {
        return Err("analysis is already recorded");
    }
    if run
        .spec
        .content_key()
        .is_some_and(|key| !state.records.contains_key(key))
    {
        return Err("analysis content record is missing");
    }
    run.validate_analysis(result, assessment)
}

/// A prepared claim stays active from `ItemPrepared` through `ItemFinished`;
/// worker events for a run outside that window are stale at both the live
/// and replay boundaries.
fn prepared_claim_is_active(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> bool {
    state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(item.state,
        QueueItemState::Claimed { claim_id: current_claim, run_id: current_run }
        | QueueItemState::Running { claim_id: current_claim, run_id: current_run }
        if current_claim == claim_id && current_run == run_id)
    })
}

pub(crate) fn validate_reservation(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
) -> Result<(), &'static str> {
    if !state.queue.iter().any(|item| {
        item.id == item_id
            && matches!(item.state,
        QueueItemState::Reserved { claim_id: current_claim, run_id: current_run }
        if current_claim == claim_id && current_run == run_id)
    }) || state.conversion_runs.contains_key(&run_id)
        || state.outputs.contains_key(&run_id)
    {
        return Err("reservation transition has a stale or prepared claim");
    }
    Ok(())
}

fn validate_reservation_outcome(outcome: &ItemOutcome) -> Result<(), &'static str> {
    match outcome {
        ItemOutcome::Stopped => Ok(()),
        ItemOutcome::Failed(facts) => {
            if !matches!(
                facts.kind,
                crate::FailureKind::Internal | crate::FailureKind::RemoteUnsettled { .. }
            ) {
                return Err("reservation failure requires preparation failure facts");
            }
            facts.validate()
        }
        _ => Err("reservation terminal requires stop or preparation failure"),
    }
}

pub(crate) fn validate_prepared_terminal(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    outcome: &ItemOutcome,
) -> Result<(), &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("terminal transition references a missing run");
    };
    if !prepared_claim_is_active(state, item_id, claim_id, run_id)
        || run.spec.item_id != item_id
        || run.spec.claim_id != claim_id
        || run.spec.run_id != run_id
    {
        return Err("terminal transition has a stale claim");
    }
    if run.outcome.is_some() {
        return Err("run already has a terminal outcome");
    }
    validate_remote_outcome(state, run_id, outcome)?;
    validate_terminal_evidence(run, state.outputs.get(&run_id), outcome)
}

pub(crate) fn validate_remote_outcome(
    state: &DurableState,
    run_id: RunId,
    outcome: &ItemOutcome,
) -> Result<(), &'static str> {
    if state.remote_holds.contains(&run_id)
        && !matches!(outcome, ItemOutcome::Incomplete | ItemOutcome::Failed(_))
    {
        return Err("remote process settlement is unconfirmed");
    }
    Ok(())
}

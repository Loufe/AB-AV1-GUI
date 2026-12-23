//! Checked durable transitions. Live application, the History store, and
//! journal replay all fold deltas through this one gate, so the three
//! boundaries accept exactly the same transitions.

use crate::{
    AnalysisResult, AttemptTrials, ClaimId, ConversionRun, DurableDelta, DurableState, ItemOutcome,
    JobAction, JobSpec, MeasuredSizes, MediaObservation, NativeObservation, NativeRecording,
    PhaseSpan, QueueItemId, QueueItemState, RunId, RunTrials, TerminalStage, UnixMillis, fold,
    media::validate_media_size, observation::checked_terminal_observation,
    output::validate_output_delta, search_trials::validate_run_searches,
};

/// Applies one durable transition in place after all checks pass. A terminal
/// recording captures the facts at this transition, before later folds.
pub fn apply_durable_transition(
    state: &mut DurableState,
    delta: &DurableDelta,
    capture_paths: bool,
) -> Result<Option<NativeRecording>, &'static str> {
    let observation = fold_checked(state, delta)?;
    Ok(observation.and_then(|(observation, trials)| {
        let run = state.conversion_runs.get(&observation.run_id)?;
        Some(NativeRecording::from_terminal(
            state,
            run,
            observation,
            trials,
            capture_paths,
        ))
    }))
}

pub(crate) fn fold_durable_transition(
    state: &mut DurableState,
    delta: &DurableDelta,
) -> Result<(), &'static str> {
    fold_checked(state, delta).map(|_| ())
}

fn fold_checked(
    state: &mut DurableState,
    delta: &DurableDelta,
) -> Result<Option<(NativeObservation, Option<RunTrials>)>, &'static str> {
    validate_durable_delta(state, delta)?;
    let observation = match delta {
        DurableDelta::ItemFinished {
            stage: TerminalStage::Prepared | TerminalStage::WorkerRequeued,
            run_id,
            outcome,
            at,
            phase_spans,
            searches,
            ..
        } => finished_observation(state, *run_id, outcome, *at, phase_spans, searches)?,
        _ => None,
    };
    fold(state, delta);
    Ok(observation)
}

/// Checks the terminal observation against the run as the fold will leave it.
fn finished_observation(
    state: &DurableState,
    run_id: RunId,
    outcome: &ItemOutcome,
    at: UnixMillis,
    phase_spans: &[PhaseSpan],
    searches: &[AttemptTrials],
) -> Result<Option<(NativeObservation, Option<RunTrials>)>, &'static str> {
    let run = state
        .conversion_runs
        .get(&run_id)
        .ok_or("terminal transition references a missing run")?;
    let trials = validate_run_searches(run, outcome, searches)?;
    let mut finished = run.clone();
    finished.finish(outcome, at, phase_spans);
    let observation = checked_terminal_observation(state, &finished)?;
    Ok(observation.map(|observation| (observation, trials)))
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
                if !matches!(item.state, QueueItemState::Queued) || item.last_run.is_some() {
                    return Err("new queue item must be queued without a prior run");
                }
                item.parameters.validate()?;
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
            let removable = state
                .queue
                .iter()
                .filter(|item| distinct.contains(&item.id) && crate::is_removable(&item.state))
                .count();
            if removable != distinct.len() {
                return Err("removed queue item does not exist or is active");
            }
        }
        DurableDelta::QueueReordered { pending_order } => {
            crate::state::validate_pending_order(&state.queue, pending_order)?;
        }
        DurableDelta::QueueRetried {
            item_id,
            parameters,
        } => {
            let item = state
                .queue
                .iter()
                .find(|item| item.id == *item_id)
                .ok_or("retried item does not exist")?;
            if crate::retry_action(&state.queue, item) != crate::RetryAction::Available {
                return Err("retried item is unfinished or its input is already queued");
            }
            parameters.validate()?;
        }
        DurableDelta::QueueEdited {
            item_id,
            parameters,
        } => {
            let queued = state
                .queue
                .iter()
                .any(|item| item.id == *item_id && matches!(item.state, QueueItemState::Queued));
            if !queued {
                return Err("edited item does not exist or is not queued");
            }
            parameters.validate()?;
        }
        DurableDelta::ItemReserved { job } => {
            if (job.claim_id, job.run_id) != state.next_runtime_ids()? {
                return Err("reservation does not use the next runtime identity pair");
            }
            if state
                .next_reservation(|item| item.id == job.item_id)?
                .as_ref()
                != Some(job.as_ref())
            {
                return Err("reservation does not match an available queue item");
            }
        }
        DurableDelta::MediaObserved { observation } => validate_observation(state, observation)?,
        DurableDelta::RemoteSettled { run_id } => {
            if !state.remote_holds.contains(run_id) {
                return Err("no remote process awaiting settlement for this run");
            }
        }
        DurableDelta::ItemPrepared { spec, observation } => {
            validate_preparation(state, spec, observation.as_deref())?;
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
            item_id,
            claim_id,
            run_id,
            result,
            ..
        } => validate_analysis_recorded(state, *item_id, *claim_id, *run_id, result)?,
        DurableDelta::ReservationReleased {
            item_id,
            claim_id,
            run_id,
        } => {
            validate_reservation(state, *item_id, *claim_id, *run_id)?;
        }
        DurableDelta::ItemFinished {
            stage,
            item_id,
            claim_id,
            run_id,
            outcome,
            phase_spans,
            searches,
            ..
        } => match stage {
            TerminalStage::Reservation => {
                validate_reservation(state, *item_id, *claim_id, *run_id)?;
                if !phase_spans.is_empty() {
                    return Err("reservation terminal cannot have phase spans");
                }
                if !searches.is_empty() {
                    return Err("reservation terminal cannot have search trials");
                }
                validate_reservation_outcome(outcome)?;
            }
            TerminalStage::Prepared | TerminalStage::WorkerRequeued => {
                validate_prepared_terminal(state, *stage, *item_id, *claim_id, *run_id, outcome)?;
            }
        },
        DurableDelta::Output(output) => {
            validate_output_delta(state, output)?;
        }
    }
    Ok(())
}

fn validate_observation(
    state: &DurableState,
    observation: &MediaObservation,
) -> Result<(), &'static str> {
    observation.validate()?;
    if let Some(previous) = state.records.get(&observation.binding.content_key) {
        validate_media_size(
            previous.metadata.size_bytes,
            observation.metadata.size_bytes,
        )?;
    }
    Ok(())
}

fn validate_preparation(
    state: &DurableState,
    spec: &JobSpec,
    observation: Option<&MediaObservation>,
) -> Result<(), &'static str> {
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
                QueueItemState::Reserved { claim_id, run_id, .. }
                    if claim_id == spec.claim_id && run_id == spec.run_id
            )
    });
    let record = spec.content_key().and_then(|key| state.records.get(key));
    let (source_matches, metadata) = match (observation, &spec.source) {
        (Some(observation), Some(source)) => {
            validate_observation(state, observation)?;
            (
                *source == crate::PreparedSource::from(observation),
                Some(&observation.metadata),
            )
        }
        (Some(_), None) => (false, None),
        (None, Some(source)) => (
            record.is_some_and(|record| {
                source.facts
                    == crate::SourceFacts::from_media(
                        source.facts.content_key.clone(),
                        &record.metadata,
                    )
                    && state.paths.get(&source.path_hash).is_some_and(|binding| {
                        binding.identity == source.identity
                            && binding.content_key == source.facts.content_key
                    })
            }),
            record.map(|record| &record.metadata),
        ),
        (None, None) => (true, None),
    };
    let expected_action = crate::select_job_action(
        metadata,
        record,
        spec.parameters.operation,
        spec.parameters.intent,
        &spec.execution,
    );
    if !matches_item
        || !source_matches
        || spec.action != expected_action
        || state.conversion_runs.contains_key(&spec.run_id)
    {
        return Err("prepared job does not match its reservation or media record");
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
        ItemOutcome::NotWorthwhile { attempts } => {
            if run.spec.source.is_none() {
                return Err("not-worthwhile outcome requires a prepared source");
            }
            if run.analysis.is_some() || output.is_some() {
                return Err("not-worthwhile outcome cannot retain analysis or output state");
            }
            let execution = &run.spec.execution;
            if attempts.is_empty()
                || attempts.iter().any(|attempt| {
                    !execution.fallback.contains(attempt.target)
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
            crate::TerminalSkipReason::Policy(reason) => {
                if !matches!(&run.spec.action, JobAction::Skip { reason: expected } if expected == reason)
                    || run.analysis.is_some()
                    || output.is_some()
                {
                    return Err("policy skip does not match the prepared job");
                }
            }
            crate::TerminalSkipReason::OutputExists => {
                if !run.spec.action.produces_output() || output.is_some() {
                    return Err("output-exists skip is incompatible with the run state");
                }
            }
        },
        ItemOutcome::Failed(facts) => {
            if facts.kind.is_reservation_only() {
                return Err("a reservation failure cannot finish a prepared run");
            }
            facts.kind.validate()?;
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
    if run.started_at().is_none() {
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
            && matches!(run.stage, crate::RunStage::Claimed)
    });
    if !matches_claim || !matches_run {
        return Err("running transition has a stale claim");
    }
    Ok(())
}

fn validate_analysis_recorded(
    state: &DurableState,
    item_id: QueueItemId,
    claim_id: ClaimId,
    run_id: RunId,
    result: &AnalysisResult,
) -> Result<(), &'static str> {
    let Some(run) = state.conversion_runs.get(&run_id) else {
        return Err("analysis references a missing run");
    };
    if !prepared_claim_is_active(state, item_id, claim_id, run_id)
        || run.spec.item_id != item_id
        || run.spec.claim_id != claim_id
        || run.spec.run_id != run_id
        || run.finished().is_some()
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
    run.validate_analysis(result)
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
        QueueItemState::Reserved { claim_id: current_claim, run_id: current_run, .. }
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
            if facts.kind != crate::FailureKind::Internal && !facts.kind.is_reservation_only() {
                return Err("reservation failure requires preparation failure facts");
            }
            facts.kind.validate()
        }
        _ => Err("reservation terminal requires stop or preparation failure"),
    }
}

fn validate_prepared_terminal(
    state: &DurableState,
    stage: TerminalStage,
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
    if run.finished().is_some() {
        return Err("run already has a terminal outcome");
    }
    if stage == TerminalStage::WorkerRequeued
        && (!run.spec.slot.is_remote() || !matches!(outcome, ItemOutcome::Stopped))
    {
        return Err("worker requeue requires a stopped remote run");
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

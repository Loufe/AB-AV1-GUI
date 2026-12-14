//! Queue display values shared by the local desktop and the controller host.

use std::collections::BTreeMap;

use crfty_core::{
    AnalysisQueueSummary, DurableState, JobPhase, JobProgress, QueueAddSummary, QueueItem,
    QueueItemState, RunId, SessionState, Telemetry, ToolAvailability, ToolVerification,
    display_file_name, item_actions, queue_actions,
};

use crate::wire::{
    ActiveRow, Activity, AddSummary, Health, PAGE_SIZE, Progress, QueueRow, QueueView, Session,
    SkipKind, Status, Tools,
};

/// A page of the queue with the verdicts every view enables actions from.
pub fn queue_view(
    durable: &DurableState,
    session: &SessionState,
    tools: &ToolAvailability,
    telemetry: &BTreeMap<RunId, Telemetry>,
    health: Health,
    offset: u64,
) -> QueueView {
    let queue = &durable.queue;
    let total = queue.len() as u64;
    let last_offset = total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE;
    let offset = offset.min(last_offset);
    let rows = queue
        .iter()
        .skip(offset as usize)
        .take(PAGE_SIZE as usize)
        .map(|item| queue_row(durable, session, item))
        .collect();
    QueueView {
        offset,
        total,
        pending: queue
            .iter()
            .filter(|item| item.state == QueueItemState::Queued)
            .count() as u64,
        rows,
        active: active_rows(durable, session, telemetry).collect(),
        health,
        session: match session {
            SessionState::Idle => Session::Idle,
            SessionState::Running => Session::Running,
            SessionState::StopAfterCurrent => Session::Draining,
            SessionState::ForceStopping => Session::Stopping,
        },
        tools: match tools {
            ToolAvailability::Missing { .. } => Tools::Missing,
            ToolAvailability::Located { verification, .. } => match verification {
                ToolVerification::Pending => Tools::Pending,
                ToolVerification::Failed(_) => Tools::Failed,
                ToolVerification::Verified { .. } => Tools::Verified,
            },
        },
        actions: queue_actions(durable, session, tools),
        add: None,
    }
}

pub fn queue_add_summary(summary: &QueueAddSummary, unavailable: u32) -> AddSummary {
    add_summary(
        summary.added,
        summary
            .skipped
            .iter()
            .map(|(reason, count)| (reason.into(), *count)),
        unavailable,
    )
}

pub fn analysis_add_summary(summary: &AnalysisQueueSummary) -> AddSummary {
    add_summary(
        summary.added,
        summary
            .excluded
            .iter()
            .map(|(exclusion, count)| (exclusion.into(), *count)),
        0,
    )
}

fn add_summary(
    added: u32,
    tallies: impl Iterator<Item = (SkipKind, u32)>,
    unavailable: u32,
) -> AddSummary {
    let mut skipped: Vec<(SkipKind, u32)> = Vec::new();
    for (kind, count) in tallies {
        match skipped.iter_mut().find(|(seen, _)| *seen == kind) {
            Some((_, total)) => *total = total.saturating_add(count),
            None => skipped.push((kind, count)),
        }
    }
    AddSummary {
        added,
        skipped,
        unavailable,
    }
}

pub fn queue_row(durable: &DurableState, session: &SessionState, item: &QueueItem) -> QueueRow {
    let name = display_file_name(&item.input).unwrap_or_else(|| "Video".to_owned());
    let blocked_by = match &item.state {
        crfty_core::QueueItemState::Finished(crfty_core::ItemOutcome::Failed(failure)) => {
            match failure.kind {
                crfty_core::FailureKind::RemoteUnsettled { run_id } => Some(run_id),
                _ => None,
            }
        }
        _ => None,
    };
    QueueRow {
        blocked_by,
        id: item.id.0,
        name,
        operation: item.operation,
        status: Status::from(&item.state),
        actions: item_actions(durable, session, item),
    }
}

pub fn active_rows<'a>(
    durable: &'a DurableState,
    session: &'a SessionState,
    telemetry: &'a BTreeMap<RunId, Telemetry>,
) -> impl Iterator<Item = ActiveRow> + 'a {
    durable
        .queue
        .iter()
        .filter_map(|item| active_row(durable, session, telemetry, item))
}

pub fn active_row(
    durable: &DurableState,
    session: &SessionState,
    telemetry: &BTreeMap<RunId, Telemetry>,
    item: &QueueItem,
) -> Option<ActiveRow> {
    let run_id = item.state.active_run_id()?;
    let run = durable.conversion_runs.get(&run_id);
    let duration_ms = run
        .and_then(|run| run.spec.source.as_ref())
        .map(|source| source.facts.duration_ms)
        .filter(|duration| *duration > 0);
    Some(ActiveRow {
        run_id,
        row: queue_row(durable, session, item),
        slot: run.map(|run| run.spec.slot),
        progress: progress(telemetry.get(&run_id), duration_ms),
    })
}

fn progress(value: Option<&Telemetry>, duration_ms: Option<u64>) -> Progress {
    let Some(value) = value else {
        return Progress {
            phase: JobPhase::Preparing,
            activity: Activity::Working,
            fps_centi: None,
            eta_ms: None,
        };
    };
    Progress {
        phase: value.phase,
        activity: match &value.progress {
            JobProgress::Phase => Activity::Working,
            JobProgress::Transfer {
                received_bytes,
                total_bytes,
            } => Activity::Transfer {
                received_bytes: *received_bytes,
                total_bytes: *total_bytes,
            },
            JobProgress::Search {
                target,
                started_at,
                last_trial,
            } => Activity::Search {
                elapsed_ms: u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                target_vmaf: target.0,
                last_trial: *last_trial,
            },
            JobProgress::OutputPositionMs(position_ms) => Activity::Output {
                position_ms: *position_ms,
                duration_ms,
            },
        },
        fps_centi: value.fps_centi,
        eta_ms: value.eta_ms,
    }
}

#[cfg(test)]
mod tests {
    use crfty_core::{AnalysisQueueExclusion, SkipReason};

    use super::*;

    #[test]
    fn add_summaries_keep_one_payload_free_count_per_kind() -> Result<(), serde_json::Error> {
        let queued = queue_add_summary(
            &QueueAddSummary {
                added: 2,
                skipped: vec![
                    (
                        SkipReason::AlreadyConverted {
                            source_run: RunId(424_242),
                        },
                        3,
                    ),
                    (SkipReason::PathNotPersistable, 1),
                ],
            },
            4,
        );
        assert_eq!(
            queued.skipped,
            [
                (SkipKind::AlreadyConverted, 3),
                (SkipKind::PathNotPersistable, 1)
            ]
        );
        assert_eq!(queued.unavailable, 4);
        assert!(!serde_json::to_string(&queued)?.contains("424242"));

        let analysis = analysis_add_summary(&AnalysisQueueSummary {
            added: 1,
            excluded: vec![
                (AnalysisQueueExclusion::Folder, 2),
                (
                    AnalysisQueueExclusion::Policy {
                        reason: SkipReason::AlreadyQueued,
                    },
                    1,
                ),
                (AnalysisQueueExclusion::DuplicateIdentity, 1),
                (AnalysisQueueExclusion::Folder, 1),
            ],
        });
        assert_eq!(
            analysis.skipped,
            [
                (SkipKind::Folder, 3),
                (SkipKind::AlreadyQueued, 1),
                (SkipKind::DuplicateIdentity, 1)
            ]
        );
        assert_eq!(analysis.unavailable, 0);
        Ok(())
    }
}

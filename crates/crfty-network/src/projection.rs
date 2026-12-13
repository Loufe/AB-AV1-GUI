//! Queue display values shared by the local desktop and the controller host.

use std::collections::BTreeMap;

use crfty_core::{DurableState, JobPhase, JobProgress, QueueItem, RunId, Telemetry};

use crate::wire::{ActiveRow, Activity, Progress, QueueRow, Status};

const MAX_NAME_CHARS: usize = 255;

pub(crate) fn file_name(name: &std::ffi::OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .take(MAX_NAME_CHARS)
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

pub fn queue_row(item: &QueueItem) -> QueueRow {
    let name = item
        .input
        .file_name()
        .map_or_else(|| "Video".to_owned(), file_name);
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
    }
}

pub fn active_rows<'a>(
    durable: &'a DurableState,
    telemetry: &'a BTreeMap<RunId, Telemetry>,
) -> impl Iterator<Item = ActiveRow> + 'a {
    durable.queue.iter().filter_map(|item| {
        let run_id = item.state.active_run_id()?;
        let run = durable.conversion_runs.get(&run_id);
        let duration_ms = run
            .and_then(|run| run.spec.source.as_ref())
            .map(|source| source.facts.duration_ms)
            .filter(|duration| *duration > 0);
        Some(ActiveRow {
            run_id,
            row: queue_row(item),
            slot: run.map(|run| run.spec.slot),
            progress: progress(telemetry.get(&run_id), duration_ms),
        })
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

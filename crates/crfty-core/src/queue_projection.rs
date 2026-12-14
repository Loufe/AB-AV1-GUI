//! Queue display values shared by the local desktop and the controller host.

use std::{collections::BTreeMap, time::Instant};

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisQueueExclusion, AnalysisQueueSummary, DISPLAY_PAGE_SIZE, DurableState, ExecutionSlotId,
    FailureKind, HistoryOutcome, ItemActions, ItemOutcome, JobPhase, JobProgress, Operation,
    QueueActions, QueueAddSummary, QueueItem, QueueItemState, RunId, SearchTrial, SessionState,
    SkipReason, Telemetry, ToolAvailability, ToolVerification, display_file_name, item_actions,
    queue_actions,
};

/// Queue display data containing file names and opaque IDs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePage {
    pub offset: u64,
    pub total: u64,
    pub pending: u64,
    pub rows: Vec<QueueRow>,
    pub active: Vec<ActiveRow>,
    pub session: SessionState,
    pub tools: Tools,
    /// Global action availability derived from the whole queue.
    pub actions: QueueActions,
}

/// One summary for every queue add, local or remote.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSummary {
    pub added: u32,
    /// Counts by kind in the order each kind first occurred. A kind appears
    /// at most once.
    pub skipped: Vec<(SkipKind, u32)>,
    /// Library entries the server could not read. A folder it could not
    /// open counts once because its files are unknown.
    pub unavailable: u32,
}

/// Why an add skipped a file. [`SkipReason`] carries run IDs and pixel
/// counts, and Analysis adds also exclude folders, repeated files and failed
/// scans. These display kinds omit those payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    LowResolution,
    AlreadyAv1Matroska,
    OutputExists,
    AlreadyConverted,
    NotWorthwhile,
    ProbableDuplicate,
    AlreadyQueued,
    PathNotPersistable,
    Folder,
    DuplicateIdentity,
    ScanFailed,
}

impl From<&SkipReason> for SkipKind {
    fn from(reason: &SkipReason) -> Self {
        match reason {
            SkipReason::LowResolution { .. } => Self::LowResolution,
            SkipReason::AlreadyAv1Matroska => Self::AlreadyAv1Matroska,
            SkipReason::OutputExists => Self::OutputExists,
            SkipReason::AlreadyConverted { .. } => Self::AlreadyConverted,
            SkipReason::NotWorthwhile { .. } => Self::NotWorthwhile,
            SkipReason::ProbableDuplicate { .. } => Self::ProbableDuplicate,
            SkipReason::AlreadyQueued => Self::AlreadyQueued,
            SkipReason::PathNotPersistable => Self::PathNotPersistable,
        }
    }
}

impl From<&AnalysisQueueExclusion> for SkipKind {
    fn from(exclusion: &AnalysisQueueExclusion) -> Self {
        match exclusion {
            AnalysisQueueExclusion::Folder => Self::Folder,
            AnalysisQueueExclusion::DuplicateIdentity => Self::DuplicateIdentity,
            AnalysisQueueExclusion::ScanFailed => Self::ScanFailed,
            AnalysisQueueExclusion::Policy { reason } => reason.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRow {
    pub blocked_by: Option<RunId>,
    pub id: u64,
    pub name: String,
    pub operation: Operation,
    pub status: Status,
    pub actions: ItemActions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRow {
    pub run_id: RunId,
    pub row: QueueRow,
    pub slot: Option<ExecutionSlotId>,
    pub progress: Progress,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: JobPhase,
    pub activity: Activity,
    pub fps_centi: Option<u32>,
    pub eta_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Working,
    Transfer {
        received_bytes: u64,
        total_bytes: u64,
    },
    Search {
        elapsed_ms: u64,
        target_vmaf: u8,
        last_trial: Option<SearchTrial>,
    },
    Output {
        position_ms: u64,
        duration_ms: Option<u64>,
    },
}

/// Tool readiness for display, with paths and diagnostics omitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tools {
    Missing,
    Pending,
    Verified,
    Failed,
}

/// Queue and History status labels with outcome details omitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Active,
    Analyzed,
    Converted,
    Remuxed,
    NotWorthwhile,
    Stopped,
    Incomplete,
    Skipped,
    Failed,
}

impl From<&QueueItemState> for Status {
    fn from(state: &QueueItemState) -> Self {
        match state {
            QueueItemState::Queued => Self::Queued,
            QueueItemState::Reserved { .. }
            | QueueItemState::Claimed { .. }
            | QueueItemState::Running { .. } => Self::Active,
            QueueItemState::Finished(outcome) => match outcome {
                ItemOutcome::Analyzed => Self::Analyzed,
                ItemOutcome::Converted(_) => Self::Converted,
                ItemOutcome::Remuxed(_) => Self::Remuxed,
                ItemOutcome::NotWorthwhile { .. } => Self::NotWorthwhile,
                ItemOutcome::Stopped => Self::Stopped,
                ItemOutcome::Incomplete => Self::Incomplete,
                ItemOutcome::Skipped { .. } => Self::Skipped,
                ItemOutcome::Failed(_) => Self::Failed,
            },
        }
    }
}

impl From<HistoryOutcome> for Status {
    fn from(outcome: HistoryOutcome) -> Self {
        match outcome {
            HistoryOutcome::Converted => Self::Converted,
            HistoryOutcome::Remuxed => Self::Remuxed,
            HistoryOutcome::NotWorthwhile => Self::NotWorthwhile,
            HistoryOutcome::Analyzed => Self::Analyzed,
            HistoryOutcome::Failed => Self::Failed,
            HistoryOutcome::Stopped => Self::Stopped,
            HistoryOutcome::Incomplete => Self::Incomplete,
        }
    }
}

/// A page of the queue with the verdicts every view enables actions from.
pub fn queue_page(
    durable: &DurableState,
    session: &SessionState,
    tools: &ToolAvailability,
    telemetry: &BTreeMap<RunId, Telemetry>,
    now: Instant,
    offset: u64,
) -> QueuePage {
    let queue = &durable.queue;
    let total = queue.len() as u64;
    let last_offset = total.saturating_sub(1) / DISPLAY_PAGE_SIZE * DISPLAY_PAGE_SIZE;
    let offset = offset.min(last_offset);
    let rows = queue
        .iter()
        .skip(offset as usize)
        .take(DISPLAY_PAGE_SIZE as usize)
        .map(|item| queue_row(durable, session, item))
        .collect();
    QueuePage {
        offset,
        total,
        pending: queue
            .iter()
            .filter(|item| item.state == QueueItemState::Queued)
            .count() as u64,
        rows,
        active: queue
            .iter()
            .filter_map(|item| active_row(durable, session, telemetry, item, now))
            .collect(),
        session: session.clone(),
        tools: match tools {
            ToolAvailability::Missing { .. } => Tools::Missing,
            ToolAvailability::Located { verification, .. } => match verification {
                ToolVerification::Pending => Tools::Pending,
                ToolVerification::Failed(_) => Tools::Failed,
                ToolVerification::Verified { .. } => Tools::Verified,
            },
        },
        actions: queue_actions(durable, session, tools),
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
        QueueItemState::Finished(ItemOutcome::Failed(failure)) => match failure.kind {
            FailureKind::RemoteUnsettled { run_id } => Some(run_id),
            _ => None,
        },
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

pub fn active_row(
    durable: &DurableState,
    session: &SessionState,
    telemetry: &BTreeMap<RunId, Telemetry>,
    item: &QueueItem,
    now: Instant,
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
        progress: progress(telemetry.get(&run_id), duration_ms, now),
    })
}

fn progress(value: Option<&Telemetry>, duration_ms: Option<u64>, now: Instant) -> Progress {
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
                elapsed_ms: u64::try_from(now.saturating_duration_since(*started_at).as_millis())
                    .unwrap_or(u64::MAX),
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
    use std::time::Duration;

    use crate::{
        ClaimId, DurableDelta, ExecutionSettings, JobAction, JobSpec, QualityTarget, QueueItemId,
        TerminalStage, UnixMillis, fold, test_support::queue_added_delta,
    };

    use super::*;

    #[test]
    fn queue_page_bounds_rows_and_shares_sanitized_active_progress()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut durable = DurableState::default();
        for id in 1..=DISPLAY_PAGE_SIZE + 1 {
            fold(
                &mut durable,
                &queue_added_delta(id, &format!("private-directory/clip-{id}.mkv")),
            );
        }
        for id in 1..=2 {
            let item = durable
                .queue
                .iter()
                .find(|item| item.id.0 == id)
                .ok_or("missing job")?;
            let spec = JobSpec {
                slot: ExecutionSlotId(id - 1),
                remote_platform: None,
                background_cores: None,
                item_id: item.id,
                claim_id: ClaimId(2 * id - 1),
                run_id: RunId(2 * id),
                input: item.input.clone(),
                source: None,
                operation: item.operation,
                intent: item.intent,
                output_target: item.output_target.clone(),
                execution: ExecutionSettings::default(),
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            };
            fold(
                &mut durable,
                &DurableDelta::ItemPrepared {
                    observation: None,
                    spec: Box::new(spec),
                },
            );
        }
        let started_at = Instant::now();
        let now = started_at + Duration::from_secs(1);
        let a = Telemetry {
            run_id: RunId(2),
            sequence: 8,
            phase: JobPhase::Analyzing,
            progress: JobProgress::Search {
                target: QualityTarget(89),
                started_at,
                last_trial: None,
            },
            fps_centi: None,
            eta_ms: None,
        };
        let b = Telemetry {
            run_id: RunId(4),
            sequence: 3,
            phase: JobPhase::Finalizing,
            progress: JobProgress::Phase,
            fps_centi: None,
            eta_ms: None,
        };
        let tools = ToolAvailability::default();
        let session = SessionState::Running;
        let mut telemetry = [(a.run_id, a), (b.run_id, b)].into();
        let first = queue_page(&durable, &session, &tools, &telemetry, now, 0);
        assert_eq!(first.rows.len(), DISPLAY_PAGE_SIZE as usize);
        let page = queue_page(&durable, &session, &tools, &telemetry, now, u64::MAX);
        assert_eq!(page.offset, DISPLAY_PAGE_SIZE);
        assert_eq!(page.total, DISPLAY_PAGE_SIZE + 1);
        assert_eq!(page.pending, DISPLAY_PAGE_SIZE - 1);
        assert_eq!(page.rows.len(), 1);
        let [a, b] = page.active.as_slice() else {
            return Err("Both active jobs should be present on every queue page".into());
        };
        assert_eq!(a.row.name, "clip-1.mkv");
        assert_eq!((a.run_id, b.run_id), (RunId(2), RunId(4)));
        assert_eq!(a.row.status, Status::Active);
        assert_eq!(a.slot, Some(ExecutionSlotId::LOCAL));
        assert!(matches!(
            a.progress.activity,
            Activity::Search {
                elapsed_ms: 1000,
                target_vmaf: 89,
                last_trial: None,
            }
        ));
        assert_eq!(b.row.name, "clip-2.mkv");
        assert_eq!(b.progress.phase, JobPhase::Finalizing);
        assert_eq!(b.slot, Some(ExecutionSlotId(1)));
        assert_eq!(page.actions.start, Err(crate::StartBlocker::SessionActive));
        assert!(page.actions.stop_after_current && !page.actions.clear);
        assert!(a.row.actions.cancel && !a.row.actions.remove);
        let pending = page.rows.first().ok_or("missing pending row")?;
        assert!(pending.actions.reorder && pending.actions.remove && !pending.actions.edit);

        let json = serde_json::to_string(&page)?;
        assert!(!json.contains("private-directory"));
        assert!(!json.contains("claim_id"));
        assert_eq!(json.matches("\"run_id\"").count(), 2);

        telemetry.remove(&RunId(4));
        fold(
            &mut durable,
            &DurableDelta::ItemFinished {
                stage: TerminalStage::Prepared,
                item_id: QueueItemId(2),
                claim_id: ClaimId(3),
                run_id: RunId(4),
                outcome: ItemOutcome::Incomplete,
                at: UnixMillis(2000),
                phase_spans: Vec::new(),
            },
        );
        let page = queue_page(&durable, &session, &tools, &telemetry, now, 0);
        assert!(page.active.iter().map(|active| active.row.id).eq([1]));
        assert!(
            page.rows
                .iter()
                .any(|row| row.id == 2 && row.status == Status::Incomplete)
        );
        Ok(())
    }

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

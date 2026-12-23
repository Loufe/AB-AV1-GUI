//! The standing state each engine subscriber reconstructs from the ordered stream.

use std::collections::BTreeMap;

use crfty_core::{
    AnalysisSnapshot, AppSnapshot, DurableDelta, EphemeralDelta, RunId, SessionAggregates,
    SessionState, Telemetry, ToolAvailability, fold, fold_analysis, fold_config,
};

use super::DriverEvent;

#[derive(Debug, Default, PartialEq, Eq)]
pub enum ReadHealth {
    #[default]
    Starting,
    Ready,
    Reconnecting,
    Degraded(String),
    Fatal(String),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadNotice {
    AbnormalShutdown,
    SessionStartFailed,
    WorkerCrashed,
}

/// Changes consumers use to invalidate reads or react to a transient notice.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReadChanges {
    /// The queue membership or pending order may have changed.
    pub queue: bool,
    pub history: bool,
    pub skipped_run: bool,
    pub analysis: bool,
    pub tools: bool,
    pub session: bool,
    pub notice: Option<ReadNotice>,
}

impl ReadChanges {
    pub fn statistics(&self) -> bool {
        self.history || self.skipped_run
    }
}

/// Compare only within one subscriber's lifetime. These count invalidations,
/// including replacement snapshots, independently of SQLite's cursor revision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ReportRevisions {
    pub history: u64,
    pub statistics: u64,
    pub analysis: u64,
}

#[derive(Default)]
pub struct ReadModel {
    pub revisions: ReportRevisions,
    pub health: ReadHealth,
    pub snapshot: AppSnapshot,
    pub analysis: AnalysisSnapshot,
    pub tools: ToolAvailability,
    pub session: SessionState,
    pub aggregates: SessionAggregates,
    pub telemetry: BTreeMap<RunId, Telemetry>,
}

impl ReadModel {
    pub fn apply(&mut self, event: DriverEvent) -> ReadChanges {
        let mut changes = ReadChanges::default();
        match event {
            DriverEvent::ViewMarker => {}
            DriverEvent::Snapshot(snapshot) => {
                self.snapshot = snapshot;
                self.health = ReadHealth::Ready;
                changes.queue = true;
                changes.history = true;
            }
            DriverEvent::ViewSnapshot(snapshot) => {
                self.snapshot = snapshot.app;
                self.analysis = snapshot.analysis;
                self.tools = snapshot.tools;
                self.session = snapshot.session;
                self.aggregates = snapshot.aggregates;
                self.telemetry = snapshot.telemetry;
                self.health = snapshot
                    .degraded
                    .map_or(ReadHealth::Ready, ReadHealth::Degraded);
                changes.queue = true;
                changes.history = true;
                changes.analysis = true;
                changes.tools = true;
                changes.session = true;
            }
            DriverEvent::Durable(delta) => {
                match &delta {
                    DurableDelta::QueueAdded { .. }
                    | DurableDelta::QueueItemsRemoved { .. }
                    | DurableDelta::QueueReordered { .. }
                    | DurableDelta::QueueRetried { .. }
                    | DurableDelta::ItemReserved { .. }
                    | DurableDelta::ReservationReleased { .. } => changes.queue = true,
                    DurableDelta::ItemFinished { stage, .. } => {
                        changes.queue = true;
                        changes.skipped_run = delta.is_prepared_skip();
                        changes.history = *stage != crfty_core::TerminalStage::Reservation
                            && !changes.skipped_run;
                    }
                    DurableDelta::Output(_)
                    | DurableDelta::QueueEdited { .. }
                    | DurableDelta::MediaObserved { .. }
                    | DurableDelta::ItemPrepared { .. }
                    | DurableDelta::RemoteSettled { .. }
                    | DurableDelta::ItemRunning { .. }
                    | DurableDelta::AnalysisRecorded { .. } => {}
                }
                fold(&mut self.snapshot.durable, &delta);
            }
            DriverEvent::Config(delta) => fold_config(&mut self.snapshot.settings, &delta),
            DriverEvent::Ephemeral(delta) => match delta {
                EphemeralDelta::Analysis(delta) => {
                    fold_analysis(&mut self.analysis, &delta);
                    changes.analysis = true;
                }
                EphemeralDelta::SessionChanged(session) => {
                    self.session = session;
                    changes.session = true;
                }
                EphemeralDelta::SessionAggregates(aggregates) => self.aggregates = aggregates,
                EphemeralDelta::Telemetry(telemetry) => {
                    self.telemetry.insert(telemetry.run_id, telemetry);
                }
                EphemeralDelta::TelemetryCleared { run_id } => {
                    self.telemetry.remove(&run_id);
                }
                EphemeralDelta::ToolsChanged(tools) => {
                    self.tools = tools;
                    changes.tools = true;
                }
                EphemeralDelta::SessionStartFailed => {
                    changes.notice = Some(ReadNotice::SessionStartFailed);
                }
                EphemeralDelta::WorkerCrashed { .. } => {
                    changes.notice = Some(ReadNotice::WorkerCrashed);
                }
                // Command errors are delivered to the submitter with their action context.
                EphemeralDelta::CommandRejected { .. } => {}
            },
            DriverEvent::HistoryChanged => changes.history = true,
            DriverEvent::Degraded(report) => self.health = ReadHealth::Degraded(report),
            DriverEvent::AbnormalShutdown => changes.notice = Some(ReadNotice::AbnormalShutdown),
            DriverEvent::Fatal { message } => self.health = ReadHealth::Fatal(message),
        }
        if changes.history {
            self.revisions.history = self.revisions.history.wrapping_add(1);
        }
        if changes.statistics() {
            self.revisions.statistics = self.revisions.statistics.wrapping_add(1);
        }
        if changes.analysis {
            self.revisions.analysis = self.revisions.analysis.wrapping_add(1);
        }
        changes
    }
}

#[cfg(test)]
mod tests {
    use crfty_core::{
        AnalysisActivity, AnalysisDelta, AnalysisGeneration, AnalysisGenerationId, AnalysisIntent,
        ClaimId, ConfigDelta, ItemOutcome, JobPhase, JobProgress, MediaTool, Operation,
        OutputTarget, OverwriteDecision, QueueItem, QueueItemId, QueueItemState, Settings,
        TerminalStage, ToolLocationFailure, UnixMillis,
    };

    use super::{super::ViewSnapshot, *};

    fn analysis() -> AnalysisSnapshot {
        AnalysisSnapshot {
            current: Some(AnalysisGeneration {
                id: AnalysisGenerationId(1),
                roots: Vec::new(),
                activity: AnalysisActivity::Discovering,
                rows: BTreeMap::new(),
            }),
        }
    }

    fn missing_tools() -> ToolAvailability {
        ToolAvailability::Missing {
            failures: vec![ToolLocationFailure::NotOnSearchPath {
                tool: MediaTool::Ffmpeg,
            }],
        }
    }

    fn queue_item(state: QueueItemState) -> QueueItem {
        QueueItem {
            id: QueueItemId(1),
            last_run: match state {
                QueueItemState::Claimed { run_id, .. } | QueueItemState::Running { run_id, .. } => {
                    Some(run_id)
                }
                _ => None,
            },
            input: "fixture.mkv".into(),
            parameters: crfty_core::JobParameters {
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target: OutputTarget::Replace,
                overwrite: OverwriteDecision::FollowSettings,
            },
            state,
        }
    }

    #[test]
    fn a_view_snapshot_replaces_standing_state_after_reconnection() {
        let mut model = ReadModel {
            health: ReadHealth::Reconnecting,
            ..Default::default()
        };
        let run_id = RunId(2);
        let telemetry = Telemetry {
            run_id,
            sequence: 4,
            phase: JobPhase::Encoding,
            progress: JobProgress::OutputPositionMs(200),
            fps_centi: Some(500),
            eta_ms: Some(1000),
        };
        let mut app = AppSnapshot::default();
        app.durable.queue.push(queue_item(QueueItemState::Running {
            claim_id: ClaimId(1),
            run_id,
        }));
        app.settings.hardware_decode = false;
        let snapshot = ViewSnapshot {
            app,
            analysis: analysis(),
            tools: missing_tools(),
            session: SessionState::Running,
            aggregates: SessionAggregates {
                runs: crfty_core::RunTotals {
                    converted: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            telemetry: [(run_id, telemetry)].into(),
            degraded: None,
        };
        let changes = model.apply(DriverEvent::ViewSnapshot(Box::new(snapshot.clone())));
        assert_eq!(
            changes,
            ReadChanges {
                queue: true,
                history: true,
                analysis: true,
                tools: true,
                session: true,
                ..Default::default()
            }
        );
        assert_eq!(model.health, ReadHealth::Ready);
        assert_eq!(model.snapshot, snapshot.app);
        assert_eq!(model.analysis, snapshot.analysis);
        assert_eq!(model.tools, snapshot.tools);
        assert_eq!(model.session, snapshot.session);
        assert_eq!(model.aggregates, snapshot.aggregates);
        assert_eq!(model.telemetry, snapshot.telemetry);

        model.apply(DriverEvent::ViewSnapshot(Box::new(ViewSnapshot {
            app: AppSnapshot::default(),
            analysis: AnalysisSnapshot::default(),
            tools: ToolAvailability::default(),
            session: SessionState::Idle,
            aggregates: SessionAggregates::default(),
            telemetry: BTreeMap::new(),
            degraded: Some("Fixture degraded report".to_owned()),
        })));
        assert_eq!(model.snapshot, AppSnapshot::default());
        assert!(model.analysis.current.is_none());
        assert_eq!(model.tools, ToolAvailability::default());
        assert_eq!(model.session, SessionState::Idle);
        assert_eq!(model.aggregates, SessionAggregates::default());
        assert!(model.telemetry.is_empty());
        assert_eq!(
            model.health,
            ReadHealth::Degraded("Fixture degraded report".to_owned())
        );
    }

    #[test]
    fn committed_changes_update_the_baseline_and_report_invalidations() {
        let mut model = ReadModel::default();
        assert_eq!(model.health, ReadHealth::Starting);
        let item = queue_item(QueueItemState::Reserved {
            pending_index: 0,
            claim_id: ClaimId(1),
            run_id: RunId(2),
        });
        let mut app = AppSnapshot::default();
        app.durable.queue.push(item.clone());
        let changes = model.apply(DriverEvent::Snapshot(app));
        assert!(changes.queue && changes.history);
        assert_eq!(model.health, ReadHealth::Ready);
        assert_eq!(model.snapshot.durable.queue, [item]);

        let initial = model.revisions;
        let changes = model.apply(DriverEvent::Durable(DurableDelta::ItemFinished {
            stage: TerminalStage::Reservation,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Stopped,
            at: UnixMillis(1000),
            phase_spans: Vec::new(),
            searches: Vec::new(),
        }));
        assert!(changes.queue && !changes.history && !changes.statistics());
        assert_eq!(
            model.snapshot.durable.queue,
            [queue_item(QueueItemState::Finished(ItemOutcome::Stopped))]
        );
        assert_eq!(model.revisions, initial);
        let changes = model.apply(DriverEvent::HistoryChanged);
        assert!(changes.history && !changes.queue);
        assert_ne!(model.revisions.history, initial.history);
        assert_ne!(model.revisions.statistics, initial.statistics);
        assert_eq!(model.revisions.analysis, initial.analysis);

        let settings = Settings {
            hardware_decode: false,
            ..Default::default()
        };
        let changes = model.apply(DriverEvent::Config(ConfigDelta::SettingsChanged {
            settings: settings.clone(),
        }));
        assert_eq!(model.snapshot.settings, settings);
        assert_eq!(changes, ReadChanges::default());
    }

    #[test]
    fn live_updates_track_state_and_keep_notices_transient() {
        let mut model = ReadModel::default();
        let analysis = analysis();
        let changes = model.apply(DriverEvent::Ephemeral(EphemeralDelta::Analysis(
            AnalysisDelta::Reset {
                snapshot: Box::new(analysis.clone()),
            },
        )));
        assert!(changes.analysis);
        assert_eq!(model.analysis, analysis);

        let reports = model.revisions;
        assert_ne!(reports.analysis, 0);
        assert_eq!(reports.history, 0);
        assert_eq!(reports.statistics, 0);

        let tools = missing_tools();
        let changes = model.apply(DriverEvent::Ephemeral(EphemeralDelta::ToolsChanged(
            tools.clone(),
        )));
        assert!(changes.tools);
        assert_eq!(model.tools, tools);

        let changes = model.apply(DriverEvent::Ephemeral(EphemeralDelta::SessionChanged(
            SessionState::Running,
        )));
        assert!(changes.session);
        assert_eq!(model.session, SessionState::Running);
        let totals = SessionAggregates {
            runs: crfty_core::RunTotals {
                converted: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        model.apply(DriverEvent::Ephemeral(EphemeralDelta::SessionAggregates(
            totals,
        )));
        assert_eq!(model.aggregates, totals);

        let run_id = RunId(2);
        let telemetry = Telemetry {
            run_id,
            sequence: 5,
            phase: JobPhase::Finalizing,
            progress: JobProgress::Phase,
            fps_centi: None,
            eta_ms: None,
        };
        model.apply(DriverEvent::Ephemeral(EphemeralDelta::Telemetry(
            telemetry.clone(),
        )));
        assert_eq!(model.telemetry.get(&run_id), Some(&telemetry));
        model.apply(DriverEvent::Ephemeral(EphemeralDelta::TelemetryCleared {
            run_id,
        }));
        assert!(model.telemetry.is_empty());
        assert_eq!(model.revisions, reports);

        let changes = model.apply(DriverEvent::AbnormalShutdown);
        assert_eq!(changes.notice, Some(ReadNotice::AbnormalShutdown));
        let changes = model.apply(DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed {
            message: "Fixture worker failure".to_owned(),
        }));
        assert_eq!(changes.notice, Some(ReadNotice::WorkerCrashed));
        assert_eq!(model.health, ReadHealth::Starting);
        model.apply(DriverEvent::Degraded("Fixture unavailable".to_owned()));
        assert_eq!(
            model.health,
            ReadHealth::Degraded("Fixture unavailable".to_owned())
        );
        model.apply(DriverEvent::Fatal {
            message: "Fixture driver failure".to_owned(),
        });
        assert_eq!(
            model.health,
            ReadHealth::Fatal("Fixture driver failure".to_owned())
        );
    }
}

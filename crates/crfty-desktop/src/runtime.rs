pub(crate) mod controller;

use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::mpsc,
    thread,
    time::Duration,
};

use crfty_engine::driver::{
    CommandError, DriverEvent, Reply,
    read_model::{ReadChanges, ReadHealth, ReadModel, ReadNotice},
};
use eframe::egui;

use crate::statistics::Statistics;

const MAX_EVENTS_PER_FRAME: usize = 256;
const NOTICE_LIMIT: usize = 8;
const WORKER_SETTLE_REPAINT: Duration = Duration::from_millis(16);

pub(crate) struct Task<T> {
    output: mpsc::Receiver<Result<T, String>>,
    result: Option<Result<T, String>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Send + 'static> Task<T> {
    pub(crate) fn spawn(
        context: &egui::Context,
        name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        let context = context.clone();
        let (sender, output) = mpsc::channel();
        let thread = thread::Builder::new()
            .name(format!("crfty-{name}"))
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or_else(|_| {
                    tracing::error!(name, "desktop worker panicked");
                    Err(format!("{name} failed unexpectedly"))
                });
                if sender.send(result).is_ok() {
                    context.request_repaint();
                }
            })
            .map_err(|error| format!("Could not start {name}: {error}"))?;
        Ok(Self {
            output,
            result: None,
            thread: Some(thread),
        })
    }

    pub(crate) fn poll(&mut self, context: &egui::Context) -> Option<Result<T, String>> {
        if self.result.is_none() {
            self.result = Some(match self.output.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("Desktop worker disconnected".to_owned())
                }
            });
        }
        // The wake runs on the worker after publishing the result. A frame
        // may observe the result before the event-loop callback returns.
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            context.request_repaint_after(WORKER_SETTLE_REPAINT);
            return None;
        }
        self.join();
        self.result.take()
    }
}

impl<T> Task<T> {
    fn join(&mut self) {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("Desktop worker failed to settle");
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.join();
    }
}

#[derive(Clone, Copy)]
pub(crate) enum NoticeSeverity {
    Info,
    Warning,
    Error,
}

pub(crate) struct Notice {
    pub(crate) source: &'static str,
    pub(crate) severity: NoticeSeverity,
    pub(crate) message: String,
    pub(crate) at: jiff::Timestamp,
}

#[derive(Default)]
pub(crate) struct Model {
    pub(crate) read: ReadModel,
    pub(crate) statistics: Option<Statistics>,
    pub(crate) queue_revision: u64,
    pub(crate) history_revision: u64,
    pub(crate) history_browse_changed: bool,
    pub(crate) analysis_revision: u64,
    pub(crate) notices: VecDeque<Notice>,
    pub(crate) show_notice: bool,
}

pub(crate) enum EventDrain {
    CaughtUp,
    Backlog,
    Disconnected,
}

impl Model {
    pub(crate) fn drain_events(
        &mut self,
        events: &mpsc::Receiver<DriverEvent>,
        context: &egui::Context,
    ) -> EventDrain {
        for _ in 0..MAX_EVENTS_PER_FRAME {
            match events.try_recv() {
                Ok(event) => {
                    let changes = self.read.apply(event);
                    self.update_presentation(changes);
                }
                Err(mpsc::TryRecvError::Empty) => return EventDrain::CaughtUp,
                Err(mpsc::TryRecvError::Disconnected) => return EventDrain::Disconnected,
            }
        }
        context.request_repaint();
        EventDrain::Backlog
    }

    fn update_presentation(&mut self, changes: ReadChanges) {
        if changes.queue {
            self.queue_revision = self.queue_revision.wrapping_add(1);
        }
        self.history_browse_changed |= changes.history;
        if changes.history || changes.output {
            self.history_revision = self.history_revision.wrapping_add(1);
            self.statistics = None;
        }
        if changes.analysis {
            self.analysis_revision = self.analysis_revision.wrapping_add(1);
        }
        match changes.notice {
            Some(ReadNotice::AbnormalShutdown) => self.notice(
                "Startup",
                NoticeSeverity::Warning,
                "CRFty recovered after an interrupted shutdown.".to_owned(),
            ),
            Some(ReadNotice::SessionStartFailed) => self.notice(
                "Queue",
                NoticeSeverity::Error,
                "Could not start the queue worker. Try starting the queue again.".to_owned(),
            ),
            Some(ReadNotice::WorkerCrashed) => self.notice(
                "Engine",
                NoticeSeverity::Error,
                "The worker stopped unexpectedly. Reopen CRFty before resuming the queue."
                    .to_owned(),
            ),
            None => {}
        }
    }

    pub(crate) fn notice(
        &mut self,
        source: &'static str,
        severity: NoticeSeverity,
        message: String,
    ) {
        if self.notices.len() == NOTICE_LIMIT {
            self.notices.pop_front();
        }
        self.notices.push_back(Notice {
            source,
            severity,
            message,
            at: jiff::Timestamp::now(),
        });
        self.show_notice = true;
    }

    pub(crate) fn writable(&self) -> bool {
        matches!(self.read.health, ReadHealth::Ready)
    }
}

pub(crate) fn accepted(reply: Reply<()>) -> Result<(), String> {
    reply.map_err(|error| match error {
        CommandError::DurabilityUnknown { reason } => {
            format!("Commit could not be verified. {reason}")
        }
        CommandError::Rejected { .. } | CommandError::Submit(_) => error.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use crfty_core::{
        AnalysisIntent, AnalysisProfile, AppSnapshot, EphemeralDelta, ExecutionSettings, Operation,
        SessionCommand, ToolAvailability,
    };
    use crfty_engine::{
        coordinator::{EngineConfig, EngineRuntime, SleepPolicy, ToolsConfig},
        tools::discovery::DiscoveryEnvironment,
    };
    use std::time::Instant;

    use super::*;

    #[test]
    fn published_result_waits_for_thread_exit_without_waiting_in_poll() -> Result<(), String> {
        let context = egui::Context::default();
        let (publish, output) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        publish.send(Ok(42)).map_err(|error| error.to_string())?;
        let thread = thread::spawn(move || {
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let mut task = Task {
            output,
            result: None,
            thread: Some(thread),
        };
        let pending = task.poll(&context);
        release.send(()).map_err(|error| error.to_string())?;
        assert!(pending.is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(result) = task.poll(&context) {
                assert_eq!(result, Ok(42));
                return Ok(());
            }
            thread::yield_now();
        }
        Err("Published result did not settle".to_owned())
    }

    #[test]
    fn engine_events_wake_the_desktop_and_pending_work_survives_restart() -> Result<(), String> {
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let config = EngineConfig {
            data_dir: directory.path().to_path_buf(),
            config_path: directory.path().join("config.json"),
            tools: ToolsConfig::Discover(DiscoveryEnvironment::default()),
            execution: ExecutionSettings::production(AnalysisProfile::production(), false),
        };
        let context = egui::Context::default();
        let (notify, wake) = mpsc::channel();
        let engine = EngineRuntime::start_with_options(
            config.clone(),
            None,
            SleepPolicy::Allow,
            Default::default(),
            move || {
                let _ = notify.send(());
            },
        )
        .map_err(|error| error.to_string())?;
        let second_log_dir = directory.path().join("second-instance-logs");
        assert!(matches!(
            EngineRuntime::start_with_options(
                config.clone(),
                Some(&second_log_dir),
                SleepPolicy::Allow,
                Default::default(),
                || {}
            ),
            Err(crfty_engine::coordinator::EngineStartError::AlreadyRunning { .. })
        ));
        assert!(!second_log_dir.exists());

        let mut model = Model::default();
        settle(&engine, &wake, &mut model, &context, |model| {
            matches!(model.read.health, ReadHealth::Ready)
                && matches!(model.read.tools, ToolAvailability::Missing { .. })
        })?;

        let source = directory.path().join("fixture.mkv");
        std::fs::write(&source, b"desktop queue fixture").map_err(|error| error.to_string())?;
        let sender = &engine.commands;
        let summary = sender.queue_add_paths(
            vec![source.clone()],
            Operation::Convert,
            AnalysisIntent::ReuseIfFresh,
        )?;
        assert_eq!(summary.added, 1);
        assert!(summary.skipped.is_empty());
        wake.recv_timeout(Duration::from_secs(5))
            .map_err(|error| format!("The queue change did not wake the desktop: {error}"))?;
        settle(&engine, &wake, &mut model, &context, |model| {
            model.read.snapshot.durable.queue.len() == 1
        })?;
        let item = model
            .read
            .snapshot
            .durable
            .queue
            .first()
            .ok_or("Missing queued fixture")?;
        assert_eq!(item.input, source);
        let item_id = item.id;

        assert!(matches!(
            sender.submit_session(SessionCommand::Start),
            Err(CommandError::Rejected { .. })
        ));
        let statistics = sender.read_statistics(60)?;
        assert_eq!(statistics.utc_offset_minutes, 60);
        assert_eq!(statistics.converted_files, 0);
        engine.shutdown().map_err(|error| error.to_string())?;

        let engine = EngineRuntime::start(config).map_err(|error| error.to_string())?;
        let mut restarted = Model::default();
        restarted.drain_events(&engine.events, &context);
        assert_eq!(
            restarted
                .read
                .snapshot
                .durable
                .queue
                .first()
                .map(|item| item.id),
            Some(item_id)
        );
        Ok(())
    }

    #[test]
    fn notices_stay_bounded_and_omit_raw_engine_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut model = Model::default();
        let (sender, events) = mpsc::channel();
        let context = egui::Context::default();
        sender.send(DriverEvent::Snapshot(AppSnapshot::default()))?;
        for _ in 0..NOTICE_LIMIT + 3 {
            sender.send(DriverEvent::Ephemeral(EphemeralDelta::WorkerCrashed {
                message: "could not read /tmp/private-media.mkv".to_owned(),
            }))?;
        }
        model.drain_events(&events, &context);
        assert!(model.writable());
        sender.send(DriverEvent::Snapshot(AppSnapshot::default()))?;
        model.drain_events(&events, &context);
        assert_eq!(model.notices.len(), NOTICE_LIMIT);
        assert!(model.notices.iter().all(|notice| {
            matches!(notice.severity, NoticeSeverity::Error)
                && !notice.message.contains("private-media")
        }));
        Ok(())
    }

    fn settle(
        engine: &EngineRuntime,
        wake: &mpsc::Receiver<()>,
        model: &mut Model,
        context: &egui::Context,
        ready: impl Fn(&Model) -> bool,
    ) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            model.drain_events(&engine.events, context);
            if let ReadHealth::Fatal(message) = &model.read.health {
                return Err(message.clone());
            }
            if ready(model) {
                return Ok(());
            }
            wake.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| format!("Could not wait for a desktop engine event: {error}"))?;
        }
    }
}

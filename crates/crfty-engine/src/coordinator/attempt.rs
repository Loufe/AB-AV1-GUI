//! One supervised operation at a time. Cancellation remains registered until
//! the adapter has settled its process tree and returned a terminal report.

use std::time::{Duration, Instant};

use super::{
    output_flow::OutputRun,
    session::{JobServices, PhaseTracker, publish_phase},
    telemetry::{encode_rate_sample, output_position, search_trial},
};
use crate::{
    ab_av1::{
        JobTerminal, SearchOutcome, Telemetry as AdapterTelemetry,
        attempt::{EncodeAttempt, SearchAttempt},
    },
    job::{JobHandle, JobReport},
    rate::{RateSample, RateTracker},
};
use crfty_core::{FailureFacts, FailureKind, JobPhase, JobProgress, Telemetry};

const ADAPTER_REPORT_POLL_INTERVAL: Duration = Duration::from_millis(20);

impl JobServices<'_> {
    pub(super) fn encode_attempt(
        self,
        output: &mut OutputRun<'_>,
        attempt: EncodeAttempt,
    ) -> Result<JobReport<JobTerminal<()>, AdapterTelemetry>, FailureFacts> {
        let staging = self
            .commands
            .libraries
            .tool_output(output.transaction())
            .map_err(|error| FailureFacts::new(FailureKind::EncodeStart, error.to_string()))?;
        let handle = self
            .media
            .encode(&staging.path, attempt)
            .map_err(|error| FailureFacts::new(FailureKind::EncodeStart, error.to_string()))?;
        let tracker = output.tracker();
        publish_phase(self.commands, self.run.id(), tracker, JobPhase::Encoding);
        self.monitor(
            handle,
            tracker,
            (
                JobPhase::Encoding,
                self.input_duration_ms.map(|ms| ms as f64),
            ),
            |update| match update {
                AdapterTelemetry::Encode(encode) => {
                    Some((output_position(encode), Some(encode_rate_sample(encode))))
                }
                AdapterTelemetry::Search(_) => {
                    tracing::warn!("unexpected search progress while encoding");
                    None
                }
            },
        )
        .map_err(|message| FailureFacts::new(FailureKind::Internal, message))
    }

    pub(super) fn search_attempt(
        self,
        attempt: SearchAttempt<'_>,
        tracker: &mut PhaseTracker,
    ) -> Result<JobTerminal<SearchOutcome>, FailureFacts> {
        let target = attempt.target;
        let started_at = tracker.enter(JobPhase::Analyzing);
        self.commands.publish_telemetry(Telemetry {
            run_id: self.run.id(),
            sequence: tracker.next_sequence(),
            phase: JobPhase::Analyzing,
            progress: JobProgress::Search {
                target,
                started_at,
                last_trial: None,
            },
            fps_centi: None,
            eta_ms: None,
        });
        let handle = self
            .media
            .search(attempt)
            .map_err(|error| FailureFacts::new(FailureKind::SearchStart, error.to_string()))?;
        self.monitor(
            handle,
            tracker,
            (JobPhase::Analyzing, None),
            |update| match update {
                AdapterTelemetry::Search(trial) => Some((
                    JobProgress::Search {
                        target,
                        started_at,
                        last_trial: Some(search_trial(trial)),
                    },
                    None,
                )),
                AdapterTelemetry::Encode(_) => {
                    tracing::warn!("unexpected encode progress while searching");
                    None
                }
            },
        )
        .map(|report| report.terminal)
        .map_err(|message| FailureFacts::new(FailureKind::Internal, message))
    }

    pub(super) fn monitor<T: Send + 'static, P: Clone + PartialEq + Send + 'static>(
        self,
        mut handle: JobHandle<T, P>,
        tracker: &mut PhaseTracker,
        (phase, total_work): (JobPhase, Option<f64>),
        map: impl Fn(&P) -> Option<(JobProgress, Option<RateSample>)>,
    ) -> Result<JobReport<T, P>, String> {
        let _registration = self.run.register_adapter(handle.cancellation_source());
        let started = Instant::now();
        let mut rates = RateTracker::new(total_work);
        let mut last_update = None;
        let mut last_published = None;
        loop {
            if let Some(report) = handle
                .recv_report(ADAPTER_REPORT_POLL_INTERVAL)
                .map_err(|error| error.to_string())?
            {
                return Ok(report);
            }
            let Some(update) = handle.latest_telemetry() else {
                continue;
            };
            if last_update.as_ref() == Some(&update) {
                continue;
            }
            let mapped = map(&update);
            // Re-reading the same snapshot would flatten the measured rate between real updates.
            last_update = Some(update);
            let Some((progress, sample)) = mapped else {
                continue;
            };
            let elapsed = started.elapsed();
            if let Some(sample) = sample {
                rates.record(elapsed, &sample);
            }
            let published = (progress, rates.fps_centi(), rates.eta_ms(elapsed));
            if last_published.as_ref() != Some(&published) {
                self.commands.publish_telemetry(Telemetry {
                    run_id: self.run.id(),
                    sequence: tracker.next_sequence(),
                    phase,
                    progress: published.0.clone(),
                    fps_centi: published.1,
                    eta_ms: published.2,
                });
                last_published = Some(published);
            }
        }
    }
}

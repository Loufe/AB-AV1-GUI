//! The session loop and per-job dispatch: claiming work, routing it to the
//! encode or remux runner, and publishing phase and terminal transitions.

use std::{
    ops::ControlFlow,
    sync::{Arc, Mutex},
    time::Instant,
};

use crfty_core::{
    AttemptTrials, ClaimedJob, DurationMs, ItemOutcome, JobAction, JobPhase, JobProgress,
    LocatedTools, PhaseSpan, RunId, SessionFinish, SystemCommand, Telemetry, TerminalSkipReason,
    ToolVerification, WorkerCommand,
};

use crate::{
    ab_av1::{
        AbAv1Runtime,
        attempt::{EncodeAttempt, MediaRun},
    },
    driver::CommandSender,
    job::CancellationSource,
    output::OutputManager,
    tools::{
        MediaTools,
        probe::{ProbeOutcome, probe_capabilities},
    },
};

use super::job::{run_encode, run_remux, search_with_fallback};
use super::output_flow::{OutputRun, resolve_output_destination};
use super::supervision::{ActiveCancellation, RunScope};
use super::{EngineConfig, dispatch::DispatchFailure};
use crate::clock::now_millis;

#[derive(Clone, Copy)]
pub(super) struct JobServices<'a> {
    pub(super) commands: &'a CommandSender,
    pub(super) media: MediaRun<'a>,
    pub(super) tools: &'a MediaTools,
    /// The run's cancellation scope: probes borrow its signal and adapter
    /// jobs register with it, so Force Stop reaches both.
    pub(super) run: &'a RunScope<'a>,
    /// Input media duration from the claim-time preflight probe; the total
    /// the encode/remux output position runs toward, so the ETA's remaining
    /// work is known. `None` (probe failed or reported zero) means no ETA.
    pub(super) input_duration_ms: Option<u64>,
}

/// Per-job telemetry sequencing plus the evidence a run accumulates: its
/// monotonic phase spans and its settled searches. The evidence rides the
/// lossless terminal command; telemetry stays the lossy path.
pub(super) struct RunTracker {
    sequence: u64,
    current: Option<(JobPhase, Instant)>,
    spans: Vec<PhaseSpan>,
    searches: Vec<AttemptTrials>,
}

impl RunTracker {
    pub(super) fn new() -> Self {
        Self {
            sequence: 0,
            current: None,
            spans: Vec::new(),
            searches: Vec::new(),
        }
    }

    pub(super) fn next_sequence(&mut self) -> u64 {
        self.sequence = self.sequence.saturating_add(1);
        self.sequence
    }

    /// Starts measuring `phase`, closing the previous span. Re-entering the
    /// running phase is a no-op so repeated search attempts accumulate into
    /// one span instead of fragmenting.
    pub(super) fn enter(&mut self, phase: JobPhase) -> Instant {
        if let Some((active, entered)) = self.current
            && active == phase
        {
            return entered;
        }
        self.close_current();
        let entered = Instant::now();
        self.current = Some((phase, entered));
        entered
    }

    /// Keeps a settled search attempt whatever later becomes of the run.
    pub(super) fn searched(&mut self, attempt: AttemptTrials) {
        self.searches.push(attempt);
    }

    fn close_current(&mut self) {
        if let Some((phase, entered)) = self.current.take() {
            let elapsed = u64::try_from(entered.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.spans.push(PhaseSpan {
                phase,
                duration: DurationMs(elapsed),
            });
        }
    }

    fn finish(&mut self) -> Vec<PhaseSpan> {
        self.close_current();
        std::mem::take(&mut self.spans)
    }
}

pub(super) fn run_session(
    commands: &CommandSender,
    runtimes: &[Arc<AbAv1Runtime>],
    config: &EngineConfig,
    tools_slot: &Mutex<Option<LocatedTools>>,
    cancellation: &ActiveCancellation,
) -> Result<(), DispatchFailure> {
    // The reducer guards discovery until the session returns to idle, so all
    // claims and the capability probe use the same binaries.
    let located = crate::sync::lock(tools_slot).clone();
    let Some(located) = located else {
        // Unreachable past the reducer's session-start gate; finish the
        // session gracefully rather than reporting a worker crash.
        return finish_undispatched(commands);
    };
    let tools = MediaTools::from(&located);
    // The probe is the gate before the first claim (ADR-023): binaries that
    // cannot encode or score never reserve an item. The reducer composes the
    // reported revisions and decoders into every claim this session prepares.
    if config.tools.discovery().is_some() {
        let probe_cancellation = CancellationSource::new();
        let outcome = {
            let _registration = cancellation.register_probe(&probe_cancellation);
            probe_capabilities(&tools, &probe_cancellation.token())
        };
        let verification = match outcome {
            ProbeOutcome::Verified {
                revisions,
                hardware_decoders,
            } => ToolVerification::Verified {
                revisions,
                hardware_decoders,
            },
            ProbeOutcome::Failed(failure) => ToolVerification::Failed(failure),
            ProbeOutcome::Cancelled => {
                return finish_undispatched(commands);
            }
        };
        let verified = match &verification {
            ToolVerification::Verified { .. } => true,
            ToolVerification::Failed(failure) => {
                tracing::warn!("media tools failed verification: {}", failure.summary());
                false
            }
            ToolVerification::Pending => false,
        };
        commands.submit_system(SystemCommand::ToolsProbed {
            tools: located,
            verification,
        })?;
        if !verified {
            return finish_undispatched(commands);
        }
    }
    super::dispatch::run(commands, runtimes, &tools, cancellation)
}

pub(super) fn process_job(
    commands: &CommandSender,
    runtime: &AbAv1Runtime,
    tools: &MediaTools,
    run: &RunScope<'_>,
    job: &ClaimedJob,
    input: &std::path::Path,
    input_duration_ms: Option<u64>,
) -> Result<(), DispatchFailure> {
    let mut tracker = RunTracker::new();
    let scratch = std::env::temp_dir();
    let services = JobServices {
        commands,
        media: MediaRun::direct(runtime, tools, input, &scratch),
        tools,
        run,
        input_duration_ms,
    };
    publish_phase(commands, job.spec.run_id, &mut tracker, JobPhase::Preparing);
    let output_manager = || {
        OutputManager::for_media(
            Some(tools.ffprobe.clone()),
            run.probes(),
            commands.libraries.clone(),
        )
    };
    match &job.spec.action {
        JobAction::Skip { reason } => {
            terminal(
                commands,
                job,
                &mut tracker,
                ItemOutcome::Skipped {
                    reason: TerminalSkipReason::Policy(*reason),
                },
                None,
            )?;
            return Ok(());
        }
        JobAction::Remux => {
            let destination = match resolve_output_destination(commands, job) {
                Ok(destination) => destination,
                Err(outcome) => return terminal(commands, job, &mut tracker, outcome, None),
            };
            let output =
                match OutputRun::begin(commands, job, &mut tracker, output_manager(), destination)?
                {
                    ControlFlow::Continue(output) => output,
                    ControlFlow::Break(outcome) => {
                        return terminal(commands, job, &mut tracker, outcome, None);
                    }
                };
            return run_remux(services, job, output);
        }
        JobAction::Analyze { .. } | JobAction::Encode { .. } => {}
    }

    let destination = if matches!(job.spec.action, JobAction::Encode { .. }) {
        let destination = match resolve_output_destination(commands, job) {
            Ok(destination) => destination,
            Err(outcome) => return terminal(commands, job, &mut tracker, outcome, None),
        };
        Some(destination)
    } else {
        None
    };
    let attempt = if let Some(selected) = job.spec.action.selected_analysis() {
        EncodeAttempt::from(selected)
    } else {
        let searched = match search_with_fallback(services, job, &mut tracker) {
            Ok(result) => result,
            Err(outcome) => {
                terminal(commands, job, &mut tracker, outcome, None)?;
                return Ok(());
            }
        };
        let attempt = EncodeAttempt::from(&searched);
        commands.submit_worker(WorkerCommand::RecordAnalysis {
            worker_probes: commands.workers.probe_tokens(),
            at: crate::clock::now_millis(),
            item_id: job.spec.item_id,
            claim_id: job.spec.claim_id,
            run_id: job.spec.run_id,
            result: Box::new(searched),
        })?;
        attempt
    };
    if matches!(job.spec.action, JobAction::Analyze { .. }) {
        publish_phase(
            commands,
            job.spec.run_id,
            &mut tracker,
            JobPhase::Finalizing,
        );
        terminal(commands, job, &mut tracker, ItemOutcome::Analyzed, None)?;
        return Ok(());
    }

    let Some(destination) = destination else {
        return Err(DispatchFailure::Invariant(
            "encode job has no resolved output destination",
        ));
    };
    let output = match OutputRun::begin(commands, job, &mut tracker, output_manager(), destination)?
    {
        ControlFlow::Continue(output) => output,
        ControlFlow::Break(outcome) => return terminal(commands, job, &mut tracker, outcome, None),
    };
    run_encode(services, job, output, attempt)
}

pub(super) fn terminal(
    commands: &CommandSender,
    job: &ClaimedJob,
    tracker: &mut RunTracker,
    outcome: ItemOutcome,
    final_telemetry: Option<Telemetry>,
) -> Result<(), DispatchFailure> {
    commands.submit_worker(WorkerCommand::Terminal {
        item_id: job.spec.item_id,
        claim_id: job.spec.claim_id,
        run_id: job.spec.run_id,
        outcome,
        at: now_millis(),
        phase_spans: tracker.finish(),
        searches: std::mem::take(&mut tracker.searches),
        final_telemetry,
    })?;
    Ok(())
}

/// Wraps a final adapter progress value for the lossless terminal command.
/// Rate is live display state, meaningless once the run is over, so the
/// terminal record never carries one.
pub(super) fn map_progress(
    run_id: RunId,
    tracker: &mut RunTracker,
    phase: JobPhase,
    progress: Option<JobProgress>,
) -> Option<Telemetry> {
    progress.map(|progress| Telemetry {
        run_id,
        sequence: tracker.next_sequence(),
        phase,
        progress,
        fps_centi: None,
        eta_ms: None,
    })
}

pub(super) fn publish_search_started(
    commands: &CommandSender,
    run_id: RunId,
    tracker: &mut RunTracker,
    target: crfty_core::QualityTarget,
) -> Instant {
    let started_at = tracker.enter(JobPhase::Analyzing);
    commands.publish_telemetry(Telemetry {
        run_id,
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
    started_at
}

pub(super) fn publish_phase(
    commands: &CommandSender,
    run_id: RunId,
    tracker: &mut RunTracker,
    phase: JobPhase,
) {
    tracker.enter(phase);
    commands.publish_telemetry(Telemetry {
        run_id,
        sequence: tracker.next_sequence(),
        phase,
        progress: JobProgress::Phase,
        fps_centi: None,
        eta_ms: None,
    });
}

/// Ends a session whose dispatcher never started, so no one remains to
/// serve a session that continues.
fn finish_undispatched(commands: &CommandSender) -> Result<(), DispatchFailure> {
    match commands.finish_session()? {
        SessionFinish::Ended => Ok(()),
        SessionFinish::Continue => Err(DispatchFailure::Invariant(
            "dispatcher cannot continue after a failed or cancelled probe",
        )),
    }
}

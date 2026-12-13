//! Worker sessions hold only volatile authority. The queue writer persists an
//! exclusive source hold before any attempt can become visible to a worker.
//! Losing a lease revokes that authority but cannot prove process settlement.

pub mod executor;

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisAttempt, AnalysisProfile, AnalysisResult, CRF_FIXED_SCALE, ClaimId, Command, Crf,
    DecodeMode, ExecutionSettings, ExecutionSlotId, HardwareDecoder, MediaObservation,
    QualityScore, QualityTarget, QueueItemId, Reply, ReservedJob, RunId, SearchMeasurement,
    SourceAssessment, ToolRevisions, WorkerCommand,
};
use serde::{Deserialize, Serialize};

use crate::{
    driver::{CommandSender, SubmitError},
    job::Cancellation,
};

const LEASE: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 16;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub platform: crfty_core::WorkerPlatform,
    pub ab_av1_digest: String,
    pub ffmpeg_digest: String,
    pub hardware_decoders: BTreeSet<HardwareDecoder>,
}

impl Capabilities {
    pub fn supports(&self, profile: &AnalysisProfile) -> bool {
        let revisions = self.revisions();
        profile.validate().is_ok()
            && profile.ab_av1_revision == revisions.ab_av1
            && profile.ffmpeg_revision == revisions.ffmpeg
            && profile.encoder_revision == revisions.encoder
            && match profile.decode_mode {
                DecodeMode::Software => true,
                DecodeMode::Hardware(decoder) => self.hardware_decoders.contains(&decoder),
            }
    }

    fn valid(&self) -> bool {
        [&self.ab_av1_digest, &self.ffmpeg_digest]
            .iter()
            .all(|digest| digest.len() == 128 && digest.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    fn revisions(&self) -> ToolRevisions {
        ToolRevisions {
            ab_av1: format!("blake2b:{}", self.ab_av1_digest.to_ascii_lowercase()),
            ffmpeg: format!("blake2b:{}", self.ffmpeg_digest.to_ascii_lowercase()),
            encoder: format!("blake2b:{}", self.ffmpeg_digest.to_ascii_lowercase()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Session([u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub slot: ExecutionSlotId,
    pub claim: ClaimId,
    pub run: RunId,
    pub number: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Search { target: QualityTarget },
    Encode { crf: Crf },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Searched {
        crf: Crf,
        score: QualityScore,
        predicted_size: u64,
        predicted_percent_basis_points: u32,
        predicted_duration_ms: u64,
        from_cache: bool,
    },
    Encoded {
        bytes: u64,
    },
    NoMatch,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub step: Step,
    pub elapsed_ms: u64,
    pub outcome: Outcome,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Register {
        nonce: [u8; 32],
        capabilities: Capabilities,
    },
    Poll {
        session: Session,
    },
    Renew {
        session: Session,
    },
    Report {
        session: Session,
        report: Report,
    },
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    Registered {
        session: Session,
        slot: ExecutionSlotId,
        lease_seconds: u64,
    },
    Idle,
    Waiting {
        previous: Step,
    },
    Attempt {
        step: Step,
        operation: Operation,
        profile: AnalysisProfile,
    },
    Cancel {
        step: Step,
    },
    Accepted,
    Rejected,
}

struct Attempt {
    step: Step,
    operation: Operation,
    profile: AnalysisProfile,
    // A report accepted under a live lease survives expiry while the
    // coordinator is still processing the preceding exchange.
    report: OnceLock<Report>,
}

impl Attempt {
    fn accepts(&self, report: Report) -> bool {
        self.step == report.step
            && match (self.operation, report.outcome) {
                (
                    Operation::Search { .. },
                    Outcome::Searched {
                        score,
                        crf,
                        predicted_size,
                        ..
                    },
                ) => {
                    self.profile.metric.validate_score(score).is_ok()
                        && crf.0 <= crate::ab_av1::MAX_CRF * CRF_FIXED_SCALE
                        && predicted_size > 0
                }
                (Operation::Search { .. }, Outcome::NoMatch) => true,
                (Operation::Encode { .. }, Outcome::Encoded { bytes }) => bytes > 0,
                (_, Outcome::Failed | Outcome::Cancelled) => true,
                _ => false,
            }
    }
}

struct Worker {
    slot: ExecutionSlotId,
    nonce: [u8; 32],
    capabilities: Capabilities,
    expires: Instant,
    reserved: bool,
    active: Option<Arc<Attempt>>,
    cancellation: Option<Cancellation>,
    last: Option<Report>,
}

impl Worker {
    fn exchange(&mut self, request: Request) -> Response {
        let cancelled = self
            .cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled);
        if let Request::Report { report, .. } = request {
            if self.last == Some(report) {
                return Response::Accepted;
            }
            let Some(active) = &self.active else {
                return Response::Rejected;
            };
            if !active.accepts(report)
                || (cancelled && report.outcome != Outcome::Cancelled)
                || active.report.set(report).is_err()
            {
                return Response::Rejected;
            }
            self.active = None;
            self.last = Some(report);
            return Response::Accepted;
        }
        let Some(attempt) = &self.active else {
            if self.reserved
                && self.cancellation.is_some()
                && let Some(report) = self.last
            {
                return Response::Waiting {
                    previous: report.step,
                };
            }
            return Response::Idle;
        };
        if cancelled {
            return Response::Cancel { step: attempt.step };
        }
        if matches!(request, Request::Renew { .. }) {
            return Response::Accepted;
        }
        Response::Attempt {
            step: attempt.step,
            operation: attempt.operation,
            profile: attempt.profile.clone(),
        }
    }
}

struct Registry {
    sessions: BTreeMap<Session, Worker>,
    next_slot: ExecutionSlotId,
    now: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Registry {
    fn expire(&mut self) -> Instant {
        let now = (self.now)();
        self.sessions.retain(|_, worker| worker.expires > now);
        now
    }

    fn exchange(&mut self, request: Request) -> Option<Response> {
        let now = self.expire();
        let session = match request {
            Request::Register {
                nonce,
                capabilities,
            } => {
                if !capabilities.valid() {
                    return None;
                }
                let lease_seconds = LEASE.as_secs();
                if let Some((&session, worker)) = self
                    .sessions
                    .iter_mut()
                    .find(|(_, worker)| worker.nonce == nonce)
                {
                    if worker.capabilities != capabilities {
                        return None;
                    }
                    worker.expires = now + LEASE;
                    return Some(Response::Registered {
                        session,
                        slot: worker.slot,
                        lease_seconds,
                    });
                }
                if self.sessions.len() >= MAX_SESSIONS {
                    return None;
                }
                let mut id = [0; 32];
                if let Err(error) = getrandom::fill(&mut id) {
                    tracing::error!(%error, "Could not generate worker session");
                    return None;
                }
                let session = Session(id);
                let slot = self.next_slot;
                self.next_slot = ExecutionSlotId(slot.0.checked_add(1)?);
                self.sessions.insert(
                    session,
                    Worker {
                        nonce,
                        capabilities,
                        slot,
                        expires: now + LEASE,
                        reserved: false,
                        active: None,
                        last: None,
                        cancellation: None,
                    },
                );
                return Some(Response::Registered {
                    session,
                    slot,
                    lease_seconds,
                });
            }
            Request::Renew { session }
            | Request::Poll { session }
            | Request::Report { session, .. } => session,
        };
        let worker = self.sessions.get_mut(&session)?;
        let response = worker.exchange(request);
        if response != Response::Rejected {
            worker.expires = now + LEASE;
        }
        Some(response)
    }
}

#[derive(Clone)]
pub struct WorkerPool(Arc<Mutex<Registry>>);

impl Default for WorkerPool {
    fn default() -> Self {
        Self::with_clock(Instant::now)
    }
}

impl WorkerPool {
    pub fn with_clock(now: impl Fn() -> Instant + Send + Sync + 'static) -> Self {
        Self(Arc::new(Mutex::new(Registry {
            sessions: BTreeMap::new(),
            next_slot: ExecutionSlotId::FIRST_REMOTE,
            now: Box::new(now),
        })))
    }

    pub fn handle(&self, request: Request) -> Response {
        self.0
            .lock()
            .ok()
            .and_then(|mut registry| registry.exchange(request))
            .unwrap_or(Response::Rejected)
    }

    /// Called by the coordinator only. HTTP handlers never choose an item.
    pub fn reserve(&self) -> Option<RemoteSlot> {
        let mut registry = self.0.lock().ok()?;
        registry.expire();
        let (&session, worker) = registry.sessions.iter_mut().find(|(_, w)| !w.reserved)?;
        worker.reserved = true;
        Some(RemoteSlot {
            pool: self.clone(),
            session,
            slot: worker.slot,
            capabilities: worker.capabilities.clone(),
            binding: None,
            awaiting: None,
        })
    }
}

struct Binding {
    step: Step,
    item_id: QueueItemId,
    execution: ExecutionSettings,
    analysis: Analysis,
    cancellation: Cancellation,
    writer: CommandSender,
}

enum Analysis {
    Searching,
    Pending(Box<AnalysisResult>),
    Recorded { crf: Crf, decoder: DecodeMode },
    Rejected,
}

impl Analysis {
    fn recorded(result: &AnalysisResult) -> Self {
        Self::Recorded {
            crf: result.measurement.crf,
            decoder: result.profile.decode_mode,
        }
    }

    fn permits(
        &self,
        operation: Operation,
        decoder: DecodeMode,
        execution: &ExecutionSettings,
    ) -> bool {
        match (self, operation) {
            (Self::Searching, Operation::Search { target }) => {
                (execution.fallback_floor..=execution.requested_target).contains(&target)
                    && (decoder == execution.profile.decode_mode || decoder == DecodeMode::Software)
            }
            (
                Self::Recorded {
                    crf,
                    decoder: measured,
                },
                Operation::Encode { crf: requested },
            ) => *crf == requested && (decoder == *measured || decoder == DecodeMode::Software),
            _ => false,
        }
    }
}

/// Losing this owner while a step is outstanding invalidates the session.
/// Only an explicit settled report lets the writer release the source.
pub struct RemoteSlot {
    pool: WorkerPool,
    session: Session,
    slot: ExecutionSlotId,
    capabilities: Capabilities,
    binding: Option<Binding>,
    awaiting: Option<Arc<Attempt>>,
}

impl RemoteSlot {
    pub fn prepare(
        &mut self,
        commands: &CommandSender,
        job: &ReservedJob,
        observation: Box<MediaObservation>,
        cancellation: Cancellation,
    ) -> Result<Reply, String> {
        if self.binding.is_some() || cancellation.is_cancelled() || !self.connected() {
            return Ok(Reply::Rejected {
                reason: "worker slot unavailable".into(),
            });
        }
        let reply = commands.admit(
            job,
            WorkerCommand::PrepareRemote {
                platform: self.capabilities.platform,
                slot: self.slot,
                item_id: job.item_id,
                claim_id: job.claim_id,
                run_id: job.run_id,
                observation,
                revisions: self.capabilities.revisions(),
                hardware_decoders: self.capabilities.hardware_decoders.clone(),
            },
        )?;
        if let Reply::Claimed(Some(claim)) = &reply {
            self.binding = Some(Binding {
                step: Step {
                    slot: self.slot,
                    claim: job.claim_id,
                    run: job.run_id,
                    number: 0,
                },
                item_id: job.item_id,
                execution: claim.spec.execution.clone(),
                analysis: claim
                    .spec
                    .action
                    .selected_analysis()
                    .map_or(Analysis::Searching, Analysis::recorded),
                cancellation,
                writer: commands.clone(),
            });
        }
        Ok(reply)
    }

    pub fn connected(&self) -> bool {
        self.pool.0.lock().is_ok_and(|mut registry| {
            registry.expire();
            registry.sessions.contains_key(&self.session)
        })
    }

    pub fn authorize(
        &mut self,
        operation: Operation,
        decoder: DecodeMode,
    ) -> Result<Step, &'static str> {
        let Binding {
            step,
            execution,
            analysis,
            cancellation,
            ..
        } = self
            .binding
            .as_mut()
            .ok_or("no committed remote assignment")?;
        let mut registry = self.pool.0.lock().map_err(|_| "worker registry failed")?;
        registry.expire();
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or("worker expired")?;
        if self.awaiting.is_some()
            || cancellation.is_cancelled()
            || !analysis.permits(operation, decoder, execution)
        {
            return Err("attempt is not authorized");
        }
        step.number = step
            .number
            .checked_add(1)
            .ok_or("attempt sequence exhausted")?;
        let mut profile = execution.profile.clone();
        profile.decode_mode = decoder;
        worker.cancellation = Some(cancellation.clone());
        let attempt = Arc::new(Attempt {
            step: *step,
            operation,
            profile,
            report: OnceLock::new(),
        });
        worker.active = Some(Arc::clone(&attempt));
        self.awaiting = Some(attempt);
        Ok(*step)
    }

    pub fn take_report(&mut self) -> Result<Option<Report>, &'static str> {
        let connected = self.connected();
        let Some(attempt) = &self.awaiting else {
            return Ok(None);
        };
        let Some(&report) = attempt.report.get() else {
            return connected.then_some(None).ok_or("worker expired");
        };
        if let (
            Operation::Search { target },
            Outcome::Searched {
                crf,
                score,
                predicted_size,
                predicted_percent_basis_points,
                predicted_duration_ms,
                from_cache,
            },
        ) = (attempt.operation, report.outcome)
        {
            let binding = self
                .binding
                .as_mut()
                .ok_or("no committed remote assignment")?;
            binding.analysis = Analysis::Pending(Box::new(AnalysisResult {
                requested_target: binding.execution.requested_target,
                successful_target: target,
                fallback_floor: binding.execution.fallback_floor,
                fallback_step: binding.execution.fallback_step,
                failed_attempts: Vec::new(),
                measurement: SearchMeasurement {
                    crf,
                    score,
                    predicted_size,
                    predicted_percent_basis_points,
                    predicted_duration_ms,
                    from_cache,
                },
                profile: attempt.profile.clone(),
            }));
        }
        self.awaiting = None;
        Ok(Some(report))
    }

    /// The coordinator supplies source continuity and retry history. Only the
    /// accepted step determines the measurement, tool profile and target.
    pub fn record_analysis(
        &mut self,
        assessment: SourceAssessment,
        failed_attempts: Vec<AnalysisAttempt>,
    ) -> Result<Reply, SubmitError> {
        let Some(binding) = &mut self.binding else {
            return Ok(Reply::Rejected {
                reason: "no committed remote assignment".into(),
            });
        };
        let current = std::mem::replace(&mut binding.analysis, Analysis::Rejected);
        let Analysis::Pending(mut result) = current else {
            binding.analysis = current;
            return Ok(Reply::Rejected {
                reason: "no settled search to record".into(),
            });
        };
        result.failed_attempts = failed_attempts;
        let recorded = Analysis::recorded(&result);
        let reply = binding
            .writer
            .submit(Command::Worker(WorkerCommand::RecordAnalysis {
                item_id: binding.item_id,
                claim_id: binding.step.claim,
                run_id: binding.step.run,
                result,
                assessment,
            }))?;
        if reply == Reply::Accepted {
            binding.analysis = recorded;
        }
        Ok(reply)
    }

    pub fn settle(mut self) -> Result<Reply, SubmitError> {
        let Some(Binding { step, writer, .. }) = self.binding.take() else {
            return Ok(Reply::Rejected {
                reason: "no committed remote assignment".into(),
            });
        };
        if self.awaiting.is_some() {
            return Ok(Reply::Rejected {
                reason: "worker termination is unconfirmed".into(),
            });
        }
        writer.submit(Command::Worker(WorkerCommand::RemoteSettled {
            run_id: step.run,
        }))
    }
}

impl Drop for RemoteSlot {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.pool.0.lock() {
            if self.awaiting.is_some() {
                registry.sessions.remove(&self.session);
            } else if let Some(worker) = registry.sessions.get_mut(&self.session) {
                worker.reserved = false;
                worker.cancellation = None;
            }
        }
    }
}

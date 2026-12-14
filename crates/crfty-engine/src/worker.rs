//! Worker sessions hold only volatile authority. The queue writer persists an
//! exclusive source hold before any attempt can become visible to a worker.
//! Losing a lease revokes that authority but cannot prove process settlement.

pub mod executor;
mod transfer;

pub(crate) use transfer::Source;
pub use transfer::{CandidateUpload, WorkerInput};

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisAttempt, AnalysisProfile, AnalysisResult, CRF_FIXED_SCALE, ClaimId, Command, Crf,
    DecodeMode, ExecutionSettings, ExecutionSlotId, HardwareDecoder, MediaObservation, Preparation,
    QualityTarget, QueueItemId, ReservedJob, RunId, SearchMeasurement, SourceAssessment,
    ToolRevisions, WorkerCommand,
};
use serde::{Deserialize, Serialize};

use crate::{
    driver::{CommandError, CommandSender, Reply},
    job::{Cancellation, CancellationSource},
    output::VerifiedStage,
};

use self::transfer::{Upload, UploadProgress};

const LEASE: Duration = Duration::from_secs(30);
const TRANSFER_STALL: Duration = Duration::from_secs(30);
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

/// A settled attempt. `InvalidMeasurement` is a search whose result no
/// measurement can hold; as on a local slot it ends the search. After
/// `Failed` the coordinator may retry a hardware-decode attempt in software.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Outcome {
    Searched(SearchMeasurement),
    Encoded { bytes: u64 },
    NoMatch { last: Option<SearchMeasurement> },
    InvalidMeasurement,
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

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Shutdown {
    Drain,
    Stop,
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
    Ready {
        session: Session,
        after: Option<RunId>,
    },
    Renew {
        session: Session,
    },
    Shutdown {
        session: Session,
        action: Shutdown,
    },
    Report {
        session: Session,
        report: Report,
    },
    Settlement {
        session: Session,
        step: Step,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Settlement {
    Pending,
    Accepted,
    Rejected,
    Unknown,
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
    Closing,
    Closed,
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
    Settlement(Settlement),
}

struct Attempt {
    step: Step,
    operation: Operation,
    profile: AnalysisProfile,
    // A report accepted under a live lease survives expiry while the
    // coordinator is still processing the preceding exchange.
    report: OnceLock<Report>,
    revoked_at: OnceLock<Instant>,
    upload: Option<Upload>,
}

impl Attempt {
    fn accepts(&self, report: Report) -> bool {
        self.step == report.step
            && match (self.operation, report.outcome) {
                (Operation::Search { .. }, Outcome::Searched(measurement)) => {
                    measurement.predicted_size > 0 && self.valid_measurement(measurement)
                }
                (Operation::Search { .. }, Outcome::NoMatch { last }) => {
                    last.is_none_or(|measurement| self.valid_measurement(measurement))
                }
                (Operation::Search { .. }, Outcome::InvalidMeasurement) => true,
                (_, Outcome::Failed | Outcome::Cancelled) => true,
                _ => false,
            }
    }

    fn valid_measurement(&self, measurement: SearchMeasurement) -> bool {
        measurement.background_cores.is_none()
            && measurement.validate(self.profile.metric).is_ok()
            && measurement.crf.0 <= crate::ab_av1::MAX_CRF * CRF_FIXED_SCALE
    }
}

struct Worker {
    slot: ExecutionSlotId,
    nonce: [u8; 32],
    capabilities: Capabilities,
    expires: Instant,
    reservation: Reservation,
    // Each offer is tied to the run the worker has finished cleaning up.
    ready: bool,
    last_ready: Option<Option<RunId>>,
    shutdown: Option<Shutdown>,
    active: Option<Arc<Attempt>>,
    last: Option<Report>,
    source: Option<Arc<Source>>,
    last_upload: Option<Arc<Attempt>>,
    previous_upload: Option<Step>,
}

enum Reservation {
    Available,
    Reserved,
    Preparing,
    Bound {
        run: RunId,
        cancel: CancellationSource,
    },
}

impl Worker {
    fn available(&self) -> bool {
        self.ready && self.shutdown.is_none() && self.settled()
    }

    fn settled(&self) -> bool {
        matches!(self.reservation, Reservation::Available)
            && !self.last_upload.as_ref().is_some_and(|attempt| {
                attempt.upload.as_ref().is_some_and(|upload| {
                    upload.settlement.get() == Some(&Settlement::Accepted)
                        && upload.acknowledged.get().is_none()
                })
            })
    }

    fn closed(&self) -> bool {
        self.shutdown.is_some() && self.settled()
    }

    fn shutdown(&mut self, action: Shutdown, now: Instant) {
        if self.shutdown.is_none() || action == Shutdown::Stop {
            self.shutdown = Some(action);
        }
        if let Reservation::Bound { cancel, .. } = &self.reservation
            && self.shutdown == Some(Shutdown::Stop)
        {
            cancel.cancel();
            self.live(now);
        }
    }

    fn live(&self, now: Instant) -> bool {
        if self.expires <= now {
            return false;
        }
        let Some(attempt) = &self.active else {
            return true;
        };
        if matches!(&self.reservation, Reservation::Bound { cancel, .. } if cancel.token().is_cancelled())
            || attempt
                .upload
                .as_ref()
                .is_some_and(|upload| upload.stalled(now))
        {
            attempt.revoked_at.get_or_init(|| now);
            if let Some(upload) = &attempt.upload {
                upload.close_unused_stage();
            }
        }
        attempt
            .revoked_at
            .get()
            .is_none_or(|revoked| *revoked + LEASE > now)
    }

    fn exchange(&mut self, request: Request) -> Response {
        if let Request::Report { report, .. } = request {
            if self.last == Some(report) {
                return Response::Accepted;
            }
            let Some(active) = &self.active else {
                return Response::Rejected;
            };
            if !active.accepts(report)
                || (active.revoked_at.get().is_some() && report.outcome != Outcome::Cancelled)
                || active.report.set(report).is_err()
            {
                return Response::Rejected;
            }
            if let Some(upload) = &active.upload {
                upload.close_unused_stage();
            }
            self.active = None;
            self.last = Some(report);
            return Response::Accepted;
        }
        if self.closed() {
            return Response::Closed;
        }
        let Some(attempt) = &self.active else {
            if matches!(request, Request::Renew { .. }) {
                return Response::Accepted;
            }
            if let Reservation::Bound { run, .. } = self.reservation
                && let Some(report) = self.last
                && report.step.run == run
            {
                return Response::Waiting {
                    previous: report.step,
                };
            }
            if self.shutdown.is_some() {
                return Response::Closing;
            }
            return Response::Idle;
        };
        if attempt.revoked_at.get().is_some() {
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
    ready: Option<Box<dyn Fn() + Send>>,
}

impl Registry {
    fn expire(&mut self) -> Instant {
        let now = (self.now)();
        self.sessions.retain(|_, worker| worker.live(now));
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
                    let closed = self.sessions.iter().find(|(_, worker)| worker.closed());
                    let (&closed, _) = closed?;
                    self.sessions.remove(&closed);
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
                        reservation: Reservation::Available,
                        ready: false,
                        last_ready: None,
                        shutdown: None,
                        active: None,
                        last: None,
                        source: None,
                        last_upload: None,
                        previous_upload: None,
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
            Request::Ready { session, after } => {
                let worker = self.sessions.get_mut(&session)?;
                if worker.shutdown.is_some() {
                    return None;
                }
                if worker.last_ready == Some(after) {
                    worker.expires = now + LEASE;
                    return Some(Response::Accepted);
                }
                if !worker.settled() || worker.last.map(|report| report.step.run) != after {
                    return None;
                }
                worker.ready = true;
                worker.last_ready = Some(after);
                worker.expires = now + LEASE;
                if let Some(ready) = &self.ready {
                    ready();
                }
                return Some(Response::Accepted);
            }
            Request::Shutdown { session, action } => {
                let worker = self.sessions.get_mut(&session)?;
                worker.expires = now + LEASE;
                let previous = worker.shutdown;
                worker.shutdown(action, now);
                if worker.shutdown != previous
                    && let Some(ready) = &self.ready
                {
                    ready();
                }
                return Some(if worker.closed() {
                    Response::Closed
                } else {
                    Response::Accepted
                });
            }
            Request::Settlement { session, step } => {
                return Some(Response::Settlement(self.settlement(session, step, now)));
            }
        };
        let worker = self.sessions.get_mut(&session)?;
        let response = worker.exchange(request);
        if response != Response::Rejected {
            worker.expires = now + LEASE;
        }
        Some(response)
    }

    fn settlement(&mut self, session: Session, step: Step, now: Instant) -> Settlement {
        let Some(worker) = self.sessions.get_mut(&session) else {
            return Settlement::Unknown;
        };
        if worker.previous_upload == Some(step) {
            return Settlement::Accepted;
        }
        let Some(attempt) = worker
            .last_upload
            .as_ref()
            .filter(|attempt| attempt.step == step)
        else {
            return Settlement::Unknown;
        };
        let Some(upload) = &attempt.upload else {
            return Settlement::Unknown;
        };
        if let Some(result) = upload.settlement.get() {
            if upload.acknowledged.set(()).is_ok()
                && let Some(ready) = &self.ready
            {
                ready();
            }
            worker.expires = now + LEASE;
            return *result;
        }
        if attempt.revoked_at.get().is_some()
            || attempt
                .report
                .get()
                .is_some_and(|report| !matches!(report.outcome, Outcome::Encoded { .. }))
        {
            Settlement::Rejected
        } else if upload.progress().is_some() {
            worker.expires = now + LEASE;
            Settlement::Pending
        } else {
            Settlement::Unknown
        }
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
            ready: None,
        })))
    }

    pub fn handle(&self, request: Request) -> Response {
        self.0
            .lock()
            .ok()
            .and_then(|mut registry| registry.exchange(request))
            .unwrap_or(Response::Rejected)
    }

    pub fn settlement(&self, session: Session, step: Step) -> Settlement {
        self.0.lock().map_or(Settlement::Unknown, |mut registry| {
            let now = registry.expire();
            registry.settlement(session, step, now)
        })
    }

    pub(crate) fn subscribe(&self, wake: impl Fn() + Send + 'static) {
        if let Ok(mut registry) = self.0.lock() {
            registry.ready = Some(Box::new(wake));
        }
    }

    pub(crate) fn unsubscribe(&self) {
        if let Ok(mut registry) = self.0.lock() {
            registry.ready = None;
        }
    }

    pub(crate) fn invalidate_sessions(&self) {
        if let Ok(mut registry) = self.0.lock() {
            registry.sessions.clear();
        }
    }

    pub(crate) fn has_capacity(&self) -> bool {
        self.0.lock().is_ok_and(|mut registry| {
            registry.expire();
            registry.sessions.values().any(Worker::available)
        })
    }

    /// Called by the coordinator only. HTTP handlers never choose an item.
    pub fn reserve(&self) -> Option<RemoteSlot> {
        let mut registry = self.0.lock().ok()?;
        registry.expire();
        let (&session, worker) = registry.sessions.iter_mut().find(|(_, w)| w.available())?;
        worker.reservation = Reservation::Reserved;
        Some(RemoteSlot {
            pool: self.clone(),
            session,
            slot: worker.slot,
            capabilities: worker.capabilities.clone(),
            binding: None,
            awaiting: None,
            candidate: None,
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
    candidate: Option<Arc<Attempt>>,
}

impl RemoteSlot {
    pub(crate) fn id(&self) -> ExecutionSlotId {
        self.slot
    }

    pub(crate) fn bind_input(&mut self, source: Source) -> Result<(), &'static str> {
        if self.binding.is_none() {
            return Err("no committed remote assignment");
        }
        let mut registry = self.pool.0.lock().map_err(|_| "worker registry failed")?;
        registry.expire();
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or("worker expired")?;
        worker.source = Some(Arc::new(source));
        Ok(())
    }

    pub fn prepare(
        &mut self,
        commands: &CommandSender,
        job: &ReservedJob,
        observation: Box<MediaObservation>,
        cancellation: CancellationSource,
    ) -> Result<Preparation, String> {
        if self.binding.is_some() || cancellation.token().is_cancelled() {
            return Ok(Preparation::RequiresLocal);
        }
        {
            let mut registry = self.pool.0.lock().map_err(|_| "worker registry failed")?;
            registry.expire();
            let Some(worker) = registry.sessions.get_mut(&self.session) else {
                return Ok(Preparation::RequiresLocal);
            };
            if worker.shutdown.is_some() || !matches!(worker.reservation, Reservation::Reserved) {
                return Ok(Preparation::RequiresLocal);
            }
            worker.reservation = Reservation::Preparing;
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
        if let Preparation::Claimed(Some(claim)) = &reply {
            // While the writer decides admission, a stop must not cancel a job
            // that needs a local slot.
            let mut registry = self.pool.0.lock().map_err(|_| "worker registry failed")?;
            if let Some(worker) = registry.sessions.get_mut(&self.session) {
                if worker.shutdown == Some(Shutdown::Stop) {
                    cancellation.cancel();
                }
                worker.reservation = Reservation::Bound {
                    run: job.run_id,
                    cancel: cancellation.clone(),
                };
            }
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
                cancellation: cancellation.token(),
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
        self.authorize_step(operation, decoder, None)
    }

    pub(crate) fn authorize_encode(
        &mut self,
        crf: Crf,
        decoder: DecodeMode,
        stage: VerifiedStage,
    ) -> Result<Step, &'static str> {
        self.authorize_step(Operation::Encode { crf }, decoder, Some(stage))
    }

    fn authorize_step(
        &mut self,
        operation: Operation,
        decoder: DecodeMode,
        stage: Option<VerifiedStage>,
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
            || matches!(operation, Operation::Encode { .. }) != stage.is_some()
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
        let attempt = Arc::new(Attempt {
            step: *step,
            operation,
            profile,
            report: OnceLock::new(),
            revoked_at: OnceLock::new(),
            upload: stage.map(Upload::new),
        });
        if attempt.upload.is_some() {
            worker.previous_upload = worker
                .last_upload
                .as_ref()
                .filter(|prior| {
                    prior.upload.as_ref().is_some_and(|upload| {
                        upload.settlement.get() == Some(&Settlement::Accepted)
                    })
                })
                .map(|prior| prior.step);
            worker.last_upload = Some(Arc::clone(&attempt));
        }
        worker.active = Some(Arc::clone(&attempt));
        worker.ready = false;
        self.awaiting = Some(attempt);
        Ok(*step)
    }

    pub fn take_report(&mut self) -> Result<Option<Report>, &'static str> {
        let connected = self.connected();
        let Some(attempt) = &self.awaiting else {
            return Ok(None);
        };
        if attempt.upload.as_ref().is_some_and(Upload::writing) {
            return Ok(None);
        }
        let Some(&report) = attempt.report.get() else {
            return connected.then_some(None).ok_or("worker expired");
        };
        if let (Operation::Search { target }, Outcome::Searched(measurement)) =
            (attempt.operation, report.outcome)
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
                measurement,
                profile: attempt.profile.clone(),
            }));
        }
        if matches!(report.outcome, Outcome::Encoded { .. }) {
            self.candidate = Some(Arc::clone(attempt));
        }
        self.awaiting = None;
        Ok(Some(report))
    }

    pub(crate) fn upload_progress(&self) -> Option<UploadProgress> {
        self.awaiting.as_ref()?.upload.as_ref()?.progress()
    }

    pub(crate) fn candidate_identity(&self) -> Option<crfty_core::DestructiveIdentity> {
        self.candidate
            .as_ref()?
            .upload
            .as_ref()?
            .candidate_identity()
    }

    pub(crate) fn confirm_candidate(&self) {
        if let Some(upload) = self
            .candidate
            .as_ref()
            .and_then(|attempt| attempt.upload.as_ref())
        {
            upload.settlement.get_or_init(|| Settlement::Accepted);
        }
    }

    /// The coordinator supplies source continuity and retry history. Only the
    /// accepted step determines the measurement, tool profile and target.
    pub fn record_analysis(
        &mut self,
        assessment: SourceAssessment,
        failed_attempts: Vec<AnalysisAttempt>,
    ) -> Reply<()> {
        let Some(binding) = &mut self.binding else {
            return Err(CommandError::Rejected {
                reason: "no committed remote assignment".into(),
            });
        };
        let current = std::mem::replace(&mut binding.analysis, Analysis::Rejected);
        let Analysis::Pending(mut result) = current else {
            binding.analysis = current;
            return Err(CommandError::Rejected {
                reason: "no settled search to record".into(),
            });
        };
        result.failed_attempts = failed_attempts;
        let recorded = Analysis::recorded(&result);
        let reply = binding
            .writer
            .accept(Command::Worker(WorkerCommand::RecordAnalysis {
                at: crate::clock::now_millis(),
                item_id: binding.item_id,
                claim_id: binding.step.claim,
                run_id: binding.step.run,
                result,
                assessment,
            }));
        if reply.is_ok() {
            binding.analysis = recorded;
        }
        reply
    }

    pub fn settle(mut self) -> Reply<()> {
        self.release_source()
    }

    pub(crate) fn release_source(&mut self) -> Reply<()> {
        if self.awaiting.is_some() {
            return Err(CommandError::Rejected {
                reason: "worker termination is unconfirmed".into(),
            });
        }
        let Some(Binding { step, writer, .. }) = self.binding.take() else {
            return Err(CommandError::Rejected {
                reason: "no committed remote assignment".into(),
            });
        };
        writer.accept(Command::Worker(WorkerCommand::RemoteSettled {
            run_id: step.run,
        }))
    }

    pub(crate) fn can_release_source(&self) -> bool {
        self.awaiting.is_none()
    }
}

impl Drop for RemoteSlot {
    fn drop(&mut self) {
        if let Ok(mut registry) = self.pool.0.lock() {
            if self.awaiting.is_some() {
                registry.sessions.remove(&self.session);
            } else if let Some(worker) = registry.sessions.get_mut(&self.session) {
                worker.reservation = Reservation::Available;
                worker.source = None;
            }
        }
    }
}

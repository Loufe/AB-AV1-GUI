//! Worker sessions hold only volatile authority. The queue writer persists an
//! exclusive source hold before any attempt can become visible to a worker.
//! Losing a lease revokes that authority but cannot prove process settlement.

pub mod executor;
mod transfer;

pub(crate) use transfer::Source;
pub use transfer::{CandidateUpload, WorkerInput};

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use crfty_core::{
    AnalysisAttempt, AnalysisProfile, AnalysisResult, CRF_FIXED_SCALE, ClaimId, Crf, DecodeMode,
    ExecutionSettings, ExecutionSlotId, HardwareDecoder, MAX_SEARCH_TRIALS, MediaObservation,
    Preparation, PrepareCommand, QualityTarget, QueueItemId, ReservedJob, RunId, SearchMeasurement,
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
    pub revisions: ToolRevisions,
    pub hardware_decoders: BTreeSet<HardwareDecoder>,
}

impl Capabilities {
    pub fn supports(&self, profile: &AnalysisProfile) -> bool {
        profile.validate().is_ok()
            && profile.revisions == self.revisions
            && match profile.decode_mode {
                DecodeMode::Software => true,
                DecodeMode::Hardware(decoder) => self.hardware_decoders.contains(&decoder),
            }
    }

    fn valid(&self) -> bool {
        crate::tools::identity::valid(&self.revisions)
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
    NoMatch,
    InvalidMeasurement,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub step: Step,
    pub elapsed_ms: u64,
    pub outcome: Outcome,
    /// Every trial a search completed, whatever its outcome, as described by
    /// [`crfty_core::AttemptTrials::trials`]. Empty for an encode.
    pub trials: Vec<Option<SearchMeasurement>>,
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
    work: Work,
    profile: AnalysisProfile,
    // A report accepted under a live lease survives expiry while the
    // coordinator is still processing the preceding exchange.
    report: OnceLock<Report>,
    revoked_at: OnceLock<Instant>,
}

/// Only an encode receives a candidate, into the output stage it was
/// authorized with.
enum Work {
    Search { target: QualityTarget },
    Encode { crf: Crf, upload: Upload },
}

impl Work {
    fn operation(&self) -> Operation {
        match self {
            Work::Search { target } => Operation::Search { target: *target },
            Work::Encode { crf, .. } => Operation::Encode { crf: *crf },
        }
    }
}

impl Attempt {
    fn upload(&self) -> Option<&Upload> {
        match &self.work {
            Work::Search { .. } => None,
            Work::Encode { upload, .. } => Some(upload),
        }
    }

    fn accepts(&self, report: &Report) -> bool {
        self.step == report.step
            && self.valid_trials(&report.trials)
            && match (self.work.operation(), report.outcome) {
                (Operation::Search { .. }, Outcome::Searched(measurement)) => {
                    measurement.predicted_size > 0 && self.valid_measurement(measurement)
                }
                (Operation::Search { .. }, Outcome::NoMatch | Outcome::InvalidMeasurement) => true,
                (_, Outcome::Failed | Outcome::Cancelled) => true,
                _ => false,
            }
    }

    fn valid_trials(&self, trials: &[Option<SearchMeasurement>]) -> bool {
        match self.work {
            Work::Encode { .. } => trials.is_empty(),
            Work::Search { .. } => {
                trials.len() <= MAX_SEARCH_TRIALS
                    && trials
                        .iter()
                        .flatten()
                        .all(|trial| self.valid_measurement(*trial))
            }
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
    offer: Offer,
    closing: bool,
    withdrawal: CancellationSource,
    active: Option<Arc<Attempt>>,
    last: Option<Report>,
    uploads: Option<Uploads>,
}

enum Reservation {
    Available,
    Reserved,
    Preparing,
    /// The run task binds its input `source` before the first attempt.
    Bound {
        run: RunId,
        cancel: CancellationSource,
        source: Option<Arc<Source>>,
    },
}

/// Each offer names the run the worker has finished cleaning up. Repeating
/// the latest offer, taken or not, retries a lost reply.
#[derive(Clone, Copy)]
enum Offer {
    Unoffered,
    Open { after: Option<RunId> },
    Taken { after: Option<RunId> },
}

impl Offer {
    fn matches_retry(self, requested: Option<RunId>) -> bool {
        matches!(self, Self::Open { after } | Self::Taken { after } if after == requested)
    }

    fn take(&mut self) {
        if let Self::Open { after } = *self {
            *self = Self::Taken { after };
        }
    }
}

/// The latest encode attempt, and the step of the one before it if the
/// coordinator had accepted that candidate, so a worker that lost the
/// acceptance reply can still settle the earlier step.
struct Uploads {
    latest: Arc<Attempt>,
    previous_accepted: Option<Step>,
}

impl Worker {
    fn available(&self) -> bool {
        matches!(self.offer, Offer::Open { .. }) && !self.closing && self.settled()
    }

    fn settled(&self) -> bool {
        matches!(self.reservation, Reservation::Available)
            && !self.uploads.as_ref().is_some_and(|uploads| {
                uploads
                    .latest
                    .upload()
                    .is_some_and(Upload::awaiting_acknowledgement)
            })
    }

    fn closed(&self) -> bool {
        self.closing && self.settled()
    }

    fn shutdown(&mut self, action: Shutdown, now: Instant) -> bool {
        let changed =
            !self.closing || (action == Shutdown::Stop && !self.withdrawal.is_cancelled());
        self.closing = true;
        if action == Shutdown::Stop {
            self.withdrawal.cancel();
            if let Reservation::Bound { cancel, .. } = &self.reservation {
                cancel.cancel();
                self.live(now);
            }
        }
        changed
    }

    fn live(&self, now: Instant) -> bool {
        if self.expires <= now {
            return false;
        }
        let Some(attempt) = &self.active else {
            return true;
        };
        if matches!(&self.reservation, Reservation::Bound { cancel, .. } if cancel.is_cancelled())
            || attempt.upload().is_some_and(|upload| upload.stalled(now))
        {
            attempt.revoked_at.get_or_init(|| now);
            if let Some(upload) = attempt.upload() {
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
            if self.last.as_ref() == Some(&report) {
                return Response::Accepted;
            }
            let Some(active) = &self.active else {
                return Response::Rejected;
            };
            if !active.accepts(&report)
                || (active.revoked_at.get().is_some() && report.outcome != Outcome::Cancelled)
                || active.report.set(report.clone()).is_err()
            {
                return Response::Rejected;
            }
            if let Some(upload) = active.upload() {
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
                && let Some(report) = &self.last
                && report.step.run == run
            {
                return Response::Waiting {
                    previous: report.step,
                };
            }
            if self.closing {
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
            operation: attempt.work.operation(),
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
                        offer: Offer::Unoffered,
                        closing: false,
                        withdrawal: CancellationSource::new(),
                        active: None,
                        last: None,
                        uploads: None,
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
                if worker.closing {
                    return None;
                }
                if worker.offer.matches_retry(after) {
                    worker.expires = now + LEASE;
                    return Some(Response::Accepted);
                }
                if !worker.settled() || worker.last.as_ref().map(|report| report.step.run) != after
                {
                    return None;
                }
                worker.offer = Offer::Open { after };
                worker.expires = now + LEASE;
                if let Some(ready) = &self.ready {
                    ready();
                }
                return Some(Response::Accepted);
            }
            Request::Shutdown { session, action } => {
                let worker = self.sessions.get_mut(&session)?;
                worker.expires = now + LEASE;
                if worker.shutdown(action, now)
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
        let Some(uploads) = &worker.uploads else {
            return Settlement::Unknown;
        };
        if uploads.previous_accepted == Some(step) {
            return Settlement::Accepted;
        }
        let attempt = &uploads.latest;
        if attempt.step != step {
            return Settlement::Unknown;
        }
        let Some(upload) = attempt.upload() else {
            return Settlement::Unknown;
        };
        if let Some(first) = upload.acknowledge() {
            if first && let Some(ready) = &self.ready {
                ready();
            }
            worker.expires = now + LEASE;
            return Settlement::Accepted;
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

    fn lock(&self) -> MutexGuard<'_, Registry> {
        crate::sync::lock(&self.0)
    }

    pub fn handle(&self, request: Request) -> Response {
        self.lock().exchange(request).unwrap_or(Response::Rejected)
    }

    pub fn settlement(&self, session: Session, step: Step) -> Settlement {
        let mut registry = self.lock();
        let now = registry.expire();
        registry.settlement(session, step, now)
    }

    pub(crate) fn subscribe(&self, wake: impl Fn() + Send + 'static) {
        self.lock().ready = Some(Box::new(wake));
    }

    pub(crate) fn unsubscribe(&self) {
        self.lock().ready = None;
    }

    pub(crate) fn invalidate_sessions(&self) {
        self.lock().sessions.clear();
    }

    pub(crate) fn probe_tokens(&self) -> BTreeSet<String> {
        let mut registry = self.lock();
        registry.expire();
        // Busy workers and workers between offers can still take a later claim.
        registry
            .sessions
            .values()
            .filter(|worker| !worker.closing)
            .filter_map(|worker| worker.capabilities.revisions.probe_token())
            .map(str::to_owned)
            .collect()
    }

    pub(crate) fn has_capacity(&self) -> bool {
        let mut registry = self.lock();
        registry.expire();
        registry.sessions.values().any(Worker::available)
    }

    /// Called by the coordinator only. HTTP handlers never choose an item.
    pub fn reserve(&self) -> Option<RemoteSlot> {
        let mut registry = self.lock();
        registry.expire();
        let (&session, worker) = registry.sessions.iter_mut().find(|(_, w)| w.available())?;
        worker.reservation = Reservation::Reserved;
        Some(RemoteSlot {
            pool: self.clone(),
            session,
            slot: worker.slot,
            capabilities: worker.capabilities.clone(),
            withdrawal: worker.withdrawal.token(),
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
                execution.fallback.contains(target)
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
    // A settled report can outlive the registry entry. Keep the contributor's
    // request distinct from cancellation by the coordinator.
    withdrawal: Cancellation,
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
        let mut registry = self.pool.lock();
        registry.expire();
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or("worker expired")?;
        let Reservation::Bound { source: bound, .. } = &mut worker.reservation else {
            return Err("no committed remote assignment");
        };
        *bound = Some(Arc::new(source));
        Ok(())
    }

    pub fn prepare(
        &mut self,
        commands: &CommandSender,
        job: &ReservedJob,
        observation: Box<MediaObservation>,
        cancellation: CancellationSource,
    ) -> Reply<Preparation> {
        if self.binding.is_some() || cancellation.is_cancelled() {
            return Ok(Preparation::WorkerUnavailable);
        }
        {
            let mut registry = self.pool.lock();
            registry.expire();
            let Some(worker) = registry.sessions.get_mut(&self.session) else {
                return Ok(Preparation::WorkerUnavailable);
            };
            if worker.closing || !matches!(worker.reservation, Reservation::Reserved) {
                return Ok(Preparation::WorkerUnavailable);
            }
            worker.reservation = Reservation::Preparing;
        }
        let reply = commands.admit(
            job,
            PrepareCommand::Remote {
                platform: self.capabilities.platform,
                slot: self.slot,
                item_id: job.item_id,
                claim_id: job.claim_id,
                run_id: job.run_id,
                observation,
                revisions: self.capabilities.revisions.clone(),
                hardware_decoders: self.capabilities.hardware_decoders.clone(),
            },
        )?;
        if let Preparation::Claimed(claim) = &reply {
            // While the writer decides admission, a stop must not cancel a job
            // that needs a local slot.
            let mut registry = self.pool.lock();
            if self.withdrawal.is_cancelled() {
                cancellation.cancel();
            }
            if let Some(worker) = registry.sessions.get_mut(&self.session) {
                worker.reservation = Reservation::Bound {
                    run: job.run_id,
                    cancel: cancellation.clone(),
                    source: None,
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
        let mut registry = self.pool.lock();
        registry.expire();
        registry.sessions.contains_key(&self.session)
    }

    pub fn authorize_search(
        &mut self,
        target: QualityTarget,
        decoder: DecodeMode,
    ) -> Result<Step, &'static str> {
        self.authorize_step(Work::Search { target }, decoder)
    }

    pub(crate) fn authorize_encode(
        &mut self,
        crf: Crf,
        decoder: DecodeMode,
        stage: VerifiedStage,
    ) -> Result<Step, &'static str> {
        self.authorize_step(
            Work::Encode {
                crf,
                upload: Upload::new(stage),
            },
            decoder,
        )
    }

    fn authorize_step(&mut self, work: Work, decoder: DecodeMode) -> Result<Step, &'static str> {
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
        let mut registry = self.pool.lock();
        registry.expire();
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or("worker expired")?;
        if self.awaiting.is_some()
            || cancellation.is_cancelled()
            || !analysis.permits(work.operation(), decoder, execution)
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
            work,
            profile,
            report: OnceLock::new(),
            revoked_at: OnceLock::new(),
        });
        if attempt.upload().is_some() {
            let previous_accepted = worker
                .uploads
                .as_ref()
                .filter(|prior| prior.latest.upload().is_some_and(Upload::accepted))
                .map(|prior| prior.latest.step);
            worker.uploads = Some(Uploads {
                latest: Arc::clone(&attempt),
                previous_accepted,
            });
        }
        worker.active = Some(Arc::clone(&attempt));
        worker.offer.take();
        self.awaiting = Some(attempt);
        Ok(*step)
    }

    pub fn take_report(&mut self) -> Result<Option<Report>, &'static str> {
        let connected = self.connected();
        let Some(attempt) = &self.awaiting else {
            return Ok(None);
        };
        if attempt.upload().is_some_and(Upload::writing) {
            return Ok(None);
        }
        let Some(report) = attempt.report.get().cloned() else {
            return connected.then_some(None).ok_or("worker expired");
        };
        if let (Operation::Search { target }, Outcome::Searched(measurement)) =
            (attempt.work.operation(), report.outcome)
        {
            let binding = self
                .binding
                .as_mut()
                .ok_or("no committed remote assignment")?;
            binding.analysis = Analysis::Pending(Box::new(AnalysisResult {
                fallback: binding.execution.fallback,
                successful_target: target,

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
        self.awaiting.as_ref()?.upload()?.progress()
    }

    pub(crate) fn candidate_identity(&self) -> Option<crfty_core::DestructiveIdentity> {
        self.candidate.as_ref()?.upload()?.candidate_identity()
    }

    pub(crate) fn confirm_candidate(&self) {
        if let Some(upload) = self.candidate.as_ref().and_then(|attempt| attempt.upload()) {
            upload.mark_accepted();
        }
    }

    /// The coordinator records a search only after the source matched across
    /// it, and supplies the retry history. Only the accepted step determines
    /// the measurement, tool profile and target.
    pub fn record_analysis(&mut self, failed_attempts: Vec<AnalysisAttempt>) -> Reply<()> {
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
        let reply = binding.writer.submit_worker(WorkerCommand::RecordAnalysis {
            worker_probes: self.pool.probe_tokens(),
            at: crate::clock::now_millis(),
            item_id: binding.item_id,
            claim_id: binding.step.claim,
            run_id: binding.step.run,
            result,
        });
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
        writer.submit_worker(WorkerCommand::RemoteSettled {
            run_id: step.run,
            withdrawn: self.withdrawal.is_cancelled(),
        })
    }

    pub(crate) fn can_release_source(&self) -> bool {
        self.awaiting.is_none()
    }
}

impl Drop for RemoteSlot {
    fn drop(&mut self) {
        let mut registry = self.pool.lock();
        if self.awaiting.is_some() {
            registry.sessions.remove(&self.session);
        } else if let Some(worker) = registry.sessions.get_mut(&self.session) {
            worker.reservation = Reservation::Available;
        }
    }
}

#[cfg(test)]
mod tests {
    use crfty_core::{Crf, DecodeMode, ExecutionSettings, HardwareDecoder, RunId};

    use super::{Analysis, Offer, Operation};

    #[test]
    fn probe_tokens_follow_live_sessions_even_between_offers() -> Result<(), &'static str> {
        use super::{Capabilities, Request, Response, Shutdown, WorkerPool};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let expired = Arc::new(AtomicBool::new(false));
        let clock = Arc::clone(&expired);
        let now = std::time::Instant::now();
        let pool = WorkerPool::with_clock(move || {
            if clock.load(Ordering::Relaxed) {
                now + super::LEASE
            } else {
                now
            }
        });
        let token = "a".repeat(32);
        let register = |nonce| {
            let request = Request::Register {
                nonce: [nonce; 32],
                capabilities: Capabilities {
                    platform: crfty_core::WorkerPlatform {
                        os: crfty_core::WorkerOs::Linux,
                        architecture: crfty_core::WorkerArchitecture::X86_64,
                    },
                    revisions: crfty_core::ToolRevisions {
                        ab_av1: format!("blake2b:{}", "a".repeat(128)),
                        ffmpeg: format!("blake2b:{}", "b".repeat(128)),
                        encoder: format!("probe:{token}"),
                    },
                    hardware_decoders: Default::default(),
                },
            };
            match pool.handle(request) {
                Response::Registered { session, .. } => Ok(session),
                _ => Err("registration failed"),
            }
        };
        let first = register(1)?;
        assert_eq!(pool.probe_tokens(), [token.clone()].into());
        assert!(
            pool.handle(Request::Shutdown {
                session: first,
                action: Shutdown::Drain
            }) == Response::Closed
        );
        assert!(pool.probe_tokens().is_empty());
        let session = register(2)?;
        assert!(
            pool.handle(Request::Ready {
                session,
                after: None
            }) == Response::Accepted
        );
        let _busy = pool.reserve().ok_or("reservation failed")?;
        assert_eq!(pool.probe_tokens(), [token].into());
        expired.store(true, Ordering::Relaxed);
        assert!(pool.probe_tokens().is_empty());
        Ok(())
    }

    #[test]
    fn encode_requires_the_recorded_crf_and_an_eligible_decoder() {
        let settings = ExecutionSettings::default();
        let encoder = |crf| Operation::Encode { crf: Crf(crf) };
        let decoder = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);
        let measured = Analysis::Recorded {
            crf: Crf(30_000),
            decoder,
        };
        assert!(measured.permits(encoder(30_000), decoder, &settings));
        assert!(measured.permits(encoder(30_000), DecodeMode::Software, &settings));
        assert!(!measured.permits(encoder(30_001), decoder, &settings));
        assert!(!measured.permits(
            encoder(30_000),
            DecodeMode::Hardware(HardwareDecoder::H264Qsv),
            &settings
        ));
        assert!(!Analysis::Searching.permits(encoder(30_000), decoder, &settings));
        assert!(!Analysis::Rejected.permits(encoder(30_000), decoder, &settings));
    }

    #[test]
    fn a_taken_offer_still_matches_its_retry_but_is_no_longer_open() {
        let mut never = Offer::Unoffered;
        never.take();
        assert!(matches!(never, Offer::Unoffered));
        assert!(!never.matches_retry(None));
        assert!(Offer::Open { after: None }.matches_retry(None));

        let mut offer = Offer::Open {
            after: Some(RunId(3)),
        };
        offer.take();
        assert!(matches!(
            offer,
            Offer::Taken {
                after: Some(RunId(3))
            }
        ));
        assert!(offer.matches_retry(Some(RunId(3))));
        assert!(!offer.matches_retry(None));
    }
}

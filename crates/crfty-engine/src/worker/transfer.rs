//! Media transfers borrow one exact worker attempt. The registry serializes
//! acceptance and revocation, while disk writes and syncs run outside it.

use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Instant,
};

use blake2::{Blake2b512, Digest};
use crfty_core::{DestructiveIdentity, PreparedSource, VideoExtension};

use crate::{libraries::Libraries, media::observe_open_file, output::VerifiedStage};

use super::{Attempt, Outcome, Report, Reservation, Session, Step, TRANSFER_STALL, WorkerPool};

pub struct WorkerInput {
    pub file: File,
    pub bytes: u64,
    pub extension: VideoExtension,
}

pub(crate) struct Source {
    libraries: Libraries,
    path: PathBuf,
    expected: PreparedSource,
    extension: VideoExtension,
}

impl Source {
    pub(crate) fn new(
        libraries: Libraries,
        path: PathBuf,
        expected: PreparedSource,
        extension: VideoExtension,
    ) -> Self {
        Self {
            libraries,
            path,
            expected,
            extension,
        }
    }

    pub(crate) fn extension(path: &Path) -> Option<VideoExtension> {
        [
            VideoExtension::Mp4,
            VideoExtension::Mkv,
            VideoExtension::Avi,
            VideoExtension::Wmv,
        ]
        .into_iter()
        .find(|extension| {
            path.extension()
                .is_some_and(|name| name.eq_ignore_ascii_case(extension.as_extension()))
        })
    }

    fn open(&self) -> io::Result<WorkerInput> {
        let pin = self.libraries.input(&self.path)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = options.open(&pin.path)?;
        let actual = observe_open_file(&file)?;
        if !file.metadata()?.is_file()
            || actual.destructive != self.expected.identity
            || self
                .expected
                .changed_ns
                .is_some_and(|changed| actual.changed_ns != Some(changed))
        {
            return Err(io::Error::other(
                "worker input no longer matches the observed source",
            ));
        }
        Ok(WorkerInput {
            file,
            bytes: actual.destructive.size,
            extension: self.extension,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct UploadProgress {
    pub(crate) total_bytes: u64,
    pub(crate) received_bytes: u64,
    advanced_at: Instant,
}

pub(super) struct Upload(Mutex<UploadState>);

/// One encode attempt's candidate. Only `Staged` holds the output stage; a
/// transfer takes it, and the writer that took it owns it until it drops.
enum UploadState {
    Staged(VerifiedStage),
    /// The attempt ended or lost authority before any transfer began.
    Unused,
    Writing(UploadProgress),
    /// The writer dropped before acceptance, which revoked the attempt.
    Abandoned(UploadProgress),
    Received {
        progress: UploadProgress,
        candidate: DestructiveIdentity,
        receipt: Receipt,
    },
}

/// What the coordinator and the worker know about a received candidate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receipt {
    Verifying,
    /// The coordinator accepted the candidate; the worker has not yet read
    /// that settlement, so its slot is not free for another assignment.
    Accepted,
    Acknowledged,
}

impl UploadState {
    fn progress(&self) -> Option<UploadProgress> {
        match self {
            Self::Staged(_) | Self::Unused => None,
            Self::Writing(progress)
            | Self::Abandoned(progress)
            | Self::Received { progress, .. } => Some(*progress),
        }
    }

    fn receipt(&self) -> Option<Receipt> {
        match self {
            Self::Received { receipt, .. } => Some(*receipt),
            _ => None,
        }
    }

    fn begin(&mut self, progress: UploadProgress) -> Option<VerifiedStage> {
        match std::mem::replace(self, Self::Writing(progress)) {
            Self::Staged(stage) => Some(stage),
            previous => {
                *self = previous;
                None
            }
        }
    }
}

impl Upload {
    pub(super) fn new(stage: VerifiedStage) -> Self {
        Self(Mutex::new(UploadState::Staged(stage)))
    }

    fn lock(&self) -> MutexGuard<'_, UploadState> {
        crate::sync::lock(&self.0)
    }

    pub(super) fn progress(&self) -> Option<UploadProgress> {
        self.lock().progress()
    }

    pub(super) fn stalled(&self, now: Instant) -> bool {
        self.progress().is_some_and(|progress| {
            progress.received_bytes < progress.total_bytes
                && now.saturating_duration_since(progress.advanced_at) >= TRANSFER_STALL
        })
    }

    pub(super) fn writing(&self) -> bool {
        matches!(*self.lock(), UploadState::Writing(_))
    }

    pub(super) fn close_unused_stage(&self) {
        let mut state = self.lock();
        if matches!(*state, UploadState::Staged(_)) {
            *state = UploadState::Unused;
        }
    }

    pub(super) fn candidate_identity(&self) -> Option<DestructiveIdentity> {
        match &*self.lock() {
            UploadState::Received { candidate, .. } => Some(candidate.clone()),
            _ => None,
        }
    }

    pub(super) fn mark_accepted(&self) {
        if let UploadState::Received { receipt, .. } = &mut *self.lock()
            && *receipt == Receipt::Verifying
        {
            *receipt = Receipt::Accepted;
        }
    }

    pub(super) fn accepted(&self) -> bool {
        matches!(
            self.lock().receipt(),
            Some(Receipt::Accepted | Receipt::Acknowledged)
        )
    }

    pub(super) fn awaiting_acknowledgement(&self) -> bool {
        self.lock().receipt() == Some(Receipt::Accepted)
    }

    /// Records that the worker read the acceptance. `None` before the
    /// coordinator accepts; otherwise whether this was the first reading.
    pub(super) fn acknowledge(&self) -> Option<bool> {
        match &mut *self.lock() {
            UploadState::Received { receipt, .. } => match receipt {
                Receipt::Verifying => None,
                Receipt::Accepted => {
                    *receipt = Receipt::Acknowledged;
                    Some(true)
                }
                Receipt::Acknowledged => Some(false),
            },
            _ => None,
        }
    }
}

/// The sole writer owns the checked descriptor through sync and closes it
/// before an acceptance or rejection can be consumed by the run task.
pub struct CandidateUpload {
    pool: WorkerPool,
    session: Session,
    attempt: Arc<Attempt>,
    stage: Option<VerifiedStage>,
    expected_bytes: u64,
    expected_digest: [u8; 64],
    received_bytes: u64,
    digest: Blake2b512,
}

impl WorkerPool {
    fn input_source(&self, session: Session, step: Step) -> Option<Arc<Source>> {
        let mut registry = self.lock();
        registry.expire();
        let worker = registry.sessions.get(&session)?;
        let active = worker.active.as_ref()?;
        let Reservation::Bound { source, .. } = &worker.reservation else {
            return None;
        };
        (active.step == step && active.revoked_at.get().is_none())
            .then(|| source.clone())
            .flatten()
    }

    pub fn authorized_input(&self, session: Session, step: Step) -> bool {
        self.input_source(session, step).is_some()
    }

    pub fn open_input(&self, session: Session, step: Step) -> io::Result<WorkerInput> {
        let input = self
            .input_source(session, step)
            .ok_or_else(unauthorized)?
            .open()?;
        if !self.authorized_input(session, step) {
            return Err(unauthorized());
        }
        Ok(input)
    }

    pub fn begin_upload(
        &self,
        session: Session,
        step: Step,
        bytes: u64,
        digest: [u8; 64],
    ) -> io::Result<CandidateUpload> {
        if bytes == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut upload = {
            let mut registry = self.lock();
            let now = registry.expire();
            let attempt = registry
                .sessions
                .get(&session)
                .and_then(|worker| worker.active.as_ref())
                .filter(|attempt| attempt.step == step && attempt.revoked_at.get().is_none())
                .ok_or_else(unauthorized)?;
            let destination = attempt.upload().ok_or_else(unauthorized)?;
            let stage = destination
                .lock()
                .begin(UploadProgress {
                    total_bytes: bytes,
                    received_bytes: 0,
                    advanced_at: now,
                })
                .ok_or_else(unauthorized)?;
            CandidateUpload {
                pool: self.clone(),
                session,
                attempt: Arc::clone(attempt),
                stage: Some(stage),
                expected_bytes: bytes,
                expected_digest: digest,
                received_bytes: 0,
                digest: Blake2b512::new(),
            }
        };
        upload.stage()?.begin(bytes)?;
        if !upload.is_authorized() {
            return Err(unauthorized());
        }
        Ok(upload)
    }
}

impl CandidateUpload {
    fn stage(&mut self) -> io::Result<&mut VerifiedStage> {
        self.stage.as_mut().ok_or_else(unauthorized)
    }

    pub fn is_authorized(&self) -> bool {
        let mut registry = self.pool.lock();
        registry.expire();
        self.is_active(&registry)
    }

    fn is_active(&self, registry: &super::Registry) -> bool {
        registry
            .sessions
            .get(&self.session)
            .and_then(|worker| worker.active.as_ref())
            .is_some_and(|active| {
                Arc::ptr_eq(active, &self.attempt) && active.revoked_at.get().is_none()
            })
    }

    pub fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        if !self.is_authorized() {
            return Err(unauthorized());
        }
        let received = self
            .received_bytes
            .checked_add(chunk.len() as u64)
            .filter(|received| *received <= self.expected_bytes)
            .ok_or(io::ErrorKind::InvalidData)?;
        self.stage()?.write_chunk(chunk)?;
        self.digest.update(chunk);
        if received != self.received_bytes {
            self.received_bytes = received;
            let registry = self.pool.lock();
            let upload = self.attempt.upload().ok_or_else(unauthorized)?;
            if let UploadState::Writing(progress) = &mut *upload.lock() {
                progress.received_bytes = received;
                progress.advanced_at = (registry.now)();
            }
        }
        Ok(())
    }

    pub fn accept(mut self) -> io::Result<()> {
        if self.received_bytes != self.expected_bytes
            || <[u8; 64]>::from(self.digest.clone().finalize()) != self.expected_digest
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let bytes = self.expected_bytes;
        let identity = self.stage()?.finish(bytes)?;
        drop(self.stage.take());
        let mut registry = self.pool.lock();
        registry.expire();
        if !self.is_active(&registry) {
            return Err(unauthorized());
        }
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or_else(unauthorized)?;
        let upload = self.attempt.upload().ok_or_else(unauthorized)?;
        let mut state = upload.lock();
        let UploadState::Writing(progress) = *state else {
            return Err(unauthorized());
        };
        let report = Report {
            step: self.attempt.step,
            elapsed_ms: 0,
            outcome: Outcome::Encoded { bytes },
        };
        self.attempt
            .report
            .set(report)
            .map_err(|_| unauthorized())?;
        *state = UploadState::Received {
            progress,
            candidate: identity,
            receipt: Receipt::Verifying,
        };
        worker.active = None;
        worker.last = Some(report);
        Ok(())
    }
}

impl Drop for CandidateUpload {
    fn drop(&mut self) {
        drop(self.stage.take());
        if let Some(upload) = self.attempt.upload() {
            let registry = self.pool.lock();
            let mut state = upload.lock();
            if let UploadState::Writing(progress) = *state {
                self.attempt.revoked_at.get_or_init(|| (registry.now)());
                *state = UploadState::Abandoned(progress);
            }
        }
    }
}

fn unauthorized() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "worker transfer is no longer authorized",
    )
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, time::Instant};

    use crfty_core::{DestructiveIdentity, FileSystemId};

    use super::{Receipt, Upload, UploadProgress, UploadState};

    fn received() -> Upload {
        Upload(Mutex::new(UploadState::Received {
            progress: UploadProgress {
                total_bytes: 3,
                received_bytes: 3,
                advanced_at: Instant::now(),
            },
            candidate: DestructiveIdentity {
                file_id: FileSystemId::Unix {
                    device: 1,
                    inode: 2,
                },
                size: 3,
                modified_ns: None,
            },
            receipt: Receipt::Verifying,
        }))
    }

    #[test]
    fn only_an_accepted_receipt_is_acknowledged_and_only_once() {
        let upload = received();
        assert_eq!(upload.acknowledge(), None);
        assert!(!upload.accepted());
        upload.mark_accepted();
        assert!(upload.accepted());
        assert!(upload.awaiting_acknowledgement());
        assert_eq!(upload.acknowledge(), Some(true));
        assert_eq!(upload.acknowledge(), Some(false));
        upload.mark_accepted();
        assert!(upload.accepted());
        assert!(!upload.awaiting_acknowledgement());
    }

    #[test]
    fn a_stage_is_taken_once_and_an_abandoned_transfer_keeps_its_progress() {
        let progress = UploadProgress {
            total_bytes: 3,
            received_bytes: 1,
            advanced_at: Instant::now(),
        };
        let mut state = UploadState::Unused;
        assert!(state.begin(progress).is_none());
        assert!(matches!(state, UploadState::Unused));
        assert!(state.progress().is_none());
        let upload = Upload(Mutex::new(UploadState::Abandoned(progress)));
        assert!(!upload.writing());
        assert!(upload.progress() == Some(progress));
        assert!(upload.candidate_identity().is_none());
        upload.mark_accepted();
        assert_eq!(upload.acknowledge(), None);
    }
}

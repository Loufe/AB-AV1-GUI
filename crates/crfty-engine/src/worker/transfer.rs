//! Media transfers borrow one exact worker attempt. The registry serializes
//! acceptance and revocation, while disk writes and syncs run outside it.

use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::Instant,
};

use blake2::{Blake2b512, Digest};
use crfty_core::{DestructiveIdentity, PreparedSource, VideoExtension};

use crate::{libraries::Libraries, media::observe_open_file, output::VerifiedStage};

use super::{
    Attempt, Operation, Outcome, Report, Session, Settlement, Step, TRANSFER_STALL, WorkerPool,
};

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

pub(super) struct Upload {
    state: Mutex<UploadState>,
    pub(super) settlement: OnceLock<Settlement>,
    pub(super) acknowledged: OnceLock<()>,
}

struct UploadState {
    stage: Option<VerifiedStage>,
    writing: bool,
    progress: Option<UploadProgress>,
    candidate: Option<DestructiveIdentity>,
}

impl Upload {
    pub(super) fn new(stage: VerifiedStage) -> Self {
        Self {
            state: Mutex::new(UploadState {
                stage: Some(stage),
                writing: false,
                progress: None,
                candidate: None,
            }),
            settlement: OnceLock::new(),
            acknowledged: OnceLock::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, UploadState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn progress(&self) -> Option<UploadProgress> {
        self.lock().progress
    }

    pub(super) fn stalled(&self, now: Instant) -> bool {
        self.progress().is_some_and(|progress| {
            progress.received_bytes < progress.total_bytes
                && now.saturating_duration_since(progress.advanced_at) >= TRANSFER_STALL
        })
    }

    pub(super) fn writing(&self) -> bool {
        self.lock().writing
    }

    pub(super) fn close_unused_stage(&self) {
        drop(self.lock().stage.take());
    }

    pub(super) fn candidate_identity(&self) -> Option<DestructiveIdentity> {
        self.lock().candidate.clone()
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
        let mut registry = self.0.lock().ok()?;
        registry.expire();
        let worker = registry.sessions.get(&session)?;
        let active = worker.active.as_ref()?;
        (active.step == step && active.revoked_at.get().is_none())
            .then(|| worker.source.clone())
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
            let mut registry = self.0.lock().map_err(|_| unauthorized())?;
            let now = registry.expire();
            let attempt = registry
                .sessions
                .get(&session)
                .and_then(|worker| worker.active.as_ref())
                .filter(|attempt| {
                    attempt.step == step
                        && attempt.revoked_at.get().is_none()
                        && matches!(attempt.operation, Operation::Encode { .. })
                })
                .ok_or_else(unauthorized)?;
            let destination = attempt.upload.as_ref().ok_or_else(unauthorized)?;
            let mut state = destination.lock();
            let stage = state.stage.take().ok_or_else(unauthorized)?;
            state.writing = true;
            state.progress = Some(UploadProgress {
                total_bytes: bytes,
                received_bytes: 0,
                advanced_at: now,
            });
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
        self.pool.0.lock().is_ok_and(|mut registry| {
            registry.expire();
            self.is_active(&registry)
        })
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
            let registry = self.pool.0.lock().map_err(|_| unauthorized())?;
            let upload = self.attempt.upload.as_ref().ok_or_else(unauthorized)?;
            if let Some(progress) = &mut upload.lock().progress {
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
        let mut registry = self.pool.0.lock().map_err(|_| unauthorized())?;
        registry.expire();
        if !self.is_active(&registry) {
            return Err(unauthorized());
        }
        let worker = registry
            .sessions
            .get_mut(&self.session)
            .ok_or_else(unauthorized)?;
        let upload = self.attempt.upload.as_ref().ok_or_else(unauthorized)?;
        let mut state = upload.lock();
        let report = Report {
            step: self.attempt.step,
            elapsed_ms: 0,
            outcome: Outcome::Encoded { bytes },
        };
        self.attempt
            .report
            .set(report)
            .map_err(|_| unauthorized())?;
        state.candidate = Some(identity);
        state.writing = false;
        worker.active = None;
        worker.last = Some(report);
        Ok(())
    }
}

impl Drop for CandidateUpload {
    fn drop(&mut self) {
        drop(self.stage.take());
        if let Some(upload) = &self.attempt.upload {
            if let Ok(registry) = self.pool.0.lock() {
                let mut state = upload.lock();
                if state.writing {
                    self.attempt.revoked_at.get_or_init(|| (registry.now)());
                    state.writing = false;
                }
            } else {
                upload.lock().writing = false;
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

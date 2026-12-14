use std::{
    ffi::OsString,
    fmt,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use crfty_core::{
    ArtifactIdentity, ConflictKind, DestructiveIdentity, DestructiveObservation, FileSystemFacts,
    OutputDelta, OutputRecoveryAction, OutputState, OutputTransaction, Replacement,
    RetainedArtifact, RetainedLocation, RunId, SourceAssessment, recover_output,
};

const MIN_VERIFIED_OUTPUT_SIZE: u64 = 1024;
const STAGING_MARKER: &str = ".crfty-";
const STAGING_PART_SUFFIX: &str = ".part";

use crate::{
    filesystem::sync_parent as sync_parent_directory,
    job::Cancellation,
    libraries::{Libraries, PinnedPath},
    media::{
        Av1Verification, ExpectedAv1, MediaError, MediaInspector, destructive_identity,
        observe_open_file,
    },
    process_supervisor::BoundedOutput,
};

/// Filesystem and media inspection behind the output transaction.
/// `inspect_file` is metadata only and must never spawn a process; the two
/// media methods may run ffprobe and report its typed outcome.
pub trait ArtifactInspector {
    fn inspect_file(&self, path: &Path) -> io::Result<DestructiveIdentity>;

    fn inspect_media(&self, path: &Path) -> Result<ArtifactIdentity, MediaError>;

    fn verify_output(&self, path: &Path) -> Result<ArtifactIdentity, MediaError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentSyncSupport {
    Supported,
    Unsupported,
}

#[must_use]
pub const fn parent_sync_support() -> ParentSyncSupport {
    if cfg!(unix) {
        ParentSyncSupport::Supported
    } else {
        ParentSyncSupport::Unsupported
    }
}

#[derive(Debug)]
pub enum OutputError {
    DestinationExists,
    IdentityMismatch(&'static str),
    Failure {
        context: &'static str,
        source: MediaError,
    },
}

impl OutputError {
    fn new(context: &'static str, source: impl Into<MediaError>) -> Self {
        Self::Failure {
            context,
            source: source.into(),
        }
    }

    /// The inspection was interrupted by cancellation rather than failing:
    /// the caller reports a stop, not a failure.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        match self {
            Self::DestinationExists | Self::IdentityMismatch(_) => false,
            Self::Failure { source, .. } => source.is_cancelled(),
        }
    }

    pub(crate) fn conflict_kind(&self) -> ConflictKind {
        match self {
            Self::IdentityMismatch(_) => ConflictKind::IdentityMismatch,
            Self::DestinationExists | Self::Failure { .. } => ConflictKind::InspectionFailed,
        }
    }

    /// The bounded stderr tail with the probed path and filename masked.
    #[must_use]
    pub fn diagnostic(&self) -> Option<&BoundedOutput> {
        match self {
            Self::DestinationExists | Self::IdentityMismatch(_) => None,
            Self::Failure { source, .. } => source.diagnostic(),
        }
    }
}

impl fmt::Display for OutputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DestinationExists => {
                formatter.write_str("output destination already exists: overwrite is disabled")
            }
            Self::IdentityMismatch(context) => formatter.write_str(context),
            Self::Failure { context, source } => write!(formatter, "{context}: {source}"),
        }
    }
}

impl std::error::Error for OutputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DestinationExists | Self::IdentityMismatch(_) => None,
            Self::Failure { source, .. } => Some(source),
        }
    }
}

pub struct OutputManager<I> {
    inspector: I,
    libraries: Libraries,
}

/// A single open descriptor to the empty, journal-owned stage. The path is
/// retained only to detect a change in directory ownership or leaf identity.
pub(crate) struct VerifiedStage {
    file: File,
    entry: PinnedPath,
    initial: DestructiveIdentity,
}

impl VerifiedStage {
    fn identity(&self) -> io::Result<DestructiveIdentity> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt as _;
            if self.file.metadata()?.nlink() != 1 {
                return Err(io::Error::other(
                    "remote staging requires an exclusive file",
                ));
            }
        }
        let actual = observe_open_file(&self.file)?.destructive;
        if actual.file_id != self.initial.file_id
            || !self.entry.path.symlink_metadata()?.is_file()
            || destructive_identity(&self.entry.path)? != actual
        {
            return Err(io::Error::other("staging ownership changed"));
        }
        Ok(actual)
    }

    pub(crate) fn begin(&self, bytes: u64) -> io::Result<()> {
        if self.identity()? != self.initial || self.initial.size != 0 || bytes == 0 {
            return Err(io::Error::other("staging is no longer empty"));
        }
        #[cfg(target_os = "linux")]
        {
            let volume = rustix::fs::fstatvfs(&self.file)?;
            if volume.f_bavail.saturating_mul(volume.f_frsize) < bytes {
                return Err(io::ErrorKind::StorageFull.into());
            }
        }
        Ok(())
    }

    pub(crate) fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<()> {
        use io::Write as _;
        self.file.write_all(chunk)
    }

    pub(crate) fn finish(&self, bytes: u64) -> io::Result<DestructiveIdentity> {
        self.finish_with(bytes, File::sync_all)
    }

    fn finish_with(
        &self,
        bytes: u64,
        sync: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<DestructiveIdentity> {
        sync(&self.file)?;
        let actual = self.identity()?;
        if actual.size != bytes {
            return Err(io::Error::other(
                "staging size differs from the transferred candidate",
            ));
        }
        Ok(actual)
    }
}

impl<I: ArtifactInspector> OutputManager<I> {
    pub fn new(inspector: I) -> Self {
        Self {
            inspector,
            libraries: Libraries::default(),
        }
    }

    fn entry(&self, path: &Path) -> Result<PinnedPath, OutputError> {
        self.libraries
            .output_entry(path)
            .map_err(|error| OutputError::new("cannot open output directory", error))
    }

    /// Plans an output transaction without touching the filesystem beyond
    /// inspection. The staging file is created separately by `create_staging`
    /// once the `OutputStarted` intent is durable, so a crash can never leave
    /// a staging file the journal does not know about.
    pub fn plan(
        &self,
        run_id: RunId,
        input: &Path,
        final_path: &Path,
        replacement: Replacement,
        overwrite_existing: bool,
    ) -> Result<OutputTransaction, OutputError> {
        let input_identity = self
            .inspector
            .inspect_file(input)
            .map_err(|error| OutputError::new("failed to inspect input", error))?;
        let final_preimage = observe_file(&self.inspector, final_path)
            .map_err(|error| OutputError::new("failed to inspect output destination", error))?
            .into_identity();
        if !overwrite_existing && final_path != input && final_preimage.is_some() {
            return Err(OutputError::DestinationExists);
        }
        let staging = staging_path(final_path)?;
        let transaction = OutputTransaction {
            run_id,
            input: input.to_path_buf(),
            input_identity,
            staging,
            final_path: final_path.to_path_buf(),
            final_preimage,
            replacement,
            state: OutputState::Started,
        };
        transaction
            .validate_replacement()
            .map_err(OutputError::IdentityMismatch)?;
        self.libraries
            .validate_transaction(&transaction)
            .map_err(|error| OutputError::new("output denied", error))?;
        Ok(transaction)
    }

    pub fn create_staging(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<DestructiveIdentity, OutputError> {
        if transaction.state != OutputState::Started {
            return Err(OutputError::new(
                "output transaction is not in started state",
                io::Error::new(io::ErrorKind::InvalidInput, "invalid output state"),
            ));
        }
        let entry = self.entry(&transaction.staging)?;
        let staging_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&entry.path)
            .map_err(|error| {
                OutputError::new("failed to create staging file exclusively", error)
            })?;
        staging_file
            .sync_all()
            .map_err(|error| OutputError::new("failed to synchronize new staging file", error))?;
        observe_open_file(&staging_file)
            .map(|observation| observation.destructive)
            .map_err(|error| OutputError::new("failed to inspect opened staging file", error))
    }

    pub(crate) fn open_upload_stage(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<VerifiedStage, OutputError> {
        let OutputState::StagingCreated { initial } = &transaction.state else {
            return Err(OutputError::IdentityMismatch(
                "staging has no journaled identity",
            ));
        };
        let entry = self.entry(&transaction.staging)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
        }
        let file = options
            .open(&entry.path)
            .map_err(|error| OutputError::new("failed to open remote staging file", error))?;
        let stage = VerifiedStage {
            file,
            entry,
            initial: initial.clone(),
        };
        let current = stage.identity().map_err(|error| {
            OutputError::new("failed to verify remote staging ownership", error)
        })?;
        if current != *initial || current.size != 0 {
            return Err(OutputError::IdentityMismatch(
                "remote staging is no longer empty",
            ));
        }
        Ok(stage)
    }

    pub fn verify_staging(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<ArtifactIdentity, OutputError> {
        if !matches!(transaction.state, OutputState::StagingCreated { .. }) {
            return Err(OutputError::new(
                "output transaction has no recorded staging file",
                io::Error::new(io::ErrorKind::InvalidInput, "invalid output state"),
            ));
        }
        let pin = self
            .libraries
            .media(&transaction.staging)
            .map_err(|error| OutputError::new("cannot pin output", error))?;
        let staging = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pin.path)
            .map_err(|error| OutputError::new("failed to open staging file", error))?;
        staging
            .sync_all()
            .map_err(|error| OutputError::new("failed to synchronize staging output", error))?;
        self.inspector
            .verify_output(&transaction.staging)
            .map_err(|error| OutputError::new("staging output verification failed", error))
    }

    pub fn retry_intent(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<OutputDelta, OutputError> {
        if !matches!(transaction.state, OutputState::StagingCreated { .. }) {
            return Err(OutputError::IdentityMismatch(
                "retry requires a staged attempt",
            ));
        }
        let staging_identity = observe_file(&self.inspector, &transaction.staging)
            .map_err(|error| OutputError::new("failed to inspect staging before retry", error))?
            .into_identity();
        if staging_identity
            .as_ref()
            .is_some_and(|identity| !transaction.can_abandon_staging(identity))
        {
            return Err(OutputError::IdentityMismatch(
                "staging ownership changed before retry",
            ));
        }
        Ok(OutputDelta::RetryStaging {
            run_id: transaction.run_id,
            staging_identity,
            next_path: staging_path(&transaction.final_path)?,
        })
    }

    /// Removes a staging file whose `StagingCreated` record could not be
    /// journaled. Best effort: if this fails, startup recovery abandons the
    /// file from the durable `OutputStarted` intent instead.
    pub(crate) fn remove_staging(
        &self,
        staging: &Path,
        expected: &DestructiveIdentity,
    ) -> Result<(), OutputError> {
        require_identity(
            &self.inspector,
            staging,
            expected,
            "new staging file changed before journal acknowledgement",
        )?;
        let entry = self.entry(staging)?;
        std::fs::remove_file(&entry.path).map_err(|error| {
            OutputError::new("failed to remove unjournaled staging file", error)
        })?;
        sync_parent(&entry.path)
    }

    pub fn abandon_intent(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<OutputDelta, OutputError> {
        let staging_identity = match self.inspector.inspect_file(&transaction.staging) {
            Ok(identity) => identity,
            // The adapter may have already removed its partial output.
            // Missing Ready staging can instead mean promotion happened.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && matches!(
                        transaction.state,
                        OutputState::Started | OutputState::StagingCreated { .. }
                    ) =>
            {
                return Ok(OutputDelta::Abandoned {
                    run_id: transaction.run_id,
                });
            }
            Err(error) => {
                return Err(OutputError::new(
                    "failed to inspect abandoned staging",
                    error,
                ));
            }
        };
        if !transaction.can_abandon_staging(&staging_identity) {
            return Err(OutputError::new(
                "staging ownership does not authorize abandonment",
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staging identity or state changed",
                ),
            ));
        }
        Ok(OutputDelta::AbandonStagingIntent {
            run_id: transaction.run_id,
            staging_identity,
        })
    }

    pub fn facts(&self, transaction: &OutputTransaction) -> Result<FileSystemFacts, OutputError> {
        let staging = observe_file(&self.inspector, &transaction.staging)
            .map_err(|error| OutputError::new("failed to inspect staging path", error))?;
        let ready = matches!(transaction.state, OutputState::Ready { .. });
        let final_path = match observe_file(&self.inspector, &transaction.final_path) {
            Ok(observed) => Some(observed),
            Err(error)
                if ready
                    && transaction.replacement == Replacement::ReplaceInPlace
                    && transaction.input == transaction.final_path =>
            {
                tracing::warn!(run_id = transaction.run_id.0, %error, "could not assess the original");
                None
            }
            Err(error) => return Err(OutputError::new("failed to inspect final path", error)),
        };
        let needs_final_artifact = (ready && matches!(staging, DestructiveObservation::Absent))
            || matches!(
                transaction.state,
                OutputState::Committed { .. } | OutputState::RetireIntent { .. }
            );
        Ok(FileSystemFacts {
            staging_artifact: inspect_present_media(
                &self.inspector,
                &transaction.staging,
                Some(&staging),
                ready,
            )
            .map_err(|error| OutputError::new("failed to verify staging artifact", error))?,
            final_artifact: inspect_present_media(
                &self.inspector,
                &transaction.final_path,
                final_path.as_ref(),
                needs_final_artifact,
            )
            .map_err(|error| OutputError::new("failed to verify final artifact", error))?,
            staging,
            // A failed same-path inspection also disqualifies the source.
            original: final_path
                .as_ref()
                .and_then(|_| self.observe_original(transaction)),
            final_path,
        })
    }

    fn observe_original(&self, transaction: &OutputTransaction) -> Option<DestructiveObservation> {
        match observe_file(&self.inspector, &transaction.input) {
            Ok(observation) => Some(observation),
            Err(error) => {
                tracing::warn!(run_id = transaction.run_id.0, %error, "could not assess the original");
                None
            }
        }
    }

    fn assess_original(&self, transaction: &OutputTransaction) -> SourceAssessment {
        self.observe_original(transaction)
            .map_or(SourceAssessment::Unassessable, |original| {
                original.assess_source(&transaction.input_identity)
            })
    }

    pub fn recover_once(
        &self,
        transaction: &OutputTransaction,
    ) -> Result<Option<OutputDelta>, OutputError> {
        self.libraries
            .validate_transaction(transaction)
            .map_err(|error| OutputError::new("output recovery denied", error))?;
        let facts = self.facts(transaction)?;
        let action = recover_output(transaction, &facts);
        self.execute(transaction, action)
    }

    fn publish_new(&self, source: &Path, destination: &Path) -> Result<(), OutputError> {
        #[cfg(target_os = "linux")]
        if self.libraries.restricted_mode() {
            // A link/unlink fallback can leave two names after a crash.
            // Restricted libraries cannot authorize multiply-linked media.
            use rustix::fs::{CWD, RenameFlags, renameat_with};
            return renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE).map_err(
                |error| {
                    OutputError::new(
                        "atomic no-replace publication failed",
                        io::Error::from(error),
                    )
                },
            );
        }
        let mut path = tempfile::TempPath::try_from_path(source).map_err(|error| {
            OutputError::new("failed to open staging path for publication", error)
        })?;
        // The ledger owns cleanup even if persistence fails.
        path.disable_cleanup(true);
        path.persist_noclobber(destination).map_err(|error| {
            OutputError::new("failed to publish output without overwriting", error.error)
        })?;
        Ok(())
    }

    fn execute(
        &self,
        transaction: &OutputTransaction,
        action: OutputRecoveryAction,
    ) -> Result<Option<OutputDelta>, OutputError> {
        match action {
            OutputRecoveryAction::None => Ok(None),
            OutputRecoveryAction::Append(delta) => Ok(Some(delta)),
            OutputRecoveryAction::Conflict(conflict) => Ok(Some(OutputDelta::Conflict {
                run_id: transaction.run_id,
                kind: conflict.kind,
                detail: conflict.detail,
            })),
            OutputRecoveryAction::DeleteStaging {
                path,
                expected,
                completion,
                published,
            } => {
                if let Some(published) = published {
                    require_identity(
                        &self.inspector,
                        &transaction.final_path,
                        &published,
                        "published output changed",
                    )?;
                }
                require_identity(&self.inspector, &path, &expected, "staging file changed")?;
                let entry = self.entry(&path)?;
                std::fs::remove_file(&entry.path).map_err(|error| {
                    OutputError::new("failed to remove abandoned staging file", error)
                })?;
                sync_parent(&entry.path)?;
                Ok(Some(completion))
            }
            OutputRecoveryAction::Promote {
                staging,
                final_path,
                expected_staging,
                expected_final,
            } => {
                require_identity(
                    &self.inspector,
                    &staging,
                    &expected_staging.destructive,
                    "staging file changed before promotion",
                )?;
                let assessment = self.assess_original(transaction);
                if assessment != SourceAssessment::Matched {
                    return Ok(Some(OutputDelta::Retained {
                        run_id: transaction.run_id,
                        artifact: RetainedArtifact {
                            location: RetainedLocation::Staging,
                            identity: expected_staging,
                            assessment,
                        },
                    }));
                }
                let destination_checked = transaction.replacement == Replacement::ReplaceInPlace
                    && final_path == transaction.input
                    && expected_final.as_ref() == Some(&transaction.input_identity);
                if !destination_checked {
                    require_observation(
                        &self.inspector,
                        &final_path,
                        expected_final.as_ref(),
                        "destination changed before promotion",
                    )?;
                }
                let source = self.entry(&staging)?;
                let destination = self.entry(&final_path)?;
                if expected_final.is_none() {
                    self.publish_new(&source.path, &destination.path)?;
                } else {
                    std::fs::rename(&source.path, &destination.path).map_err(|error| {
                        OutputError::new("failed to promote staging output", error)
                    })?;
                }
                sync_parent(&destination.path)?;
                let final_identity =
                    self.inspector.verify_output(&final_path).map_err(|error| {
                        OutputError::new("promoted output verification failed", error)
                    })?;
                if !expected_staging.matches_promoted(&final_identity) {
                    return Err(OutputError::IdentityMismatch(
                        "promoted output identity differs from staging",
                    ));
                }
                if transaction.replacement != Replacement::ReplaceInPlace {
                    let assessment = self.assess_original(transaction);
                    if assessment != SourceAssessment::Matched {
                        return Ok(Some(OutputDelta::Retained {
                            run_id: transaction.run_id,
                            artifact: RetainedArtifact {
                                location: RetainedLocation::Destination,
                                identity: final_identity,
                                assessment,
                            },
                        }));
                    }
                }
                if expected_final.is_none()
                    && !matches!(
                        observe_file(&self.inspector, &staging).map_err(|error| {
                            OutputError::new("failed to inspect published staging path", error)
                        })?,
                        DestructiveObservation::Absent
                    )
                {
                    let action = recover_output(transaction, &self.facts(transaction)?);
                    return match action {
                        OutputRecoveryAction::DeleteStaging { .. }
                        | OutputRecoveryAction::Append(_) => self.execute(transaction, action),
                        _ => Err(OutputError::IdentityMismatch(
                            "staging changed after publication",
                        )),
                    };
                }
                Ok(Some(OutputDelta::OutputCommitted {
                    run_id: transaction.run_id,
                    final_identity,
                }))
            }
            OutputRecoveryAction::DeleteOriginal {
                path,
                expected_original,
                expected_final,
            } => {
                require_identity(
                    &self.inspector,
                    &transaction.final_path,
                    &expected_final,
                    "output changed before original retirement",
                )?;
                let observed = self.observe_original(transaction);
                if matches!(observed, Some(DestructiveObservation::Absent)) {
                    return Ok(Some(OutputDelta::OriginalRetired {
                        run_id: transaction.run_id,
                    }));
                }
                let assessment = observed.map_or(SourceAssessment::Unassessable, |original| {
                    original.assess_source(&expected_original)
                });
                if assessment != SourceAssessment::Matched {
                    let identity =
                        transaction
                            .promoted_identity()
                            .ok_or(OutputError::IdentityMismatch(
                                "verified output is required before retirement",
                            ))?;
                    return Ok(Some(OutputDelta::Retained {
                        run_id: transaction.run_id,
                        artifact: RetainedArtifact {
                            location: RetainedLocation::Destination,
                            identity: identity.clone(),
                            assessment,
                        },
                    }));
                }
                let entry = self.entry(&path)?;
                std::fs::remove_file(&entry.path)
                    .map_err(|error| OutputError::new("failed to retire original", error))?;
                sync_parent(&entry.path)?;
                Ok(Some(OutputDelta::OriginalRetired {
                    run_id: transaction.run_id,
                }))
            }
        }
    }
}

trait ObservationExt {
    fn into_identity(self) -> Option<DestructiveIdentity>;
}

impl ObservationExt for DestructiveObservation {
    fn into_identity(self) -> Option<DestructiveIdentity> {
        match self {
            Self::Absent => None,
            Self::Present(identity) => Some(identity),
        }
    }
}

fn observe_file<I: ArtifactInspector>(
    inspector: &I,
    path: &Path,
) -> io::Result<DestructiveObservation> {
    match inspector.inspect_file(path) {
        Ok(identity) => Ok(DestructiveObservation::Present(identity)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(DestructiveObservation::Absent),
        Err(error) => Err(error),
    }
}

fn inspect_present_media<I: ArtifactInspector>(
    inspector: &I,
    path: &Path,
    observation: Option<&DestructiveObservation>,
    required: bool,
) -> Result<Option<ArtifactIdentity>, MediaError> {
    if required && matches!(observation, Some(DestructiveObservation::Present(_))) {
        inspector.inspect_media(path).map(Some)
    } else {
        Ok(None)
    }
}

fn require_identity<I: ArtifactInspector>(
    inspector: &I,
    path: &Path,
    expected: &DestructiveIdentity,
    message: &'static str,
) -> Result<(), OutputError> {
    require_observation(inspector, path, Some(expected), message)
}

fn require_observation<I: ArtifactInspector>(
    inspector: &I,
    path: &Path,
    expected: Option<&DestructiveIdentity>,
    message: &'static str,
) -> Result<(), OutputError> {
    let actual = observe_file(inspector, path)
        .map_err(|error| OutputError::new("failed to revalidate filesystem path", error))?;
    let matches = match (actual, expected) {
        (DestructiveObservation::Absent, None) => true,
        (DestructiveObservation::Present(actual), Some(expected)) => &actual == expected,
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(OutputError::IdentityMismatch(message))
    }
}

fn staging_path(final_path: &Path) -> Result<PathBuf, OutputError> {
    let Some(file_stem) = final_path.file_stem() else {
        return Err(OutputError::new(
            "final path has no file name",
            io::Error::new(io::ErrorKind::InvalidInput, "missing file name"),
        ));
    };
    let Some(extension) = final_path.extension() else {
        return Err(OutputError::new(
            "final path has no container extension",
            io::Error::new(io::ErrorKind::InvalidInput, "missing container extension"),
        ));
    };
    let mut staging_name = OsString::from(".");
    staging_name.push(file_stem);
    let mut random = [0; 16];
    getrandom::fill(&mut random).map_err(|error| {
        OutputError::new("failed to choose a staging name", io::Error::other(error))
    })?;
    let nonce = u128::from_ne_bytes(random);
    staging_name.push(format!("{STAGING_MARKER}{nonce}{STAGING_PART_SUFFIX}."));
    staging_name.push(extension);
    Ok(final_path.with_file_name(staging_name))
}

pub(crate) fn is_staging_file(path: &Path) -> bool {
    let Some(stem) = path.file_stem() else {
        return false;
    };
    let stem = stem.to_string_lossy();
    stem.starts_with('.')
        && stem
            .strip_suffix(STAGING_PART_SUFFIX)
            .and_then(|name| name.rsplit_once(STAGING_MARKER))
            .is_some_and(|(_, id)| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

fn sync_parent(path: &Path) -> Result<(), OutputError> {
    sync_parent_directory(path)
        .map_err(|error| OutputError::new("failed to synchronize parent directory", error))
}

#[cfg(any(test, feature = "contract-test-fixture"))]
/// Deterministic byte inspector for tests; not a production media verifier.
#[derive(Debug, Clone, Copy, Default)]
pub struct FixtureByteInspector;

#[cfg(any(test, feature = "contract-test-fixture"))]
impl ArtifactInspector for FixtureByteInspector {
    fn inspect_file(&self, path: &Path) -> io::Result<DestructiveIdentity> {
        destructive_identity(path)
    }

    fn inspect_media(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
        Ok(byte_artifact_identity(path)?)
    }

    fn verify_output(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
        let identity = byte_artifact_identity(path)?;
        if identity.destructive.size == 0 {
            return Err(MediaError::OutputTooSmall {
                size_bytes: 0,
                minimum_bytes: 1,
            });
        }
        Ok(identity)
    }
}

#[cfg(any(test, feature = "contract-test-fixture"))]
fn byte_artifact_identity(path: &Path) -> io::Result<ArtifactIdentity> {
    let bytes = std::fs::read(path)?;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in &bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    Ok(ArtifactIdentity {
        content_key: crfty_core::ContentKey(format!("fnv1a64:{hash:016x}")),
        destructive: destructive_identity(path)?,
    })
}

/// The production inspector. Every ffprobe it runs answers to the
/// cancellation it was built with, so a force-stopped run reaches its
/// output-verification probes as well as its encode.
#[derive(Debug, Clone)]
pub(crate) struct MediaArtifactInspector {
    libraries: Libraries,
    media: Option<MediaInspector>,
    cancellation: Cancellation,
}

impl OutputManager<MediaArtifactInspector> {
    pub(crate) fn for_media(
        ffprobe: Option<PathBuf>,
        cancellation: Cancellation,
        libraries: Libraries,
    ) -> Self {
        Self {
            inspector: MediaArtifactInspector {
                media: ffprobe.map(MediaInspector::new),
                cancellation,
                libraries: libraries.clone(),
            },
            libraries,
        }
    }

    pub(crate) fn expect_av1(
        &self,
        source: &Path,
        expected_source: &DestructiveIdentity,
        verification: Av1Verification,
        cancellation: &Cancellation,
    ) -> Result<ExpectedAv1, OutputError> {
        let inspect = || {
            let input = self.libraries.input(source)?;
            self.inspector.media()?.expect_av1(
                &input.path,
                expected_source,
                verification,
                cancellation,
            )
        };
        inspect().map_err(|error| OutputError::new("source media verification failed", error))
    }

    pub(crate) fn verify_received(
        &self,
        transaction: &OutputTransaction,
        received: &DestructiveIdentity,
        expected: &ExpectedAv1,
    ) -> Result<ArtifactIdentity, OutputError> {
        if expected.source_identity() != &transaction.input_identity {
            return Err(OutputError::IdentityMismatch(
                "remote verification evidence describes a different original",
            ));
        }
        if transaction.replacement != Replacement::KeepOriginal && !expected.has_packet_evidence() {
            return Err(OutputError::IdentityMismatch(
                "remote replacement requires source packet verification",
            ));
        }
        if !matches!(transaction.state, OutputState::StagingCreated { .. }) {
            return Err(OutputError::IdentityMismatch(
                "received output has no recorded staging file",
            ));
        }
        require_identity(
            &self.inspector,
            &transaction.staging,
            received,
            "received staging changed before verification",
        )?;
        let pin = self
            .libraries
            .media(&transaction.staging)
            .map_err(|error| OutputError::new("cannot pin received output", error))?;
        let identity = self
            .inspector
            .media()
            .and_then(|media| {
                media.verify_av1_conversion(
                    &pin.path,
                    MIN_VERIFIED_OUTPUT_SIZE,
                    expected,
                    &self.inspector.cancellation,
                )
            })
            .map_err(|error| OutputError::new("staging output verification failed", error))?;
        if identity.destructive != *received {
            return Err(OutputError::IdentityMismatch(
                "received staging changed during verification",
            ));
        }
        require_identity(
            &self.inspector,
            &transaction.staging,
            received,
            "received staging changed during verification",
        )?;
        Ok(identity)
    }
}

impl MediaArtifactInspector {
    fn media(&self) -> Result<&MediaInspector, MediaError> {
        self.media
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "ffprobe is unavailable").into())
    }
}

impl ArtifactInspector for MediaArtifactInspector {
    fn inspect_file(&self, path: &Path) -> io::Result<DestructiveIdentity> {
        destructive_identity(&self.libraries.media(path)?.path)
    }

    fn inspect_media(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
        self.media()?
            .inspect_artifact(&self.libraries.media(path)?.path, &self.cancellation)
    }

    fn verify_output(&self, path: &Path) -> Result<ArtifactIdentity, MediaError> {
        self.media()?.verify_av1(
            &self.libraries.media(path)?.path,
            MIN_VERIFIED_OUTPUT_SIZE,
            &self.cancellation,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{ConflictKind, OutputError};

    #[test]
    fn conflict_classification_ignores_diagnostic_wording() {
        for detail in ["identity mismatch", "failed to inspect staging", "other"] {
            assert_eq!(
                OutputError::IdentityMismatch(detail).conflict_kind(),
                ConflictKind::IdentityMismatch
            );
            assert_eq!(
                OutputError::new(detail, std::io::Error::other(detail)).conflict_kind(),
                ConflictKind::InspectionFailed
            );
        }
    }
}

#[cfg(test)]
mod upload_tests;

//! A run binds one input to one executor. The coordinator supplies operation
//! parameters and chooses when to retry. Each handle returns one settled report.

pub(super) mod scratch;

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisProfile, CRF_FIXED_SCALE, Crf, DecodeMode, PERCENT_BASIS_POINTS_SCALE, QualityMetric,
    QualityTarget, VideoExtension,
};

use super::{
    AbAv1Runtime, EncodeRequest, JobTerminal, SearchOutcome, SearchRequest, StartJobError,
    Telemetry,
};
use crate::{job::JobHandle, tools::MediaTools};

/// The owner keeps this directory through retries and explicitly closes it
/// after settlement. A library path never contributes a component of its name.
pub struct RunWorkspace {
    directory: tempfile::TempDir,
    input: PathBuf,
    candidate: PathBuf,
    // A live run prevents restart cleanup even if its worker is shutting down.
    scratch_lock: Option<std::sync::Arc<crate::lock::DataLock>>,
}

impl RunWorkspace {
    pub fn create(parent: &Path, extension: VideoExtension) -> io::Result<Self> {
        if !parent.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scratch root must be absolute",
            ));
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix(scratch::RUN_PREFIX);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir_in(parent)?;
        let input = directory
            .path()
            .join("input")
            .with_extension(extension.as_extension());
        let candidate = directory.path().join("candidate.mkv");
        Ok(Self {
            directory,
            input,
            candidate,
            scratch_lock: None,
        })
    }

    pub fn input(&self) -> &Path {
        &self.input
    }

    pub fn candidate(&self) -> &Path {
        &self.candidate
    }

    pub fn close(self) -> io::Result<()> {
        self.directory.close()
    }
}

#[derive(Clone, Copy)]
pub struct MediaRun<'a> {
    runtime: &'a AbAv1Runtime,
    tools: &'a MediaTools,
    input: &'a Path,
    scratch: &'a Path,
    private_candidate: Option<&'a Path>,
}

pub struct SearchAttempt<'a> {
    pub background_cores: Option<std::num::NonZeroU16>,
    pub target: QualityTarget,
    pub profile: &'a AnalysisProfile,
}

pub struct EncodeAttempt {
    pub crf: Crf,
    pub preset: u8,
    pub decode_mode: DecodeMode,
}

impl<'a> MediaRun<'a> {
    pub fn direct(
        runtime: &'a AbAv1Runtime,
        tools: &'a MediaTools,
        input: &'a Path,
        scratch: &'a Path,
    ) -> Self {
        Self {
            runtime,
            tools,
            input,
            scratch,
            private_candidate: None,
        }
    }

    pub fn isolated(
        runtime: &'a AbAv1Runtime,
        tools: &'a MediaTools,
        workspace: &'a RunWorkspace,
    ) -> Self {
        Self {
            runtime,
            tools,
            input: workspace.input(),
            scratch: workspace.directory.path(),
            private_candidate: Some(workspace.candidate()),
        }
    }

    pub(crate) fn input(self) -> &'a Path {
        self.input
    }

    pub fn search(
        &self,
        attempt: SearchAttempt<'_>,
    ) -> Result<JobHandle<JobTerminal<SearchOutcome>, Telemetry>, StartJobError> {
        let SearchAttempt {
            profile,
            target,
            background_cores,
        } = attempt;
        self.runtime.start_search(
            self.tools.clone(),
            SearchRequest {
                background_cores,
                input: self.input.to_owned(),
                scratch: self.scratch.to_owned(),
                target_vmaf: match profile.metric {
                    QualityMetric::Vmaf => f32::from(target.0),
                },
                max_encoded_percent: profile.max_encoded_percent_basis_points as f32
                    / PERCENT_BASIS_POINTS_SCALE as f32,
                preset: profile.preset,
                samples: profile.samples,
                sample_duration: Duration::from_millis(profile.sample_duration_ms),
                thorough: profile.thorough,
                decode_mode: profile.decode_mode,
            },
        )
    }

    /// The host supplies its own staging path only after authorizing the encode.
    pub fn encode(
        &self,
        staging: &Path,
        attempt: EncodeAttempt,
    ) -> Result<JobHandle<JobTerminal<()>, Telemetry>, StartJobError> {
        // The coordinator owns a pre-created local stage. An isolated slot must
        // never clobber an earlier candidate or follow a link in its place.
        if let Some(candidate) = self.private_candidate {
            if staging.as_os_str() != candidate.as_os_str() {
                return Err(StartJobError::InvalidRequest {
                    reason: "encode target is outside the assigned workspace".into(),
                });
            }
            if !matches!(candidate.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
            {
                return Err(StartJobError::InvalidRequest {
                    reason: "workspace candidate must be absent before encoding".into(),
                });
            }
        }
        self.runtime.start_encode(
            self.tools.clone(),
            EncodeRequest {
                input: self.input.to_owned(),
                output: staging.to_owned(),
                crf: attempt.crf.0 as f32 / CRF_FIXED_SCALE as f32,
                preset: attempt.preset,
                decode_mode: attempt.decode_mode,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_attempt_cannot_clobber_an_unrelated_or_pending_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let outside = root.path().join("candidate.mkv");
        std::fs::write(&outside, b"unrelated")?;
        let workspace = RunWorkspace::create(root.path(), VideoExtension::Mp4)?;
        let runtime = AbAv1Runtime::start()?;
        let tools = MediaTools {
            ab_av1: PathBuf::new(),
            ffmpeg: PathBuf::new(),
            ffprobe: PathBuf::new(),
        };
        let run = MediaRun::isolated(&runtime, &tools, &workspace);
        let attempt = || EncodeAttempt {
            crf: Crf(30_000),
            preset: 6,
            decode_mode: DecodeMode::Software,
        };
        assert!(matches!(
            run.encode(&outside, attempt()),
            Err(StartJobError::InvalidRequest { .. })
        ));
        std::fs::hard_link(&outside, workspace.candidate())?;
        assert!(matches!(
            run.encode(workspace.candidate(), attempt()),
            Err(StartJobError::InvalidRequest { .. })
        ));
        workspace.close()?;
        assert_eq!(std::fs::read(outside)?, b"unrelated");
        runtime.shutdown()?;
        Ok(())
    }
}

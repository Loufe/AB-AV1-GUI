//! A run binds one input to one executor. The coordinator supplies operation
//! parameters and chooses when to retry. Each handle returns one settled report.

pub(super) mod scratch;

use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use crfty_core::{
    AnalysisProfile, AnalysisResult, CRF_FIXED_SCALE, Crf, DecodeMode, MAX_SEARCH_TRIALS,
    PERCENT_BASIS_POINTS_SCALE, QualityMetric, QualityScore, QualityTarget, SearchMeasurement,
    VMAF_SCORE_FIXED_SCALE, VideoExtension,
};

use super::{
    AbAv1Runtime, EncodeRequest, EncodeTelemetry, JobFailure, JobFailureKind, JobTerminal,
    SearchOutcome, SearchReport, SearchRequest, SearchTelemetry, StartJobError,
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

#[derive(Clone, Copy)]
pub struct EncodeAttempt {
    pub crf: Crf,
    pub preset: u8,
    pub decode_mode: DecodeMode,
}

impl From<&AnalysisResult> for EncodeAttempt {
    fn from(analysis: &AnalysisResult) -> Self {
        Self {
            crf: analysis.measurement.crf,
            preset: analysis.profile.preset,
            decode_mode: analysis.profile.decode_mode,
        }
    }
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
    ) -> Result<JobHandle<SearchReport, SearchTelemetry>, StartJobError> {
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
    ) -> Result<JobHandle<JobTerminal<()>, EncodeTelemetry>, StartJobError> {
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

/// How a settled search ends. The local and remote runners both classify
/// through this, so a result neither can record ends either search the same
/// way.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum SettledSearch {
    Measured(SearchMeasurement),
    /// ab-av1 found no CRF meeting the target; this is its last trial.
    NoMatch(SearchMeasurement),
    /// The search settled with a value no measurement can hold. It ends the
    /// search and is never eligible for the software restart.
    Invalid(String),
    /// Any other settled failure. Unless it is a cleanup failure, the caller
    /// may restart the search in software.
    Failed(JobFailure),
}

impl SettledSearch {
    /// `metric` selects the score the search ran under; `background_cores`
    /// marks a duration measured on a restricted process tree.
    pub(crate) fn new(
        settled: Result<SearchOutcome, JobFailure>,
        metric: QualityMetric,
        background_cores: Option<std::num::NonZeroU16>,
    ) -> Self {
        let measure = |outcome| measurement(&outcome, metric, background_cores);
        match settled {
            Ok(outcome) => measure(outcome).map_or_else(Self::Invalid, Self::Measured),
            Err(JobFailure {
                kind: JobFailureKind::NoGoodCrf { last },
                ..
            }) => measure(last).map_or_else(Self::Invalid, Self::NoMatch),
            Err(failure) => Self::Failed(failure),
        }
    }
}

/// The trials one settled search completed, in order. A value no measurement
/// can hold leaves a marked gap, so recording trials can neither fail a search
/// nor shift the order of the others.
pub(crate) fn completed_trials(
    trials: &[SearchOutcome],
    metric: QualityMetric,
    background_cores: Option<std::num::NonZeroU16>,
) -> Vec<Option<SearchMeasurement>> {
    if trials.len() > MAX_SEARCH_TRIALS {
        tracing::warn!(
            completed = trials.len(),
            "search completed more trials than its CRF range allows; keeping the first {MAX_SEARCH_TRIALS}"
        );
    }
    trials
        .iter()
        .take(MAX_SEARCH_TRIALS)
        .map(|trial| match measurement(trial, metric, background_cores) {
            Ok(measurement) => Some(measurement),
            Err(error) => {
                tracing::warn!("could not record a completed search trial: {error}");
                None
            }
        })
        .collect()
}

/// The protocol has already rejected non-finite and out-of-range values; what
/// remains is whether the percentage fits its fixed-point field.
fn measurement(
    outcome: &SearchOutcome,
    metric: QualityMetric,
    background_cores: Option<std::num::NonZeroU16>,
) -> Result<SearchMeasurement, String> {
    let (score, scale) = match metric {
        QualityMetric::Vmaf => (outcome.vmaf, VMAF_SCORE_FIXED_SCALE),
    };
    let scaled_percent = outcome.predicted_percent * f64::from(PERCENT_BASIS_POINTS_SCALE);
    if scaled_percent > f64::from(u32::MAX) {
        return Err("ab-av1 returned an analysis value too large to persist".to_owned());
    }
    Ok(SearchMeasurement {
        crf: Crf((outcome.crf * CRF_FIXED_SCALE as f32).round() as u32),
        score: QualityScore((score * f32::from(scale)).round() as u16),
        predicted_size: outcome.predicted_size,
        predicted_percent_basis_points: scaled_percent.round() as u32,
        predicted_duration_ms: outcome.predicted_duration.as_millis() as u64,
        background_cores,
        from_cache: outcome.from_cache,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(predicted_percent: f64) -> SearchOutcome {
        SearchOutcome {
            crf: 34.25,
            vmaf: 95.5,
            predicted_size: 123,
            predicted_percent,
            predicted_duration: Duration::from_millis(1500),
            from_cache: true,
        }
    }

    #[test]
    fn settled_search_scales_results_and_ends_on_an_unrecordable_value() {
        let cores = std::num::NonZeroU16::new(2);
        let expected = SearchMeasurement {
            crf: Crf(34_250),
            score: QualityScore(9_550),
            predicted_size: 123,
            predicted_percent_basis_points: 4_125,
            predicted_duration_ms: 1_500,
            background_cores: cores,
            from_cache: true,
        };
        let settle = |settled| SettledSearch::new(settled, QualityMetric::Vmaf, cores);
        assert_eq!(
            settle(Ok(outcome(41.25))),
            SettledSearch::Measured(expected)
        );
        assert_eq!(
            settle(Err(JobFailure::no_good_crf(outcome(41.25)))),
            SettledSearch::NoMatch(expected)
        );
        let unrecordable = f64::from(u32::MAX);
        assert!(matches!(
            settle(Ok(outcome(unrecordable))),
            SettledSearch::Invalid(_)
        ));
        assert!(matches!(
            settle(Err(JobFailure::no_good_crf(outcome(unrecordable)))),
            SettledSearch::Invalid(_)
        ));
        let failure = JobFailure::new("tool failed");
        assert_eq!(settle(Err(failure.clone())), SettledSearch::Failed(failure));
    }

    #[test]
    fn an_unrecordable_trial_keeps_its_place_and_a_long_list_is_cut() {
        let recorded = |percents: &[f64]| {
            let trials: Vec<_> = percents.iter().copied().map(outcome).collect();
            completed_trials(&trials, QualityMetric::Vmaf, None)
                .into_iter()
                .map(|trial| trial.map(|trial| trial.predicted_percent_basis_points))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            recorded(&[60.0, f64::from(u32::MAX), 41.25]),
            [Some(6_000), None, Some(4_125)]
        );
        assert_eq!(
            recorded(&vec![50.0; MAX_SEARCH_TRIALS + 1]).len(),
            MAX_SEARCH_TRIALS
        );
    }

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

//! Completed quality-search trials, kept as evidence about the run that paid
//! for them. They are not part of an [`crate::AnalysisResult`], which later
//! runs reuse, nor of a [`crate::NativeObservation`], which estimates,
//! Statistics and History pages read.

use serde::{Deserialize, Serialize};

use crate::{
    AnalysisProfile, ConversionRun, DecodeMode, ItemOutcome, QualityMetric, QualityTarget,
    SearchMeasurement,
};

/// ab-av1 steps CRF by 0.25 and never repeats a step within one search, so a
/// search over every CRF CRFty accepts (0 to 70) completes at most this many
/// trials. Its own default range starts at 5 and allows 261.
pub const MAX_SEARCH_TRIALS: usize = 281;

/// One search attempt at one quality target, with every trial it completed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptTrials {
    pub target: QualityTarget,
    pub decode: DecodeMode,
    /// In completion order. `None` marks a completed trial whose values no
    /// measurement can hold; it keeps its place so later trials keep theirs.
    pub trials: Vec<Option<SearchMeasurement>>,
    pub terminal: AttemptTerminal,
}

/// What ab-av1 concluded, when its conclusion can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum AttemptTerminal {
    /// The position of the trial the result repeats. Absent when it repeats no
    /// recorded trial.
    Selected { trial: Option<u32> },
    /// Every trial ran and none met the target.
    NoSuitableCrf,
    /// The attempt was cancelled, its tool failed, or its source changed. Its
    /// trials say nothing about whether a suitable CRF exists.
    NoTerminal,
}

/// Every search attempt of one run in execution order, including attempts
/// under hardware decode that a software restart superseded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunTrials {
    pub metric: QualityMetric,
    pub attempts: Vec<AttemptTrials>,
}

impl AttemptTerminal {
    #[must_use]
    pub fn selecting(
        trials: &[Option<SearchMeasurement>],
        measurement: &SearchMeasurement,
    ) -> Self {
        Self::Selected {
            trial: trials
                .iter()
                .rposition(|trial| trial.as_ref() == Some(measurement))
                .and_then(|index| u32::try_from(index).ok()),
        }
    }
}

impl AttemptTrials {
    fn selected(&self) -> Result<Option<&SearchMeasurement>, &'static str> {
        let AttemptTerminal::Selected { trial: Some(index) } = self.terminal else {
            return Ok(None);
        };
        usize::try_from(index)
            .ok()
            .and_then(|index| self.trials.get(index)?.as_ref())
            .map(Some)
            .ok_or("search selection refers to no recorded trial")
    }

    fn validate(&self, metric: QualityMetric) -> Result<(), &'static str> {
        metric.validate_target(self.target)?;
        validate_trials(&self.trials, metric)?;
        self.selected().map(|_| ())
    }
}

/// The checks shared by a run's evidence and a worker's report of one attempt.
pub fn validate_trials(
    trials: &[Option<SearchMeasurement>],
    metric: QualityMetric,
) -> Result<(), &'static str> {
    if trials.len() > MAX_SEARCH_TRIALS {
        return Err("search attempt holds more trials than a search can complete");
    }
    trials
        .iter()
        .flatten()
        .try_for_each(|trial| trial.validate(metric))
}

impl RunTrials {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.attempts.is_empty() {
            return Err("search evidence holds no attempts");
        }
        for attempt in &self.attempts {
            attempt.validate(self.metric)?;
        }
        for (earlier, later) in self.attempts.iter().zip(self.attempts.iter().skip(1)) {
            if matches!(earlier.terminal, AttemptTerminal::Selected { .. }) {
                return Err("search evidence continues after a selection");
            }
            if earlier.decode == later.decode {
                if earlier.terminal != AttemptTerminal::NoSuitableCrf
                    || earlier.target <= later.target
                {
                    return Err("search fallback must follow an unsuitable higher target");
                }
            } else if !matches!(earlier.decode, DecodeMode::Hardware(_))
                || later.decode != DecodeMode::Software
            {
                return Err("search evidence restarts other than from hardware to software");
            }
        }
        Ok(())
    }
}

/// Checks the search evidence a terminal delivers against the run it ends.
pub(crate) fn validate_run_searches(
    run: &ConversionRun,
    outcome: &ItemOutcome,
    searches: &[AttemptTrials],
) -> Result<Option<RunTrials>, &'static str> {
    let Some(last) = searches.last() else {
        return Ok(None);
    };
    let spec = &run.spec;
    if !spec.action.searches() {
        return Err("a run that performed no search cannot report search trials");
    }
    let AnalysisProfile {
        metric,
        decode_mode,
        ..
    } = spec.execution.profile;
    let recorded = RunTrials {
        metric,
        attempts: searches.to_vec(),
    };
    recorded.validate()?;
    if searches.iter().any(|attempt| {
        !spec.execution.fallback.contains(attempt.target)
            || (attempt.decode != decode_mode && attempt.decode != DecodeMode::Software)
            || attempt
                .trials
                .iter()
                .flatten()
                .any(|trial| trial.background_cores != spec.background_cores)
    }) {
        return Err("search trials are inconsistent with the claimed job");
    }
    match (&run.analysis, last.terminal) {
        (Some(analysis), AttemptTerminal::Selected { .. }) => {
            if last.target != analysis.successful_target
                || last.decode != analysis.profile.decode_mode
                || last
                    .selected()?
                    .is_some_and(|trial| *trial != analysis.measurement)
            {
                return Err("selected search trial differs from the recorded analysis");
            }
        }
        (Some(_), _) => return Err("recorded analysis requires a selected search attempt"),
        (None, _) => {}
    }
    if matches!(outcome, ItemOutcome::NotWorthwhile { .. })
        && last.terminal != AttemptTerminal::NoSuitableCrf
    {
        return Err("not-worthwhile outcome requires a search that found no suitable CRF");
    }
    Ok(Some(recorded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnalysisResult, Crf, HardwareDecoder, JobAction, Operation, RunStage, UnixMillis,
        test_support::{analysis, key, spec},
    };

    const HARDWARE: DecodeMode = DecodeMode::Hardware(HardwareDecoder::HevcCuvid);

    fn trial(crf: u32) -> Option<SearchMeasurement> {
        Some(analysis(crf, 9_400).measurement)
    }

    fn attempt(target: u8, decode: DecodeMode, terminal: AttemptTerminal) -> AttemptTrials {
        AttemptTrials {
            target: QualityTarget(target),
            decode,
            trials: vec![trial(30_000), trial(24_000)],
            terminal,
        }
    }

    fn selected(target: u8, decode: DecodeMode) -> AttemptTrials {
        attempt(target, decode, AttemptTerminal::Selected { trial: Some(1) })
    }

    fn run(analysis: Option<AnalysisResult>) -> ConversionRun {
        let mut spec = spec(1, &key("source"), Operation::Analyze);
        spec.execution.profile.decode_mode = HARDWARE;
        ConversionRun {
            spec,
            analysis,
            stage: RunStage::Running {
                started_at: UnixMillis(0),
            },
        }
    }

    fn analyzed(target: u8, decode: DecodeMode) -> ConversionRun {
        let mut result = analysis(24_000, 9_400);
        result.successful_target = QualityTarget(target);
        result.profile.decode_mode = decode;
        run(Some(result))
    }

    fn accepted(run: &ConversionRun, searches: &[AttemptTrials]) -> bool {
        match validate_run_searches(run, &ItemOutcome::Stopped, searches) {
            Ok(Some(recorded)) => {
                assert_eq!(recorded.attempts, searches);
                true
            }
            Ok(None) => panic!("search evidence was dropped"),
            Err(_) => false,
        }
    }

    #[test]
    fn a_selection_names_the_trial_it_repeats() {
        let trials = [trial(30_000), None, trial(24_000), trial(26_000)];
        let selecting =
            |crf| AttemptTerminal::selecting(&trials, &analysis(crf, 9_400).measurement);
        assert_eq!(
            selecting(24_000),
            AttemptTerminal::Selected { trial: Some(2) }
        );
        assert_eq!(selecting(25_000), AttemptTerminal::Selected { trial: None });
    }

    #[test]
    fn hardware_attempts_stay_ahead_of_the_software_restart() {
        use AttemptTerminal::{NoSuitableCrf, NoTerminal};
        let searches = [
            attempt(95, HARDWARE, NoSuitableCrf),
            attempt(94, HARDWARE, NoTerminal),
            attempt(95, DecodeMode::Software, NoSuitableCrf),
            selected(94, DecodeMode::Software),
        ];
        assert!(accepted(&analyzed(94, DecodeMode::Software), &searches));
        for (interrupted, expected) in [(NoTerminal, false), (NoSuitableCrf, true)] {
            let searches = [
                attempt(95, HARDWARE, interrupted),
                attempt(94, HARDWARE, NoTerminal),
            ];
            assert_eq!(accepted(&run(None), &searches), expected);
        }
        for impossible in [
            [
                attempt(95, DecodeMode::Software, NoTerminal),
                attempt(95, HARDWARE, NoTerminal),
            ],
            [
                attempt(94, HARDWARE, NoSuitableCrf),
                attempt(95, HARDWARE, NoTerminal),
            ],
            [
                selected(95, HARDWARE),
                attempt(95, DecodeMode::Software, NoTerminal),
            ],
        ] {
            assert!(!accepted(&run(None), &impossible));
        }
    }

    #[test]
    fn a_run_reports_only_searches_it_performed_for_its_own_job() {
        let decode = DecodeMode::Software;
        let searches = [selected(95, decode)];
        assert!(accepted(&analyzed(95, decode), &searches));

        let mut reused = analyzed(95, decode);
        reused.spec.action = JobAction::Encode {
            selected_analysis: reused.analysis.clone().map(Box::new),
        };
        assert!(!accepted(&reused, &searches));
        assert_eq!(
            validate_run_searches(&reused, &ItemOutcome::Analyzed, &[]),
            Ok(None)
        );

        assert!(!accepted(&run(None), &[selected(80, decode)]));
        let foreign = DecodeMode::Hardware(HardwareDecoder::Av1Qsv);
        assert!(!accepted(&run(None), &[selected(95, foreign)]));

        let mut throttled = run(None);
        throttled.spec.background_cores = std::num::NonZeroU16::new(2);
        assert!(!accepted(&throttled, &searches));

        let mut other = analyzed(95, decode);
        if let Some(analysis) = &mut other.analysis {
            analysis.measurement.crf = Crf(30_000);
        }
        assert!(!accepted(&other, &searches));
        assert!(!accepted(
            &analyzed(95, decode),
            &[attempt(95, decode, AttemptTerminal::NoTerminal)]
        ));
    }

    #[test]
    fn an_interrupted_search_cannot_support_a_not_worthwhile_outcome() {
        let outcome = ItemOutcome::NotWorthwhile {
            attempts: Vec::new(),
        };
        let recorded = |terminal| {
            validate_run_searches(
                &run(None),
                &outcome,
                &[attempt(90, DecodeMode::Software, terminal)],
            )
            .is_ok()
        };
        assert!(recorded(AttemptTerminal::NoSuitableCrf));
        assert!(!recorded(AttemptTerminal::NoTerminal));
    }

    #[test]
    fn trial_lists_are_bounded_and_measured_in_the_run_metric() {
        let with = |trials, terminal| {
            accepted(
                &run(None),
                &[AttemptTrials {
                    target: QualityTarget(95),
                    decode: DecodeMode::Software,
                    trials,
                    terminal,
                }],
            )
        };
        let stopped = AttemptTerminal::NoTerminal;
        assert!(with(vec![trial(24_000); MAX_SEARCH_TRIALS], stopped));
        assert!(!with(vec![trial(24_000); MAX_SEARCH_TRIALS + 1], stopped));
        assert!(!with(
            vec![Some(analysis(24_000, 10_001).measurement)],
            stopped
        ));
        assert!(with(vec![None, trial(24_000)], stopped));
        for index in [0, 2] {
            assert!(!with(
                vec![None, trial(24_000)],
                AttemptTerminal::Selected { trial: Some(index) }
            ));
        }
    }
}

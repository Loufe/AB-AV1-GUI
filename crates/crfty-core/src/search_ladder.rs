//! The quality-search fallback ladder every search runner follows.
//!
//! A runner performs each attempt at [`SearchLadder::target`] under
//! [`SearchLadder::profile`], checks the source, and reports how the attempt
//! settled; the ladder chooses the next target, the single hardware-to-software
//! restart and the terminal result. Cancellation, adapter panics and unsettled
//! cleanup never reach the ladder: they end the search in the runner.

use crate::{
    AnalysisAttempt, AnalysisProfile, AnalysisResult, AttemptTerminal, AttemptTrials, DecodeMode,
    ExecutionSettings, ItemOutcome, QualityTarget, SearchMeasurement,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchLadder {
    fallback: crate::FallbackRange,
    target: QualityTarget,
    profile: AnalysisProfile,
    failed_attempts: Vec<AnalysisAttempt>,
}

impl SearchLadder {
    #[must_use]
    pub fn new(execution: &ExecutionSettings) -> Self {
        Self {
            fallback: execution.fallback,
            target: execution.fallback.requested(),
            profile: execution.profile.clone(),
            failed_attempts: Vec::new(),
        }
    }

    #[must_use]
    pub fn target(&self) -> QualityTarget {
        self.target
    }

    #[must_use]
    pub fn profile(&self) -> &AnalysisProfile {
        &self.profile
    }

    /// The trials of the current attempt, labelled with what it searched for
    /// and how it decoded.
    #[must_use]
    pub fn attempt(
        &self,
        trials: Vec<Option<SearchMeasurement>>,
        terminal: AttemptTerminal,
    ) -> AttemptTrials {
        AttemptTrials {
            target: self.target,
            decode: self.profile.decode_mode,
            trials,
            terminal,
        }
    }

    /// The attempt met the current target.
    #[must_use]
    pub fn select(self, measurement: SearchMeasurement) -> AnalysisResult {
        AnalysisResult {
            fallback: self.fallback,
            successful_target: self.target,
            failed_attempts: self.failed_attempts,
            measurement,
            profile: self.profile,
        }
    }

    /// The attempt found no CRF meeting the current target, and the source
    /// still matched afterwards. The target is recorded with its last
    /// measurement and the ladder steps down; once the next step would fall
    /// below the floor the whole cascade is not worthwhile.
    pub fn no_match(mut self, last: Option<SearchMeasurement>) -> Result<Self, ItemOutcome> {
        self.failed_attempts.push(AnalysisAttempt {
            target: self.target,
            last_measurement: last,
        });
        if let Some(next) = self.fallback.next(self.target) {
            self.target = next;
            Ok(self)
        } else {
            Err(ItemOutcome::NotWorthwhile {
                attempts: self.failed_attempts,
            })
        }
    }

    /// Any other settled attempt failure, whatever its cause: the trigger
    /// never depends on parsing tool output. Under hardware decode the whole
    /// ladder restarts once with the software profile; `None` means the
    /// failure is terminal. Attempts measured under hardware leave the result so
    /// it is honest about the profile it ran with; their trials stay in the
    /// run's evidence. `permitted_profiles` admits the software variant while
    /// the `JobSpec` stays as requested.
    #[must_use]
    pub fn restart_in_software(mut self) -> Option<Self> {
        if !matches!(self.profile.decode_mode, DecodeMode::Hardware(_)) {
            return None;
        }
        self.profile.decode_mode = DecodeMode::Software;
        self.target = self.fallback.requested();
        self.failed_attempts.clear();
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HardwareDecoder, test_support::analysis};

    const HARDWARE: DecodeMode = DecodeMode::Hardware(HardwareDecoder::HevcCuvid);

    fn ladder(requested: u8, floor: u8, step: u8, decode_mode: DecodeMode) -> SearchLadder {
        let mut profile = AnalysisProfile::production();
        profile.decode_mode = decode_mode;
        SearchLadder::new(&ExecutionSettings {
            fallback: crate::test_support::range(requested, floor, step),
            ..ExecutionSettings::production(profile, false)
        })
    }

    /// A measurement distinguishable by the target it was taken at.
    fn measured(target: u8) -> SearchMeasurement {
        analysis(u32::from(target) * 1_000, 9_400).measurement
    }

    /// Misses at each target in turn, asserting the ladder visits them in order.
    fn miss(ladder: SearchLadder, targets: &[u8]) -> Result<SearchLadder, ItemOutcome> {
        targets.iter().try_fold(ladder, |ladder, &target| {
            assert_eq!(ladder.target(), QualityTarget(target));
            ladder.no_match(Some(measured(target)))
        })
    }

    fn recorded(targets: &[u8]) -> Vec<AnalysisAttempt> {
        targets
            .iter()
            .map(|&target| AnalysisAttempt {
                target: QualityTarget(target),
                last_measurement: Some(measured(target)),
            })
            .collect()
    }

    fn not_worthwhile(targets: &[u8]) -> Result<SearchLadder, ItemOutcome> {
        Err(ItemOutcome::NotWorthwhile {
            attempts: recorded(targets),
        })
    }

    #[test]
    fn first_attempt_selects_the_requested_target() -> Result<(), &'static str> {
        let start = ladder(95, 90, 1, DecodeMode::Software);
        let profile = start.profile().clone();
        let result = start.select(measured(95));
        assert_eq!(
            result,
            AnalysisResult {
                fallback: Default::default(),
                successful_target: QualityTarget(95),

                failed_attempts: Vec::new(),
                measurement: measured(95),
                profile,
            }
        );
        result.validate_consistent()
    }

    #[test]
    fn each_miss_steps_down_until_the_floor_ends_not_worthwhile() {
        let all = [95, 94, 93, 92, 91, 90];
        assert_eq!(
            miss(ladder(95, 90, 1, DecodeMode::Software), &all),
            not_worthwhile(&all)
        );
    }

    #[test]
    fn a_fallback_success_carries_every_failed_target_in_order() -> Result<(), ItemOutcome> {
        let result = miss(ladder(95, 90, 1, DecodeMode::Software), &[95, 94])?.select(measured(93));
        assert_eq!(result.successful_target, QualityTarget(93));
        assert_eq!(result.failed_attempts, recorded(&[95, 94]));
        assert_eq!(result.validate_consistent(), Ok(()));
        Ok(())
    }

    #[test]
    fn a_step_that_would_pass_the_floor_ends_the_ladder() {
        assert_eq!(
            miss(ladder(95, 90, 3, DecodeMode::Software), &[95, 92]),
            not_worthwhile(&[95, 92])
        );
    }

    #[test]
    fn a_target_at_the_floor_allows_one_attempt() {
        assert_eq!(
            miss(ladder(90, 90, 1, DecodeMode::Software), &[90]),
            not_worthwhile(&[90])
        );
    }

    #[test]
    fn a_hardware_failure_restarts_once_from_the_requested_target() -> Result<(), ItemOutcome> {
        let failed = miss(ladder(95, 90, 1, HARDWARE), &[95, 94])?;
        let Some(restarted) = failed.restart_in_software() else {
            panic!("a hardware profile restarts in software");
        };
        assert_eq!(restarted.target(), QualityTarget(95));
        assert_eq!(restarted.profile().decode_mode, DecodeMode::Software);
        let result = restarted.clone().select(measured(95));
        assert_eq!(result.failed_attempts, Vec::new());
        assert_eq!(result.profile.decode_mode, DecodeMode::Software);
        assert_eq!(restarted.restart_in_software(), None);
        Ok(())
    }

    #[test]
    fn a_software_failure_is_terminal() {
        assert_eq!(
            ladder(95, 90, 1, DecodeMode::Software).restart_in_software(),
            None
        );
    }
}

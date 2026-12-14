//! The quality-search fallback ladder every search runner follows.
//!
//! A runner performs each attempt at [`SearchLadder::target`] under
//! [`SearchLadder::profile`], checks the source, and reports how the attempt
//! settled; the ladder chooses the next target, the single hardware-to-software
//! restart and the terminal result. Cancellation, adapter panics and unsettled
//! cleanup never reach the ladder: they end the search in the runner.

use crate::{
    AnalysisAttempt, AnalysisProfile, AnalysisResult, DecodeMode, ExecutionSettings, FailureFacts,
    ItemOutcome, QualityTarget, SearchMeasurement, SourceAssessment, UnqualifiedSearch,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchLadder {
    requested_target: QualityTarget,
    fallback_floor: QualityTarget,
    fallback_step: u8,
    target: QualityTarget,
    profile: AnalysisProfile,
    failed_attempts: Vec<AnalysisAttempt>,
}

impl SearchLadder {
    #[must_use]
    pub fn new(execution: &ExecutionSettings) -> Self {
        Self {
            requested_target: execution.requested_target,
            fallback_floor: execution.fallback_floor,
            fallback_step: execution.fallback_step,
            target: execution.requested_target,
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

    /// The attempt met the current target.
    #[must_use]
    pub fn select(self, measurement: SearchMeasurement) -> AnalysisResult {
        AnalysisResult {
            requested_target: self.requested_target,
            successful_target: self.target,
            fallback_floor: self.fallback_floor,
            fallback_step: self.fallback_step,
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
        let next = QualityTarget(self.target.0.saturating_sub(self.fallback_step));
        if self.target > self.fallback_floor
            && self.fallback_step > 0
            && next >= self.fallback_floor
        {
            self.target = next;
            Ok(self)
        } else {
            Err(ItemOutcome::NotWorthwhile {
                attempts: self.failed_attempts,
                assessment: SourceAssessment::Matched,
            })
        }
    }

    /// Any other settled attempt failure, whatever its cause: the trigger
    /// never depends on parsing tool output. Under hardware decode the whole
    /// ladder restarts once with the software profile; `None` means the
    /// failure is terminal. Attempts measured under hardware are discarded so
    /// the recorded result is honest about the profile it ran with;
    /// `permitted_profiles` admits the software variant while the `JobSpec`
    /// stays as requested.
    #[must_use]
    pub fn restart_in_software(mut self) -> Option<Self> {
        if !matches!(self.profile.decode_mode, DecodeMode::Hardware(_)) {
            return None;
        }
        self.profile.decode_mode = DecodeMode::Software;
        self.target = self.requested_target;
        self.failed_attempts.clear();
        Some(self)
    }

    /// The source failed assessment before the next attempt started. Attempts
    /// already recorded travel with the failure as unqualified evidence.
    #[must_use]
    pub fn source_conflict(self, mut failure: FailureFacts) -> ItemOutcome {
        if !self.failed_attempts.is_empty() {
            failure.unqualified_search = Some(Box::new(UnqualifiedSearch {
                metric: self.profile.metric,
                decode: self.profile.decode_mode,
                attempts: self.failed_attempts,
            }));
        }
        ItemOutcome::Failed(failure)
    }

    /// The source failed assessment after the current attempt settled. That
    /// attempt is recorded, with whatever it measured, before the conflict.
    #[must_use]
    pub fn source_conflict_after(
        mut self,
        failure: FailureFacts,
        last: Option<SearchMeasurement>,
    ) -> ItemOutcome {
        self.failed_attempts.push(AnalysisAttempt {
            target: self.target,
            last_measurement: last,
        });
        self.source_conflict(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FailureKind, HardwareDecoder, QualityMetric, test_support::analysis};

    const HARDWARE: DecodeMode = DecodeMode::Hardware(HardwareDecoder::HevcCuvid);

    fn ladder(requested: u8, floor: u8, step: u8, decode_mode: DecodeMode) -> SearchLadder {
        let mut profile = AnalysisProfile::production();
        profile.decode_mode = decode_mode;
        SearchLadder::new(&ExecutionSettings {
            requested_target: QualityTarget(requested),
            fallback_floor: QualityTarget(floor),
            fallback_step: step,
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
            assessment: SourceAssessment::Matched,
        })
    }

    fn conflict() -> FailureFacts {
        FailureFacts::new(
            FailureKind::SourceConflict {
                assessment: SourceAssessment::IdentityDiffers,
            },
            "The source path resolved to a different file",
        )
    }

    fn unqualified(attempts: Vec<AnalysisAttempt>) -> ItemOutcome {
        let mut failure = conflict();
        failure.unqualified_search = Some(Box::new(UnqualifiedSearch {
            metric: QualityMetric::Vmaf,
            decode: HARDWARE,
            attempts,
        }));
        ItemOutcome::Failed(failure)
    }

    #[test]
    fn first_attempt_selects_the_requested_target() -> Result<(), &'static str> {
        let start = ladder(95, 90, 1, DecodeMode::Software);
        let profile = start.profile().clone();
        let result = start.select(measured(95));
        assert_eq!(
            result,
            AnalysisResult {
                requested_target: QualityTarget(95),
                successful_target: QualityTarget(95),
                fallback_floor: QualityTarget(90),
                fallback_step: 1,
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
    fn a_zero_step_or_a_target_at_the_floor_allows_one_attempt() {
        assert_eq!(
            miss(ladder(95, 90, 0, DecodeMode::Software), &[95]),
            not_worthwhile(&[95])
        );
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

    #[test]
    fn a_conflict_before_any_attempt_carries_no_unqualified_search() {
        assert_eq!(
            ladder(95, 90, 1, HARDWARE).source_conflict(conflict()),
            ItemOutcome::Failed(conflict())
        );
    }

    #[test]
    fn a_conflict_keeps_exactly_the_attempts_that_ran() -> Result<(), ItemOutcome> {
        let failed = miss(ladder(95, 90, 1, HARDWARE), &[95, 94])?;
        assert_eq!(
            failed.clone().source_conflict(conflict()),
            unqualified(recorded(&[95, 94]))
        );
        assert_eq!(
            failed
                .clone()
                .source_conflict_after(conflict(), Some(measured(93))),
            unqualified(recorded(&[95, 94, 93]))
        );
        let mut unmeasured = recorded(&[95, 94]);
        unmeasured.push(AnalysisAttempt {
            target: QualityTarget(93),
            last_measurement: None,
        });
        assert_eq!(
            failed.source_conflict_after(conflict(), None),
            unqualified(unmeasured)
        );
        Ok(())
    }
}

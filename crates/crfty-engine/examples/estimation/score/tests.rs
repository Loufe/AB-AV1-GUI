use super::{Prediction, Row, Tier, bootstrap, log_error, quantile::Distribution, score};

fn row(work: &str, candidate: Option<f64>, comparator: Option<f64>) -> Row {
    Row {
        work: work.to_owned(),
        measured: 100.0,
        post_search: None,
        candidate: candidate.map(|point| Prediction {
            lower: point,
            point,
            upper: point,
        }),
        comparator,
        tier: comparator.map(|_| Tier::Global),
    }
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
}

#[test]
fn coverage_and_error_use_their_own_group_denominators() -> Result<(), String> {
    let rows = [
        row("a", Some(130.0), Some(200.0)),
        row("a", Some(100.0), None),
        row("a", Some(100.0), None),
        row("a", Some(100.0), None),
        row("b", Some(140.0), Some(150.0)),
        row("b", Some(100.0), None),
        row("b", None, Some(150.0)),
        row("c", None, None),
    ];
    let report = score(&rows, 42)?;
    assert_eq!(report.labeled.works, 3);
    assert_eq!(report.labeled.rows, 8);
    assert_eq!(report.candidate.model.returned.works, 2);
    assert_eq!(report.candidate.model.returned.rows, 6);
    close(
        required(report.candidate.model.weighted_coverage)?,
        5.0 / 9.0,
    );
    close(required(report.comparator.weighted_coverage)?, 11.0 / 36.0);
    assert_eq!(
        report.ladder_coverage.get(&Tier::Global),
        Some(&report.comparator.weighted_coverage)
    );
    let calibration = required(report.candidate.calibration)?;
    close(calibration.observed_interval_coverage, 0.625);
    close(calibration.median_interval_width_ratio, 1.0);
    let returned = required(report.candidate.model.error)?;
    close(returned.median_absolute_log_error, 0.0);
    close(returned.p90_absolute_log_error, 1.4_f64.ln());
    assert_eq!(report.overlap.counts.works, 2);
    assert_eq!(report.overlap.counts.rows, 2);
    let candidate = required(report.overlap.candidate)?;
    let comparator = required(report.overlap.comparator)?;
    close(candidate.median_absolute_log_error, 1.3_f64.ln());
    close(candidate.median_signed_log_error, 1.3_f64.ln());
    close(comparator.median_absolute_log_error, 1.5_f64.ln());
    assert!(!report.gates.support);
    assert!(!report.gates.coverage);
    Ok(())
}

#[test]
fn all_gates_pass_at_the_inclusive_support_and_coverage_cutoffs() -> Result<(), String> {
    let rows: Vec<_> = (0..40)
        .map(|work| Row {
            work: format!("work-{work}"),
            measured: 100.0,
            post_search: None,
            candidate: (work < 30).then_some(Prediction {
                lower: if work < 21 { 100.0 } else { 105.0 },
                point: 110.0,
                upper: 120.0,
            }),
            comparator: (work < 30).then_some(150.0),
            tier: None,
        })
        .collect();
    let report = score(&rows, 42)?;
    assert!(report.gates.support);
    assert!(report.gates.coverage);
    assert!(report.gates.point_error);
    assert!(report.gates.directional_bias);
    assert!(report.gates.calibration);
    assert!(report.gates.improvement);
    assert!(report.gates.all_pass);
    let calibration = required(report.candidate.calibration)?;
    close(calibration.observed_interval_coverage, 0.70);
    close(calibration.median_interval_width_ratio, 1.20);
    Ok(())
}

#[test]
fn bootstrap_keeps_all_rows_of_each_draw_and_preserves_pairing() -> Result<(), String> {
    let candidate_a = [0.01; 80];
    let comparator_a = [0.50; 80];
    let candidate = Distribution::new(&[&candidate_a, &[0.40], &[0.20]], |value| *value);
    let comparator = Distribution::new(&[&comparator_a, &[0.10], &[0.30]], |value| *value);
    let [lower, upper] = required(bootstrap::paired_interval(&candidate, &comparator, 42))?;
    close(lower, -0.49);
    close(upper, 0.30);

    let mut rows = vec![
        row("z", Some(101.0), Some(150.0)),
        row("a", Some(140.0), Some(110.0)),
        row("z", Some(101.0), Some(150.0)),
        row("m", Some(120.0), Some(130.0)),
    ];
    let first = score(&rows, 42)?;
    assert!(!first.gates.improvement);
    rows.reverse();
    let second = score(&rows, 42)?;
    assert_eq!(
        serde_json::to_string(&first).map_err(|error| error.to_string())?,
        serde_json::to_string(&second).map_err(|error| error.to_string())?,
    );
    Ok(())
}

#[test]
fn exact_weighted_percentile_ties_choose_the_smaller_value() -> Result<(), String> {
    let thirds = [0.0, 1.0, 2.0];
    let sixths = [0.0, 0.0, 0.0, 0.0, 3.0, 3.0];
    let distribution = Distribution::new(&[&thirds, &sixths], |value| *value);
    close(required(distribution.quantile(0.5))?, 0.0);

    let tenths = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0];
    let p90 = Distribution::new(&[&tenths], |value| *value);
    close(required(p90.quantile(0.9))?, 0.0);
    Ok(())
}

#[test]
fn no_labels_or_no_overlap_never_passes_improvement() -> Result<(), String> {
    let empty = score(&[], 0)?;
    assert_eq!(empty.labeled.works, 0);
    assert!(empty.candidate.model.weighted_coverage.is_none());
    assert!(empty.candidate.model.error.is_none());
    assert!(empty.candidate.calibration.is_none());
    assert!(empty.improvement.is_none());
    assert!(!empty.gates.all_pass);

    let missing = score(
        &[row("a", Some(100.0), None), row("b", None, Some(100.0))],
        0,
    )?;
    close(required(missing.candidate.model.weighted_coverage)?, 0.5);
    assert_eq!(missing.overlap.counts.works, 0);
    assert!(missing.improvement.is_none());
    assert!(!missing.gates.improvement);

    let zeros = score(&[row("a", Some(100.0), Some(100.0))], 0)?;
    let improvement = required(zeros.improvement)?;
    assert!(improvement.candidate_to_comparator_median_ratio.is_none());
    let [lower, upper] = improvement.bootstrap_interval_95;
    close(lower, 0.0);
    close(upper, 0.0);
    assert!(!zeros.gates.improvement);
    Ok(())
}

#[test]
fn invalid_rows_fail_instead_of_reducing_coverage() {
    let invalid = [
        Row {
            measured: f64::NAN,
            ..row("a", None, None)
        },
        Row {
            measured: 0.0,
            ..row("a", None, None)
        },
        row("a", None, Some(f64::INFINITY)),
        row("a", Some(-2.0), None),
        row("", None, None),
        Row {
            candidate: Some(Prediction {
                lower: 10.0,
                point: 15.0,
                upper: 14.0,
            }),
            ..row("a", None, None)
        },
        Row {
            candidate: Some(Prediction {
                lower: f64::MIN_POSITIVE,
                point: 1.0,
                upper: f64::MAX,
            }),
            ..row("a", None, None)
        },
    ];
    for invalid_row in invalid {
        assert!(
            matches!(score(&[row("valid", None, None), invalid_row], 0), Err(error) if error.starts_with("scoring row 2:"))
        );
    }
}

#[test]
fn extreme_point_ratios_have_finite_log_errors() {
    let smallest = f64::from_bits(1);
    let largest = f64::MAX;
    let forward = log_error(largest, smallest);
    let backward = log_error(smallest, largest);
    assert!(forward.is_finite());
    assert!(forward > 1000.0);
    close(forward, -backward);
    assert!(log_error(largest.next_down(), largest) < 0.0);
}

fn required<T>(value: Option<T>) -> Result<T, String> {
    value.ok_or_else(|| "expected a metric for the scored subset".to_owned())
}

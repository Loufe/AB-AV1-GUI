//! Live inspection against the source baseline frozen at preparation.

use std::io;

use crfty_core::{
    ClaimedJob, DestructiveIdentity, DiagnosticTail, FailureFacts, FailureKind, FileTimeNs,
    Operation, SourceAssessment,
};

use crate::media::{SourceObservation, source_observation};

pub(super) fn assess_source(
    libraries: &crate::libraries::Libraries,
    job: &ClaimedJob,
) -> SourceAssessment {
    inspect_source(libraries, job).0
}

fn inspect_source(
    libraries: &crate::libraries::Libraries,
    job: &ClaimedJob,
) -> (SourceAssessment, Option<SourceObservation>) {
    let Some(source) = &job.spec.source else {
        return (SourceAssessment::Unassessable, None);
    };
    match libraries
        .input(&job.spec.input)
        .and_then(|pin| source_observation(&pin.path))
    {
        Ok(actual) => {
            let mut assessment = source.identity.assess_source(&actual.destructive);
            if assessment == SourceAssessment::Matched
                && let Some(expected) = source.changed_ns
            {
                assessment = match actual.changed_ns {
                    Some(current) if current == expected => SourceAssessment::Matched,
                    Some(_) => SourceAssessment::PropertiesChanged,
                    None => SourceAssessment::Unassessable,
                };
            }
            (assessment, Some(actual))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (SourceAssessment::Absent, None),
        Err(error) => {
            tracing::warn!(run_id = job.spec.run_id.0, %error, "source assessment failed");
            (SourceAssessment::Unassessable, None)
        }
    }
}

pub(super) enum SearchBoundary {
    Before,
    After,
}

pub(super) fn search_source_failure(
    libraries: &crate::libraries::Libraries,
    job: &ClaimedJob,
    boundary: SearchBoundary,
) -> Option<FailureFacts> {
    let (assessment, actual) = inspect_source(libraries, job);
    let changes = match (assessment, job.spec.source.as_ref(), actual) {
        (SourceAssessment::PropertiesChanged, Some(expected), Some(actual)) => {
            source_property_changes(&expected.identity, expected.changed_ns, &actual)
        }
        _ => Vec::new(),
    };
    let summary = match assessment {
        SourceAssessment::Matched => return None,
        SourceAssessment::IdentityDiffers => {
            "The source path resolved to a different file".to_owned()
        }
        SourceAssessment::Absent => "The source file became unavailable".to_owned(),
        SourceAssessment::Unassessable => "CRFty could not verify the source file".to_owned(),
        SourceAssessment::PropertiesChanged => changes.first().map_or_else(
            || "Source metadata changed".to_owned(),
            |(field, _)| format!("The source's {field} changed"),
        ),
    };
    let when = match boundary {
        SearchBoundary::Before => "before quality search",
        SearchBoundary::After => "during quality search",
    };
    let disposition = match job.spec.parameters.operation {
        Operation::Convert => "Stopped before encoding.",
        Operation::Analyze => "Analysis stopped.",
    };
    let retry = match assessment {
        SourceAssessment::Absent | SourceAssessment::Unassessable => {
            "Check that the source is accessible, then retry."
        }
        _ => "Retry once the file is stable.",
    };
    let mut failure = FailureFacts::new(
        FailureKind::SourceConflict { assessment },
        format!("{summary} {when}. {disposition} {retry}"),
    );
    if !changes.is_empty() {
        let details = changes
            .into_iter()
            .map(|(_, detail)| detail)
            .collect::<Vec<_>>()
            .join("\n");
        failure = failure.with_diagnostic(DiagnosticTail::truncated(&details));
    }
    Some(failure)
}

fn source_property_changes(
    expected: &DestructiveIdentity,
    expected_changed_ns: Option<FileTimeNs>,
    actual: &SourceObservation,
) -> Vec<(&'static str, String)> {
    let mut changes = Vec::new();
    if expected.size != actual.destructive.size {
        changes.push((
            "file size",
            format!(
                "File size: {} bytes → {} bytes",
                expected.size, actual.destructive.size
            ),
        ));
    }
    for (field, label, before, after) in [
        (
            "modification time",
            "Modification time",
            expected.modified_ns,
            actual.destructive.modified_ns,
        ),
        (
            "metadata-change time",
            "Metadata-change time",
            expected_changed_ns,
            actual.changed_ns,
        ),
    ] {
        if let (Some(before), Some(after)) = (before, after)
            && before != after
        {
            changes.push((
                field,
                format!(
                    "{label} (Unix seconds): {} → {}",
                    unix_seconds(before),
                    unix_seconds(after)
                ),
            ));
        }
    }
    changes
}

fn unix_seconds(time: FileTimeNs) -> String {
    format!("{}.{:09}", time.0 / 1_000_000_000, time.0 % 1_000_000_000)
}

pub(super) fn source_failure(assessment: SourceAssessment, when: &str) -> Option<FailureFacts> {
    let detail = match assessment {
        SourceAssessment::Matched => return None,
        SourceAssessment::IdentityDiffers => "the path points to a different file",
        SourceAssessment::PropertiesChanged => "the file size or timestamp changed",
        SourceAssessment::Absent => "the file is missing",
        SourceAssessment::Unassessable => "the required file information is unavailable",
    };
    Some(FailureFacts::new(
        FailureKind::SourceConflict { assessment },
        format!("Source check failed {when}: {detail}"),
    ))
}

#[cfg(test)]
mod tests {
    use crfty_core::FileSystemId;

    use super::*;

    #[test]
    fn reports_the_timestamp_that_changed_and_preserves_its_precision() {
        let expected = DestructiveIdentity {
            file_id: FileSystemId::Unix {
                device: 1,
                inode: 2,
            },
            size: 4_096,
            modified_ns: Some(FileTimeNs(10_000_000_001)),
        };
        let expected_changed_ns = Some(FileTimeNs(11_000_000_001));
        let mut actual = SourceObservation {
            destructive: expected.clone(),
            changed_ns: expected_changed_ns,
        };

        actual.destructive.modified_ns = Some(FileTimeNs(10_000_000_002));
        let result = source_property_changes(&expected, expected_changed_ns, &actual);
        assert_eq!(
            result,
            [(
                "modification time",
                "Modification time (Unix seconds): 10.000000001 → 10.000000002".to_owned(),
            )]
        );

        actual.destructive.modified_ns = expected.modified_ns;
        actual.changed_ns = Some(FileTimeNs(11_000_000_002));
        let result = source_property_changes(&expected, expected_changed_ns, &actual);
        assert_eq!(
            result,
            [(
                "metadata-change time",
                "Metadata-change time (Unix seconds): 11.000000001 → 11.000000002".to_owned(),
            )]
        );
    }
}

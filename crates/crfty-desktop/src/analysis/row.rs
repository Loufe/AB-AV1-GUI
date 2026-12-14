//! Borrow the same display facts from the local generation or a server file page.

use crfty_core::{
    AnalysisDisplayText, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisRowStatus,
    AnalysisScanFailure, VideoMeta,
};
use crfty_network::wire::{AnalysisFile, ScanFailure};

#[derive(Clone, Copy)]
pub(super) enum Row<'a> {
    Local(&'a AnalysisRow),
    Remote(&'a AnalysisFile),
}

impl<'a> Row<'a> {
    pub(super) fn id(self) -> AnalysisRowId {
        match self {
            Self::Local(row) => row.id,
            Self::Remote(row) => row.id,
        }
    }

    pub(super) fn name(self) -> &'a str {
        match self {
            Self::Local(row) => &row.display_name.text,
            Self::Remote(row) => &row.display_name.text,
        }
    }

    pub(super) fn path(self) -> &'a AnalysisDisplayText {
        match self {
            Self::Local(row) => &row.display_path,
            Self::Remote(row) => &row.display_path,
        }
    }

    pub(super) fn is_file(self) -> bool {
        match self {
            Self::Local(row) => matches!(row.entry, AnalysisRowEntry::File { .. }),
            Self::Remote(_) => true,
        }
    }

    pub(super) fn metadata(self) -> Option<&'a VideoMeta> {
        match self {
            Self::Local(row) => match &row.entry {
                AnalysisRowEntry::File { scan } => scan.metadata(),
                AnalysisRowEntry::Folder { .. } => None,
            },
            Self::Remote(row) => row.metadata.as_ref(),
        }
    }

    pub(super) fn standing(self) -> Option<&'a AnalysisRowStatus> {
        match self {
            Self::Local(row) => match &row.entry {
                AnalysisRowEntry::File { scan } => scan.standing().ok().flatten(),
                AnalysisRowEntry::Folder { .. } => None,
            },
            Self::Remote(row) => row.standing.as_ref().ok()?.as_deref(),
        }
    }

    pub(super) fn failure(self) -> Option<Failure<'a>> {
        match self {
            Self::Local(row) => match &row.entry {
                AnalysisRowEntry::File { scan } => scan.standing().err().map(Failure::Local),
                AnalysisRowEntry::Folder { .. } => None,
            },
            Self::Remote(row) => row.standing.as_ref().err().copied().map(Failure::Remote),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Failure<'a> {
    Local(&'a AnalysisScanFailure),
    Remote(ScanFailure),
}

impl<'a> Failure<'a> {
    pub(super) fn description(self) -> &'a str {
        let kind = match self {
            Self::Local(
                AnalysisScanFailure::Unavailable { detail }
                | AnalysisScanFailure::InvalidOutput { detail, .. }
                | AnalysisScanFailure::Supervision { detail, .. },
            ) if !detail.is_empty() => return detail,
            Self::Local(failure) => ScanFailure::from(failure),
            Self::Remote(kind) => kind,
        };
        match kind {
            ScanFailure::Missing => "File is missing",
            ScanFailure::Unavailable => "Cannot read the file. Check access permissions.",
            ScanFailure::TimedOut => "Media inspection timed out",
            ScanFailure::Rejected => "ffprobe rejected the file",
            ScanFailure::InvalidOutput => "ffprobe returned invalid media information",
            ScanFailure::Supervision => {
                "Media inspection failed. Check the media tools and try again."
            }
            ScanFailure::Changed => "File changed during inspection",
        }
    }

    pub(super) fn diagnostic(self) -> Option<&'a str> {
        match self {
            Self::Local(
                AnalysisScanFailure::TimedOut { diagnostic }
                | AnalysisScanFailure::Rejected { diagnostic }
                | AnalysisScanFailure::InvalidOutput { diagnostic, .. }
                | AnalysisScanFailure::Supervision { diagnostic, .. },
            ) if !diagnostic.text.is_empty() => Some(&diagnostic.text),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crfty_core::AnalysisDiagnosticTail;

    #[test]
    fn remote_failures_always_explain_the_problem_without_local_details() {
        let diagnostic = AnalysisDiagnosticTail {
            text: "private diagnostic".into(),
            truncated: false,
        };
        for failure in [
            AnalysisScanFailure::Unavailable {
                detail: "private detail".into(),
            },
            AnalysisScanFailure::InvalidOutput {
                detail: "private detail".into(),
                diagnostic: diagnostic.clone(),
            },
            AnalysisScanFailure::Supervision {
                detail: "private detail".into(),
                diagnostic,
            },
        ] {
            let remote = Failure::Remote(ScanFailure::from(&failure));
            assert!(!remote.description().is_empty());
            assert!(!remote.description().contains("private"));
            assert!(remote.diagnostic().is_none());
            assert_eq!(Failure::Local(&failure).description(), "private detail");
        }
    }
}

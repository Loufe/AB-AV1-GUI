//! Resolve every selection against its owning server and Analysis generation.
//! Only visible rows cross the connection. Native spellings stay in the registry.

use crfty_core::{
    AnalysisActivity, AnalysisDisplayText, AnalysisGeneration, AnalysisGenerationId,
    AnalysisQueueRequest, AnalysisRow, AnalysisRowEntry, AnalysisSelection, DISPLAY_PAGE_SIZE,
    Operation, queue_projection::analysis_add_summary,
};
use crfty_engine::{analysis::AnalysisError, driver::CommandError, libraries::LibraryRole};

use super::{Control, Host, files::file_error};
use crate::wire::{AnalysisFile, AnalysisPage, FileRef, Response, ScanFailure};

impl Host {
    pub(super) fn discover(&self, source: &FileRef) -> Response {
        let Some(browser) = crfty_engine::sync::try_lock(&self.browser) else {
            return Response::Rejected;
        };
        let source = match browser.resolve(source, LibraryRole::Input) {
            Ok(entry) => entry,
            Err(error) => return Response::FileError(error),
        };
        if self.control(Control::CheckReady) != Response::Accepted {
            return Response::Rejected;
        }
        match self.commands.discover_library(source) {
            Ok(_) => self.after_change(Response::Accepted),
            Err(error) => Response::FileError(file_error(error)),
        }
    }

    fn generation(&self, token: &str) -> Option<AnalysisGenerationId> {
        let (host, id) = token.split_once('-')?;
        (host == self.namespace).then_some(())?;
        let generation = AnalysisGenerationId(id.parse().ok()?);
        (self.control(Control::CheckGeneration(generation)) == Response::Accepted)
            .then_some(generation)
    }

    pub(super) fn scan(&self, token: &str, selection: Option<AnalysisSelection>) -> Response {
        let Some(generation) = self.generation(token) else {
            return Response::Rejected;
        };
        let result = match selection {
            Some(selection) if valid_selection(&selection) => self
                .commands
                .begin_analysis_basic_scan(generation, selection),
            Some(_) => return Response::Rejected,
            None => self.commands.cancel_analysis(generation),
        };
        match result {
            Ok(()) => self.after_change(Response::Accepted),
            Err(AnalysisError::Rejected(_) | AnalysisError::MissingTools) => Response::Rejected,
            Err(_) => {
                tracing::warn!("Server could not confirm Analysis command");
                Response::Unknown
            }
        }
    }

    pub(super) fn enqueue(
        &self,
        token: &str,
        selection: AnalysisSelection,
        operation: Operation,
        destination: Option<&FileRef>,
    ) -> Response {
        let Some(generation) = self.generation(token) else {
            return Response::Rejected;
        };
        if !valid_selection(&selection) {
            return Response::Rejected;
        }
        let Some(browser) = crfty_engine::sync::try_lock(&self.browser) else {
            return Response::Rejected;
        };
        let destination = match destination
            .map(|id| browser.resolve(id, LibraryRole::Output))
            .transpose()
        {
            Ok(entry) => entry.cloned(),
            Err(error) => return Response::FileError(error),
        };
        drop(browser);
        let request = AnalysisQueueRequest {
            generation,
            selection,
            operation,
        };
        let result = self
            .commands
            .enqueue_library_analysis(request, destination.as_ref());
        match result {
            Ok(Ok(summary)) => self.after_change(Response::Added(analysis_add_summary(&summary))),
            Ok(Err(CommandError::Rejected { .. })) => Response::Rejected,
            Ok(Err(CommandError::DurabilityUnknown { .. } | CommandError::Submit(_))) => {
                self.after_change(Response::Unknown)
            }
            Err(error) => Response::FileError(file_error(error)),
        }
    }
}

fn valid_selection(selection: &AnalysisSelection) -> bool {
    match selection {
        AnalysisSelection::AllFiles => true,
        AnalysisSelection::Selected { row_ids } => {
            (1..=DISPLAY_PAGE_SIZE as usize).contains(&row_ids.len())
        }
    }
}

pub(super) fn page(current: &AnalysisGeneration, namespace: &str, offset: u64) -> AnalysisPage {
    let crfty_core::AnalysisFilePage {
        offset,
        total,
        unreadable_folders,
        unavailable_entries,
        rows,
    } = current.file_page(offset);
    let rows = rows
        .into_iter()
        .filter_map(|row| public_row(row, current))
        .collect();
    let activity = match &current.activity {
        AnalysisActivity::Failed { .. } => AnalysisActivity::Failed {
            detail: "Server scan failed".into(),
        },
        AnalysisActivity::Discovering
        | AnalysisActivity::Discovered
        | AnalysisActivity::BasicScanning
        | AnalysisActivity::Ready
        | AnalysisActivity::Cancelled => current.activity.clone(),
    };
    AnalysisPage {
        unavailable_entries,
        unreadable_folders,
        generation: format!("{}-{}", namespace, current.id.0),
        offset,
        total,
        rows,
        activity,
    }
}

fn public_row(row: &AnalysisRow, current: &AnalysisGeneration) -> Option<AnalysisFile> {
    let AnalysisRowEntry::File { scan } = &row.entry else {
        return None;
    };
    // Build a relative presentation path from display components. Stripping
    // a byte prefix from a lossy native path could disclose the mount point.
    let mut names = vec![row.display_name.text.as_str()];
    let mut lossy = row.display_name.lossy;
    let mut parent = row.parent;
    while let Some(folder) = parent.and_then(|key| current.rows.get(&key)) {
        if folder.parent.is_none() {
            break;
        }
        names.push(&folder.display_name.text);
        lossy |= folder.display_name.lossy;
        parent = folder.parent;
    }
    names.reverse();
    Some(AnalysisFile {
        id: row.id,
        display_name: display(&row.display_name.text, row.display_name.lossy),
        display_path: display(&names.join("/"), lossy),
        metadata: scan.metadata().cloned(),
        standing: scan
            .standing()
            .map(|status| status.cloned().map(Box::new))
            .map_err(ScanFailure::from),
    })
}

fn display(text: &str, lossy: bool) -> AnalysisDisplayText {
    AnalysisDisplayText {
        text: text
            .chars()
            .map(|ch| if ch.is_control() { '�' } else { ch })
            .collect(),
        lossy: lossy || text.chars().any(char::is_control),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crfty_core::{
        AnalysisDiagnosticTail, AnalysisFileScan, AnalysisRowId, AnalysisRowStatus,
        AnalysisScanFailure, ApplicableLevel, ContentKey, HistoricalLevel, MediaContainer,
        ReuseStanding, RowEligibility, VideoCodec, VideoMeta,
    };

    #[test]
    fn a_failed_refresh_keeps_previous_metadata_and_excludes_server_details()
    -> Result<(), serde_json::Error> {
        let id = AnalysisRowId(7);
        let row = AnalysisRow {
            id,
            parent: None,
            display_name: display("clip.mkv", false),
            display_path: display("private-root/clip.mkv", false),
            entry: AnalysisRowEntry::File {
                scan: AnalysisFileScan::Scanned {
                    content_key: ContentKey("private-key".into()),
                    metadata: VideoMeta {
                        codec: VideoCodec::H264,
                        container: MediaContainer::Matroska,
                        width: 1920,
                        height: 1080,
                        rotation_degrees: 0,
                        duration_ms: 5000,
                        size_bytes: 1234,
                        audio: Vec::new(),
                        subtitle_count: 0,
                    },
                    refresh_failure: Some(Box::new(AnalysisScanFailure::InvalidOutput {
                        detail: "private-detail".into(),
                        diagnostic: AnalysisDiagnosticTail {
                            text: "private-diagnostic".into(),
                            truncated: true,
                        },
                    })),
                    status: Box::new(AnalysisRowStatus {
                        applicable: ApplicableLevel::Scanned {
                            reuse: ReuseStanding::Unanalyzed,
                        },
                        historical: HistoricalLevel::Scanned,
                        analyze: RowEligibility::Eligible,
                        convert: RowEligibility::Eligible,
                    }),
                },
            },
        };
        let current = AnalysisGeneration {
            id: AnalysisGenerationId(1),
            roots: vec![],
            activity: AnalysisActivity::Failed {
                detail: "private-error".into(),
            },
            rows: [(id, row)].into(),
        };
        let page = page(&current, "test", 0);
        let json = serde_json::to_string(&page)?;
        assert!(!json.contains("private"));
        assert!(!json.contains("diagnostic"));
        assert_eq!(serde_json::from_str::<AnalysisPage>(&json)?, page);
        assert!(matches!(page.rows.as_slice(), [file] if
            file.standing == Err(ScanFailure::InvalidOutput)
            && file.metadata.as_ref().map(|m| m.size_bytes) == Some(1234)));
        Ok(())
    }
}

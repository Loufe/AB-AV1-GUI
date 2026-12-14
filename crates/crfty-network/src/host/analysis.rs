//! Resolve every selection against its owning server and Analysis generation.
//! Only visible rows cross the connection. Native spellings stay in the registry.

use crfty_core::{
    AnalysisActivity, AnalysisDirectoryFailure, AnalysisFileScan, AnalysisGeneration,
    AnalysisGenerationId, AnalysisQueueExclusion, AnalysisQueueRequest, AnalysisRow,
    AnalysisRowEntry, AnalysisRowId, AnalysisScanFailure, AnalysisSelection, Operation, Reply,
    SkipReason,
};
use crfty_engine::{analysis::AnalysisError, libraries::LibraryRole};

use super::{Control, Host, files::file_error};
use crate::wire::{AddSummary, AnalysisPage, FileRef, PAGE_SIZE, Response, Selection};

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

    pub(super) fn scan(&self, token: &str, selection: Option<Selection>) -> Response {
        let Some(generation) = self.generation(token) else {
            return Response::Rejected;
        };
        let result = match selection {
            Some(selection) => {
                let Some(selection) = selected(selection) else {
                    return Response::Rejected;
                };
                self.commands
                    .begin_analysis_basic_scan(generation, selection)
            }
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
        selection: Selection,
        operation: Operation,
        destination: Option<&FileRef>,
    ) -> Response {
        let (Some(generation), Some(selection)) = (self.generation(token), selected(selection))
        else {
            return Response::Rejected;
        };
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
            Ok(Reply::AnalysisQueued(summary)) => {
                let mut skipped = 0u32;
                let mut unpersistable = 0;
                for (reason, count) in summary.excluded {
                    skipped = skipped.saturating_add(count);
                    if matches!(
                        reason,
                        AnalysisQueueExclusion::Policy {
                            reason: SkipReason::PathNotPersistable
                        }
                    ) {
                        unpersistable = count;
                    }
                }
                self.after_change(Response::Added(AddSummary {
                    added: summary.added,
                    skipped,
                    unpersistable,
                    unavailable: 0,
                }))
            }
            Ok(Reply::Rejected { .. }) => Response::Rejected,
            Ok(_) => self.after_change(Response::Unknown),
            Err(error) => Response::FileError(file_error(error)),
        }
    }
}

fn selected(selection: Selection) -> Option<AnalysisSelection> {
    match selection {
        Selection::All => Some(AnalysisSelection::AllFiles),
        Selection::Rows(ids) if (1..=PAGE_SIZE as usize).contains(&ids.len()) => {
            Some(AnalysisSelection::Selected {
                row_ids: ids.into_iter().map(AnalysisRowId).collect(),
            })
        }
        Selection::Rows(_) => None,
    }
}

pub(super) fn page(current: &AnalysisGeneration, namespace: &str, offset: u64) -> AnalysisPage {
    let mut total = 0u64;
    let mut unreadable_folders = 0u64;
    let mut unavailable_entries = 0u64;
    for row in current.rows.values() {
        match &row.entry {
            AnalysisRowEntry::File { .. } => total += 1,
            AnalysisRowEntry::Folder { failure: None } => {}
            AnalysisRowEntry::Folder {
                failure: Some(AnalysisDirectoryFailure::EntriesUnavailable { count, .. }),
            } => {
                unavailable_entries = unavailable_entries.saturating_add(u64::from(*count));
            }
            AnalysisRowEntry::Folder { failure: Some(_) } => unreadable_folders += 1,
        }
    }
    let offset = offset.min(total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
    let rows = current
        .rows
        .values()
        .filter(|row| matches!(row.entry, AnalysisRowEntry::File { .. }))
        .skip(offset as usize)
        .take(PAGE_SIZE as usize)
        .map(|row| public_row(row, current))
        .collect();
    let activity = match &current.activity {
        AnalysisActivity::Failed { .. } => AnalysisActivity::Failed {
            detail: "Server scan failed".into(),
        },
        other => other.clone(),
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

fn public_row(row: &AnalysisRow, current: &AnalysisGeneration) -> AnalysisRow {
    let mut row = row.clone();
    // Build a relative presentation path from display components. Stripping
    // a byte prefix from a lossy native path could disclose the mount point.
    let mut names = vec![row.display_name.text.as_str()];
    let mut parent = row.parent;
    while let Some(folder) = parent.and_then(|key| current.rows.get(&key)) {
        if folder.parent.is_none() {
            break;
        }
        names.push(&folder.display_name.text);
        parent = folder.parent;
    }
    names.reverse();
    row.display_path.text = names.join("/");
    for text in [&mut row.display_name.text, &mut row.display_path.text] {
        *text = text
            .chars()
            .map(|ch| if ch.is_control() { '�' } else { ch })
            .collect();
    }
    if let AnalysisRowEntry::File { scan } = &mut row.entry {
        match scan {
            AnalysisFileScan::Scanned {
                refresh_failure: Some(failure),
                ..
            }
            | AnalysisFileScan::SettledOutput {
                refresh_failure: Some(failure),
                ..
            } => redact(failure),
            AnalysisFileScan::Failed { failure } => redact(failure),
            _ => {}
        }
    }
    row
}

fn redact(failure: &mut AnalysisScanFailure) {
    use AnalysisScanFailure::*;
    match failure {
        Missing | ChangedAfterProbe | ChangedDuringSampling => {}
        TimedOut { diagnostic } | Rejected { diagnostic } => diagnostic.text.clear(),
        InvalidOutput { detail, diagnostic } | Supervision { detail, diagnostic } => {
            diagnostic.text.clear();
            detail.clear();
        }
        Unavailable { detail } => detail.clear(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crfty_core::AnalysisDisplayText;

    #[test]
    fn partial_folders_contribute_only_their_unavailable_entry_count() {
        let display = AnalysisDisplayText {
            text: "private".into(),
            lossy: false,
        };
        let failures = [
            AnalysisDirectoryFailure::PermissionDenied,
            AnalysisDirectoryFailure::EntriesUnavailable {
                count: 3,
                detail: "private".into(),
            },
            AnalysisDirectoryFailure::EntriesUnavailable {
                count: 2,
                detail: "private".into(),
            },
        ];
        let rows = (1..)
            .zip(failures)
            .map(|(index, failure)| {
                let id = AnalysisRowId(index);
                (
                    id,
                    AnalysisRow {
                        id,
                        parent: None,
                        entry: AnalysisRowEntry::Folder {
                            failure: Some(failure),
                        },
                        display_name: display.clone(),
                        display_path: display.clone(),
                    },
                )
            })
            .collect();
        let generation = AnalysisGeneration {
            id: AnalysisGenerationId(1),
            roots: vec![],
            activity: AnalysisActivity::Discovered,
            rows,
        };
        let report = page(&generation, "server", 0);
        assert_eq!(report.unreadable_folders, 1);
        assert_eq!(report.unavailable_entries, 5);
        assert_eq!(report.total, 0);
        assert!(report.rows.is_empty());
    }
}

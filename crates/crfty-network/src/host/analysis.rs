//! Resolve every selection against its owning server and Analysis generation.
//! Only visible rows cross the connection. Native spellings stay in the registry.

use crfty_core::{
    AnalysisActivity, AnalysisFileScan, AnalysisGeneration, AnalysisGenerationId,
    AnalysisQueueRequest, AnalysisRow, AnalysisRowEntry, AnalysisRowId, AnalysisScanFailure,
    AnalysisSelection, DISPLAY_PAGE_SIZE, Operation, queue_projection::analysis_add_summary,
};
use crfty_engine::{analysis::AnalysisError, driver::CommandError, libraries::LibraryRole};

use super::{Control, Host, files::file_error};
use crate::wire::{AnalysisPage, FileRef, Response, Selection};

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
            Ok(Ok(summary)) => self.after_change(Response::Added(analysis_add_summary(&summary))),
            Ok(Err(CommandError::Rejected { .. })) => Response::Rejected,
            Ok(Err(CommandError::DurabilityUnknown { .. } | CommandError::Submit(_))) => {
                self.after_change(Response::Unknown)
            }
            Err(error) => Response::FileError(file_error(error)),
        }
    }
}

fn selected(selection: Selection) -> Option<AnalysisSelection> {
    match selection {
        Selection::All => Some(AnalysisSelection::AllFiles),
        Selection::Rows(ids) if (1..=DISPLAY_PAGE_SIZE as usize).contains(&ids.len()) => {
            Some(AnalysisSelection::Selected {
                row_ids: ids.into_iter().map(AnalysisRowId).collect(),
            })
        }
        Selection::Rows(_) => None,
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

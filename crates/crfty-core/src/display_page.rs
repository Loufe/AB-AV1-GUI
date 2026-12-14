//! Page bounds shared by the queue, Analysis files and folder listings.

use crate::{
    AnalysisDirectoryFailure, AnalysisGeneration, AnalysisRow, AnalysisRowEntry, DISPLAY_PAGE_SIZE,
};

/// A shrinking result set can leave the requested offset beyond the final page.
#[must_use]
pub fn display_page_offset(requested: u64, total: u64) -> u64 {
    requested.min(total.saturating_sub(1) / DISPLAY_PAGE_SIZE * DISPLAY_PAGE_SIZE)
}

pub struct AnalysisFilePage<'a> {
    pub offset: u64,
    pub total: u64,
    pub unreadable_folders: u64,
    pub unavailable_entries: u64,
    pub rows: Vec<&'a AnalysisRow>,
}

impl AnalysisGeneration {
    /// Folders contribute to the warnings but never occupy a file slot.
    #[must_use]
    pub fn file_page(&self, requested: u64) -> AnalysisFilePage<'_> {
        let mut total = 0;
        let mut unreadable_folders = 0;
        let mut unavailable_entries = 0u64;
        for row in self.rows.values() {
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
        let offset = display_page_offset(requested, total);
        let rows = self
            .rows
            .values()
            .filter(|row| matches!(row.entry, AnalysisRowEntry::File { .. }))
            .skip(offset as usize)
            .take(DISPLAY_PAGE_SIZE as usize)
            .collect();
        AnalysisFilePage {
            offset,
            total,
            unreadable_folders,
            unavailable_entries,
            rows,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AnalysisActivity, AnalysisDisplayText, AnalysisFileScan, AnalysisGenerationId,
        AnalysisRowId,
    };

    #[test]
    fn offset_stays_within_the_last_nonempty_page() {
        assert_eq!(display_page_offset(u64::MAX, 0), 0);
        assert_eq!(display_page_offset(u64::MAX, DISPLAY_PAGE_SIZE), 0);
        assert_eq!(
            display_page_offset(u64::MAX, DISPLAY_PAGE_SIZE + 1),
            DISPLAY_PAGE_SIZE
        );
        assert_eq!(display_page_offset(4, u64::MAX), 4);
    }

    #[test]
    fn file_pages_count_folder_failures_separately_and_skip_folders() {
        let failures = [
            AnalysisDirectoryFailure::PermissionDenied,
            AnalysisDirectoryFailure::EntriesUnavailable {
                count: 3,
                detail: "partial".into(),
            },
            AnalysisDirectoryFailure::EntriesUnavailable {
                count: 2,
                detail: "partial".into(),
            },
        ];
        let folders = failures
            .into_iter()
            .map(|failure| AnalysisRowEntry::Folder {
                failure: Some(failure),
            });
        let files = (0..=DISPLAY_PAGE_SIZE).map(|_| AnalysisRowEntry::File {
            scan: AnalysisFileScan::Discovered,
        });
        let rows = (1..)
            .zip(folders.chain(files))
            .map(|(index, entry)| {
                let id = AnalysisRowId(index);
                let name = AnalysisDisplayText {
                    text: index.to_string(),
                    lossy: false,
                };
                (
                    id,
                    AnalysisRow {
                        id,
                        parent: None,
                        entry,
                        display_name: name.clone(),
                        display_path: name,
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
        let report = generation.file_page(u64::MAX);
        assert_eq!(report.unreadable_folders, 1);
        assert_eq!(report.unavailable_entries, 5);
        assert_eq!(report.total, DISPLAY_PAGE_SIZE + 1);
        assert_eq!(report.offset, DISPLAY_PAGE_SIZE);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(
            report.rows.first().map(|row| row.id),
            Some(AnalysisRowId(DISPLAY_PAGE_SIZE + 4))
        );
    }
}

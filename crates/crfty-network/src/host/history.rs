//! Keyset cursors stay on the server. A cursor is valid only for its original
//! query and the client's revision check guards against shifts between pages.

use std::collections::{BTreeSet, VecDeque};

use crfty_core::{DISPLAY_PAGE_SIZE, display_file_name};
use crfty_engine::history_store::{Cursor, HistoryReadError, PageRequest};

use super::{Host, random_key};
use crate::wire::{HistoryEntry, HistoryFilter, HistoryPage, Response};

const MAX_CURSORS: usize = 256;

#[derive(Default)]
pub(super) struct Cursors(VecDeque<(String, Cursor)>);

impl Host {
    pub(super) fn history(&self, cursor: Option<String>, filter: HistoryFilter) -> Response {
        let Some(mut cursors) = crfty_engine::sync::try_lock(&self.cursors) else {
            return Response::Rejected;
        };
        let after = match cursor {
            Some(key) => {
                let Some((_, cursor)) = cursors.0.iter().find(|(id, _)| *id == key) else {
                    return Response::Rejected;
                };
                Some(cursor)
            }
            None => None,
        };
        let request = PageRequest {
            order: filter.order,
            direction: filter.direction,
            outcomes: filter.outcome.map(|outcome| BTreeSet::from([outcome])),
            search: Some(filter.search),
            after,
            limit: DISPLAY_PAGE_SIZE as usize,
        };
        let page = match self.commands.read_history(request) {
            Ok(page) => page,
            Err(HistoryReadError::ForeignCursor) => return Response::Rejected,
            Err(error) => {
                tracing::warn!(%error, "Server could not read History for a controller");
                return Response::Unavailable;
            }
        };
        let next = if let Some(cursor) = page.next {
            let Ok(key) = random_key() else {
                return Response::Unavailable;
            };
            if cursors.0.len() == MAX_CURSORS {
                cursors.0.pop_front();
            }
            cursors.0.push_back((key.clone(), cursor));
            Some(key)
        } else {
            None
        };
        let entries = page
            .entries
            .into_iter()
            .map(|entry| HistoryEntry {
                seq: entry.seq,
                name: entry
                    .paths
                    .as_ref()
                    .and_then(|paths| display_file_name(&paths.source)),
                observation: entry.observation,
            })
            .collect();
        Response::History(HistoryPage {
            entries,
            matched: page.matched,
            revision: page.revision,
            next,
        })
    }

    pub(super) fn statistics(&self, offset: i32) -> Response {
        match self.commands.read_statistics(offset) {
            Ok(statistics) => Response::Statistics {
                native: statistics.native,
                imported: statistics.imported,
            },
            Err(HistoryReadError::InvalidUtcOffset) => Response::Rejected,
            Err(error) => {
                tracing::warn!(%error, "Server could not read statistics for a controller");
                Response::Unavailable
            }
        }
    }
}

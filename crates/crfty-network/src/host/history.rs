//! Keyset cursors stay on the server. A cursor is valid only for its original
//! query and the client's revision check guards against shifts between pages.

use std::collections::{BTreeSet, VecDeque};

use crfty_core::{DISPLAY_PAGE_SIZE, display_file_name};
use crfty_engine::history_store::{Cursor, Direction, Order, PageRequest};

use super::{Host, random_key};
use crate::wire::{HistoryEntry, HistoryFilter, HistoryOrder, HistoryPage, Response};

const MAX_CURSORS: usize = 256;

#[derive(Default)]
pub(super) struct Cursors(VecDeque<(String, HistoryFilter, Cursor)>);

impl Host {
    pub(super) fn history(&self, cursor: Option<String>, filter: HistoryFilter) -> Response {
        let Some(mut cursors) = crfty_engine::sync::try_lock(&self.cursors) else {
            return Response::Rejected;
        };
        let after = match cursor {
            Some(key) => {
                // Checked here so an engine read error means the read failed, not that
                // the cursor came from another query.
                let Some((_, _, cursor)) = cursors
                    .0
                    .iter()
                    .find(|(id, query, _)| *id == key && *query == filter)
                else {
                    return Response::Rejected;
                };
                Some(cursor)
            }
            None => None,
        };
        let request = PageRequest {
            order: match filter.order {
                HistoryOrder::Date => Order::Date,
                HistoryOrder::File => Order::File,
                HistoryOrder::Before => Order::Before,
                HistoryOrder::After => Order::After,
                HistoryOrder::Change => Order::Change,
                HistoryOrder::Quality => Order::Quality,
                HistoryOrder::Took => Order::Took,
                HistoryOrder::Recorded => Order::Recorded,
            },
            direction: if filter.descending {
                Direction::Descending
            } else {
                Direction::Ascending
            },
            outcomes: filter.outcome.map(|outcome| BTreeSet::from([outcome])),
            search: Some(filter.search.clone()),
            after,
            limit: DISPLAY_PAGE_SIZE as usize,
        };
        let Ok(page) = self.commands.read_history(request) else {
            // The engine logs the storage cause, which can name a path.
            tracing::warn!("Server could not read History for a controller");
            return Response::Unavailable;
        };
        let next = if let Some(cursor) = page.next {
            let Ok(key) = random_key() else {
                return Response::Rejected;
            };
            if cursors.0.len() == MAX_CURSORS {
                cursors.0.pop_front();
            }
            cursors.0.push_back((key.clone(), filter, cursor));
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
        let read = self.commands.read_statistics(offset).and_then(|native| {
            let imported = self.commands.read_imported_statistics(offset)?;
            Ok(Response::Statistics { native, imported })
        });
        read.unwrap_or_else(|error| {
            tracing::warn!(%error, "Server could not read statistics for a controller");
            Response::Unavailable
        })
    }
}

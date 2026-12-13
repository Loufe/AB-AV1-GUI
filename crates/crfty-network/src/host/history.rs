//! Keyset cursors stay on the server. A cursor is valid only for its original
//! query and the client's revision check guards against shifts between pages.

use std::collections::{BTreeSet, VecDeque};

use crfty_engine::history_store::{Cursor, Direction, Order, PageRequest};

use super::{Host, random_key};
use crate::wire::{HistoryEntry, HistoryFilter, HistoryOrder, HistoryPage, PAGE_SIZE, Response};

const MAX_CURSORS: usize = 256;

#[derive(Default)]
pub(super) struct Cursors(VecDeque<(String, Cursor)>);

impl Host {
    pub(super) fn history(&self, cursor: Option<String>, filter: HistoryFilter) -> Response {
        let Ok(mut cursors) = self.cursors.try_lock() else {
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
            search: Some(filter.search),
            after,
            limit: PAGE_SIZE as usize,
        };
        let Ok(page) = self.commands.read_history(request) else {
            return Response::Rejected;
        };
        let next = if let Some(cursor) = page.next {
            let Ok(key) = random_key() else {
                return Response::Rejected;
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
                    .and_then(|paths| paths.source.file_name())
                    .map(crate::projection::file_name),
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
        let Ok(native) = self.commands.read_statistics(offset) else {
            return Response::Rejected;
        };
        let Ok(imported) = self.commands.read_imported_statistics(offset) else {
            return Response::Rejected;
        };
        Response::Statistics { native, imported }
    }
}

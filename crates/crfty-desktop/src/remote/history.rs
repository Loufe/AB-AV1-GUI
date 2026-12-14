use crfty_core::DISPLAY_PAGE_SIZE;
use crfty_core::{HistoryOutcome, Observation};
use crfty_network::wire::{
    HistoryCursor, HistoryEntry, HistoryFilter, HistoryOrder, HistoryPage, Request,
};
use eframe::egui;
use fastframe_ui::TableState;

use crate::{
    history::{self, Record, Sort},
    ui::{palette, secondary},
};

impl Record for HistoryEntry {
    fn seq(&self) -> u64 {
        self.seq
    }
    fn name(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| "Path unavailable".into())
    }
    fn observation(&self) -> &Observation {
        &self.observation
    }
}

#[derive(Default)]
pub(super) struct History {
    table: TableState,
    search: String,
    outcome: Option<HistoryOutcome>,
    sort: Sort,
    page: Option<HistoryPage>,
    starts: Vec<HistoryCursor>,
    scroll_to_start: bool,
}

impl History {
    pub(super) fn invalidate(&mut self) {
        self.table.selection.clear();
        self.starts.clear();
        self.scroll_to_start = true;
    }

    pub(super) fn query(&self) -> Request {
        let (order, descending) = match self.sort {
            Sort::Recent => (HistoryOrder::Date, true),
            Sort::Name => (HistoryOrder::File, false),
            Sort::Input => (HistoryOrder::Before, true),
        };
        Request::History {
            cursor: self.starts.last().cloned(),
            filter: HistoryFilter {
                search: self.search.clone(),
                outcome: self.outcome,
                order,
                descending,
            },
        }
    }

    pub(super) fn receive(&mut self, page: HistoryPage) -> bool {
        if !self.starts.is_empty()
            && self
                .page
                .as_ref()
                .is_some_and(|old| old.revision != page.revision)
        {
            self.invalidate();
            self.page = None;
            return false;
        }
        if self
            .table
            .selection
            .cursor()
            .is_some_and(|key| !page.entries.iter().any(|row| row.seq == key))
        {
            self.table.selection.clear();
        }
        self.page = Some(page);
        true
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, ready: bool) -> bool {
        let mut changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.heading("History");
            if let Some(page) = &self.page {
                if !self.starts.is_empty() || page.next.is_some() {
                    let offset = self.starts.len() as u64 * DISPLAY_PAGE_SIZE;
                    if secondary(
                        ui,
                        ready && !self.starts.is_empty(),
                        "Previous",
                        "Show the previous page",
                    )
                    .clicked()
                    {
                        self.starts.pop();
                        changed = true;
                    }
                    ui.label(format!(
                        "{}–{} of {} records",
                        offset + 1,
                        offset + page.entries.len() as u64,
                        page.matched
                    ));
                    if secondary(
                        ui,
                        ready && page.next.is_some(),
                        "Next",
                        "Show the next page",
                    )
                    .clicked()
                        && let Some(cursor) = &page.next
                    {
                        self.starts.push(cursor.clone());
                        changed = true;
                    }
                } else {
                    ui.colored_label(palette(ui).muted, format!("{} records", page.matched));
                }
            }
            if secondary(
                ui,
                ready,
                "Refresh History",
                "Read the latest server results",
            )
            .clicked()
            {
                self.invalidate();
                changed = true;
            }
        });
        // Search remains editable while a previous request is in flight.
        // Workspace checks the filter and cursor before accepting that reply.
        if history::filters(
            ui,
            &mut self.search,
            crfty_network::MAX_SEARCH_CHARS,
            &mut self.outcome,
            &mut self.sort,
        ) {
            self.invalidate();
            self.page = None;
            changed = true;
        }
        if changed {
            self.table.selection.clear();
            self.scroll_to_start = true;
            return true;
        }
        match &self.page {
            Some(page) if page.entries.is_empty() => {
                ui.label("No matching records. Change the filters or process files on the server.");
            }
            Some(page) => history::show_page(
                ui,
                &mut self.table,
                &mut self.scroll_to_start,
                &page.entries,
                None,
            ),
            None => {
                ui.label("Reading History…");
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{View, Workspace};
    use crfty_network::wire::Response;

    fn page(revision: u64) -> HistoryPage {
        HistoryPage {
            entries: vec![],
            matched: 0,
            revision,
            next: Some("next".into()),
        }
    }

    #[test]
    fn stale_filter_and_shifted_cursor_cannot_replace_the_current_page() {
        let mut model = Workspace::default();
        model.view = View::History;
        let old = model.history.query();
        model.history.search = "new".into();
        model.receive(old, Response::History(page(1)));
        assert!(model.history.page.is_none());
        model.receive(model.history.query(), Response::History(page(2)));
        model.history.starts.push("next".into());
        model.receive(model.history.query(), Response::History(page(3)));
        assert!(model.history.page.is_none());
        assert!(model.refresh);
        assert!(
            matches!(model.history.query(),Request::History{cursor:None,filter} if filter.search=="new")
        );
    }

    #[test]
    fn search_text_stops_at_what_one_request_can_carry() -> Result<(), String> {
        use egui_kittest::{Harness, kittest::Queryable};
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, history: &mut History| {
                    history.show(ui, true);
                },
                History::default(),
            );
        harness
            .get_by_role_and_label(egui::Role::TextInput, "Search file names")
            .click();
        harness.run_steps(3);
        let pasted = "a".repeat(crfty_network::MAX_SEARCH_CHARS + 100);
        harness.event(egui::Event::Text(pasted));
        harness.run_steps(3);
        let Request::History { filter, .. } = harness.state().query() else {
            return Err("History must query History".into());
        };
        assert_eq!(
            filter.search.chars().count(),
            crfty_network::MAX_SEARCH_CHARS
        );
        Ok(())
    }

    #[test]
    fn expired_server_cursor_restarts_from_the_first_page() {
        let mut model = Workspace::default();
        model.view = View::History;
        model.history.starts.push("expired".into());
        model.receive(model.history.query(), Response::Rejected);
        assert!(model.refresh);
        assert!(matches!(
            model.history.query(),
            Request::History { cursor: None, .. }
        ));
    }
}

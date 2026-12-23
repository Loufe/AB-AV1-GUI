use crfty_core::Observation;
use crfty_network::wire::{
    HistoryCursor, HistoryEntry, HistoryFilter, HistoryPage, Request, Response,
};
use eframe::egui;

use crate::history::{
    Record,
    results::{self, Results},
};

impl Record for HistoryEntry {
    fn seq(&self) -> u64 {
        self.seq
    }
    fn file_name(&self) -> Option<String> {
        self.name.clone()
    }
    fn observation(&self) -> &Observation {
        &self.observation
    }
}

#[derive(Default)]
pub(super) struct History {
    results: Results<HistoryEntry, HistoryCursor>,
}

impl History {
    pub(super) fn invalidate(&mut self) {
        self.results.invalidate();
    }

    pub(super) fn restart(&mut self) {
        self.results.restart();
    }

    pub(super) fn reset(&mut self) {
        self.results.reset();
    }

    pub(super) fn query(&self) -> Request {
        let (order, direction) = self.results.sort.order();
        Request::History {
            cursor: self.results.cursor().cloned(),
            filter: HistoryFilter {
                search: self.results.search.clone(),
                outcome: self.results.outcome,
                order,
                direction,
            },
        }
    }

    pub(super) fn receive(&mut self, page: HistoryPage) -> bool {
        self.results
            .receive(page.entries, page.matched, page.revision, page.next)
    }

    /// Return true to restart an expired continuation. A failed first page
    /// needs an explicit retry so a busy host cannot cause a loop.
    pub(super) fn apply_reply(&mut self, response: Response) -> bool {
        let message = match response {
            Response::History(page) => return !self.receive(page),
            Response::Rejected if self.results.cursor().is_some() => {
                self.restart();
                return true;
            }
            Response::Rejected => "The server declined the History request.",
            Response::Unavailable => "The server could not read History.",
            _ => "The server returned an unexpected History response.",
        };
        self.results.fail(message.to_owned());
        false
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, ready: bool) -> bool {
        // Search remains editable while a previous request is in flight.
        // Workspace checks the filter and cursor before accepting that reply.
        let changed = self
            .results
            .controls(ui, ready, crfty_network::MAX_SEARCH_CHARS, |ui| {
                results::refresh(ui, ready)
            });
        self.results.show(ui, None);
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{View, Workspace};
    use crfty_core::{DISPLAY_PAGE_SIZE, ObservedOutcome};
    use egui_kittest::{
        Harness,
        kittest::{NodeT, Queryable},
    };

    fn page(revision: u64) -> HistoryPage {
        HistoryPage {
            entries: (1..=DISPLAY_PAGE_SIZE)
                .map(|seq| HistoryEntry {
                    seq,
                    name: Some(format!("clip-{seq}.mkv")),
                    observation: crate::history::tests::observation(
                        seq,
                        seq,
                        ObservedOutcome::Stopped,
                    ),
                })
                .collect(),
            matched: 3 * DISPLAY_PAGE_SIZE,
            revision,
            next: Some(format!("next-{revision}")),
        }
    }

    fn harness(history: &mut History) -> Harness<'_, &mut History> {
        Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, history: &mut &mut History| {
                    history.show(ui, true);
                },
                history,
            )
    }

    fn next_page(history: &mut History) {
        let mut harness = harness(history);
        harness
            .get_by_role_and_label(egui::Role::Button, "Next page")
            .click();
        harness.run_steps(3);
        assert!(harness.state().results.cursor().is_some());
    }

    #[test]
    fn end_keeps_the_selected_pathless_record_visible_when_details_open() {
        let mut history = History::default();
        let mut records = page(1);
        for record in &mut records.entries {
            record.name = None;
        }
        history.receive(records);
        let mut harness = harness(&mut history);
        let table = "Conversion history";
        harness
            .get_by_role_and_label(egui::Role::Table, table)
            .focus();
        harness.run_steps(3);
        harness.key_press(egui::Key::End);
        harness.run_steps(4);
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Table, table)
                .is_focused()
        );
        for seq in [DISPLAY_PAGE_SIZE - 1, DISPLAY_PAGE_SIZE] {
            harness.get_by_role_and_label(
                egui::Role::Row,
                &format!("Record {seq} · Path unavailable, Stopped"),
            );
        }
        harness.get_by_label(&format!("Record {DISPLAY_PAGE_SIZE}  ·  Stopped"));
        harness.get_by_label("Source path unavailable");
        assert!(harness.query_by_label("Open source").is_none());
        assert!(harness.query_by_label("Show source folder").is_none());
    }

    #[test]
    fn a_refresh_follows_the_focused_record_without_taking_focus_from_search() {
        let mut history = History::default();
        history.receive(page(1));
        let mut harness = harness(&mut history);
        let table = "Conversion history";
        harness
            .get_by_role_and_label(egui::Role::Table, table)
            .focus();
        harness.run_steps(3);
        harness.key_press(egui::Key::End);
        harness.run_steps(4);
        harness.state_mut().restart();
        harness.run_steps(4);
        harness.get_by_label("Reading History");
        harness.state_mut().receive(page(2));
        harness.run_steps(4);
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Table, table)
                .is_focused()
        );
        harness.get_by_role_and_label(
            egui::Role::Row,
            &format!("clip-{DISPLAY_PAGE_SIZE}.mkv, Stopped"),
        );

        harness.state_mut().restart();
        harness.run_steps(3);
        let search = "Search file names";
        harness
            .get_by_role_and_label(egui::Role::TextInput, search)
            .focus();
        harness.run_steps(3);
        harness.state_mut().receive(page(3));
        harness.run_steps(3);
        assert!(
            harness
                .get_by_role_and_label(egui::Role::TextInput, search)
                .is_focused()
        );
    }

    #[test]
    fn reconnect_keeps_the_last_range_but_disables_expired_cursors_until_refreshed() {
        let mut history = History::default();
        history.receive(page(1));
        next_page(&mut history);
        history.receive(page(1));
        history.invalidate();
        assert!(history.results.cursor().is_none());
        let mut harness = harness(&mut history);
        harness.get_by_label(&format!(
            "{}–{} of {} records",
            DISPLAY_PAGE_SIZE + 1,
            2 * DISPLAY_PAGE_SIZE,
            3 * DISPLAY_PAGE_SIZE
        ));
        for label in ["Previous page", "Next page"] {
            assert!(
                harness
                    .get_by_role_and_label(egui::Role::Button, label)
                    .accesskit_node()
                    .is_disabled()
            );
        }
        harness.state_mut().receive(page(2));
        harness.run_steps(3);
        harness
            .get_by_role_and_label(egui::Role::Button, "Next page")
            .click();
        harness.run_steps(3);
        assert_eq!(
            harness.state().results.cursor().map(String::as_str),
            Some("next-2")
        );
    }

    #[test]
    fn stale_filter_and_shifted_cursor_cannot_replace_the_current_page() {
        let mut model = Workspace::default();
        model.view = View::History;
        let old = model.history.query();
        model.history.results.search = "new".into();
        for reply in [
            Response::History(page(1)),
            Response::Rejected,
            Response::Unavailable,
        ] {
            assert!(crate::remote::command_notice(&old, &reply).is_none());
            model.receive(old.clone(), reply);
            harness(&mut model.history).get_by_label("Reading History");
            assert!(!model.refresh);
        }
        model.receive(model.history.query(), Response::History(page(2)));
        next_page(&mut model.history);
        model.receive(model.history.query(), Response::History(page(3)));
        harness(&mut model.history).get_by_label("Reading History");
        assert!(model.refresh);
        assert!(
            matches!(model.history.query(),Request::History{cursor:None,filter} if filter.search=="new")
        );
    }

    #[test]
    fn search_text_stops_at_what_one_request_can_carry() -> Result<(), String> {
        let mut history = History::default();
        let mut harness = harness(&mut history);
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
    fn failed_reads_stop_loading_and_retry_the_same_filter_from_the_first_page() {
        for (reply, message) in [
            (Response::Unavailable, "The server could not read History."),
            (
                Response::Rejected,
                "The server declined the History request.",
            ),
        ] {
            let mut model = Workspace::default();
            model.view = View::History;
            model.history.results.search = "clip".into();
            let first = model.history.query();
            if reply == Response::Unavailable {
                model.history.receive(page(1));
                next_page(&mut model.history);
            }
            model.receive(model.history.query(), reply);
            assert!(!model.refresh);
            let mut harness = harness(&mut model.history);
            assert!(harness.query_by_label("Reading History").is_none());
            crate::ui::check_controls(&mut harness, &[message, "Refresh History"]);
            harness.get_by_label("Refresh History").focus();
            harness.run_steps(2);
            harness.key_press(egui::Key::Enter);
            harness.run_steps(3);
            harness.get_by_label("Reading History");
            assert_eq!(harness.state().query(), first);
            harness.state_mut().receive(page(2));
            harness.run_steps(3);
            assert!(harness.query_by_label(message).is_none());
        }
    }

    #[test]
    fn expired_server_cursor_restarts_from_the_first_page() {
        let mut model = Workspace::default();
        model.view = View::History;
        model.history.receive(page(1));
        next_page(&mut model.history);
        model.receive(model.history.query(), Response::Rejected);
        assert!(model.refresh);
        assert!(matches!(
            model.history.query(),
            Request::History { cursor: None, .. }
        ));
    }
}

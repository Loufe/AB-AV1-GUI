//! A continuation belongs to the query and revision that produced it.
//! The desktop only needs to keep the cursor and return it to its source.

use crfty_core::{DISPLAY_PAGE_SIZE, HistoryOutcome};
use eframe::egui;
use fastframe_ui::TableState;

use super::{Record, Sort, filters, show_page};
use crate::{
    app::{Actions, View},
    ui::{landing, pager, palette, secondary},
};

pub(crate) struct Results<R, C> {
    pub(crate) search: String,
    pub(crate) outcome: Option<HistoryOutcome>,
    pub(crate) sort: Sort,
    starts: Vec<(u64, C)>,
    state: ReadState<R, C>,
    pub(super) table: TableState,
    reset_scroll: bool,
    content_id: Option<egui::Id>,
}

enum ReadState<R, C> {
    Reading,
    Ready(Page<R, C>),
    Failed(String),
}

pub(crate) fn refresh(ui: &mut egui::Ui, ready: bool) -> bool {
    secondary(
        ui,
        ready,
        "Refresh History",
        "Repeat the search from the first page",
    )
    .clicked()
}

pub(super) struct Page<R, C> {
    pub(super) entries: Vec<R>,
    pub(super) matched: u64,
    pub(super) revision: u64,
    next: Option<C>,
    offset: u64,
    confirmed: bool,
}

impl<R, C> Default for Results<R, C> {
    fn default() -> Self {
        Self {
            search: String::new(),
            outcome: None,
            sort: Sort::default(),
            starts: Vec::new(),
            state: ReadState::Reading,
            table: TableState::default(),
            reset_scroll: false,
            content_id: None,
        }
    }
}

impl<R: Record, C> Results<R, C> {
    pub(super) fn page(&self) -> Option<&Page<R, C>> {
        match &self.state {
            ReadState::Ready(page) => Some(page),
            _ => None,
        }
    }

    pub(super) fn error(&self) -> Option<&str> {
        match &self.state {
            ReadState::Failed(error) => Some(error),
            _ => None,
        }
    }

    pub(crate) fn fail(&mut self, error: String) {
        self.starts.clear();
        self.state = ReadState::Failed(error);
    }

    pub(crate) fn cursor(&self) -> Option<&C> {
        self.starts.last().map(|(_, cursor)| cursor)
    }

    pub(crate) fn receive(
        &mut self,
        entries: Vec<R>,
        matched: u64,
        revision: u64,
        next: Option<C>,
    ) -> bool {
        if self
            .starts
            .last()
            .is_some_and(|(origin, _)| *origin != revision)
        {
            self.restart();
            return false;
        }
        if self
            .table
            .selection
            .cursor()
            .is_some_and(|key| !entries.iter().any(|row| row.seq() == key))
        {
            self.table.selection.clear();
        }
        // A page that replaces an unconfirmed one can cover another range.
        self.reset_scroll |= self.page().is_some_and(|page| !page.confirmed);
        self.state = ReadState::Ready(Page {
            entries,
            matched,
            revision,
            next,
            offset: self.starts.len() as u64 * DISPLAY_PAGE_SIZE,
            confirmed: true,
        });
        true
    }

    /// A disconnected controller can still show the last received range and
    /// its selection. The next page starts from the beginning and decides
    /// whether the selected record survives.
    pub(crate) fn invalidate(&mut self) {
        if let ReadState::Ready(page) = &mut self.state {
            page.confirmed = false;
        }
        self.starts.clear();
    }

    /// Another query or server session cannot confirm the selected record.
    pub(crate) fn reset(&mut self) {
        self.table.selection.clear();
        self.restart();
    }

    pub(crate) fn restart(&mut self) {
        self.starts.clear();
        self.reset_scroll = true;
        self.state = ReadState::Reading;
    }

    pub(crate) fn controls(
        &mut self,
        ui: &mut egui::Ui,
        ready: bool,
        search_limit: usize,
        extra: impl FnOnce(&mut egui::Ui) -> bool,
    ) -> bool {
        let (step, refresh) = ui
            .horizontal_wrapped(|ui| {
                landing::heading(ui, View::History, "History");
                let step = self.page().and_then(|page| {
                    if page.offset == 0 && page.next.is_none() {
                        let noun = if page.matched == 1 {
                            "record"
                        } else {
                            "records"
                        };
                        ui.colored_label(palette(ui).muted, format!("{} {noun}", page.matched));
                        return None;
                    }
                    pager::show(
                        ui,
                        ready && page.confirmed,
                        page.offset..page.offset + page.entries.len() as u64,
                        page.matched,
                        page.next.is_some(),
                        " records",
                    )
                });
                let refresh = ui
                    .with_layout(egui::Layout::right_to_left(egui::Align::Center), extra)
                    .inner;
                (step, refresh)
            })
            .inner;

        if filters(
            ui,
            &mut self.search,
            search_limit,
            &mut self.outcome,
            &mut self.sort,
        ) || refresh
        {
            self.reset();
            return true;
        }
        let Some(step) = step else { return false };
        match step {
            pager::Step::Previous => {
                self.starts.pop();
            }
            pager::Step::Next => {
                if let ReadState::Ready(page) = &mut self.state
                    && let Some(cursor) = page.next.take()
                {
                    self.starts.push((page.revision, cursor));
                }
            }
        }
        self.table.selection.clear();
        self.reset_scroll = true;
        self.state = ReadState::Reading;
        true
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui, actions: Option<&mut Actions>) {
        // Keep keyboard focus on the loading label only while the table owns it.
        // A user who moved to the filters during the read keeps that focus.
        let previous = self
            .content_id
            .take()
            .filter(|id| ui.memory(|m| m.has_focus(*id)));
        let content = match &self.state {
            ReadState::Failed(message) => ui.add(
                egui::Label::new(egui::RichText::new(message).color(palette(ui).danger))
                    .sense(egui::Sense::focusable_noninteractive()),
            ),
            ReadState::Reading => {
                ui.spinner();
                ui.add(
                    egui::Label::new("Reading History")
                        .sense(egui::Sense::focusable_noninteractive()),
                )
            }
            ReadState::Ready(page) if page.entries.is_empty() => {
                let (headline, help) = if self.search.is_empty() && self.outcome.is_none() {
                    (
                        "No completed work yet",
                        "Use the status filter to see failed, stopped or interrupted runs.",
                    )
                } else {
                    (
                        "No matching records",
                        "Try another file name or reset the filters.",
                    )
                };
                crate::ui::empty(ui, fastframe_ui::Icon::Clock, headline, help);
                if previous.is_some() {
                    ui.memory_mut(|m| m.request_focus(super::filter_id(ui)));
                }
                return;
            }
            ReadState::Ready(page) => {
                let table = show_page(
                    ui,
                    &mut self.table,
                    &mut self.reset_scroll,
                    &page.entries,
                    actions,
                );
                landing::finish(ui, View::History, &table);
                table
            }
        };
        if previous.is_some_and(|id| id != content.id) {
            content.request_focus();
        }
        self.content_id = Some(content.id);
    }
}

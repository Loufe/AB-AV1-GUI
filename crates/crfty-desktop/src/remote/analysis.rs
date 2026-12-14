use crfty_core::Operation;
use crfty_network::wire::{AnalysisPage, Request};
use eframe::egui;

use super::browser::Browser;
use crate::{
    analysis::{
        AnalysisView, Source,
        toolbar::{self, Access, Command},
    },
    ui::{palette, primary, secondary},
};

#[derive(Default)]
pub(super) struct Analysis {
    page: Option<AnalysisPage>,
    confirmed: bool,
    view: AnalysisView,
    page_changed: bool,
}

impl Analysis {
    pub(super) fn current(&self, generation: &str) -> bool {
        self.confirmed
            && self
                .page
                .as_ref()
                .is_some_and(|page| page.generation == generation)
    }

    pub(super) fn busy(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| toolbar::busy(&page.activity))
    }

    pub(super) fn query(&self) -> Request {
        Request::Analysis {
            offset: self.page.as_ref().map_or(0, |page| page.offset),
        }
    }

    pub(super) fn suspend(&mut self) {
        self.confirmed = false;
    }

    pub(super) fn receive(&mut self, page: Option<AnalysisPage>) {
        // The wire generation includes the server namespace, which changes on restart.
        let same_page = self
            .page
            .as_ref()
            .zip(page.as_ref())
            .is_some_and(|(old, new)| old.generation == new.generation && old.offset == new.offset);
        if !same_page {
            self.page_changed = true;
        }
        self.page = page;
        self.confirmed = true;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        ready: bool,
        tools: bool,
        browser: &mut Option<Browser>,
    ) -> Option<Request> {
        let mut request = None;

        let return_focus = std::mem::take(&mut self.page_changed) && self.view.reset(ui);
        let Some(page) = &self.page else {
            AnalysisView::empty(ui, |ui| {
                let chooser = primary(
                    ui,
                    ready,
                    "Choose server folder…",
                    "Discover videos in a server library",
                );
                if return_focus {
                    chooser.request_focus();
                }
                if chooser.clicked() {
                    *browser = Some(Browser::discover());
                }
            });
            return None;
        };

        let can_act = ready && self.confirmed;
        let scan_blocked = (!tools)
            .then_some("Configure the media tools on the server to scan and process files.");
        let access = Access {
            can_control: can_act,
            can_cancel: can_act,
            scan_blocked,
        };
        let command = self.view.render(
            ui,
            Source::Remote(page),
            access,
            |ui| {
                if !self.confirmed {
                    ui.colored_label(
                        palette(ui).warning,
                        "Showing the last received files. File actions resume after refresh.",
                    );
                }
                super::unavailable_warning(ui, page.unavailable_entries);
                if page.unreadable_folders > 0 {
                    ui.colored_label(
                        palette(ui).warning,
                        format!(
                            "Could not read {} server folders. Check access permissions.",
                            page.unreadable_folders
                        ),
                    );
                }
                if let Some(message) = scan_blocked {
                    ui.colored_label(palette(ui).warning, message);
                }
            },
            |ui| {
                if crate::ui::tool(
                    ui,
                    fastframe_ui::Icon::Folder,
                    "Choose server folder…",
                    "Replace this list with a new server folder",
                    ready,
                    false,
                )
                .clicked()
                {
                    *browser = Some(Browser::discover());
                }
                if secondary(
                    ui,
                    ready,
                    "Refresh",
                    "Refresh media details and predictions",
                )
                .clicked()
                {
                    request = Some(Request::Analysis {
                        offset: page.offset,
                    });
                }
                if let Some(offset) = crate::ui::pager::offset(ui, page.offset, page.total, can_act)
                {
                    request = Some(Request::Analysis { offset });
                }
            },
        );
        let generation = &page.generation;
        let Some(command) = command else {
            return request;
        };
        match command {
            Command::Cancel => Some(Request::CancelScan {
                generation: generation.clone(),
            }),
            Command::Scan(selection) => Some(Request::BasicScan {
                generation: generation.clone(),
                selection,
            }),
            Command::Enqueue(Operation::Analyze, selection) => Some(Request::Enqueue {
                generation: generation.clone(),
                selection,
                operation: Operation::Analyze,
                destination: None,
            }),
            Command::Enqueue(Operation::Convert, selection) => {
                *browser = Some(Browser::convert(generation.clone(), selection));
                None
            }
        }
    }
}

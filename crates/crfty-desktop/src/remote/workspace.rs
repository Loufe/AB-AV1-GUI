use crfty_engine::driver::read_model::ReportRevisions;
use crfty_network::wire::{Request, Response, ServerSettings};
use eframe::egui;
use fastframe_ui::TableState;

use super::{analysis::Analysis, history::History};
use crate::{
    app::View,
    settings,
    statistics::{Statistics, StatisticsView},
    ui::{palette, primary, secondary},
};

#[derive(Default)]
pub(super) struct Workspace {
    pub(super) view: View,
    pub(super) refresh: bool,
    pub(super) queue: TableState,
    pub(super) queue_id: Option<egui::Id>,
    pub(super) reveal: Option<u64>,
    pub(super) analysis: Analysis,
    pub(super) history: History,
    pub(super) confirm_clear: bool,
    statistics: Option<Statistics>,
    dashboard: StatisticsView,
    saved: Option<ServerSettings>,
    draft: Option<ServerSettings>,
}

impl Workspace {
    pub(super) fn navigate(&mut self, view: View) {
        if self.view != view {
            self.view = view;
            self.confirm_clear = false;
            self.refresh = view != View::Settings || self.draft == self.saved;
        }
    }

    pub(super) fn query(&self, offset: u64) -> Request {
        match self.view {
            View::Queue => Request::View { offset },
            View::Analysis => self.analysis.query(),
            View::History => self.history.query(),
            View::Statistics => Self::statistics_request(),
            View::Settings => Request::Settings,
        }
    }

    pub(super) fn server_restarted(&mut self) {
        self.invalidate();
        self.history.restart();
        self.statistics = None;
        self.analysis.receive(None);
    }

    pub(super) fn invalidate(&mut self) {
        self.refresh = false;
        self.queue.selection.clear();
        self.reveal = None;
        self.confirm_clear = false;
        self.analysis.suspend();
        self.history.invalidate();
        self.saved = None;
        self.draft = None;
    }

    // The queue poll follows the report read. A change between the two can
    // invalidate even the reply we just received, including a pre-scrub name.
    pub(super) fn observe(&mut self, previous: ReportRevisions, current: ReportRevisions) {
        if previous.history != current.history {
            self.history.restart();
            self.refresh |= self.view == View::History;
        }
        if previous.statistics != current.statistics {
            self.statistics = None;
            self.refresh |= self.view == View::Statistics;
        }
        // A running scan already polls its page at the regular interval.
        if previous.analysis != current.analysis && !self.analysis.busy() {
            self.analysis.suspend();
            self.refresh |= self.view == View::Analysis;
        }
    }

    pub(super) fn receive(&mut self, request: Request, response: Response) {
        match (request, response) {
            (Request::Analysis { .. }, Response::Analysis(page)) => self.analysis.receive(page),
            (Request::Discover { .. }, response) => {
                if response == Response::Accepted {
                    self.analysis.receive(None);
                } else {
                    self.analysis.suspend();
                }
                self.refresh |= self.view == View::Analysis;
            }
            (
                Request::BasicScan { .. } | Request::CancelScan { .. } | Request::Enqueue { .. },
                _,
            ) => {
                self.refresh |= self.view == View::Analysis;
            }
            (query @ Request::History { .. }, Response::History(page))
                if self.history.query() == query =>
            {
                if !self.history.receive(page) && self.view == View::History {
                    self.refresh = true;
                }
            }
            (
                query @ Request::History {
                    cursor: Some(_), ..
                },
                Response::Rejected,
            ) if self.history.query() == query => {
                self.history.invalidate();
                self.refresh |= self.view == View::History;
            }
            (Request::Statistics { .. }, Response::Statistics { native, imported }) => {
                self.statistics = Some(Statistics { native, imported });
            }
            (Request::Settings | Request::SaveSettings(_), Response::Settings(settings)) => {
                self.saved = Some(settings.clone());
                self.draft = Some(settings);
            }
            (Request::SaveSettings(_), _) => {
                self.saved = None;
                self.draft = None;
                self.refresh |= self.view == View::Settings;
            }
            _ => {}
        }
    }

    fn statistics_request() -> Request {
        Request::Statistics {
            utc_offset_minutes: jiff::ZonedDateTime::now().offset().seconds() / 60,
        }
    }

    pub(super) fn statistics(&mut self, ui: &mut egui::Ui, ready: bool) -> Option<Request> {
        self.dashboard
            .dashboard(ui, self.statistics.as_ref(), ready)
            .then(Self::statistics_request)
    }

    pub(super) fn restore_locked_edits(&mut self) {
        if let (Some(saved), Some(draft)) = (&self.saved, &mut self.draft) {
            draft.scan_extensions.clone_from(&saved.scan_extensions);
            draft.hardware_decode = saved.hardware_decode;
            draft.background_analysis_cores = saved.background_analysis_cores;
        }
    }

    pub(super) fn settings(
        &mut self,
        ui: &mut egui::Ui,
        ready: bool,
        execution_editable: bool,
    ) -> Option<Request> {
        let mut request = None;
        ui.horizontal_wrapped(|ui| {
            ui.heading("Server settings");
            let dirty = self.saved != self.draft;
            if primary(
                ui,
                ready
                    && dirty
                    && self
                        .draft
                        .as_ref()
                        .is_some_and(|d| !d.scan_extensions.is_empty()),
                "Save changes",
                "Update the server for every connected desktop",
            )
            .clicked()
            {
                request = self.draft.clone().map(Request::SaveSettings);
            }
            if secondary(
                ui,
                ready,
                "Reload settings",
                "Discard unsaved edits and read current server settings",
            )
            .clicked()
            {
                request = Some(Request::Settings);
            }
        });
        ui.colored_label(
            palette(ui).muted,
            "Changes apply to the server. Configure library roots and media tools on the host.",
        );
        if !execution_editable {
            ui.label(settings::SETTINGS_LOCKED);
        }
        ui.separator();
        let Some(draft) = self.draft.as_mut() else {
            ui.label("Waiting for server settings…");
            return request;
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_enabled_ui(ready, |ui| {
                ui.add_enabled_ui(execution_editable, |ui| {
                    settings::extension_controls(ui, &mut draft.scan_extensions);
                    if draft.scan_extensions.is_empty() {
                        ui.colored_label(palette(ui).warning, "Choose at least one extension.");
                    }
                    settings::decoding_control(ui, &mut draft.hardware_decode);
                    settings::background_analysis_control(ui, &mut draft.background_analysis_cores);
                });
                ui.separator();
                settings::privacy_controls(ui, &mut draft.privacy);
            });
        });
        request
    }
}

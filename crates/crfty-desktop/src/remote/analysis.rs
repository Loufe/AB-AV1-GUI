use crfty_core::{AnalysisActivity, AnalysisSelection, Operation};
use crfty_network::wire::{AnalysisPage, Request, Selection};
use eframe::egui;
use fastframe_ui::TableState;

use super::{browser::Browser, view::paging};
use crate::{
    analysis::{self, toolbar::Scope},
    ui::{filter_field, palette, primary, secondary, section},
};

#[derive(Default)]
pub(super) struct Analysis {
    page: Option<AnalysisPage>,
    table: TableState,
    filter: String,
}

fn selection(value: AnalysisSelection) -> Selection {
    match value {
        AnalysisSelection::AllFiles => Selection::All,
        AnalysisSelection::Selected { row_ids } => {
            Selection::Rows(row_ids.into_iter().map(|id| id.0).collect())
        }
    }
}

impl Analysis {
    pub(super) fn current(&self, generation: &str) -> bool {
        self.page
            .as_ref()
            .is_some_and(|page| page.generation == generation)
    }

    pub(super) fn busy(&self) -> bool {
        self.page.as_ref().is_some_and(|page| {
            matches!(
                page.activity,
                AnalysisActivity::Discovering | AnalysisActivity::BasicScanning
            )
        })
    }

    pub(super) fn query(&self) -> Request {
        Request::Analysis {
            offset: self.page.as_ref().map_or(0, |page| page.offset),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.page = None;
        self.table.selection.clear();
        self.filter.clear();
    }

    pub(super) fn receive(&mut self, page: Option<AnalysisPage>) {
        let same_page = self
            .page
            .as_ref()
            .zip(page.as_ref())
            .is_some_and(|(old, new)| old.generation == new.generation && old.offset == new.offset);
        if !same_page {
            self.invalidate();
        }
        self.page = page;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        ready: bool,
        tools: bool,
        browser: &mut Option<Browser>,
    ) -> Option<Request> {
        let mut request = None;
        let Some(page) = &self.page else {
            ui.heading("Analysis");
            crate::ui::empty(
                ui,
                fastframe_ui::Icon::Search,
                "Find videos on the server",
                "Discover videos, scan metadata and queue an analysis or conversion.",
            );
            ui.vertical_centered(|ui| {
                if primary(
                    ui,
                    ready,
                    "Choose server folder…",
                    "Discover videos in a server library",
                )
                .clicked()
                {
                    *browser = Some(Browser::discover());
                }
            });
            return None;
        };
        ui.horizontal_wrapped(|ui| {
            section(
                ui,
                "Analysis",
                &format!(
                    "{} · {} files",
                    analysis::activity(&page.activity),
                    page.total
                ),
            );
            if secondary(
                ui,
                ready,
                "Choose server folder…",
                "Replace this list with a new server folder",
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
                request = Some(self.query());
            }
        });
        if let AnalysisActivity::Failed { detail } = &page.activity {
            ui.colored_label(palette(ui).danger, detail);
        }
        if page.unreadable_folders > 0 {
            ui.colored_label(
                palette(ui).warning,
                format!(
                    "Could not read {} server folders. Check access permissions.",
                    page.unreadable_folders
                ),
            );
        }
        if !tools {
            ui.colored_label(
                palette(ui).warning,
                "Configure the media tools on the server to scan and process files.",
            );
        }
        ui.horizontal_wrapped(|ui| {
            filter_field(
                ui,
                ui.make_persistent_id("analysis-filter"),
                &mut self.filter,
                "Filter this page",
                "Filter this page",
            );
            if let Some(offset) = paging(ui, page.offset, page.total, ready) {
                request = Some(Request::Analysis { offset });
            }
        });
        let needle = self.filter.trim().to_lowercase();
        let visible: Vec<_> = page
            .rows
            .iter()
            .filter(|row| {
                needle.is_empty() || row.display_path.text.to_lowercase().contains(&needle)
            })
            .collect();
        let filtered_files =
            (!needle.is_empty()).then(|| visible.iter().map(|row| row.id).collect::<Vec<_>>());
        let selected: Vec<_> = page
            .rows
            .iter()
            .filter(|row| self.table.selection.contains(row.id.0))
            .map(|row| row.id)
            .collect();
        let scope = Scope {
            selected: &selected,
            filtered_files: filtered_files.as_deref(),
            total: usize::try_from(page.total).unwrap_or(usize::MAX),
            has_selection: !selected.is_empty(),
        };
        let generation = &page.generation;
        let busy = self.busy();
        ui.horizontal_wrapped(|ui| {
            if busy {
                if secondary(
                    ui,
                    ready,
                    "Cancel scan",
                    "Cancel discovery or media inspection",
                )
                .clicked()
                {
                    request = Some(Request::CancelScan {
                        generation: generation.clone(),
                    });
                }
                ui.spinner();
            } else if page.activity.is_live()
                && let Some(target) = scope.action(
                    ui,
                    "Scan",
                    page.activity == AnalysisActivity::Discovered,
                    ready && tools,
                    "Read media metadata on the server without encoding",
                )
            {
                request = Some(Request::BasicScan {
                    generation: generation.clone(),
                    selection: selection(target),
                });
            }
            ui.separator();
            ui.colored_label(palette(ui).muted, "Add to queue");
            let enabled = ready && page.activity.is_live();
            if let Some(target) = scope.action(
                ui,
                "Analyze",
                false,
                enabled,
                "Queue a quality search to predict output size",
            ) {
                request = Some(Request::Enqueue {
                    generation: generation.clone(),
                    selection: selection(target),
                    operation: Operation::Analyze,
                    destination: None,
                });
            }
            if let Some(target) = scope.action(
                ui,
                "Convert",
                page.activity == AnalysisActivity::Ready,
                enabled,
                "Choose an output folder and add conversions to the server queue",
            ) {
                *browser = Some(Browser::convert(generation.clone(), selection(target)));
            }
            if let Some(ids) = &filtered_files {
                ui.end_row();
                let hidden = selected.len()
                    - ids
                        .iter()
                        .filter(|id| self.table.selection.contains(id.0))
                        .count();
                ui.label(format!("{} visible on this page", ids.len()));
                if hidden > 0 {
                    ui.colored_label(
                        palette(ui).warning,
                        format!("{hidden} selected hidden by filter"),
                    );
                } else if !scope.has_selection && ids.len() < scope.total {
                    ui.colored_label(
                        palette(ui).warning,
                        "All includes files outside this filter",
                    );
                }
            }
            if scope.has_selection && ui.link("Clear selection").clicked() {
                self.table.selection.clear();
            }
        });
        analysis::remote_table(ui, &mut self.table, page, &visible, !needle.is_empty());
        request
    }
}

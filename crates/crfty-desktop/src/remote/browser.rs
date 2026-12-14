//! Names are display text. Only the host can interpret a selection.
use crfty_core::{AnalysisSelection, DISPLAY_PAGE_SIZE, Operation};
use crfty_engine::libraries::LibraryRole;
use crfty_network::wire::{Entry, Listing, Request};
use eframe::egui;

use crate::ui::{primary, secondary, section};

#[derive(Default)]
enum Purpose {
    #[default]
    Add,
    Discover,
    Convert {
        generation: String,
        selection: AnalysisSelection,
    },
}

#[derive(Default)]
pub(super) struct Browser {
    purpose: Purpose,
    source: Option<Entry>,
    folders: Vec<Entry>,
    listing: Option<Listing>,
}

impl Browser {
    pub(super) fn discover() -> Self {
        Self {
            purpose: Purpose::Discover,
            ..Self::default()
        }
    }

    pub(super) fn convert(generation: String, selection: AnalysisSelection) -> Self {
        Self {
            purpose: Purpose::Convert {
                generation,
                selection,
            },
            ..Self::default()
        }
    }

    fn role(&self) -> LibraryRole {
        if self.source.is_some() || matches!(self.purpose, Purpose::Convert { .. }) {
            LibraryRole::Output
        } else {
            LibraryRole::Input
        }
    }

    pub(super) fn browse(&self, offset: u64) -> Request {
        Request::Browse {
            role: self.role(),
            directory: self.folders.last().map(|entry| entry.id.clone()),
            offset,
        }
    }

    pub(super) fn receive(&mut self, listing: Listing) {
        self.listing = Some(listing);
    }

    fn choose(&mut self, entry: Entry) -> Request {
        match &self.purpose {
            Purpose::Discover => return Request::Discover { source: entry.id },
            Purpose::Convert {
                generation,
                selection,
            } => {
                return Request::Enqueue {
                    generation: generation.clone(),
                    selection: selection.clone(),
                    operation: Operation::Convert,
                    destination: Some(entry.id),
                };
            }
            Purpose::Add => {}
        }
        if let Some(source) = &self.source {
            return Request::Add {
                source: source.id.clone(),
                destination: entry.id,
            };
        }
        self.source = Some(entry);
        self.folders.clear();
        self.browse(0)
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui) -> Option<Request> {
        let mut request = None;
        ui.horizontal_wrapped(|ui| {
            if self.role() == LibraryRole::Output {
                section(
                    ui,
                    "Choose output folder",
                    "Existing outputs will be skipped",
                );
                if self.source.is_some()
                    && secondary(ui, true, "Change input", "Choose another file or folder")
                        .clicked()
                {
                    *self = Self::default();
                    request = Some(self.browse(0));
                }
                if let Some(source) = &self.source {
                    ui.add(egui::Label::new(format!("Input · {}", source.name)).truncate());
                }
            } else if matches!(self.purpose, Purpose::Discover) {
                section(
                    ui,
                    "Choose a server folder",
                    "Discovery replaces the current Analysis list.",
                );
            } else {
                section(
                    ui,
                    "Choose input",
                    "Open a folder or select a video on the server",
                );
            }
        });
        if let Some(current) = self.folders.last().cloned() {
            ui.horizontal_wrapped(|ui| {
                if secondary(
                    ui,
                    true,
                    "Up",
                    "Go to the containing folder or library list",
                )
                .clicked()
                {
                    self.folders.pop();
                    request = Some(self.browse(0));
                }
                let (label, tip) = if self.role() == LibraryRole::Output {
                    ("Add to queue", "Convert into this server folder")
                } else {
                    (
                        "Choose this folder",
                        "Include videos in this folder and its subfolders",
                    )
                };
                if primary(ui, true, label, tip).clicked() {
                    request = Some(self.choose(current));
                }
                let path = self
                    .folders
                    .iter()
                    .map(|folder| folder.name.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ");
                ui.add(egui::Label::new(path).truncate());
            });
        }
        let Some(listing) = &self.listing else {
            ui.label("Waiting for the server…");
            return request;
        };
        super::unavailable_warning(ui, u64::from(listing.unavailable));
        if listing.unavailable == 0
            && (listing.entries.is_empty()
                || (matches!(self.purpose, Purpose::Discover)
                    && listing.entries.iter().all(|entry| !entry.directory)))
        {
            ui.label(match (self.folders.is_empty(), self.role()) {
                (true, LibraryRole::Input) => {
                    "No input libraries available. Check libraries.json on the server."
                }
                (true, LibraryRole::Output) => {
                    "No output libraries available. Check libraries.json on the server."
                }
                (false, LibraryRole::Input) if matches!(self.purpose, Purpose::Discover) => {
                    "No subfolders here. Choose this folder to discover videos."
                }
                (false, LibraryRole::Input) => "No files or folders here.",
                (false, LibraryRole::Output) => "No subfolders here. You can use this folder.",
            });
        }
        if listing.total > DISPLAY_PAGE_SIZE || listing.offset > 0 {
            ui.horizontal(|ui| {
                let end = listing
                    .offset
                    .saturating_add(DISPLAY_PAGE_SIZE)
                    .min(listing.total);
                if secondary(ui, listing.offset > 0, "Previous", "Show previous entries").clicked()
                {
                    request = Some(self.browse(listing.offset.saturating_sub(DISPLAY_PAGE_SIZE)));
                }
                ui.label(format!(
                    "{}–{end} of {}",
                    listing.offset.saturating_add(1),
                    listing.total
                ));
                if secondary(ui, end < listing.total, "Next", "Show next entries").clicked() {
                    request = Some(self.browse(end));
                }
            });
        }
        let mut clicked = None;
        egui::ScrollArea::vertical()
            .id_salt((
                "library",
                self.folders.len(),
                listing.offset,
                self.source.is_some(),
            ))
            .show(ui, |ui| {
                for entry in &listing.entries {
                    if !entry.directory && matches!(self.purpose, Purpose::Discover) {
                        continue;
                    }

                    let kind = if entry.directory { "Folder" } else { "File" };
                    let label = format!("{kind} · {}", entry.name);
                    if ui
                        .add(egui::Button::new(&label).truncate())
                        .on_hover_text(&label)
                        .clicked()
                    {
                        clicked = Some(entry.clone());
                    }
                }
            });
        if let Some(entry) = clicked {
            if entry.directory {
                self.folders.push(entry);
                request = Some(self.browse(0));
            } else {
                request = Some(self.choose(entry));
            }
        }
        if request.is_some() {
            self.listing = None;
        }
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Density;
    use crfty_core::AnalysisRowId;
    use crfty_network::wire::FileRef;
    use egui_kittest::{Harness, kittest::Queryable};

    fn entry(name: &str, id: &str, directory: bool) -> Entry {
        Entry {
            name: name.into(),
            id: FileRef(id.into()),
            directory,
        }
    }

    fn listing(entry: Entry) -> Listing {
        Listing {
            unavailable: 0,
            entries: vec![entry],
            total: 1,
            offset: 0,
        }
    }

    #[test]
    fn discovery_and_conversion_bind_the_server_folder_and_original_selection() {
        let mut discover = Browser::discover();
        let source = entry("Films", "input", true);
        assert_eq!(
            discover.choose(source.clone()),
            Request::Discover { source: source.id }
        );
        let selection = AnalysisSelection::Selected {
            row_ids: vec![AnalysisRowId(7)],
        };
        let mut output = Browser::convert("host-2".into(), selection.clone());
        let folder = entry("Results", "output", true);
        assert_eq!(
            output.choose(folder.clone()),
            Request::Enqueue {
                generation: "host-2".into(),
                selection,
                operation: Operation::Convert,
                destination: Some(folder.id)
            }
        );
    }

    #[test]
    fn server_names_are_display_only_through_input_and_output_selection() {
        for (width, height, scale) in [
            (780., 520., 1.),
            (1280., 720., 1.),
            (1920., 1080., 1.),
            (1920., 1080., 2.),
            (3440., 1440., 1.),
            (3840., 2160., 1.),
        ] {
            for density in [Density::Compact, Density::Standard] {
                for theme in [egui::Theme::Dark, egui::Theme::Light] {
                    let mut browser = Browser::default();
                    let video = entry("Episode: 01?.mkv", "source", false);
                    let destination = entry("Converted", "destination", true);
                    browser.receive(listing(entry("Films", "root", true)));
                    let mut harness = Harness::builder()
                        .with_size(egui::vec2(width, height))
                        .with_pixels_per_point(scale)
                        .build_ui_state(
                            move |ui, (browser, request): &mut (Browser, Option<Request>)| {
                                ui.ctx().set_theme(theme);
                                if Density::current(ui.ctx()) != density {
                                    density.apply(ui.ctx());
                                }
                                if let Some(action) = browser.show(ui) {
                                    *request = Some(action);
                                }
                            },
                            (browser, None),
                        );
                    harness.run();
                    harness.get_by_label("Folder · Films").click();
                    harness.run();
                    assert_eq!(
                        harness.state_mut().1.take(),
                        Some(Request::Browse {
                            role: LibraryRole::Input,
                            directory: Some(FileRef("root".into())),
                            offset: 0
                        })
                    );
                    harness.state_mut().0.receive(listing(video.clone()));
                    harness.run();
                    harness.get_by_label("Choose this folder");
                    harness.get_by_label("File · Episode: 01?.mkv").click();
                    harness.run();
                    assert_eq!(
                        harness.state_mut().1.take(),
                        Some(Request::Browse {
                            role: LibraryRole::Output,
                            directory: None,
                            offset: 0
                        })
                    );
                    harness.state_mut().0.receive(listing(destination.clone()));
                    harness.run();
                    harness.get_by_label("Folder · Converted").click();
                    harness.run();
                    assert_eq!(
                        harness.state_mut().1.take(),
                        Some(Request::Browse {
                            role: LibraryRole::Output,
                            directory: Some(destination.id.clone()),
                            offset: 0
                        })
                    );
                    harness.state_mut().0.receive(Listing {
                        unavailable: 2,
                        entries: vec![],
                        total: 0,
                        offset: 0,
                    });
                    harness.run();
                    harness.get_by_label("Unavailable entries skipped · 2");
                    harness.get_by_label("Add to queue").click();
                    harness.run();
                    assert_eq!(
                        harness.state_mut().1.take(),
                        Some(Request::Add {
                            source: video.id,
                            destination: destination.id
                        })
                    );
                }
            }
        }
    }
}

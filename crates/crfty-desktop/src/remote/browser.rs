//! Names are display text. Only the host can interpret a selection.
use crfty_network::wire::{Entry, Listing, PAGE_SIZE, Request, Role};
use eframe::egui;

use crate::ui::{primary, secondary, section};

#[derive(Default)]
pub(super) struct Browser {
    source: Option<Entry>,
    folders: Vec<Entry>,
    listing: Option<Listing>,
}

impl Browser {
    fn role(&self) -> Role {
        if self.source.is_some() {
            Role::Output
        } else {
            Role::Input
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
            if self.source.is_some() {
                section(
                    ui,
                    "Choose output folder",
                    "Existing outputs will be skipped",
                );
                if secondary(ui, true, "Change input", "Choose another file or folder").clicked() {
                    *self = Self::default();
                    request = Some(self.browse(0));
                }
                if let Some(source) = &self.source {
                    ui.add(egui::Label::new(format!("Input · {}", source.name)).truncate());
                }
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
                let (label, tip) = if self.source.is_some() {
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
        if listing.entries.is_empty() {
            ui.label(match (self.folders.is_empty(), self.role()) {
                (true, Role::Input) => {
                    "No input libraries available. Check libraries.json on the server."
                }
                (true, Role::Output) => {
                    "No output libraries available. Check libraries.json on the server."
                }
                (false, Role::Input) => "No files or folders here.",
                (false, Role::Output) => "No subfolders here. You can use this folder.",
            });
        }
        if listing.total > PAGE_SIZE || listing.offset > 0 {
            ui.horizontal(|ui| {
                let end = listing.offset.saturating_add(PAGE_SIZE).min(listing.total);
                if secondary(ui, listing.offset > 0, "Previous", "Show previous entries").clicked()
                {
                    request = Some(self.browse(listing.offset.saturating_sub(PAGE_SIZE)));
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
            entries: vec![entry],
            total: 1,
            offset: 0,
        }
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
                            role: Role::Input,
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
                            role: Role::Output,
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
                            role: Role::Output,
                            directory: Some(destination.id.clone()),
                            offset: 0
                        })
                    );
                    harness.state_mut().0.receive(Listing {
                        entries: vec![],
                        total: 0,
                        offset: 0,
                    });
                    harness.run();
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

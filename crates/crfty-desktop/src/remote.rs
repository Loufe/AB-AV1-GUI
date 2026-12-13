//! A controller owns only its connection and the last server view.
//! Serialize requests so a late page cannot replace a newer command result.

mod browser;
mod view;

use crfty_network::{
    Client, Profile, RequestError,
    wire::{Health, Listing, QueueView, Request, Response, Session, Tools},
};
use eframe::egui;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::runtime::Task;
pub(crate) use view::Window;

const REFRESH: Duration = Duration::from_secs(1);
const RECONNECT: Duration = Duration::from_secs(3);

pub(crate) struct Controller {
    client: Arc<Client>,
    page: QueueView,
    task: Option<Task<Update>>,
    browser: Option<browser::Browser>,
    refresh_at: Option<Instant>,
    disconnected: Option<String>,
    notice: Option<Notice>,
}

enum Notice {
    Success(String),
    Warning(String),
}

struct Update {
    page: Result<QueueView, RequestError>,
    listing: Option<Listing>,
    notice: Option<Notice>,
}

fn read_page(reply: Result<Response, RequestError>) -> Result<QueueView, RequestError> {
    match reply? {
        Response::View(page) => Ok(page),
        _ => Err(RequestError::Incompatible),
    }
}

fn exchange(
    request: Request,
    current_offset: u64,
    send: impl Fn(Request) -> Result<Response, RequestError>,
) -> Update {
    let mut listing = None;
    let (offset, notice) = match request {
        Request::View { offset } => (offset, None),
        Request::Browse { .. } => {
            let notice = match send(request) {
                Ok(Response::Listing(page)) => {
                    listing = Some(page);
                    None
                }
                Ok(Response::FileError(error)) => Some(Notice::Warning(error.to_string())),
                Ok(_) => Some(Notice::Warning(
                    "Unable to browse server files. Check the library configuration.".into(),
                )),
                Err(error) => {
                    return Update {
                        page: Err(error),
                        listing: None,
                        notice: None,
                    };
                }
            };
            (current_offset, notice)
        }
        Request::Start | Request::Drain | Request::Add { .. } => {
            // A missing reply does not tell us whether the writer committed.
            // Only a fresh read may re-enable actions. Never replay this request.
            let notice = match send(request) {
                Ok(Response::Accepted) => None,
                Ok(Response::Added { added, skipped, unpersistable }) => {
                    let mut summary = format!("Added {added} · Skipped {skipped}");
                    if unpersistable > 0 {
                        summary.push_str(&format!(" · {unpersistable} paths could not be saved"));
                    }
                    Some(if skipped == 0 && added > 0 { Notice::Success(summary) } else { Notice::Warning(summary) })
                }
                Ok(Response::FileError(error)) => Some(Notice::Warning(error.to_string())),
                Ok(Response::Rejected) => {
                    Some(Notice::Warning("The server declined this action. Check queue status.".into()))
                }
                _ => Some(Notice::Warning(
                    "The server did not confirm the action. Check the refreshed queue before trying again.".into(),
                )),
            };
            (current_offset, notice)
        }
    };
    Update {
        page: read_page(send(Request::View { offset })),
        listing,
        notice,
    }
}

impl Controller {
    pub(crate) fn connect(name: &str) -> Result<Self, String> {
        let client = Arc::new(Client::new(Profile::load_client(name)?)?);
        // Validate the endpoint before creating a viewport or starting any local engine.
        let page = read_page(client.request(Request::View { offset: 0 }))
            .map_err(|error| error.to_string())?;
        Ok(Self {
            client,
            page,
            task: None,
            browser: None,
            refresh_at: Some(Instant::now() + REFRESH),
            disconnected: None,
            notice: None,
        })
    }

    fn available(&self) -> bool {
        self.disconnected.is_none() && self.task.is_none()
    }

    fn allows(&self, request: &Request) -> bool {
        if self.task.is_some() {
            return false;
        }
        let ready = self.disconnected.is_none() && self.page.health == Health::Ready;
        match request {
            Request::Start => {
                ready
                    && self.page.session == Session::Idle
                    && self.page.pending > 0
                    && self.page.active.is_empty()
                    && self.page.tools != Tools::Missing
            }
            Request::Drain => ready && self.page.session == Session::Running,
            Request::View { .. } => true,
            Request::Browse { .. } | Request::Add { .. } => ready,
        }
    }

    fn submit(&mut self, ctx: &egui::Context, request: Request) {
        if !self.allows(&request) {
            return;
        }
        if !matches!(request, Request::View { .. }) {
            self.notice = None;
        }
        let client = Arc::clone(&self.client);
        let offset = self.page.offset;
        match Task::spawn(ctx, "remote queue", move || {
            Ok(exchange(request, offset, |req| client.request(req)))
        }) {
            Ok(task) => self.task = Some(task),
            Err(message) => self.failed(message, false),
        }
    }

    fn failed(&mut self, message: String, retry: bool) {
        self.browser = None;
        self.disconnected = Some(message);
        self.refresh_at = retry.then(|| Instant::now() + RECONNECT);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(task) = &mut self.task {
            let Some(result) = task.poll(ctx) else { return };
            self.task = None;
            match result {
                Ok(update) => {
                    if let Some(notice) = update.notice {
                        self.notice = Some(notice);
                        self.browser = None;
                    }
                    if let (Some(browser), Some(listing)) = (&mut self.browser, update.listing) {
                        browser.receive(listing);
                    }
                    match update.page {
                        Ok(page) => {
                            if page.health != Health::Ready {
                                self.browser = None;
                            }
                            self.page = page;
                            self.disconnected = None;
                            self.refresh_at = Some(Instant::now() + REFRESH);
                        }
                        Err(error) => {
                            self.failed(error.to_string(), error == RequestError::Unavailable)
                        }
                    }
                }
                Err(message) => self.failed(message, false),
            }
        }
        let Some(deadline) = self.refresh_at else {
            return;
        };
        let delay = deadline.saturating_duration_since(Instant::now());
        if delay.is_zero() {
            self.submit(
                ctx,
                Request::View {
                    offset: self.page.offset,
                },
            );
        } else {
            ctx.request_repaint_after(delay);
        }
    }
}

#[cfg(test)]
mod tests;

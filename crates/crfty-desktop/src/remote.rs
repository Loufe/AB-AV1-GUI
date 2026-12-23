//! A connected desktop owns no engine. One outstanding request at a time keeps
//! mutations ordered and a reconnect cannot overtake an outstanding read.

mod analysis;
mod browser;
mod contribution;
mod history;
mod requests;
mod view;
mod workspace;

use crfty_core::queue_projection::AddSummary;
use crfty_network::{
    Client, Profile, RequestError,
    wire::{AddOutcome, AddStatus, Health, QueueEdit, QueueView, Request, Response},
};
use eframe::egui;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crate::app::View;
use requests::Requests;
pub(crate) use view::Window;
use workspace::Workspace;

const REFRESH: Duration = Duration::from_secs(1);
const RECONNECT: Duration = Duration::from_secs(3);
const DECLINED: &str =
    "The server declined this action. Refresh the view and check your selection.";
const UNCONFIRMED: &str =
    "The server did not confirm the action. Check the refreshed view before trying again.";
const UNSENT: &str =
    "The server view changed before the action was sent. Check it before trying again.";

pub(crate) struct Controller {
    client: Arc<Client>,
    page: QueueView,
    requests: Requests,
    /// The outstanding request is a routine poll. Controls stay usable so a
    /// click that overlaps it is not lost.
    polling: bool,
    /// An action chosen during a routine poll. It is sent only if the
    /// refreshed page still allows it.
    waiting: Option<Request>,
    /// The server accepted an add whose outcome no view has reported yet.
    adding: bool,
    workspace: Workspace,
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
    reply: Option<(Request, Response)>,
    notice: Option<Notice>,
}

fn available_when_degraded(view: View) -> bool {
    matches!(view, View::History | View::Statistics | View::Settings)
}

fn processing_lock(page: &QueueView) -> Option<&'static str> {
    if page.health == Health::Degraded {
        Some("Only privacy settings can change while the queue is unavailable.")
    } else if !page.queue.session.allows_execution_settings() {
        Some(crate::settings::SETTINGS_LOCKED)
    } else {
        None
    }
}

fn read_page(reply: Result<Response, RequestError>) -> Result<QueueView, RequestError> {
    match reply? {
        Response::View(page) => Ok(page),
        _ => Err(RequestError::Incompatible),
    }
}

fn reads(request: &Request) -> bool {
    matches!(
        request,
        Request::View { .. }
            | Request::Browse { .. }
            | Request::History { .. }
            | Request::Analysis { .. }
            | Request::Settings
            | Request::Statistics { .. }
    )
}

fn exchange(
    request: Request,
    current_offset: u64,
    send: impl Fn(Request) -> Result<Response, RequestError>,
) -> Update {
    let mut reply = None;
    let mut notice = None;
    let offset = if let Request::View { offset } = request {
        offset
    } else {
        let response = match send(request.clone()) {
            Ok(response) => response,
            Err(error) if reads(&request) => {
                return Update {
                    page: Err(error),
                    reply: None,
                    notice: None,
                };
            }
            // A missing reply does not tell us whether the writer committed.
            // Refresh before re-enabling actions. Never replay the mutation.
            Err(error) => {
                tracing::warn!(%error, "Controller action reply was not confirmed");
                Response::Unknown
            }
        };
        notice = command_notice(&request, &response);
        reply = Some((request, response));
        current_offset
    };
    Update {
        page: read_page(send(Request::View { offset })),
        reply,
        notice,
    }
}

fn unavailable_warning(ui: &mut eframe::egui::Ui, count: u64) {
    if count > 0 {
        ui.colored_label(
            crate::ui::palette(ui).warning,
            format!("Unavailable entries skipped · {count}"),
        );
    }
}

fn added_notice(summary: &AddSummary) -> Notice {
    let report = crate::display::add_report(summary);
    if report.attention {
        Notice::Warning(report.text)
    } else {
        Notice::Success(report.text)
    }
}

/// The server marks an add running before accepting it, so every later view
/// reports that add until the next one starts.
fn add_notice(status: Option<&AddStatus>) -> Option<Notice> {
    let outcome = match status {
        Some(AddStatus::Running) => return None,
        Some(AddStatus::Finished(outcome)) => outcome,
        // A restarted server no longer knows the add.
        None => &AddOutcome::Unknown,
    };
    Some(match outcome {
        AddOutcome::Added(summary) => added_notice(summary),
        AddOutcome::FileError(error) => Notice::Warning(error.to_string()),
        AddOutcome::Rejected => Notice::Warning(DECLINED.into()),
        AddOutcome::Unknown => Notice::Warning(UNCONFIRMED.into()),
    })
}

fn command_notice(request: &Request, response: &Response) -> Option<Notice> {
    // History displays errors beside the matching search. Its reply may
    // already be obsolete by the time the queue poll completes.
    if matches!(request, Request::History { .. }) {
        return None;
    }
    match response {
        Response::Added(summary) => Some(added_notice(summary)),
        Response::FileError(error) => Some(Notice::Warning(error.to_string())),
        Response::Rejected
            if matches!(
                request,
                Request::Edit(crfty_network::wire::QueueEdit::Operation {
                    operation: crfty_core::Operation::Convert,
                    ..
                })
            ) =>
        {
            Some(Notice::Warning(
                "Cannot change this job. To choose an output folder, select Convert in Analysis."
                    .into(),
            ))
        }
        Response::Rejected => Some(Notice::Warning(DECLINED.into())),
        Response::Unavailable => Some(Notice::Warning(
            "The server could not read its stored data. Try again, or check the server log if this continues."
                .into(),
        )),
        Response::Unknown => Some(Notice::Warning(UNCONFIRMED.into())),
        Response::Accepted if matches!(request, Request::SaveSettings(_)) => {
            Some(Notice::Success("Server settings saved.".into()))
        }
        _ => None,
    }
}

impl Controller {
    pub(crate) fn connect(name: &str) -> Result<Self, String> {
        let profile = Profile::load_client(name).map_err(|error| error.to_string())?;
        let client = Arc::new(Client::new(profile).map_err(|error| error.to_string())?);
        // Validate the endpoint before creating a viewport or starting any local engine.
        let page = read_page(client.request(Request::View { offset: 0 }))
            .map_err(|error| error.to_string())?;
        tracing::info!("Controller connected");
        let requests = {
            let client = Arc::clone(&client);
            Requests::start(move |request| client.request(request))?
        };
        Ok(Self {
            client,
            page,
            requests,
            polling: false,
            waiting: None,
            adding: false,
            workspace: Workspace::default(),
            browser: None,
            refresh_at: Some(Instant::now() + REFRESH),
            disconnected: None,
            notice: None,
        })
    }

    fn blocked(&self) -> bool {
        self.requests.busy() && (!self.polling || self.waiting.is_some())
    }

    fn available(&self) -> bool {
        self.disconnected.is_none() && !self.blocked() && !self.workspace.refresh
    }

    fn can_query(&self, view: View) -> bool {
        self.disconnected.is_none()
            && (self.page.health == Health::Ready
                || (self.page.health == Health::Degraded && available_when_degraded(view)))
    }

    fn contribution_client(&self) -> Option<&Arc<Client>> {
        (self.page.health != Health::Degraded).then_some(&self.client)
    }

    fn allows(&self, request: &Request) -> bool {
        if self.blocked() {
            return false;
        }
        let ready = self.disconnected.is_none() && self.page.health == Health::Ready;
        let actions = &self.page.queue.actions;
        match request {
            Request::Start => ready && actions.start.is_ok(),
            Request::Drain => ready && actions.stop_after_current,
            Request::CancelRun { run_id } => {
                ready
                    && self
                        .page
                        .queue
                        .active
                        .iter()
                        .any(|active| active.run_id == *run_id && active.row.actions.cancel)
            }
            Request::Edit(edit) => {
                let row = |id: &u64| {
                    self.page
                        .queue
                        .rows
                        .iter()
                        .find(|row| row.id == *id)
                        .map(|row| row.actions)
                        .unwrap_or_default()
                };
                ready
                    && match edit {
                        QueueEdit::ClearCompleted => actions.clear_completed,
                        QueueEdit::Remove { id } => row(id).remove,
                        QueueEdit::Retry { id } => {
                            row(id).retry == crfty_core::RetryAction::Available
                        }
                        QueueEdit::Operation { id, operation } => {
                            row(id).change_to == Some(*operation)
                        }
                        QueueEdit::Move { id, up } => row(id).can_move(*up),
                    }
            }
            Request::View { .. } => true,
            Request::History { .. } => self.can_query(View::History),
            Request::Statistics { .. } => self.can_query(View::Statistics),
            Request::Settings => self.can_query(View::Settings),
            Request::SaveSettings(changes) => {
                self.can_query(View::Settings)
                    && (processing_lock(&self.page).is_none()
                        || self.workspace.privacy_only(changes))
            }
            Request::BasicScan { generation, .. }
            | Request::CancelScan { generation }
            | Request::Enqueue { generation, .. } => {
                ready && self.workspace.analysis.current(generation)
            }
            _ => ready,
        }
    }

    fn submit(&mut self, ctx: &egui::Context, request: Request) {
        if !self.allows(&request) {
            return;
        }
        if !matches!(
            request,
            Request::View { .. }
                | Request::History { .. }
                | Request::Analysis { .. }
                | Request::Statistics { .. }
                | Request::Settings
        ) {
            self.notice = None;
        }
        if self.requests.busy() {
            self.waiting = Some(request);
            return;
        }
        self.polling = false;
        if let Err(message) = self.requests.submit(ctx, request, self.page.queue.offset) {
            self.failed(message, false);
        }
    }

    fn abandon(&mut self, request: &Request) {
        if !reads(request) {
            self.notice = Some(Notice::Warning(UNSENT.into()));
        }
    }

    fn failed(&mut self, message: String, retry: bool) {
        if self.disconnected.as_ref() != Some(&message) {
            tracing::warn!(error = %message, "Controller connection interrupted");
        }
        if let Some(request) = self.waiting.take() {
            self.abandon(&request);
        }
        self.browser = None;
        self.workspace.invalidate();
        self.disconnected = Some(message);
        self.refresh_at = retry.then(|| Instant::now() + RECONNECT);
    }

    fn accept(&mut self, update: Update) {
        if let Some(notice) = update.notice {
            self.notice = Some(notice);
        }
        if matches!(
            update.reply,
            Some((Request::Add { .. }, Response::Accepted))
        ) {
            self.adding = true;
        }
        let page = match update.page {
            Ok(page) => page,
            Err(error) => {
                self.failed(error.to_string(), error == RequestError::Unavailable);
                return;
            }
        };
        let restarted = self.page.namespace != page.namespace;
        if self.adding
            && let Some(notice) = add_notice(page.add.as_ref().filter(|_| !restarted))
        {
            self.adding = false;
            self.notice = Some(notice);
        }
        if self.disconnected.is_some() {
            tracing::info!("Controller reconnected");
        }
        // A degraded host can serve reports for the lifetime of this connection.
        // Reset cursors on the transition, never on each subsequent queue poll.
        if restarted || self.disconnected.is_some() || page.health != self.page.health {
            // Item numbers can match across server sessions.
            if let Some(request) = self.waiting.take() {
                self.abandon(&request);
            }
            self.browser = None;
            if restarted {
                self.workspace.server_restarted();
            } else {
                self.workspace.invalidate();
            }
            self.workspace.refresh = self.workspace.view != View::Queue;
        } else if let Some(reply) = update.reply {
            match reply {
                (Request::Browse { .. }, Response::Listing(listing)) => {
                    if let Some(browser) = &mut self.browser {
                        browser.receive(listing);
                    }
                }
                (request, response) => {
                    self.browser = None;
                    self.workspace.receive(request, response);
                }
            }
        }
        if !restarted {
            self.workspace.observe(self.page.revisions, page.revisions);
        }
        if self
            .workspace
            .queue
            .selection
            .cursor()
            .is_some_and(|id| !page.queue.rows.iter().any(|row| row.id == id))
        {
            self.workspace.queue.selection.clear();
        }
        if self.page.queue.rows != page.queue.rows || self.page.queue.total != page.queue.total {
            self.workspace.confirm_clear = false;
        }
        if let Some(id) = self.workspace.reveal
            && !page.queue.rows.iter().any(|row| row.id == id)
        {
            self.workspace.reveal = None;
            self.notice = Some(Notice::Warning(
                "The queue changed. Select the finished job again.".into(),
            ));
        }
        if processing_lock(&page).is_some() {
            self.workspace.restore_locked_edits();
        }
        self.page = page;
        self.disconnected = None;
        self.refresh_at = Some(Instant::now() + REFRESH);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.requests.busy() {
            let Some(result) = self.requests.poll() else {
                return;
            };
            match result {
                Ok(update) => self.accept(update),
                Err(message) => self.failed(message, false),
            }
            if let Some(request) = self.waiting.take() {
                if self.allows(&request) {
                    self.submit(ctx, request);
                    return;
                }
                self.abandon(&request);
            }
        }
        let Some(deadline) = self.refresh_at else {
            return;
        };
        if self.can_query(self.workspace.view)
            && self.browser.is_none()
            && std::mem::take(&mut self.workspace.refresh)
        {
            self.submit(ctx, self.workspace.query(self.page.queue.offset));
            return;
        }
        let delay = deadline.saturating_duration_since(Instant::now());
        if delay.is_zero() {
            let request = if self.available()
                && self.page.health == Health::Ready
                && self.browser.is_none()
                && self.workspace.view == View::Analysis
                && self.workspace.analysis.busy()
            {
                self.workspace.analysis.query()
            } else {
                Request::View {
                    offset: self.page.queue.offset,
                }
            };
            self.submit(ctx, request);
            // An automatic reconnect is not routine. It confirms the page.
            self.polling = self.disconnected.is_none();
        } else {
            ctx.request_repaint_after(delay);
        }
    }
}

#[cfg(test)]
mod tests;

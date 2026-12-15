//! Which queue commands the reducer accepts in the current state, decided
//! once so local buttons, menus, shortcuts and the remote controller enable
//! the same actions. The reducer gates each command on the predicates here,
//! so a verdict and an acceptance read one rule.

use serde::{Deserialize, Serialize};

use crate::{DurableState, ItemOutcome, QueueItem, QueueItemState, SessionState, ToolAvailability};

/// Why Start is unavailable, in the order a person would resolve them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StartBlocker {
    /// A session is already running or stopping.
    SessionActive,
    /// No item is pending. The reducer accepts this Start, but the session
    /// would end at once, so no view offers it.
    NothingPending,
    /// An interrupted run must settle first.
    Settling,
    /// The newest discovery request has not reported yet.
    ToolsDiscovering,
    /// Media tools have not been located.
    ToolsMissing,
}

/// Queue-wide verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueActions {
    pub start: Result<(), StartBlocker>,
    pub stop_after_current: bool,
    pub force_stop: bool,
    /// Clear is idle-only. The view offers it for any nonempty queue.
    pub clear: bool,
    /// Clear completed is offered only when it would remove an item.
    pub clear_completed: bool,
}

/// Verdicts for one item, or for every item of a selection when combined
/// with [`selection_actions`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemActions {
    pub remove: bool,
    /// The item can move within a complete pending order.
    pub reorder: bool,
    /// A retry without changes.
    pub retry: bool,
    /// An edit of a pending item.
    pub edit: bool,
    /// A retry that also changes the finished item's settings.
    pub edit_and_retry: bool,
    /// Cancelling the item's prepared run.
    pub cancel: bool,
}

/// Why the reducer rejects Start, in the order it checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartRejection {
    SessionActive,
    Settling,
    ToolsDiscovering,
    ToolsMissing,
}

impl From<StartRejection> for StartBlocker {
    fn from(rejection: StartRejection) -> Self {
        match rejection {
            StartRejection::SessionActive => Self::SessionActive,
            StartRejection::Settling => Self::Settling,
            StartRejection::ToolsDiscovering => Self::ToolsDiscovering,
            StartRejection::ToolsMissing => Self::ToolsMissing,
        }
    }
}

/// `active` is whether any item holds a run.
pub(crate) const fn start_rejection(
    session: &SessionState,
    active: bool,
    tools: &ToolAvailability,
) -> Option<StartRejection> {
    if !matches!(session, SessionState::Idle) {
        Some(StartRejection::SessionActive)
    } else if active {
        Some(StartRejection::Settling)
    } else if matches!(tools, ToolAvailability::Discovering { .. }) {
        Some(StartRejection::ToolsDiscovering)
    } else if tools.blocks_media_work() {
        Some(StartRejection::ToolsMissing)
    } else {
        None
    }
}

pub(crate) const fn stops_after_current(session: &SessionState) -> bool {
    matches!(session, SessionState::Running)
}

pub(crate) const fn force_stops(session: &SessionState) -> bool {
    matches!(
        session,
        SessionState::Running | SessionState::StopAfterCurrent
    )
}

/// Edits, edited retries and Clear rewrite pending work, so they wait for a
/// session that is not claiming it.
pub(crate) const fn rewrites_pending_work(session: &SessionState) -> bool {
    matches!(session, SessionState::Idle)
}

/// Pending items can be edited and reordered.
pub(crate) const fn is_pending(state: &QueueItemState) -> bool {
    matches!(state, QueueItemState::Queued)
}

pub(crate) const fn can_edit(session: &SessionState, state: &QueueItemState) -> bool {
    rewrites_pending_work(session) && is_pending(state)
}

pub(crate) const fn is_retryable(state: &QueueItemState) -> bool {
    matches!(state, QueueItemState::Finished(_))
}

pub(crate) const fn is_removable(state: &QueueItemState) -> bool {
    is_pending(state) || is_retryable(state)
}

/// `ClearCompleted` keeps failed and incomplete work visible until it is
/// addressed.
pub(crate) const fn clears_as_completed(state: &QueueItemState) -> bool {
    matches!(
        state,
        QueueItemState::Finished(outcome)
            if !matches!(outcome, ItemOutcome::Failed(_) | ItemOutcome::Incomplete)
    )
}

#[must_use]
pub fn queue_actions(
    durable: &DurableState,
    session: &SessionState,
    tools: &ToolAvailability,
) -> QueueActions {
    let (mut pending, mut active, mut completed) = (false, false, false);
    for item in &durable.queue {
        pending |= is_pending(&item.state);
        active |= item.state.active_run_id().is_some();
        completed |= clears_as_completed(&item.state);
    }
    let start = match start_rejection(session, active, tools) {
        Some(StartRejection::SessionActive) => Err(StartBlocker::SessionActive),
        _ if !pending => Err(StartBlocker::NothingPending),
        Some(rejection) => Err(rejection.into()),
        None => Ok(()),
    };
    QueueActions {
        start,
        stop_after_current: stops_after_current(session),
        force_stop: force_stops(session),
        clear: rewrites_pending_work(session) && !durable.queue.is_empty(),
        clear_completed: completed,
    }
}

#[must_use]
pub fn item_actions(
    durable: &DurableState,
    session: &SessionState,
    item: &QueueItem,
) -> ItemActions {
    let state = &item.state;
    let rewrites = rewrites_pending_work(session);
    ItemActions {
        remove: is_removable(state),
        reorder: is_pending(state),
        retry: is_retryable(state),
        edit: can_edit(session, state),
        edit_and_retry: rewrites && is_retryable(state),
        cancel: state
            .active_run_id()
            .is_some_and(|run_id| durable.can_cancel_run(session, run_id)),
    }
}

/// An action applies to a selection when it applies to every selected item.
/// An empty selection allows nothing.
#[must_use]
pub fn selection_actions(items: impl IntoIterator<Item = ItemActions>) -> ItemActions {
    items
        .into_iter()
        .reduce(|all, item| ItemActions {
            remove: all.remove && item.remove,
            reorder: all.reorder && item.reorder,
            retry: all.retry && item.retry,
            edit: all.edit && item.edit,
            edit_and_retry: all.edit_and_retry && item.edit_and_retry,
            cancel: all.cancel && item.cancel,
        })
        .unwrap_or_default()
}

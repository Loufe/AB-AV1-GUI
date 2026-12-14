//! Which queue commands the reducer accepts in the current state, decided
//! once so local buttons, menus, shortcuts and the remote controller enable
//! the same actions. Each verdict mirrors the reducer's acceptance rule for
//! its command; the reducer still validates every submission.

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

/// `ClearCompleted` keeps failed and incomplete work visible until it is
/// addressed.
pub(crate) const fn cleared_as_completed(outcome: &ItemOutcome) -> bool {
    !matches!(outcome, ItemOutcome::Failed(_) | ItemOutcome::Incomplete)
}

#[must_use]
pub fn queue_actions(
    durable: &DurableState,
    session: &SessionState,
    tools: &ToolAvailability,
) -> QueueActions {
    let idle = *session == SessionState::Idle;
    let (mut pending, mut active, mut completed) = (false, false, false);
    for item in &durable.queue {
        match &item.state {
            QueueItemState::Queued => pending = true,
            QueueItemState::Finished(outcome) => completed |= cleared_as_completed(outcome),
            QueueItemState::Reserved { .. }
            | QueueItemState::Claimed { .. }
            | QueueItemState::Running { .. } => active = true,
        }
    }
    let start = if !idle {
        Err(StartBlocker::SessionActive)
    } else if !pending {
        Err(StartBlocker::NothingPending)
    } else if active {
        Err(StartBlocker::Settling)
    } else if matches!(tools, ToolAvailability::Missing { .. }) {
        Err(StartBlocker::ToolsMissing)
    } else {
        Ok(())
    };
    QueueActions {
        start,
        stop_after_current: *session == SessionState::Running,
        force_stop: matches!(
            session,
            SessionState::Running | SessionState::StopAfterCurrent
        ),
        clear: idle && !durable.queue.is_empty(),
        clear_completed: completed,
    }
}

#[must_use]
pub fn item_actions(
    durable: &DurableState,
    session: &SessionState,
    item: &QueueItem,
) -> ItemActions {
    let idle = *session == SessionState::Idle;
    match &item.state {
        QueueItemState::Queued => ItemActions {
            remove: true,
            reorder: true,
            edit: idle,
            ..ItemActions::default()
        },
        QueueItemState::Finished(_) => ItemActions {
            remove: true,
            retry: true,
            edit_and_retry: idle,
            ..ItemActions::default()
        },
        state => ItemActions {
            cancel: state
                .active_run_id()
                .is_some_and(|run_id| durable.can_cancel_run(session, run_id)),
            ..ItemActions::default()
        },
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

use crate::test_support::{active_state, add_command, apply_ok, located, verified_tools};
use crate::{
    AppState, ClaimId, Command, FailureFacts, FailureKind, ItemActions, ItemOutcome, Operation,
    QueueCommand, QueueItemEdit, QueueItemId, QueueItemState, RunId, SessionCommand, SessionState,
    StartBlocker, ToolVerification, item_actions, queue_actions, selection_actions,
};

const SESSIONS: [SessionState; 4] = [
    SessionState::Idle,
    SessionState::Running,
    SessionState::StopAfterCurrent,
    SessionState::ForceStopping,
];

/// Item 1 runs a prepared job, items 2 to 4 finished as failed, incomplete
/// and stopped, 5 and 6 are pending and 7 holds an unprepared reservation.
#[expect(clippy::expect_used, reason = "fixture setup")]
fn mixed_queue() -> AppState {
    let mut state = active_state();
    for id in 2..=7 {
        let _added = apply_ok(&mut state, add_command(format!("clip-{id}.mkv")));
    }
    for (id, item_state) in [
        (
            2,
            QueueItemState::Finished(ItemOutcome::Failed(FailureFacts::new(
                FailureKind::Internal,
                "fixture",
            ))),
        ),
        (3, QueueItemState::Finished(ItemOutcome::Incomplete)),
        (4, QueueItemState::Finished(ItemOutcome::Stopped)),
        (
            7,
            QueueItemState::Reserved {
                pending_index: 0,
                claim_id: ClaimId(9),
                run_id: RunId(10),
            },
        ),
    ] {
        state
            .durable
            .queue
            .iter_mut()
            .find(|item| item.id == QueueItemId(id))
            .expect("fixture item")
            .state = item_state;
    }
    state
}

fn accepts(state: &AppState, command: Command) -> bool {
    crate::apply(&mut state.clone(), command).is_ok()
}

fn reducer_verdicts(state: &AppState, item_id: QueueItemId) -> ItemActions {
    let pending = state
        .durable
        .queue
        .iter()
        .filter(|item| item.state == QueueItemState::Queued && item.id != item_id)
        .map(|item| item.id);
    let run_id = state
        .durable
        .queue
        .iter()
        .find(|item| item.id == item_id)
        .and_then(|item| item.state.active_run_id());
    let queue = |command| Command::Queue(command);
    ItemActions {
        remove: accepts(
            state,
            queue(QueueCommand::RemoveMany {
                item_ids: vec![item_id],
            }),
        ),
        reorder: accepts(
            state,
            queue(QueueCommand::ReorderPending {
                pending_order: std::iter::once(item_id).chain(pending).collect(),
            }),
        ),
        retry: accepts(
            state,
            queue(QueueCommand::Retry {
                item_id,
                patch: None,
            }),
        ),
        edit: accepts(
            state,
            queue(QueueCommand::Edit {
                item_id,
                patch: QueueItemEdit {
                    operation: Some(Operation::Analyze),
                    ..QueueItemEdit::default()
                },
            }),
        ),
        edit_and_retry: accepts(
            state,
            queue(QueueCommand::Retry {
                item_id,
                patch: Some(QueueItemEdit::default()),
            }),
        ),
        cancel: run_id.is_some_and(|run_id| {
            accepts(
                state,
                Command::Session(SessionCommand::CancelRun { run_id }),
            )
        }),
    }
}

#[test]
fn item_verdicts_match_what_the_reducer_accepts_in_every_session() {
    let mut state = mixed_queue();
    for session in SESSIONS {
        state.session = session.clone();
        for item in &state.durable.queue {
            assert_eq!(
                item_actions(&state.durable, &state.session, item),
                reducer_verdicts(&state, item.id),
                "item {} in {session:?}",
                item.id.0
            );
        }
    }
}

#[test]
fn queue_verdicts_match_what_the_reducer_accepts_in_every_session() {
    let mut state = mixed_queue();
    for session in SESSIONS {
        state.session = session.clone();
        let actions = queue_actions(&state.durable, &state.session, &state.tools);
        assert_eq!(
            actions.stop_after_current,
            accepts(&state, Command::Session(SessionCommand::StopAfterCurrent)),
            "{session:?}"
        );
        assert_eq!(
            actions.force_stop,
            accepts(&state, Command::Session(SessionCommand::ForceStop)),
            "{session:?}"
        );
        assert_eq!(
            actions.clear,
            accepts(&state, Command::Queue(QueueCommand::Clear)),
            "{session:?}"
        );
        assert_eq!(
            actions.start.is_ok(),
            accepts(&state, Command::Session(SessionCommand::Start)),
            "{session:?}"
        );
    }
}

#[test]
fn clear_completed_is_offered_only_when_it_removes_an_item() {
    let mut state = mixed_queue();
    let removes = |state: &AppState| {
        crate::apply(
            &mut state.clone(),
            Command::Queue(QueueCommand::ClearCompleted),
        )
        .is_ok_and(|applied| applied.durable.is_some())
    };
    let offered = |state: &AppState| {
        queue_actions(&state.durable, &state.session, &state.tools).clear_completed
    };
    assert!(offered(&state) && removes(&state));
    state.durable.queue.retain(|item| item.id != QueueItemId(4));
    assert!(!offered(&state) && !removes(&state));
}

#[test]
fn start_reports_the_first_blocker_a_person_must_resolve() {
    let actions = |state: &AppState| queue_actions(&state.durable, &state.session, &state.tools);
    let mut state = AppState::default();
    assert_eq!(actions(&state).start, Err(StartBlocker::NothingPending));
    let _added = apply_ok(&mut state, add_command("clip.mkv"));
    assert_eq!(actions(&state).start, Err(StartBlocker::ToolsMissing));
    state.tools = located(ToolVerification::Pending);
    assert_eq!(actions(&state).start, Ok(()));

    let mut settling = mixed_queue();
    settling.session = SessionState::Idle;
    assert_eq!(actions(&settling).start, Err(StartBlocker::Settling));
    settling.session = SessionState::StopAfterCurrent;
    assert_eq!(actions(&settling).start, Err(StartBlocker::SessionActive));

    state.tools = verified_tools();
    state.durable.queue.clear();
    assert!(accepts(&state, Command::Session(SessionCommand::Start)));
    assert_eq!(actions(&state).start, Err(StartBlocker::NothingPending));
}

#[test]
fn a_selection_allows_only_what_every_selected_item_allows() {
    let state = mixed_queue();
    let verdicts = |ids: &[u64]| {
        selection_actions(
            state
                .durable
                .queue
                .iter()
                .filter(|item| ids.contains(&item.id.0))
                .map(|item| item_actions(&state.durable, &state.session, item)),
        )
    };
    assert_eq!(verdicts(&[]), ItemActions::default());
    let pending = verdicts(&[5, 6]);
    assert!(pending.remove && pending.reorder && !pending.retry);
    let mixed = verdicts(&[4, 5]);
    assert!(mixed.remove && !mixed.reorder && !mixed.retry);
    let with_active = verdicts(&[1, 5]);
    assert_eq!(with_active, ItemActions::default());
    assert!(verdicts(&[1]).cancel);
}

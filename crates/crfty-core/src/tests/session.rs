use crate::test_support::{active_state, add_command, apply_ok, apply_rejected, start_session};
use crate::{
    AppState, ClaimId, Command, DecodeMode, DurationMs, Effect, EncodeCompletion, EphemeralDelta,
    FailureFacts, FailureKind, ItemOutcome, JobPhase, PhaseSpan, QueueItemId, RemuxCompletion,
    RunId, SessionAggregates, SessionCommand, SessionFinish, SessionState, SuccessReply,
    TerminalSkipReason, UnixMillis, WorkerCommand,
};

#[test]
fn stop_after_current_does_not_kill_but_force_stop_does() {
    let mut state = active_state();
    let graceful = apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    assert_eq!(graceful.effects, [Effect::Drain]);
    assert_eq!(state.session, SessionState::StopAfterCurrent);
    let forced = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    assert_eq!(forced.effects, [Effect::ForceStop]);
}

#[test]
fn session_aggregates_absorb_counts_every_outcome_and_live_evidence() {
    let mut aggregates = SessionAggregates::default();
    aggregates.absorb(&ItemOutcome::Analyzed, &[]);
    aggregates.absorb(
        &ItemOutcome::Converted(EncodeCompletion::LiveEncode {
            input_size: 1_000,
            output_size: 400,
            encode_decode: DecodeMode::Software,
        }),
        &[
            PhaseSpan {
                phase: JobPhase::Analyzing,
                duration: DurationMs(30_000),
            },
            PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(90_000),
            },
        ],
    );
    aggregates.absorb(
        &ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
            input_size: 500,
            output_size: 480,
        }),
        &[],
    );
    // A crash-recovered success counts the item but measured no bytes.
    aggregates.absorb(
        &ItemOutcome::Converted(EncodeCompletion::RecoveredAtStartup),
        &[],
    );
    aggregates.absorb(
        &ItemOutcome::NotWorthwhile {
            attempts: Vec::new(),
        },
        &[],
    );
    aggregates.absorb(&ItemOutcome::Stopped, &[]);
    aggregates.absorb(&ItemOutcome::Incomplete, &[]);
    aggregates.absorb(
        &ItemOutcome::Skipped {
            reason: TerminalSkipReason::OutputExists,
        },
        &[],
    );
    aggregates.absorb(
        &ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
        &[],
    );
    assert_eq!(
        aggregates,
        SessionAggregates {
            runs: crate::RunTotals {
                converted: 2,
                failed: 1,
                skipped: 1,
                stopped: 1,
                incomplete: 1,
                not_worthwhile: 1,
                analyzed: 1,
                remuxed: 1,
            },
            input_bytes: 1_500,
            output_bytes: 880,
            encode_duration_ms: 90_000,
        }
    );
}

#[test]
fn session_start_zeroes_the_aggregates_for_the_new_run() {
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    // Leftover totals from a previous session are display state, not history.
    state.aggregates.runs.converted = 5;
    let started = start_session(&mut state);
    assert_eq!(started.reply, SuccessReply::Accepted);
    assert_eq!(
        started.ephemeral,
        vec![
            EphemeralDelta::SessionChanged(SessionState::Running),
            EphemeralDelta::SessionAggregates(SessionAggregates::default()),
        ]
    );
    assert_eq!(state.aggregates, SessionAggregates::default());
}

#[test]
fn terminal_and_abandonment_emit_the_updated_aggregates() {
    let mut state = active_state();
    let terminal = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Terminal {
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            outcome: ItemOutcome::Failed(FailureFacts::new(FailureKind::Internal, "fixture")),
            at: UnixMillis(2_000),
            phase_spans: vec![PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(1_500),
            }],
            searches: Vec::new(),
            final_telemetry: None,
        }),
    );
    assert_eq!(terminal.reply, SuccessReply::Accepted);
    let expected = SessionAggregates {
        runs: crate::RunTotals {
            failed: 1,
            ..Default::default()
        },
        encode_duration_ms: 1_500,
        ..SessionAggregates::default()
    };
    assert_eq!(
        terminal.ephemeral.last(),
        Some(&EphemeralDelta::SessionAggregates(expected))
    );
    assert_eq!(state.aggregates, expected);
    assert_eq!(
        state.aggregates.runs,
        crate::observation::run_totals(&state.durable)
    );

    // An abandoned reservation finishes as Stopped and counts as one.
    let mut state = AppState::default();
    let _added = apply_ok(&mut state, add_command("video.mkv"));
    let _started = start_session(&mut state);
    let _reserved = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    let _stopping = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    let stopped = apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::AbandonReservation {
            disposition: crate::ReservationDisposition::Stopped,
            item_id: QueueItemId(1),
            claim_id: ClaimId(1),
            run_id: RunId(2),
            at: UnixMillis(1_000),
        }),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    let expected = SessionAggregates {
        runs: crate::RunTotals {
            stopped: 1,
            ..Default::default()
        },
        ..SessionAggregates::default()
    };
    assert_eq!(
        stopped.ephemeral,
        vec![EphemeralDelta::SessionAggregates(expected)]
    );
    assert_eq!(state.aggregates, expected);
    // An abandoned reservation never became a prepared run.
    assert!(state.durable.conversion_runs.is_empty());
}

#[test]
fn force_stop_without_a_reserved_run_still_cancels_session_work() {
    let mut state = AppState {
        session: SessionState::Running,
        ..AppState::default()
    };
    let stopped = apply_ok(&mut state, Command::Session(SessionCommand::ForceStop));
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    assert_eq!(stopped.effects, [Effect::ForceStop]);
    assert_eq!(state.session, SessionState::ForceStopping);
    let _restart = apply_rejected(&mut state, Command::Session(SessionCommand::Start));

    let finished = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(finished.reply, SuccessReply::Finished(SessionFinish::Ended));
    assert_eq!(state.session, SessionState::Idle);
}

#[test]
fn graceful_stop_before_a_run_waits_for_worker_completion() {
    let mut state = AppState {
        session: SessionState::Running,
        ..AppState::default()
    };
    let stopped = apply_ok(
        &mut state,
        Command::Session(SessionCommand::StopAfterCurrent),
    );
    assert_eq!(stopped.reply, SuccessReply::Accepted);
    assert_eq!(stopped.effects, [Effect::Drain]);
    assert_eq!(state.session, SessionState::StopAfterCurrent);
    let _restart = apply_rejected(&mut state, Command::Session(SessionCommand::Start));

    let finished = apply_ok(&mut state, Command::FinishSession);
    assert_eq!(finished.reply, SuccessReply::Finished(SessionFinish::Ended));
    assert_eq!(state.session, SessionState::Idle);
}

#[test]
fn failed_session_start_preserves_pending_work_and_allows_restart() {
    let mut state = AppState::default();
    apply_ok(&mut state, add_command("first.mkv"));
    let before = state.durable.clone();
    let failed = Command::Worker(WorkerCommand::StartFailed);
    apply_rejected(&mut state, failed.clone());
    start_session(&mut state);
    let report = apply_ok(&mut state, failed.clone());
    assert_eq!(
        report.ephemeral,
        [
            EphemeralDelta::SessionStartFailed,
            EphemeralDelta::SessionChanged(SessionState::Idle),
        ]
    );
    assert!(report.effects.is_empty());
    assert_eq!(state.durable, before);
    apply_ok(&mut state, Command::Session(SessionCommand::Start));
    let next = apply_ok(&mut state, Command::ReserveNext(Default::default()));
    assert!(matches!(next.reply, SuccessReply::Reserved(Some(_))));
    apply_rejected(&mut state, failed);
}

#[test]
fn racing_stop_closes_admission_without_a_protocol_error() {
    for stop in [SessionCommand::StopAfterCurrent, SessionCommand::ForceStop] {
        let mut state = AppState::default();
        apply_ok(&mut state, add_command("pending.mkv"));
        start_session(&mut state);
        apply_ok(&mut state, Command::Session(stop));
        let next = apply_ok(&mut state, Command::ReserveNext(Default::default()));
        assert_eq!(next.reply, SuccessReply::Reserved(None));
        assert!(next.durable.is_none());
        apply_ok(&mut state, Command::FinishSession);
        assert_eq!(state.session, SessionState::Idle);
    }
}

use crate::test_support::{apply_ok, apply_rejected};
use crate::{AppState, Command, ProjectionCommand, SuccessReply};

#[test]
fn statistics_request_replies_without_publishing_or_touching_state() {
    let mut state = AppState::default();
    let applied = apply_ok(
        &mut state,
        Command::Projection(ProjectionCommand::RequestStatistics {
            utc_offset_minutes: 60,
        }),
    );
    assert!(applied.durable.is_empty());
    assert!(applied.config.is_empty());
    assert!(applied.effects.is_empty());
    assert!(applied.ephemeral.is_empty());
    let SuccessReply::Statistics(payload) = applied.reply else {
        panic!("expected a statistics reply");
    };
    assert_eq!(payload.utc_offset_minutes, 60);
    assert_eq!(payload.converted_files, 0);
    assert_eq!(state, AppState::default());
}

#[test]
fn statistics_request_rejects_an_implausible_offset() {
    let mut state = AppState::default();
    for offset in [i32::MIN, -1_441, 1_441, i32::MAX] {
        let _applied = apply_rejected(
            &mut state,
            Command::Projection(ProjectionCommand::RequestStatistics {
                utc_offset_minutes: offset,
            }),
        );

        assert_eq!(state, AppState::default());
    }
}

#[test]
fn statistics_request_accepts_offsets_at_the_validation_boundaries() {
    let mut state = AppState::default();
    for offset in [-1_440, 0, 1_440] {
        let applied = apply_ok(
            &mut state,
            Command::Projection(ProjectionCommand::RequestStatistics {
                utc_offset_minutes: offset,
            }),
        );
        let SuccessReply::Statistics(payload) = applied.reply else {
            panic!("expected a statistics reply");
        };
        assert_eq!(payload.utc_offset_minutes, offset);
        assert_eq!(state, AppState::default());
    }
}

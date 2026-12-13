use crfty_core::{
    AnalysisResult, ClaimId, CompletionEvidence, ConversionRun, Crf, DecodeMode, DurationMs,
    ExecutionSettings, JobAction, JobPhase, JobSpec, PhaseSpan, QualityScore, RunId,
    SearchMeasurement,
};
use egui_kittest::{Harness, kittest::Queryable};

use super::*;
use crate::ui::Density;

fn converted() -> Model {
    let mut model = Model::default();
    let execution = ExecutionSettings::default();
    let run_id = RunId(1);
    let item_id = QueueItemId(1);
    let outcome = ItemOutcome::Converted(CompletionEvidence::LiveEncode {
        input_size: 8_000,
        output_size: 3_000,
        encode_decode: DecodeMode::Software,
    });
    let input = PathBuf::from("synthetic-video.mkv");
    let output_target = OutputTarget::Suffix {
        suffix: "-av1".to_owned(),
    };
    model.snapshot.durable.queue.push(QueueItem {
        id: item_id,
        input: input.clone(),
        operation: Operation::Convert,
        intent: AnalysisIntent::ReuseIfFresh,
        output_target: output_target.clone(),
        overwrite: OverwriteDecision::FollowSettings,
        state: QueueItemState::Finished(outcome.clone()),
    });
    model.snapshot.durable.conversion_runs.insert(
        run_id,
        ConversionRun {
            analysis: Some(AnalysisResult {
                profile: execution.profile.clone(),
                requested_target: execution.requested_target,
                successful_target: execution.requested_target,
                fallback_floor: execution.fallback_floor,
                fallback_step: execution.fallback_step,
                failed_attempts: Vec::new(),
                measurement: SearchMeasurement {
                    crf: Crf(31_250),
                    score: QualityScore(9_650),
                    predicted_size: 4_000,
                    predicted_percent_basis_points: 5_000,
                    predicted_duration_ms: 5_000,
                    from_cache: false,
                },
            }),
            spec: JobSpec {
                slot: crfty_core::ExecutionSlotId::LOCAL,
                item_id,
                claim_id: ClaimId(1),
                run_id,
                input,
                source: None,
                operation: Operation::Convert,
                intent: AnalysisIntent::ReuseIfFresh,
                output_target,
                execution,
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            },
            search_assessment: None,
            output_content_key: None,
            outcome: Some(outcome),
            started_at: None,
            finished_at: None,
            phase_spans: vec![PhaseSpan {
                phase: JobPhase::Encoding,
                duration: DurationMs(2_000),
            }],
        },
    );
    model
}

#[test]
fn queue_inspects_prediction_and_measurement_only_for_the_completed_attempt()
-> Result<(), &'static str> {
    let predicted =
        "Predicted output 4.0 KB · Predicted encode time 0:05 · CRF 31.25 · Search VMAF 96.50";
    let measured = "Measured output 3.0 KB · Measured encode time 0:02";
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        for density in [Density::Standard, Density::Compact] {
            let mut actions = Actions::default();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780.0, 520.0))
                .build_ui_state(
                    |ui, (view, model): &mut (QueueView, Model)| view.show(ui, model, &mut actions),
                    (QueueView::default(), converted()),
                );
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            harness.run();
            harness
                .get_by_role_and_label(egui::Role::Row, "synthetic-video.mkv, Convert, Converted")
                .click();
            harness.run();
            for label in [predicted, measured, "Edit and retry…"] {
                let rect = harness.get_by_label(label).rect();
                assert!(rect.left() >= 0.0 && rect.right() <= 780.0);
                assert!(rect.top() >= 0.0 && rect.bottom() <= 520.0);
            }

            let (_, model) = harness.state_mut();
            let item = model
                .snapshot
                .durable
                .queue
                .first_mut()
                .ok_or("missing item")?;
            item.state = QueueItemState::Queued;
            harness.run();
            harness.get_by_role_and_label(egui::Role::Row, "synthetic-video.mkv, Convert, Pending");
            assert!(harness.query_by_label(predicted).is_none());
            assert!(harness.query_by_label(measured).is_none());
        }
    }
    Ok(())
}

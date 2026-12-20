use crfty_core::{
    AnalysisResult, ClaimId, ConversionRun, Crf, DecodeMode, DurationMs, EncodeCompletion,
    ExecutionSettings, FinishedRun, JobAction, JobPhase, JobSpec, PhaseSpan, QualityScore, RunId,
    RunStage, SearchMeasurement, UnixMillis,
};
use egui_kittest::{Harness, kittest::Queryable};

use super::*;
use crate::ui::Density;

fn converted() -> Model {
    let mut model = Model::default();
    let execution = ExecutionSettings::default();
    let run_id = RunId(1);
    let item_id = QueueItemId(1);
    let outcome = ItemOutcome::Converted(EncodeCompletion::LiveEncode {
        input_size: 8_000,
        output_size: 3_000,
        encode_decode: DecodeMode::Software,
    });
    let input = PathBuf::from("synthetic-video.mkv");
    let output_target = OutputTarget::Suffix {
        suffix: "-av1".to_owned(),
    };
    model.read.snapshot.durable.queue.push(QueueItem {
        id: item_id,
        last_run: Some(run_id),
        input: input.clone(),
        parameters: crfty_core::JobParameters {
            operation: Operation::Convert,
            intent: AnalysisIntent::ReuseIfFresh,
            output_target: output_target.clone(),
            overwrite: OverwriteDecision::FollowSettings,
        },
        state: QueueItemState::Finished(outcome.clone()),
    });
    model.read.snapshot.durable.conversion_runs.insert(
        run_id,
        ConversionRun {
            analysis: Some(AnalysisResult {
                profile: execution.profile.clone(),
                fallback: execution.fallback,
                successful_target: execution.fallback.requested(),

                failed_attempts: Vec::new(),
                measurement: SearchMeasurement {
                    crf: Crf(31_250),
                    score: QualityScore(9_650),
                    predicted_size: 4_000,
                    predicted_percent_basis_points: 5_000,
                    predicted_duration_ms: 5_000,
                    background_cores: None,
                    from_cache: false,
                },
            }),
            spec: JobSpec {
                slot: crfty_core::ExecutionSlotId::LOCAL,
                remote_platform: None,
                background_cores: None,
                item_id,
                claim_id: ClaimId(1),
                run_id,
                input,
                source: None,
                parameters: crfty_core::JobParameters {
                    operation: Operation::Convert,
                    intent: AnalysisIntent::ReuseIfFresh,
                    output_target,
                    overwrite: crfty_core::OverwriteDecision::FollowSettings,
                },
                execution,
                action: JobAction::Encode {
                    selected_analysis: None,
                },
            },
            stage: RunStage::Finished(FinishedRun {
                outcome,
                started_at: None,
                finished_at: UnixMillis(2_000),
                phase_spans: vec![PhaseSpan {
                    phase: JobPhase::Encoding,
                    duration: DurationMs(2_000),
                }],
            }),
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
                    |ui, (view, model): &mut (QueueView, Model)| {
                        let summary = view.summary(model);
                        view.show(ui, model, &summary, &mut actions, false);
                    },
                    (QueueView::default(), converted()),
                );
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            harness.run();
            harness
                .get_by_role_and_label(
                    egui::Role::Row,
                    "synthetic-video.mkv, Convert, Converted, Suffix -av1",
                )
                .click();
            harness.run();
            for label in [predicted, measured, "Edit and retry…"] {
                let rect = harness.get_by_label(label).rect();
                assert!(rect.left() >= 0.0 && rect.right() <= 780.0);
                assert!(rect.top() >= 0.0 && rect.bottom() <= 520.0);
            }

            let (_, model) = harness.state_mut();
            let item = model
                .read
                .snapshot
                .durable
                .queue
                .first_mut()
                .ok_or("missing item")?;
            item.state = QueueItemState::Queued;
            harness.run();
            harness.get_by_role_and_label(
                egui::Role::Row,
                "synthetic-video.mkv, Convert, Pending, Suffix -av1",
            );
            assert!(harness.query_by_label(predicted).is_none());
            assert!(harness.query_by_label(measured).is_none());
        }
    }
    Ok(())
}

#[test]
fn queue_offers_cancellation_for_an_assigned_run_and_dismisses_a_stale_confirmation()
-> Result<(), &'static str> {
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        for density in [Density::Standard, Density::Compact] {
            let run_id = RunId(1);
            let mut model = converted();
            model.read.session = SessionState::Running;
            let assigned = model
                .read
                .snapshot
                .durable
                .queue
                .first_mut()
                .ok_or("missing item")?;
            assigned.state = QueueItemState::Running {
                claim_id: ClaimId(1),
                run_id,
            };
            let mut unassigned = assigned.clone();
            unassigned.id = QueueItemId(2);
            unassigned.input = PathBuf::from("unassigned.mkv");
            unassigned.state = QueueItemState::Reserved {
                pending_index: 0,
                claim_id: ClaimId(3),
                run_id: RunId(4),
            };
            model.read.snapshot.durable.queue.push(unassigned);
            let run = model
                .read
                .snapshot
                .durable
                .conversion_runs
                .get_mut(&run_id)
                .ok_or("missing run")?;
            let RunStage::Finished(finished) = std::mem::replace(
                &mut run.stage,
                RunStage::Running {
                    started_at: UnixMillis(1_000),
                },
            ) else {
                return Err("missing outcome");
            };
            let outcome = finished.outcome.clone();
            let mut view = QueueView::default();
            view.table.selection.set([1]);
            let mut actions = Actions::default();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780.0, 520.0))
                .build_ui_state(
                    |ui, (view, model): &mut (QueueView, Model)| {
                        let summary = view.summary(model);
                        view.show(ui, model, &summary, &mut actions, false);
                    },
                    (view, model),
                );
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            let layouts = [
                (780.0, 520.0, 1.0),
                (1280.0, 720.0, 1.0),
                (1920.0, 1080.0, 1.0),
                (3440.0, 1440.0, 1.0),
                (3840.0, 2160.0, 1.0),
                (1920.0, 1080.0, 2.0),
            ];
            for (width, height, scale) in layouts.into_iter().chain(layouts.into_iter().rev()) {
                harness
                    .set_pixels_per_point(scale)
                    .set_size(egui::vec2(width, height));
                harness.run_steps(3);
                for label in ["Cancel this file…", super::DRAIN_LABEL] {
                    let rect = harness.get_by_label(label).rect();
                    assert!(
                        rect.left() >= 0.0 && rect.right() <= width,
                        "{label} {rect:?}"
                    );
                    assert!(
                        rect.top() >= 0.0 && rect.bottom() <= height,
                        "{label} {rect:?}"
                    );
                }
            }

            harness.state_mut().0.table.selection.set([2]);
            harness.run_steps(3);
            assert!(harness.query_by_label("Cancel this file…").is_none());

            let (view, model) = harness.state_mut();
            view.table.selection.set([1]);
            view.confirm = Some(QueueCommandConfirmation::CancelRun(run_id));
            model.read.session = SessionState::StopAfterCurrent;
            harness.run_steps(3);
            harness.get_by_label("Cancel this file?");

            let (_, model) = harness.state_mut();
            let run = model
                .read
                .snapshot
                .durable
                .conversion_runs
                .get_mut(&run_id)
                .ok_or("missing run")?;
            run.stage = RunStage::Finished(finished);
            let item = model
                .read
                .snapshot
                .durable
                .queue
                .first_mut()
                .ok_or("missing item")?;
            item.state = QueueItemState::Finished(outcome);
            harness.run_steps(3);
            assert!(harness.query_by_label("Cancel this file?").is_none());
            assert!(harness.query_by_label("Cancel this file…").is_none());
        }
    }
    Ok(())
}

#[test]
fn review_tracks_only_pending_replacements_and_preserves_queue_selection()
-> Result<(), &'static str> {
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        for density in [Density::Standard, Density::Compact] {
            let mut model = Model::default();
            model.read.snapshot.durable.queue = (1..=5)
                .map(|id| QueueItem {
                    id: QueueItemId(id),
                    last_run: None,
                    input: PathBuf::from(format!("batch/synthetic-{id}.mkv")),
                    parameters: JobParameters {
                        operation: if id == 2 {
                            Operation::Analyze
                        } else {
                            Operation::Convert
                        },
                        intent: AnalysisIntent::ReuseIfFresh,
                        output_target: if id == 3 {
                            OutputTarget::Suffix {
                                suffix: "-av1".to_owned(),
                            }
                        } else {
                            OutputTarget::Replace
                        },
                        overwrite: OverwriteDecision::FollowSettings,
                    },
                    state: if id == 1 {
                        QueueItemState::Finished(ItemOutcome::Incomplete)
                    } else {
                        QueueItemState::Queued
                    },
                })
                .collect();
            let mut view = QueueView::default();
            view.table.selection.set([2]);
            let mut actions = Actions::default();
            let mut harness = Harness::builder()
                .with_size(egui::vec2(780.0, 520.0))
                .build_ui_state(
                    |ui, (view, model): &mut (QueueView, Model)| {
                        let summary = view.summary(model);
                        view.show(ui, model, &summary, &mut actions, false);
                    },
                    (view, model),
                );
            harness.ctx.set_theme(theme);
            density.apply(&harness.ctx);
            harness.run();
            for label in [
                "2 pending conversions replace original files.",
                "Review files",
                "Start queue",
            ] {
                let rect = harness.get_by_label(label).rect();
                assert!(rect.left() >= 0.0 && rect.right() <= 780.0);
                assert!(rect.top() >= 0.0 && rect.bottom() <= 520.0);
            }
            harness.get_by_label("Review files").click();
            harness.run_steps(4);
            harness.key_press(egui::Key::End);
            harness.run_steps(2);
            assert_eq!(
                harness
                    .state()
                    .0
                    .review
                    .as_ref()
                    .and_then(|table| table.selection.cursor()),
                Some(5)
            );
            harness
                .get_by_role_and_label(egui::Role::Row, "batch/synthetic-4.mkv")
                .click();
            harness.run_steps(4);
            harness.get_by_role_and_label(egui::Role::Row, "batch/synthetic-5.mkv");
            assert_eq!(harness.state().0.table.selection.cursor(), Some(2));
            let queue = &mut harness.state_mut().1.read.snapshot.durable.queue;
            queue.pop();
            harness.run_steps(3);
            assert!(harness.query_by_label("batch/synthetic-5.mkv").is_none());
            harness.key_press(egui::Key::Escape);
            harness.run_steps(3);
            assert!(harness.state().0.review.is_none());
            harness.get_by_label("1 pending conversion replaces the original file.");
            let item = harness
                .state_mut()
                .1
                .read
                .snapshot
                .durable
                .queue
                .last_mut()
                .ok_or("missing replacement")?;
            item.parameters.operation = Operation::Analyze;
            harness.run();
            assert!(harness.query_by_label("Review files").is_none());

            let queue = &mut harness.state_mut().1.read.snapshot.durable.queue;
            queue.rotate_left(1);
            queue.last_mut().ok_or("missing finished job")?.state = QueueItemState::Queued;
            harness.run();
            harness.get_by_label("Review files").click();
            harness.run_steps(3);
            harness.get_by_role_and_label(egui::Role::Row, "batch/synthetic-1.mkv");
            let item = harness
                .state_mut()
                .1
                .read
                .snapshot
                .durable
                .queue
                .last_mut()
                .ok_or("missing retry")?;
            item.parameters.output_target = OutputTarget::Suffix {
                suffix: "-av1".to_owned(),
            };
            harness.run_steps(3);
            assert!(harness.query_by_label("Review files").is_none());
            assert!(harness.query_by_label("Pending replacements").is_none());
        }
    }
    Ok(())
}

#[test]
fn retry_conflict_selects_the_existing_job() -> Result<(), &'static str> {
    let mut model = converted();
    let queue = &mut model.read.snapshot.durable.queue;
    let mut pending = queue.first().ok_or("missing finished item")?.clone();
    pending.id = QueueItemId(2);
    pending.state = QueueItemState::Queued;
    queue.push(pending);
    let mut view = QueueView::default();
    view.table.selection.set([1]);
    let mut actions = Actions::default();
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(
            |ui, (view, model): &mut (QueueView, Model)| {
                let summary = view.summary(model);
                view.show(ui, model, &summary, &mut actions, false);
            },
            (view, model),
        );
    harness.run();
    assert!(harness.query_by_label("Edit and retry…").is_none());
    harness.get_by_label("Show existing job").click();
    harness.run();
    assert_eq!(harness.state().0.table.selection.cursor(), Some(2));
    Ok(())
}

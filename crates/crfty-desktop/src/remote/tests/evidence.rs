use crfty_core::{
    AnalysisActivity, AnalysisRowStatus, ApplicableLevel, ContentKey, ConversionSummary,
    HistoricalLevel, MeasuredSizes, MediaContainer, Observation, ObservedOutcome, RemuxCompletion,
    RemuxEvidence, RemuxMeasurement, RowEligibility, RunId, SourceFacts, UnixMillis, VideoCodec,
    VideoMeta,
};
use crfty_network::wire::{AnalysisPage, HistoryEntry, HistoryPage, ScanFailure};

use super::*;

fn remuxed() -> Result<(Window, AnalysisPage), String> {
    let mut client = controller()?;
    let sizes = MeasuredSizes {
        input: 8_000_000,
        output: 7_900_000,
    };
    let media = VideoMeta {
        codec: VideoCodec::Av1,
        container: MediaContainer::Other("mp4".into()),
        width: 1920,
        height: 1080,
        rotation_degrees: 90,
        duration_ms: 180_000,
        size_bytes: sizes.input,
        audio: vec![],
        subtitle_count: 0,
    };
    let mut analysis = analysis_page("host-1");
    analysis.activity = AnalysisActivity::Ready;
    let row = analysis.rows.first_mut().ok_or("missing file")?;
    row.display_name.text = "portrait.mp4".into();
    row.display_path.text = "Films/portrait.mp4".into();
    row.metadata = Some(media.clone());
    row.standing = Ok(Some(Box::new(AnalysisRowStatus {
        applicable: ApplicableLevel::Converted {
            summary: ConversionSummary::Remuxed {
                input_size: Some(sizes.input),
                output_size: Some(sizes.output),
                decided_at: UnixMillis(1000),
                source_run: RunId(2),
            },
        },
        historical: HistoricalLevel::Converted,
        analyze: RowEligibility::Eligible,
        convert: RowEligibility::Skip {
            reason: crfty_core::PolicySkipReason::ProbableDuplicate {
                source_run: RunId(2),
            },
        },
    })));

    let state = QueueItemState::Finished(ItemOutcome::Remuxed(RemuxCompletion::LiveRemux {
        input_size: sizes.input,
        output_size: sizes.output,
    }));
    let mut durable = queue(&[(12, &row.display_name.text, state)]);
    durable
        .queue
        .first_mut()
        .ok_or("missing job")?
        .parameters
        .operation = Operation::Convert;
    client.page = served(&durable, &SessionState::Idle);

    let mut observation = crate::history::tests::observation(
        2,
        1000,
        ObservedOutcome::Remuxed {
            remux: RemuxEvidence {
                measurement: RemuxMeasurement::Live { sizes },
                output_content_key: None,
            },
        },
    );
    let Observation::Native(native) = &mut observation else {
        return Err("missing native observation".into());
    };
    native.source = Some(SourceFacts::from_media(ContentKey("input".into()), &media));
    client.workspace.history.receive(HistoryPage {
        entries: vec![HistoryEntry {
            seq: 3,
            name: Some(row.display_name.text.clone()),
            observation,
        }],
        matched: 1,
        revision: 1,
        next: None,
    });
    client.workspace.analysis.receive(Some(analysis.clone()));
    let window = Window::new(&egui::Context::default(), client, "home".into(), false);
    Ok((window, analysis))
}

#[test]
fn remux_is_identifiable_across_queue_analysis_and_history() -> Result<(), String> {
    let (window, mut analysis) = remuxed()?;
    let mut harness = Harness::builder()
        .with_size(egui::vec2(780., 520.))
        .build_ui_state(|ui, window: &mut Window| window.render(ui), window);
    harness.get_by_role_and_label(egui::Role::Row, "portrait.mp4, Convert, Remuxed");
    let output = "Measured output 7.9 MB";
    let measurements = ["1080 × 1920 · AV1 · Duration 3:00", output];
    for (key, table, row) in [
        (
            egui::Key::Num2,
            "Analysis files",
            "Films/portrait.mp4, Remuxed, 7.9 MB, 100.0 KB saved",
        ),
        (
            egui::Key::Num3,
            "Conversion history",
            "portrait.mp4, Remuxed",
        ),
    ] {
        harness.key_press_modifiers(egui::Modifiers::COMMAND, key);
        harness.run_steps(3);
        harness.get_by_role_and_label(egui::Role::Row, row);
        harness
            .get_by_role_and_label(egui::Role::Table, table)
            .focus();
        harness.run_steps(3);
        harness.key_press(egui::Key::Home);
        harness.run_steps(4);
        crate::ui::check_controls(&mut harness, &measurements);
        assert!(
            harness
                .get_by_role_and_label(egui::Role::Table, table)
                .is_focused()
        );
    }
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::Num2);
    harness.run_steps(3);
    harness.get_by_label(output);

    analysis.rows.first_mut().ok_or("missing row")?.standing = Err(ScanFailure::Missing);
    harness
        .state_mut()
        .controller
        .workspace
        .analysis
        .receive(Some(analysis));
    harness.run_steps(3);
    harness.get_by_label("File is missing");
    harness.get_by_label("Previous metadata shown. Scan again to refresh.");
    assert!(harness.query_by_label(output).is_none());
    Ok(())
}

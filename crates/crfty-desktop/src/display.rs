use crfty_core::{
    AnalysisIntent, CRF_FIXED_SCALE, Crf, DurationMs, JobPhase, ObservedOutcome, Operation,
    OutputTarget, QualityMetric, SearchPrediction, SkipKind, TerminalSkipReason, VideoCodec,
    queue_projection::{AddSummary, Status},
};
use eframe::egui;

use crate::ui::Palette;

pub(crate) const MISSING: &str = "—";

pub(crate) fn crf(value: Crf) -> String {
    format!("{:.2}", f64::from(value.0) / f64::from(CRF_FIXED_SCALE))
}

/// Queue, History and Statistics name an item's state the same way.
pub(crate) const fn outcome(status: Status) -> &'static str {
    match status {
        Status::Queued => "Pending",
        Status::Active => "Running",
        Status::Analyzed => "Analyzed",
        Status::Converted => "Converted",
        Status::Remuxed => "Remuxed",
        Status::NotWorthwhile => "Not worthwhile",
        Status::Stopped => "Stopped",
        Status::Incomplete => "Interrupted",
        Status::Skipped => "Skipped",
        Status::Failed => "Failed",
    }
}

/// Activity colour is reserved for work in progress; finished work uses the
/// success, warning and failure roles from the design guide.
pub(crate) const fn outcome_color(status: Status, colors: &Palette) -> egui::Color32 {
    match status {
        Status::Active => colors.active,
        Status::Analyzed | Status::Converted | Status::Remuxed => colors.success,
        Status::Queued | Status::NotWorthwhile | Status::Skipped => colors.muted,
        Status::Stopped | Status::Incomplete => colors.warning,
        Status::Failed => colors.danger,
    }
}

pub(crate) fn bytes(value: u64) -> String {
    format_bytes(u128::from(value))
}

fn format_bytes(value: u128) -> String {
    let size = value as f64;
    if value >= 1_000_000_000_000 {
        format!("{:.2} TB", size / 1e12)
    } else if value >= 1_000_000_000 {
        format!("{:.2} GB", size / 1e9)
    } else if value >= 1_000_000 {
        format!("{:.1} MB", size / 1e6)
    } else if value >= 1_000 {
        format!("{:.1} KB", size / 1e3)
    } else {
        format!("{value} B")
    }
}

pub(crate) fn signed_bytes(value: impl Into<i128>) -> String {
    let value = value.into();
    let amount = format_bytes(value.unsigned_abs());
    if value < 0 {
        format!("−{amount}")
    } else {
        amount
    }
}

pub(crate) fn opt_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| MISSING.to_owned(), bytes)
}

pub(crate) fn duration(milliseconds: u64) -> String {
    let seconds = milliseconds / 1_000;
    match (seconds / 3_600, seconds / 60 % 60, seconds % 60) {
        (0, minutes, seconds) => format!("{minutes}:{seconds:02}"),
        (hours, minutes, seconds) => format!("{hours}:{minutes:02}:{seconds:02}"),
    }
}

pub(crate) fn show_video_facts(
    ui: &mut egui::Ui,
    dimensions: Option<(u32, u32)>,
    video_codec: Option<&VideoCodec>,
    duration_ms: Option<u64>,
) {
    let mut fields = Vec::new();
    if let Some((width, height)) = dimensions {
        fields.push(format!("{width} × {height}"));
    }
    if let Some(video_codec) = video_codec {
        fields.push(codec(video_codec));
    }
    if let Some(time) = duration_ms {
        fields.push(format!("Duration {}", duration(time)));
    }
    if !fields.is_empty() {
        ui.label(fields.join(" · "));
    }
}

pub(crate) fn show_prediction(ui: &mut egui::Ui, prediction: &SearchPrediction) {
    let metric = match prediction.metric {
        QualityMetric::Vmaf => "Search VMAF",
    };
    let size = bytes(prediction.predicted_size);
    let time = prediction
        .predicted_duration_ms
        .map_or_else(|| "—".to_owned(), duration);
    let crf = crf(prediction.crf);
    let score = prediction.metric.normalize(prediction.score);
    let line = format!(
        "Predicted output {size} · Predicted encode time {time} · CRF {crf} · {metric} {score:.2}"
    );
    let font = egui::TextStyle::Body.resolve(ui.style());
    let galley = ui
        .painter()
        .layout_no_wrap(line, font, ui.visuals().text_color());
    if galley.size().x <= ui.available_size_before_wrap().x {
        ui.label(galley);
        return;
    }
    egui::Grid::new("prediction").show(ui, |ui| {
        for (label, value) in [
            ("Predicted output", size),
            ("Predicted encode time", time),
            ("CRF", crf),
            (metric, format!("{score:.2}")),
        ] {
            ui.colored_label(crate::ui::palette(ui).muted, label);
            ui.label(value);
            ui.end_row();
        }
    });
}

pub(crate) fn show_native_run_evidence(ui: &mut egui::Ui, outcome: &ObservedOutcome) {
    match outcome {
        ObservedOutcome::Analyzed { search } => {
            show_prediction(ui, &SearchPrediction::from_result(&search.analysis));
        }
        ObservedOutcome::Converted { search, encode } => {
            show_prediction(ui, &SearchPrediction::from_result(&search.analysis));
            show_measurements(
                ui,
                encode.measurement.sizes().map(|sizes| sizes.output),
                encode.duration,
            );
        }
        ObservedOutcome::Remuxed { remux } => {
            show_measurements(
                ui,
                remux.measurement.sizes().map(|sizes| sizes.output),
                None,
            );
        }
        _ => {}
    }
}

pub(crate) fn show_measurements(
    ui: &mut egui::Ui,
    output_bytes: Option<u64>,
    encode_time: Option<DurationMs>,
) {
    let text = match (output_bytes, encode_time) {
        (Some(size), Some(time)) => {
            format!(
                "Measured output {} · Measured encode time {}",
                bytes(size),
                duration(time.0)
            )
        }
        (Some(size), None) => format!("Measured output {}", bytes(size)),
        (None, Some(time)) => format!("Measured encode time {}", duration(time.0)),
        (None, None) => return,
    };
    ui.strong(text);
}

pub(crate) fn codec(codec: &VideoCodec) -> String {
    match codec {
        VideoCodec::H264 => "H.264".to_owned(),
        VideoCodec::Hevc => "HEVC".to_owned(),
        VideoCodec::Av1 => "AV1".to_owned(),
        VideoCodec::Vp9 => "VP9".to_owned(),
        VideoCodec::Other(value) => value.clone(),
    }
}

pub(crate) fn operation(value: Operation) -> &'static str {
    match value {
        Operation::Analyze => "Analyze",
        Operation::Convert => "Convert",
    }
}

pub(crate) fn operation_menu(ui: &mut egui::Ui, value: &mut Operation) {
    egui::ComboBox::new("operation", "Operation")
        .selected_text(operation(*value))
        .show_ui(ui, |ui| {
            for choice in [Operation::Convert, Operation::Analyze] {
                ui.selectable_value(value, choice, operation(choice));
            }
        });
}

pub(crate) fn intent_menu(ui: &mut egui::Ui, value: &mut AnalysisIntent) {
    egui::ComboBox::new("intent", "Analysis results")
        .selected_text(intent(*value))
        .show_ui(ui, |ui| {
            for choice in [AnalysisIntent::ReuseIfFresh, AnalysisIntent::Refresh] {
                ui.selectable_value(value, choice, intent(choice));
            }
        });
}

fn intent(value: AnalysisIntent) -> &'static str {
    match value {
        AnalysisIntent::ReuseIfFresh => "Reuse eligible results",
        AnalysisIntent::Refresh => "Search again",
    }
}

pub(crate) fn output(value: &OutputTarget) -> String {
    match value {
        OutputTarget::Replace => "Replace original".to_owned(),
        OutputTarget::Suffix { suffix } => format!("Suffix {suffix}"),
        OutputTarget::SeparateFolder { directory, .. } => directory.display().to_string(),
    }
}

pub(crate) fn phase(value: JobPhase) -> &'static str {
    match value {
        JobPhase::Preparing => "Preparing",
        JobPhase::Analyzing => "Searching quality",
        JobPhase::Encoding => "Encoding",
        JobPhase::Receiving => "Receiving output",
        JobPhase::Remuxing => "Remuxing",
        JobPhase::Verifying => "Verifying output",
        JobPhase::Finalizing => "Finalizing",
    }
}

pub(crate) fn terminal_skip_reason(reason: &TerminalSkipReason) -> &'static str {
    match reason {
        TerminalSkipReason::Policy(reason) => skip_kind(reason.into()),
        TerminalSkipReason::OutputExists => "Output already exists",
    }
}

pub(crate) const fn skip_kind(kind: SkipKind) -> &'static str {
    match kind {
        SkipKind::LowResolution => "Resolution below threshold",
        SkipKind::AlreadyAv1Matroska => "Already AV1 in Matroska",
        SkipKind::AlreadyConverted => "Already converted",
        SkipKind::NotWorthwhile => "Previous search found no worthwhile result",
        SkipKind::ProbableDuplicate => "Matching content was already processed",
        SkipKind::AlreadyQueued => "Already queued",
        SkipKind::PathNotPersistable => "Path cannot be stored",
        SkipKind::Folder => "Folder",
        SkipKind::DuplicateIdentity => "Duplicate file",
        SkipKind::ScanFailed => "Scan failed",
    }
}

/// The words for every queue-add result, local or on a server.
pub(crate) struct AddReport {
    /// Nothing was added, or a skip needs the person to act. Routine skips,
    /// such as files already converted or queued, do not.
    pub(crate) attention: bool,
    pub(crate) text: String,
}

pub(crate) fn add_report(summary: &AddSummary) -> AddReport {
    use std::fmt::Write as _;
    let mut text = format!("Added {} to the queue", summary.added);
    for (kind, count) in &summary.skipped {
        let _ = write!(text, "\n{count} skipped · {}", skip_kind(*kind));
    }
    if summary.unavailable > 0 {
        let _ = write!(text, "\n{} skipped · Unavailable", summary.unavailable);
    }
    AddReport {
        attention: summary.added == 0
            || summary.unavailable > 0
            || summary.skipped.iter().any(|(kind, _)| {
                matches!(kind, SkipKind::PathNotPersistable | SkipKind::ScanFailed)
            }),
        text,
    }
}

pub(crate) fn status(ui: &mut egui::Ui, message: &str, error: bool) {
    if error {
        ui.colored_label(ui.visuals().error_fg_color, message);
    } else {
        ui.label(message);
    }
}

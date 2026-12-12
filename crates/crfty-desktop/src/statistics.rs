use crfty_core::StatisticsPayload;
use eframe::egui;
use egui_plot::{Bar, BarChart, Line, Plot};

use crate::{
    app::{Actions, Completion, View},
    display::{bytes, codec, duration, signed_bytes},
    runtime::Model,
};

pub(crate) struct Statistics {
    native: Box<StatisticsPayload>,
    imported: Option<Box<StatisticsPayload>>,
}

#[derive(Default)]
pub(crate) struct StatisticsView {
    requested_revision: Option<u64>,
}

impl StatisticsView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        if actions.can_control() && self.requested_revision != Some(model.history_revision) {
            self.request(ui, model, actions);
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    actions.can_control(),
                    egui::Button::new("Refresh statistics"),
                )
                .clicked()
            {
                self.request(ui, model, actions);
            }
        });

        let Some(statistics) = &model.statistics else {
            ui.label("Statistics appear after History contains reportable results.");
            return;
        };
        egui::ScrollArea::vertical()
            .id_salt("statistics")
            .show(ui, |ui| {
                ui.heading("Native conversion results");
                ui.push_id("native", |ui| show_results(ui, &statistics.native, false));
                if let Some(imported) = &statistics.imported {
                    ui.separator();
                    ui.heading("Imported V2 History");
                    ui.push_id("imported", |ui| show_results(ui, imported, true));
                }
            });
    }

    fn request(&mut self, ui: &egui::Ui, model: &Model, actions: &mut Actions) {
        let utc_offset_minutes = jiff::ZonedDateTime::now().offset().seconds() / 60;
        if actions.command(
            ui.ctx(),
            View::Statistics,
            "read statistics",
            move |sender| {
                Ok(Completion::Statistics(Statistics {
                    native: sender.read_statistics(utc_offset_minutes)?,
                    imported: sender.read_imported_statistics(utc_offset_minutes)?,
                }))
            },
        ) {
            self.requested_revision = Some(model.history_revision);
        }
    }
}

fn show_results(ui: &mut egui::Ui, statistics: &StatisticsPayload, imported: bool) {
    egui::Grid::new("statistics-totals")
        .striped(true)
        .show(ui, |ui| {
            metric(ui, "Converted", statistics.converted_files);
            if imported {
                metric(ui, "Analyzed", statistics.imported_analyzed);
            } else {
                metric(ui, "Remuxed", statistics.remuxed_files);
                metric(
                    ui,
                    "Remux size reduction",
                    signed_bytes(statistics.remux_reduction_bytes),
                );
            }
            metric(ui, "Not worthwhile", statistics.not_worthwhile_files);
            metric(ui, "Converted input", bytes(statistics.total_input_bytes));
            metric(ui, "Converted output", bytes(statistics.total_output_bytes));
            metric(
                ui,
                "Conversion size reduction",
                signed_bytes(statistics.total_reduction_bytes),
            );
            metric(ui, "Processing time", duration(statistics.total_time_ms));
            if let Some(rate) = statistics.gigabytes_per_hour {
                metric(ui, "Throughput", format!("{rate:.2} GB/h"));
            }
            if let Some(spread) = &statistics.reduction_percent {
                metric(
                    ui,
                    "Size reduction",
                    format!(
                        "{:.1}% average · {:.1}% to {:.1}%",
                        spread.average, spread.minimum, spread.maximum
                    ),
                );
            }
            if let Some(spread) = &statistics.crf {
                metric(
                    ui,
                    "CRF",
                    format!(
                        "{:.2} average · {:.2} to {:.2}",
                        spread.average, spread.minimum, spread.maximum
                    ),
                );
            }
            for quality in &statistics.quality {
                let spread = &quality.spread;
                metric(
                    ui,
                    format!("{:?}", quality.metric),
                    format!(
                        "{:.2} average · {:.2} to {:.2}",
                        spread.average, spread.minimum, spread.maximum
                    ),
                );
            }
        });
    ui.separator();
    if !imported {
        let runs = &statistics.runs;
        ui.label(format!("Recorded runs · {} analyzed · {} converted · {} remuxed · {} not worthwhile · {} skipped · {} stopped · {} interrupted · {} failed", runs.analyzed, runs.converted, runs.remuxed, runs.not_worthwhile, runs.skipped, runs.stopped, runs.incomplete, runs.failed));
    }
    if statistics.sized_converted_files > 0 {
        charts(ui, statistics);
    }
    if !statistics.codecs.is_empty() {
        ui.heading("Source codecs");
        for entry in &statistics.codecs {
            ui.label(format!("{} · {}", codec(&entry.codec), entry.count));
        }
    }
}

fn metric(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>, value: impl std::fmt::Display) {
    ui.label(label);
    ui.strong(value.to_string());
    ui.end_row();
}

fn charts(ui: &mut egui::Ui, statistics: &StatisticsPayload) {
    let orange = egui::Color32::from_rgb(229, 117, 57);
    if !statistics.cumulative_reduction.is_empty() {
        ui.heading("Cumulative size reduction");
        let points: Vec<_> = statistics
            .cumulative_reduction
            .iter()
            .map(|point| {
                [
                    point.epoch_day as f64,
                    point.cumulative_reduction_bytes as f64 / 1e9,
                ]
            })
            .collect();
        Plot::new("cumulative-size")
            .height(200.0)
            .y_axis_label("GB")
            .x_axis_formatter(|mark, _| {
                let days = mark.value.round() as i64;
                days.checked_mul(86_400)
                    .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
                    .map_or_else(String::new, |time| {
                        time.to_zoned_datetime(jiff::tz::TimeZone::UTC)
                            .date()
                            .to_string()
                    })
            })
            .show(ui, |plot| {
                plot.line(
                    Line::new("Cumulative reduction", points)
                        .color(orange)
                        .fill(0.0),
                )
            });
    }
    ui.heading("Output size reduction distribution");
    ui.label(format!(
        "{} conversions produced larger files.",
        statistics.grew_count
    ));
    let bars: Vec<_> = statistics
        .reduction_bins
        .iter()
        .enumerate()
        .map(|(index, count)| Bar::new(index as f64 * 10.0 + 5.0, f64::from(*count)).width(9.0))
        .collect();
    Plot::new("size-distribution")
        .height(150.0)
        .x_axis_label("Reduction (%)")
        .y_axis_label("Conversions")
        .include_y(0.0)
        .show(ui, |plot| {
            plot.bar_chart(BarChart::new("Conversions", bars).color(orange))
        });
    ui.collapsing("Read distribution values", |ui| {
        for (index, count) in statistics.reduction_bins.iter().enumerate() {
            ui.label(format!("{}–{}% · {count}", index * 10, (index + 1) * 10));
        }
    });
}

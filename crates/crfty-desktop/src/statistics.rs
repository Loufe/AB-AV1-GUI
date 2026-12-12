use crfty_core::StatisticsPayload;
use eframe::egui;
use egui_plot::{Bar, BarChart, HoverPosition, Line, Plot};

use crate::{
    app::{Actions, Completion, View},
    display::{MISSING, bytes, codec, duration, signed_bytes},
    runtime::Model,
    ui::{palette, tool},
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
        ui.horizontal_wrapped(|ui| {
            ui.heading("Statistics");
            if tool(
                ui,
                fastframe_ui::Icon::RefreshCw,
                "Refresh statistics",
                "Refresh statistics from History",
                actions.can_control(),
                false,
            )
            .clicked()
            {
                self.request(ui, model, actions);
            }
        });
        let Some(statistics) = &model.statistics else {
            ui.label("Waiting for results from History…");
            return;
        };
        egui::ScrollArea::vertical()
            .id_salt("statistics")
            .show(ui, |ui| {
                if statistics.imported.is_none()
                    && statistics.native.runs == crfty_core::RunTotals::default()
                    && statistics.native.converted_files == 0
                    && statistics.native.remuxed_files == 0
                    && statistics.native.not_worthwhile_files == 0
                {
                    crate::ui::empty(
                        ui,
                        fastframe_ui::Icon::Inbox,
                        "No conversions yet",
                        "Run a conversion to compare file sizes and see trends over time.",
                    );
                    return;
                }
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
    let runs = &statistics.runs;
    if statistics.converted_files > 0 {
        summary(ui, statistics);
        if statistics.sized_converted_files > 0 {
            charts(ui, statistics);
        }
    }
    if !imported {
        ui.separator();
        ui.strong("Recorded runs · Native");
        ui.horizontal_wrapped(|ui| {
            for (name, count) in [
                ("Analyzed", runs.analyzed),
                ("Converted", runs.converted),
                ("Remuxed", runs.remuxed),
                ("Not worthwhile", runs.not_worthwhile),
                ("Skipped", runs.skipped),
                ("Stopped", runs.stopped),
                ("Interrupted", runs.incomplete),
                ("Failed", runs.failed),
            ] {
                ui.label(
                    egui::RichText::new(format!("{name}  {count}")).color(if count == 0 {
                        palette(ui).muted
                    } else {
                        palette(ui).text
                    }),
                );
            }
        });
        if statistics.converted_files == 0
            && statistics.remuxed_files == 0
            && statistics.not_worthwhile_files == 0
        {
            return;
        }
    }
    ui.separator();
    ui.heading("File totals");
    egui::Grid::new("statistics-totals")
        .striped(true)
        .show(ui, |ui| {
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
                    match quality.metric {
                        crfty_core::QualityMetric::Vmaf => "VMAF",
                    },
                    format!(
                        "{:.2} average · {:.2} to {:.2}",
                        spread.average, spread.minimum, spread.maximum
                    ),
                );
            }
        });
    if !statistics.codecs.is_empty() {
        ui.separator();
        ui.heading("Source codecs");
        ui.horizontal_wrapped(|ui| {
            for entry in &statistics.codecs {
                ui.label(format!("{}  {}", codec(&entry.codec), entry.count));
            }
        });
    }
}

fn summary(ui: &mut egui::Ui, statistics: &StatisticsPayload) {
    let colors = palette(ui);
    let reduction_color = match statistics.total_reduction_bytes.cmp(&0) {
        std::cmp::Ordering::Less => colors.warning,
        std::cmp::Ordering::Greater => colors.success,
        std::cmp::Ordering::Equal => colors.text,
    };
    let measured = statistics.sized_converted_files > 0;
    let metrics = [
        (
            "Converted files",
            statistics.converted_files.to_string(),
            colors.text,
        ),
        (
            "Input size",
            if measured {
                bytes(statistics.total_input_bytes)
            } else {
                MISSING.to_owned()
            },
            colors.text,
        ),
        (
            "Output size",
            if measured {
                bytes(statistics.total_output_bytes)
            } else {
                MISSING.to_owned()
            },
            colors.text,
        ),
        (
            "Size reduction",
            if measured {
                signed_bytes(statistics.total_reduction_bytes)
            } else {
                MISSING.to_owned()
            },
            reduction_color,
        ),
    ];
    egui::Frame::group(ui.style())
        .fill(colors.surface)
        .inner_margin(ui.spacing().window_margin)
        .show(ui, |ui| {
            let columns = if ui.available_width() < ui.spacing().interact_size.y * 20.0 {
                2
            } else {
                4
            };
            for row in metrics.chunks(columns) {
                ui.columns(columns, |cells| {
                    for (cell, (title, value, color)) in cells.iter_mut().zip(row) {
                        cell.colored_label(colors.muted, *title);
                        cell.label(egui::RichText::new(value).heading().color(*color));
                    }
                });
            }
            ui.colored_label(
                colors.muted,
                format!(
                    "Size totals include {} of {} conversions with both sizes recorded.",
                    statistics.sized_converted_files, statistics.converted_files
                ),
            );
        });
}

fn metric(ui: &mut egui::Ui, label: impl Into<egui::WidgetText>, value: impl std::fmt::Display) {
    ui.label(label);
    ui.strong(value.to_string());
    ui.end_row();
}

fn charts(ui: &mut egui::Ui, statistics: &StatisticsPayload) {
    if ui.available_width() >= ui.spacing().interact_size.y * 30.0
        && statistics.cumulative_reduction.len() > 1
    {
        ui.columns(2, |cells| {
            if let [left, right] = cells {
                cumulative(left, statistics);
                distribution(right, statistics);
            }
        });
    } else {
        cumulative(ui, statistics);
        distribution(ui, statistics);
    }
}

fn day_label(days: i64) -> String {
    days.checked_mul(86_400)
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .map_or_else(String::new, |time| {
            time.to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .date()
                .to_string()
        })
}

fn cumulative(ui: &mut egui::Ui, statistics: &StatisticsPayload) {
    let accent = palette(ui).accent;
    match statistics.cumulative_reduction.as_slice() {
        [] => {}
        [day] => {
            ui.label(format!(
                "{}  ·  {} cumulative size reduction",
                day_label(day.epoch_day),
                signed_bytes(day.cumulative_reduction_bytes)
            ));
        }
        series => {
            ui.strong("Cumulative size reduction");
            ui.colored_label(
                palette(ui).muted,
                format!("{} days with recorded conversions", series.len()),
            );
            let points: Vec<_> = series
                .iter()
                .map(|point| {
                    [
                        point.epoch_day as f64,
                        point.cumulative_reduction_bytes as f64 / 1e9,
                    ]
                })
                .collect();
            Plot::new("cumulative-size")
                .height(ui.spacing().interact_size.y * 6.0)
                .allow_scroll(false)
                .include_y(0.0)
                .y_axis_label("GB")
                .x_axis_formatter(|mark, _| {
                    if mark.value.fract() == 0.0 {
                        day_label(mark.value as i64)
                    } else {
                        String::new()
                    }
                })
                .label_formatter(|point| match point {
                    HoverPosition::NearDataPoint { position, .. } => Some(format!(
                        "{} · {:.2} GB",
                        day_label(position.x as i64),
                        position.y
                    )),
                    HoverPosition::Elsewhere { .. } => None,
                })
                .show(ui, |plot| {
                    plot.line(
                        Line::new("Cumulative reduction", points)
                            .color(accent)
                            .fill(0.0),
                    )
                });
            ui.collapsing("Read cumulative values", |ui| {
                let line = ui.text_style_height(&egui::TextStyle::Body);
                egui::ScrollArea::vertical()
                    .id_salt("cumulative-values")
                    .max_height(line * 8.0)
                    .show_rows(ui, line, series.len(), |ui, rows| {
                        if let Some(days) = series.get(rows) {
                            for day in days {
                                ui.label(format!(
                                    "{}  ·  {}",
                                    day_label(day.epoch_day),
                                    signed_bytes(day.cumulative_reduction_bytes)
                                ));
                            }
                        }
                    });
            });
        }
    }
}

fn distribution(ui: &mut egui::Ui, statistics: &StatisticsPayload) {
    let accent = palette(ui).accent;
    ui.strong("Output size reduction distribution");
    ui.colored_label(
        palette(ui).muted,
        format!(
            "{} conversions produced larger files.",
            statistics.grew_count
        ),
    );
    let bars: Vec<_> = statistics
        .reduction_bins
        .iter()
        .enumerate()
        .map(|(index, count)| Bar::new(index as f64 * 10.0 + 5.0, f64::from(*count)).width(9.0))
        .collect();
    Plot::new("size-distribution")
        .height(ui.spacing().interact_size.y * 6.0)
        .allow_scroll(false)
        .x_axis_label("Reduction (%)")
        .y_axis_label("Conversions")
        .include_y(0.0)
        .show(ui, |plot| {
            plot.bar_chart(BarChart::new("Conversions", bars).color(accent))
        });
    ui.collapsing("Read distribution values", |ui| {
        for (index, count) in statistics.reduction_bins.iter().enumerate() {
            ui.label(format!("{}–{}% · {count}", index * 10, (index + 1) * 10));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chart_dates_use_calendar_days_without_an_extra_offset() {
        assert_eq!(day_label(0), "1970-01-01");
        assert_eq!(day_label(-1), "1969-12-31");
        assert!(day_label(i64::MAX).is_empty());
    }
}

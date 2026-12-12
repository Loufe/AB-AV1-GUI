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
    imported: bool,
}

impl StatisticsView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        if actions.can_control() && self.requested_revision != Some(model.history_revision) {
            self.request(ui, model, actions);
        }
        let native = model.statistics.as_ref().is_some_and(|stats| {
            let data = &stats.native;
            data.runs != crfty_core::RunTotals::default()
                || data.converted_files > 0
                || data.remuxed_files > 0
                || data.not_worthwhile_files > 0
        });
        let imported = model
            .statistics
            .as_ref()
            .and_then(|stats| stats.imported.as_deref());
        ui.horizontal_wrapped(|ui| {
            ui.heading("Statistics");
            if imported.is_some() {
                if native {
                    ui.selectable_value(&mut self.imported, false, "Native");
                    ui.selectable_value(&mut self.imported, true, "Imported V2 History");
                } else {
                    ui.colored_label(palette(ui).muted, "Imported V2 History");
                }
            }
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
        let (data, is_imported) = match imported {
            Some(data) if self.imported || !native => (data, true),
            _ if native => (statistics.native.as_ref(), false),
            _ => {
                crate::ui::empty(
                    ui,
                    fastframe_ui::Icon::Inbox,
                    "No conversions yet",
                    "Run a conversion to compare file sizes and see trends over time.",
                );
                return;
            }
        };
        egui::ScrollArea::vertical()
            .id_salt(("statistics", is_imported))
            .show(ui, |ui| {
                ui.push_id(is_imported, |ui| show_results(ui, data, is_imported));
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

fn show_results(ui: &mut egui::Ui, data: &StatisticsPayload, imported: bool) {
    let p = palette(ui);
    if data.converted_files > 0 {
        summary(ui, data);
        if data.sized_converted_files > 0 {
            charts(ui, data);
        }
    }
    if !imported && data.runs != crfty_core::RunTotals::default() {
        let runs = &data.runs;
        ui.horizontal_wrapped(|ui| {
            ui.strong("Recorded runs");
            for (name, count, color) in [
                ("Analyzed", runs.analyzed, p.text),
                ("Converted", runs.converted, p.success),
                ("Remuxed", runs.remuxed, p.text),
                ("Not worthwhile", runs.not_worthwhile, p.text),
                ("Skipped", runs.skipped, p.muted),
                ("Stopped", runs.stopped, p.warning),
                ("Interrupted", runs.incomplete, p.warning),
                ("Failed", runs.failed, p.danger),
            ] {
                if count > 0 {
                    ui.separator();
                    ui.colored_label(color, format!("{name}  {count}"));
                }
            }
        });
    }
    if data.converted_files > 0
        || data.remuxed_files > 0
        || data.not_worthwhile_files > 0
        || imported
    {
        ui.columns(2, |cells| {
            if let [left, right] = cells {
                panel(left, |ui| {
                    file_counts(ui, data, imported);
                });
                if data.reduction_percent.is_some()
                    || data.crf.is_some()
                    || !data.quality.is_empty()
                {
                    panel(right, |ui| {
                        quality_table(ui, data);
                    });
                }
            }
        });
    }
}

fn file_counts(ui: &mut egui::Ui, data: &StatisticsPayload, imported: bool) {
    ui.spacing_mut().interact_size.y = ui.text_style_height(&egui::TextStyle::Body);
    ui.strong("Files");
    ui.separator();
    if imported {
        metric(ui, "Analyzed", data.imported_analyzed);
    } else {
        metric(ui, "Remuxed", data.remuxed_files);
        if data.remuxed_files > 0 {
            metric(
                ui,
                "Remux size reduction",
                signed_bytes(data.remux_reduction_bytes),
            );
        }
    }
    metric(ui, "Not worthwhile", data.not_worthwhile_files);
    if !data.codecs.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Source codecs");
            for entry in &data.codecs {
                ui.separator();
                ui.label(format!("{}  {}", codec(&entry.codec), entry.count));
            }
        });
    }
}

fn quality_table(ui: &mut egui::Ui, data: &StatisticsPayload) {
    let p = palette(ui);
    let row = |ui: &mut egui::Ui, values: [String; 4], header: bool| {
        ui.columns(4, |cells| {
            for (i, (cell, value)) in cells.iter_mut().zip(values).enumerate() {
                let align = if i == 0 {
                    egui::Align::LEFT
                } else {
                    egui::Align::RIGHT
                };
                cell.with_layout(egui::Layout::top_down(align), |ui| {
                    ui.colored_label(if header { p.muted } else { p.text }, value);
                });
            }
        });
    };
    row(
        ui,
        ["Metric", "Average", "Min", "Max"].map(String::from),
        true,
    );
    ui.separator();
    let mut spread = |name: &str, avg: f64, min: f64, max: f64, unit: &str| {
        row(
            ui,
            [
                name.into(),
                format!("{avg:.2}{unit}"),
                format!("{min:.2}{unit}"),
                format!("{max:.2}{unit}"),
            ],
            false,
        );
    };
    if let Some(s) = &data.reduction_percent {
        spread("Reduction", s.average, s.minimum, s.maximum, "%");
    }
    if let Some(s) = &data.crf {
        spread("CRF", s.average, s.minimum, s.maximum, "");
    }
    for quality in &data.quality {
        let s = &quality.spread;
        let name = match quality.metric {
            crfty_core::QualityMetric::Vmaf => "VMAF",
        };
        spread(name, s.average, s.minimum, s.maximum, "");
    }
}

fn panel(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::group(ui.style())
        .fill(palette(ui).surface)
        .inner_margin(ui.spacing().window_margin)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            contents(ui);
        });
}

fn metric(ui: &mut egui::Ui, name: &str, value: impl ToString) {
    ui.horizontal(|ui| {
        ui.colored_label(palette(ui).muted, name);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.strong(value.to_string());
        });
    });
}

fn summary(ui: &mut egui::Ui, data: &StatisticsPayload) {
    let p = palette(ui);
    let color = match data.total_reduction_bytes.cmp(&0) {
        std::cmp::Ordering::Less => p.warning,
        std::cmp::Ordering::Greater => p.success,
        std::cmp::Ordering::Equal => p.text,
    };
    let measured = |s: String| {
        if data.sized_converted_files > 0 {
            s
        } else {
            MISSING.to_owned()
        }
    };
    let metrics = [
        ("Converted", data.converted_files.to_string(), p.text),
        ("Input", measured(bytes(data.total_input_bytes)), p.text),
        ("Output", measured(bytes(data.total_output_bytes)), p.text),
        (
            "Reduction",
            measured(signed_bytes(data.total_reduction_bytes)),
            color,
        ),
        ("Processing time", duration(data.total_time_ms), p.text),
        (
            "Throughput",
            data.gigabytes_per_hour
                .map_or_else(|| MISSING.to_owned(), |rate| format!("{rate:.2} GB/h")),
            p.text,
        ),
    ];
    panel(ui, |ui| {
        let narrow = ui.available_width() < ui.text_style_height(&egui::TextStyle::Heading) * 38.;
        let columns = if ui.available_width() < ui.text_style_height(&egui::TextStyle::Body) * 42. {
            3
        } else {
            6
        };
        for row in metrics.chunks(columns) {
            ui.columns(columns, |cells| {
                for (cell, (title, value, color)) in cells.iter_mut().zip(row) {
                    cell.colored_label(p.muted, *title);
                    let number = egui::RichText::new(value).color(*color);
                    cell.label(if narrow {
                        number.strong()
                    } else {
                        number.heading()
                    });
                }
            });
        }
        if data.sized_converted_files < data.converted_files {
            ui.colored_label(
                p.muted,
                format!(
                    "Sizes available for {} of {} conversions",
                    data.sized_converted_files, data.converted_files
                ),
            );
        }
    });
}

fn charts(ui: &mut egui::Ui, data: &StatisticsPayload) {
    if data.cumulative_reduction.len() > 1 {
        ui.columns(2, |cells| {
            if let [left, right] = cells {
                panel(left, |ui| cumulative(ui, data));
                panel(right, |ui| distribution(ui, data));
            }
        });
    } else {
        panel(ui, |ui| {
            cumulative(ui, data);
            distribution(ui, data);
        });
    }
}

fn plot(ui: &egui::Ui, id: &'static str) -> Plot<'static> {
    Plot::new(id)
        .height((ui.ctx().content_rect().height() * 0.21).clamp(
            ui.spacing().interact_size.y * 3.5,
            ui.spacing().interact_size.y * 7.,
        ))
        .allow_scroll(false)
        .show_background(false)
        .show_grid([false, true])
        .grid_color(palette(ui).line)
        .include_y(0.)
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
            ui.horizontal_wrapped(|ui| {
                ui.strong("Cumulative reduction");
                ui.colored_label(palette(ui).muted, format!("{} active days", series.len()));
            });
            let points: Vec<_> = series
                .iter()
                .map(|point| {
                    [
                        point.epoch_day as f64,
                        point.cumulative_reduction_bytes as f64 / 1e9,
                    ]
                })
                .collect();
            plot(ui, "cumulative-size")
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
            ui.collapsing("Daily totals", |ui| {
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
    let accent = palette(ui).active;
    ui.horizontal_wrapped(|ui| {
        ui.strong("Reduction per file");
        if statistics.grew_count > 0 {
            ui.colored_label(
                palette(ui).warning,
                format!("{} larger", statistics.grew_count),
            );
        }
    });
    let bars: Vec<_> = statistics
        .reduction_bins
        .iter()
        .enumerate()
        .map(|(index, count)| Bar::new(index as f64 * 10.0 + 5.0, f64::from(*count)).width(9.0))
        .collect();
    let em = ui.text_style_height(&egui::TextStyle::Body);
    plot(ui, "size-distribution")
        .x_grid_spacer(|_| {
            (0..=5)
                .map(|i| egui_plot::GridMark {
                    value: f64::from(i * 20),
                    step_size: 20.,
                })
                .collect()
        })
        .custom_x_axes(vec![
            egui_plot::AxisHints::new_x()
                .label_spacing((em * 2.)..=(em * 3.))
                .formatter(|mark, _| format!("{:.0}%", mark.value)),
        ])
        .y_axis_formatter(|mark, _| {
            if mark.value.fract() == 0. {
                format!("{:.0}", mark.value)
            } else {
                String::new()
            }
        })
        .y_axis_label("Files")
        .show(ui, |plot| {
            plot.bar_chart(BarChart::new("Conversions", bars).color(accent))
        });
    ui.collapsing("File counts by range", |ui| {
        for (index, count) in statistics.reduction_bins.iter().enumerate() {
            ui.label(format!("{}–{}% · {count}", index * 10, (index + 1) * 10));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_sources_keeps_run_and_file_counts_separate() -> Result<(), &'static str> {
        use crfty_core::{
            ImportedFact, ImportedKind, ImportedStatistics, QualityMetric, TranslatedQuality,
            TranslatedSource,
        };
        use egui_kittest::{Harness, kittest::Queryable};
        let mut totals = ImportedStatistics::new(0);
        totals.add(&ImportedFact {
            source: TranslatedSource {
                codec: None,
                width: None,
                height: None,
                duration_ms: None,
                size_bytes: None,
            },
            metric: QualityMetric::Vmaf,
            updated_at: None,
            kind: ImportedKind::Converted {
                quality: TranslatedQuality {
                    crf: None,
                    score: None,
                    target: None,
                },
                sizes: None,
                encode_duration: None,
            },
        });
        let imported = totals.finish().ok_or("missing statistics")?;
        let mut native = imported.clone();
        native.runs.converted = 3;
        let model = Model {
            statistics: Some(Statistics {
                native: Box::new(native),
                imported: Some(Box::new(imported)),
            }),
            ..Model::default()
        };
        let mut view = StatisticsView::default();
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui(|ui| {
                view.show(ui, &model, &mut Actions::default());
            });
        harness.get_by_label("Converted  3");
        harness.get_by_label("Imported V2 History").click();
        harness.run_steps(3);
        harness.get_by_label("Analyzed");
        assert!(harness.query_by_label("Recorded runs").is_none());
        harness.get_by_label("Native").click();
        harness.run_steps(3);
        harness.get_by_label("Converted  3");
        Ok(())
    }

    #[test]
    fn chart_dates_use_calendar_days_without_an_extra_offset() {
        assert_eq!(day_label(0), "1970-01-01");
        assert_eq!(day_label(-1), "1969-12-31");
        assert!(day_label(i64::MAX).is_empty());
    }
}

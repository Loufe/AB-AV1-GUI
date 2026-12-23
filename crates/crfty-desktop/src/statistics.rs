use crfty_core::{StatisticsPayload, queue_projection::Status, reduction_percent};
use crfty_engine::history_store::Statistics;
use eframe::egui;
use egui_plot::{Bar, BarChart, HoverPosition, Line, Plot};

use crate::{
    app::{Actions, Completion, View},
    display::{MISSING, bytes, codec, duration, outcome, outcome_color, signed_bytes},
    runtime::Model,
    ui::{landing, palette, tool},
};

#[derive(Default)]
pub(crate) struct StatisticsView {
    requested_revision: Option<u64>,
    imported: bool,
}

impl StatisticsView {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        ui.scope(|ui| self.contents(ui, model, actions));
    }

    fn contents(&mut self, ui: &mut egui::Ui, model: &Model, actions: &mut Actions) {
        if actions.can_control() && self.requested_revision != Some(model.read.revisions.statistics)
        {
            self.request(ui, model, actions);
        }
        if self.dashboard(ui, model.statistics.as_ref(), actions.can_control()) {
            self.request(ui, model, actions);
        }
    }

    pub(crate) fn dashboard(
        &mut self,
        ui: &mut egui::Ui,
        statistics: Option<&Statistics>,
        can_refresh: bool,
    ) -> bool {
        let mut refresh = false;
        let native = statistics.is_some_and(|stats| {
            let data = &stats.native;
            data.runs != crfty_core::RunTotals::default()
                || data.converted_files > 0
                || data.remuxed_files > 0
                || data.not_worthwhile_files > 0
        });
        let imported = statistics.and_then(|stats| stats.imported.as_deref());
        ui.horizontal_wrapped(|ui| {
            landing::heading(ui, View::Statistics, "Statistics");
            if imported.is_some() {
                if native {
                    ui.selectable_value(&mut self.imported, false, "Native");
                    ui.selectable_value(&mut self.imported, true, "Imported V2 History");
                } else {
                    ui.colored_label(palette(ui).muted, "Imported V2 History");
                }
            }
            let current = if self.imported || !native {
                imported
            } else {
                statistics.map(|stats| stats.native.as_ref())
            };
            if let Some(data) = current
                && let (Some(first), Some(last)) = (data.first_epoch_day, data.last_epoch_day)
            {
                let range = if first == last {
                    day_label(first)
                } else {
                    format!("{} – {}", day_label(first), day_label(last))
                };
                ui.separator();
                ui.colored_label(palette(ui).muted, range)
                    .on_hover_text("First and last dated conversions in this history.");
            }
            if tool(
                ui,
                fastframe_ui::Icon::RefreshCw,
                "Refresh statistics",
                "Refresh statistics from History",
                can_refresh,
                false,
            )
            .clicked()
            {
                refresh = true;
            }
        });
        let Some(statistics) = statistics else {
            ui.label("Waiting for results from History…");
            return refresh;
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
                return refresh;
            }
        };
        let bottom = ui.available_rect_before_wrap().bottom();
        egui::ScrollArea::vertical()
            .id_salt(("statistics", is_imported))
            .show(ui, |ui| {
                ui.push_id(is_imported, |ui| {
                    show_results(ui, data, is_imported, bottom)
                });
            });
        refresh
    }

    fn request(&mut self, ui: &egui::Ui, model: &Model, actions: &mut Actions) {
        let utc_offset_minutes = jiff::ZonedDateTime::now().offset().seconds() / 60;
        if actions.statistics_command(ui.ctx(), model.read.revisions.statistics, move |sender| {
            sender
                .read_statistics(utc_offset_minutes)
                .map(Completion::Statistics)
                .map_err(|error| error.to_string())
        }) {
            self.requested_revision = Some(model.read.revisions.statistics);
        }
    }
}

struct Dashboard {
    paired: bool,
    trend: f32,
    histogram: f32,
    table_gap: f32,
}

impl Dashboard {
    fn fit(size: egui::Vec2, line: f32, control: f32, gap: f32) -> Self {
        let paired = size.y < line * 29.;
        let overhead = control * 3.25;
        let chart = if paired {
            size.y - line * 9. - overhead
        } else {
            (size.y - gap) / 2. - overhead
        };
        let histogram = chart.min(size.x * 0.25).min(line * 23.).max(control * 3.5);
        let trend = if paired {
            histogram
        } else {
            (size.y - histogram - overhead * 2. - gap)
                .min(size.x * 0.42)
                .max(control * 3.5)
        };
        let table_gap = if paired {
            (size.y - histogram - overhead - line * 7.8) / 5.
        } else {
            (histogram + overhead - line * 14.) / 9.
        };
        Self {
            paired,
            trend,
            histogram,
            table_gap: table_gap.clamp(gap, line * 2.),
        }
    }
}

fn show_results(ui: &mut egui::Ui, data: &StatisticsPayload, imported: bool, bottom: f32) {
    let p = palette(ui);
    let other_files =
        data.imported_analyzed > 0 || data.remuxed_files > 0 || data.not_worthwhile_files > 0;
    let recorded = !imported && data.runs != crfty_core::RunTotals::default();
    if data.converted_files > 0 {
        summary(ui, data);
        let footer = (u8::from(other_files) + u8::from(recorded)) as f32
            * (ui.spacing().interact_size.y + ui.spacing().item_spacing.y);
        let layout = Dashboard::fit(
            egui::vec2(
                ui.available_width(),
                bottom - ui.next_widget_position().y - footer,
            ),
            ui.text_style_height(&egui::TextStyle::Body),
            ui.spacing().interact_size.y,
            ui.spacing().item_spacing.y,
        );
        let measured = data.reduction_percent.is_some();
        let paired = layout.paired && measured && data.cumulative_reduction.len() > 1;
        if paired {
            ui.columns(2, |cells| {
                if let [left, right] = cells {
                    panel(left, |ui| cumulative(ui, data, layout.trend));
                    panel(right, |ui| distribution(ui, data, layout.histogram));
                }
            });
        } else if !data.cumulative_reduction.is_empty() {
            panel(ui, |ui| cumulative(ui, data, layout.trend));
        }
        let quality = |ui: &mut egui::Ui| {
            ui.spacing_mut().item_spacing.y = layout.table_gap;
            quality_table(ui, data);
        };
        let sources = |ui: &mut egui::Ui| {
            ui.spacing_mut().item_spacing.y = layout.table_gap;
            codecs(ui, data);
        };
        ui.columns(2, |cells| {
            if let [left, right] = cells {
                if measured && !paired {
                    panel(right, quality);
                    align_panels(
                        left,
                        right,
                        |ui| distribution(ui, data, layout.histogram),
                        sources,
                    );
                } else if measured || data.crf.is_some() || !data.quality.is_empty() {
                    align_panels(left, right, quality, sources);
                } else {
                    panel(left, sources);
                }
            }
        });
    }
    if other_files {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Other files");
            if data.imported_analyzed > 0 {
                ui.separator();
                ui.label("Analyzed");
                ui.strong(data.imported_analyzed.to_string());
            }
            if data.remuxed_files > 0 {
                ui.separator();
                ui.label(format!(
                    "Remuxed  {} · {} saved",
                    data.remuxed_files,
                    signed_bytes(data.remux_reduction_bytes)
                ));
            }
            if data.not_worthwhile_files > 0 {
                ui.separator();
                ui.label(format!("Not worthwhile  {}", data.not_worthwhile_files));
            }
        });
    }
    if recorded {
        let runs = &data.runs;
        ui.horizontal_wrapped(|ui| {
            ui.strong("Recorded runs");
            for (status, count) in [
                (Status::Analyzed, runs.analyzed),
                (Status::Converted, runs.converted),
                (Status::Remuxed, runs.remuxed),
                (Status::NotWorthwhile, runs.not_worthwhile),
                (Status::Skipped, runs.skipped),
                (Status::Stopped, runs.stopped),
                (Status::Incomplete, runs.incomplete),
                (Status::Failed, runs.failed),
            ] {
                if count > 0 {
                    ui.separator();
                    ui.colored_label(
                        outcome_color(status, &p),
                        format!("{}  {count}", outcome(status)),
                    );
                }
            }
        });
    }
}

fn codecs(ui: &mut egui::Ui, data: &StatisticsPayload) {
    let p = palette(ui);
    let em = ui.text_style_height(&egui::TextStyle::Body);
    ui.spacing_mut().interact_size.y = em;
    ui.strong("Source codecs");
    ui.separator();
    let mut known = 0_u32;
    let mut row = |name: String, count: u32| {
        let fraction = f64::from(count) / f64::from(data.converted_files);
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(em * 5., em),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_width(em * 5.);
                    ui.add(egui::Label::new(name).truncate());
                },
            );
            let width = (ui.available_width() - em * 10.).max(em);
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(width, em * 0.45), egui::Sense::hover());
            ui.painter().rect_filled(rect, 2., p.line);
            let mut fill = rect;
            fill.set_width(rect.width() * fraction as f32);
            ui.painter().rect_filled(fill, 2., p.active);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let share = if fraction < 0.001 {
                    "<0.1%".into()
                } else {
                    format!("{:.1}%", 100. * fraction)
                };
                ui.add_sized(
                    [em * 4., em],
                    egui::Label::new(egui::RichText::new(share).color(p.muted))
                        .halign(egui::Align::RIGHT),
                );
                ui.label(count.to_string());
            });
        });
    };
    for entry in &data.codecs {
        row(codec(&entry.codec), entry.count);
        known = known.saturating_add(entry.count);
    }
    if known < data.converted_files {
        row("Unknown".into(), data.converted_files - known);
    }
}

fn quality_table(ui: &mut egui::Ui, data: &StatisticsPayload) {
    let p = palette(ui);
    let row = |ui: &mut egui::Ui, values: [String; 4], tip: Option<&str>| {
        ui.columns(4, |cells| {
            for (i, (cell, value)) in cells.iter_mut().zip(values).enumerate() {
                let align = if i == 0 {
                    egui::Align::LEFT
                } else {
                    egui::Align::RIGHT
                };
                cell.with_layout(egui::Layout::top_down(align), |ui| {
                    let label =
                        ui.colored_label(if tip.is_none() { p.muted } else { p.text }, value);
                    if let Some(tip) = tip {
                        label.on_hover_text(tip);
                    }
                });
            }
        });
    };
    row(
        ui,
        ["Per file", "Average", "Min", "Max"].map(String::from),
        None,
    );
    ui.separator();
    let mut spread = |name: &str, avg: f64, min: f64, max: f64, unit: &str, tip: &str| {
        row(
            ui,
            [
                name.into(),
                format!("{avg:.2}{unit}"),
                format!("{min:.2}{unit}"),
                format!("{max:.2}{unit}"),
            ],
            Some(tip),
        );
    };
    if let Some(s) = &data.reduction_percent {
        spread(
            "Reduction",
            s.average,
            s.minimum,
            s.maximum,
            "%",
            "Each file has equal weight here. Overall savings give larger files more weight.",
        );
    }
    if let Some(s) = &data.crf {
        spread(
            "CRF",
            s.average,
            s.minimum,
            s.maximum,
            "",
            "Constant rate factor. Lower values generally preserve more detail at the cost of larger files.",
        );
    }
    for quality in &data.quality {
        let s = &quality.spread;
        let name = match quality.metric {
            crfty_core::QualityMetric::Vmaf => "VMAF",
        };
        spread(
            name,
            s.average,
            s.minimum,
            s.maximum,
            "",
            "Perceptual quality score from the quality search. Higher scores indicate a closer match to the source.",
        );
    }
}

fn panel_frame(ui: &egui::Ui) -> egui::Frame {
    egui::Frame::group(ui.style())
        .fill(palette(ui).surface)
        .inner_margin(ui.spacing().window_margin)
}

fn panel(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    panel_frame(ui).show(ui, |ui| {
        ui.set_width(ui.available_width());
        contents(ui);
    });
}

// The two columns can have different starting positions and variable row counts.
fn align_panels(
    left: &mut egui::Ui,
    right: &mut egui::Ui,
    first: impl FnOnce(&mut egui::Ui),
    second: impl FnOnce(&mut egui::Ui),
) {
    let mut a = panel_frame(left).begin(left);
    let mut b = panel_frame(right).begin(right);
    first(&mut a.content_ui);
    second(&mut b.content_ui);
    let bottom = a
        .content_ui
        .min_rect()
        .bottom()
        .max(b.content_ui.min_rect().bottom());
    for ui in [&mut a.content_ui, &mut b.content_ui] {
        ui.set_width(ui.available_width());
        ui.expand_to_include_y(bottom);
    }
    a.end(left);
    b.end(right);
}

fn summary(ui: &mut egui::Ui, data: &StatisticsPayload) {
    let p = palette(ui);
    let color = match data.total_reduction_bytes.cmp(&0) {
        std::cmp::Ordering::Less => p.warning,
        std::cmp::Ordering::Greater => p.success,
        std::cmp::Ordering::Equal => p.text,
    };
    let (saved, sizes) = if data.sized_converted_files > 0 {
        let amount = signed_bytes(data.total_reduction_bytes);
        let overall = reduction_percent(data.total_input_bytes, data.total_output_bytes);
        let value = match overall {
            Some(pct) => format!("{amount}  ({pct:.1}%)"),
            None => amount,
        };
        let sizes = format!(
            "{} to {}",
            bytes(data.total_input_bytes),
            bytes(data.total_output_bytes)
        );
        (value, sizes)
    } else {
        (MISSING.to_owned(), "No sizes recorded".to_owned())
    };
    panel(ui, |ui| {
        ui.columns(3, |cells| {
            let [storage, files, time] = cells else { return };
            metric(
                storage,
                "Net savings",
                egui::RichText::new(saved).color(color),
                sizes,
                "Input minus output for conversions with both sizes. The percentage uses total input size.",
            );
            metric(
                files,
                "Files converted",
                egui::RichText::new(data.converted_files.to_string()),
                format!(
                    "Sizes recorded for {} of {}",
                    data.sized_converted_files, data.converted_files
                ),
                "Includes conversions without recorded sizes.",
            );
            let elapsed = if data.total_time_ms > 0 {
                duration(data.total_time_ms)
            } else {
                MISSING.to_owned()
            };
            let rate = data.gigabytes_per_hour
                .map_or_else(|| MISSING.to_owned(), |rate| format!("{rate:.2} GB/h"));
            metric(
                time,
                "Processing time",
                egui::RichText::new(elapsed),
                format!("Throughput  {rate}"),
                "Input GB per processing hour. Processing includes recorded quality searches and encoding.",
            );
        });
    });
}

fn metric(ui: &mut egui::Ui, title: &str, value: egui::RichText, detail: String, tip: &str) {
    let muted = palette(ui).muted;
    ui.colored_label(muted, title).on_hover_text(tip);
    ui.label(value.heading()).on_hover_text(tip);
    ui.colored_label(muted, detail).on_hover_text(tip);
}

fn grid_step(minimum: f64) -> f64 {
    if !minimum.is_finite() || minimum <= 0. {
        return 1.;
    }
    let scale = 10_f64.powf(minimum.log10().floor());
    [1., 2., 2.5, 5., 10.]
        .into_iter()
        .map(|factor| factor * scale)
        .find(|step| *step >= minimum)
        .unwrap_or(minimum)
}

fn plot(ui: &egui::Ui, id: &'static str, height: f32) -> Plot<'static> {
    let intervals = f64::from((height / ui.text_style_height(&egui::TextStyle::Body) - 1.5) / 1.8)
        .clamp(2., 8.);
    Plot::new(id)
        .height(height)
        .allow_scroll(false)
        .y_grid_spacer(egui_plot::uniform_grid_spacer(move |axis| {
            let step = grid_step((axis.bounds.1 - axis.bounds.0) / intervals);
            [step, step * 2., step * 4.]
        }))
        .show_background(false)
        .show_grid([false, true])
        .grid_color(palette(ui).line)
        .include_y(0.)
}

fn calendar_day(days: i64) -> Option<jiff::civil::Date> {
    days.checked_mul(86_400)
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .map(|time| time.to_zoned_datetime(jiff::tz::TimeZone::UTC).date())
}

fn day_label(days: i64) -> String {
    calendar_day(days).map_or_else(String::new, |date| date.to_string())
}

fn cumulative(ui: &mut egui::Ui, statistics: &StatisticsPayload, height: f32) {
    let accent = if statistics.total_reduction_bytes < 0 {
        palette(ui).warning
    } else {
        palette(ui).success
    };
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
                ui.strong("Cumulative savings");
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
            let plot_width = ui.available_width();
            let dates = f64::from(
                (plot_width / ui.text_style_height(&egui::TextStyle::Body) / 7.)
                    .floor()
                    .clamp(2., 12.),
            );
            let day_range = series
                .first()
                .zip(series.last())
                .map(|(start, end)| start.epoch_day..=end.epoch_day);
            plot(ui, "cumulative-size", height)
                .y_axis_label("GB")
                .x_grid_spacer(egui_plot::uniform_grid_spacer(move |axis| {
                    let days = ((axis.bounds.1 - axis.bounds.0) / dates).ceil().max(1.);
                    [days, days * 2., days * 4.]
                }))
                .x_axis_formatter(move |mark, range| {
                    let span = range.end() - range.start();
                    let short = span < 365.;
                    let inset = span * (if short { 24. } else { 42. }) / f64::from(plot_width);
                    if day_range
                        .as_ref()
                        .is_none_or(|days| !days.contains(&(mark.value as i64)))
                        || mark.value < range.start() + inset
                        || mark.value > range.end() - inset
                    {
                        return String::new();
                    }
                    calendar_day(mark.value as i64).map_or_else(String::new, |date| {
                        if short {
                            date.strftime("%b %d").to_string()
                        } else {
                            date.to_string()
                        }
                    })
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
                    if points.len() as f32 * 8. <= plot_width {
                        plot.points(
                            egui_plot::Points::new("Daily balance", points.clone())
                                .radius(2.5)
                                .color(accent),
                        );
                    }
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

fn distribution(ui: &mut egui::Ui, statistics: &StatisticsPayload, height: f32) {
    let p = palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.strong("Files by size reduction");
        if statistics.grew_count > 0 {
            ui.colored_label(
                palette(ui).warning,
                format!("{} grew", statistics.grew_count),
            );
        }
    });
    let bars: Vec<_> = statistics
        .reduction_bins
        .iter()
        .enumerate()
        .map(|(index, count)| {
            let color = p.active.lerp_to_gamma(p.success, index as f32 / 9.);
            Bar::new(index as f64 * 10.0 + 5.0, f64::from(*count))
                .width(9.0)
                .fill(color.gamma_multiply(0.62))
                .stroke(egui::Stroke::new(1., color))
        })
        .collect();
    let em = ui.text_style_height(&egui::TextStyle::Body);
    let peak = statistics.reduction_bins.iter().copied().max().unwrap_or(0);
    let step = if ui.available_width() > em * 30. {
        10
    } else {
        20
    };
    let show_counts =
        peak.to_string().len() as f32 * em * 0.52 < (ui.available_width() - em * 4.) / 10.;
    plot(ui, "size-distribution", height)
        .include_y(f64::from(peak.max(1)) * 1.3)
        .include_x(0.)
        .include_x(100.)
        .x_grid_spacer(move |_| {
            (0..=100 / step)
                .map(|i| egui_plot::GridMark {
                    value: f64::from(i * step),
                    step_size: f64::from(step),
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
            plot.bar_chart(BarChart::new("Conversions", bars));
            if show_counts {
                for (i, count) in statistics.reduction_bins.iter().enumerate() {
                    if *count > 0 {
                        let pos = egui_plot::PlotPoint::new(i as f64 * 10. + 5., f64::from(*count));
                        plot.text(
                            egui_plot::Text::new("Files", pos, count.to_string())
                                .color(p.text)
                                .anchor(egui::Align2::CENTER_BOTTOM),
                        );
                    }
                }
            }
        });
    ui.collapsing("File counts by range", |ui| {
        for (index, count) in statistics.reduction_bins.iter().enumerate() {
            ui.label(format!("{}–{}% · {count}", index * 10, (index + 1) * 10));
        }
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    pub(crate) fn unsized_conversion() -> Result<StatisticsPayload, &'static str> {
        unsized_conversions([None])
    }

    fn unsized_conversions(
        codecs: impl IntoIterator<Item = Option<crfty_core::VideoCodec>>,
    ) -> Result<StatisticsPayload, &'static str> {
        use crfty_core::{
            ImportedFact, ImportedKind, ImportedStatistics, QualityMetric, TranslatedQuality,
            TranslatedSource,
        };
        let mut totals = ImportedStatistics::new(0);
        for codec in codecs {
            totals.add(&ImportedFact {
                search_duration: None,
                source: &TranslatedSource {
                    audio: None,
                    bitrate_bps: None,
                    codec,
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
        }
        totals.finish().ok_or("missing statistics")
    }

    #[test]
    fn summary_keeps_savings_and_coverage_aligned_across_resizes() -> Result<(), &'static str> {
        let mut native = unsized_conversion()?;
        native.converted_files = 148;
        native.sized_converted_files = 143;
        native.total_input_bytes = 120_000_000_000;
        native.total_output_bytes = 72_000_000_000;
        native.total_reduction_bytes = 48_000_000_000;
        native.total_time_ms = 72_000_000;
        native.gigabytes_per_hour = Some(6.0);
        let mut view = StatisticsView::default();
        let data = Statistics {
            native: Box::new(native),
            imported: None,
        };
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui(|ui| {
                view.dashboard(ui, Some(&data), true);
            });
        for density in [crate::ui::Density::Standard, crate::ui::Density::Compact] {
            density.apply(&harness.ctx);
            let mut height = None;
            for size in [egui::vec2(780., 520.), egui::vec2(3840., 2160.)] {
                harness.set_size(size).run_steps(3);
                let savings = harness.get_by_label("48.00 GB  (40.0%)").rect();
                assert_eq!(*height.get_or_insert(savings.height()), savings.height());
                let storage = harness.get_by_label("120.00 GB to 72.00 GB").rect();
                let files = harness.get_by_label("Sizes recorded for 143 of 148").rect();
                let time = harness.get_by_label("Throughput  6.00 GB/h").rect();
                assert!(storage.right() < files.left() && files.right() < time.left());
                assert!(time.right() <= size.x);
                assert_eq!(storage.top(), files.top());
                assert_eq!(files.top(), time.top());
            }
        }
        Ok(())
    }

    #[test]
    fn switching_sources_keeps_run_and_file_counts_separate() -> Result<(), &'static str> {
        let imported = unsized_conversion()?;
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
        harness.get_by_label("Processing time");
        harness.get_by_label("No sizes recorded");
        harness.get_by_label("Imported V2 History").click();
        harness.run_steps(3);
        harness.get_by_label("Imported V2 History");
        harness.get_by_label("Processing time");
        harness.get_by_label("Sizes recorded for 0 of 1");
        assert!(harness.query_by_label("Other files").is_none());
        assert!(harness.query_by_label("Recorded runs").is_none());
        harness.get_by_label("Native").click();
        harness.run_steps(3);
        harness.get_by_label("Converted  3");
        Ok(())
    }

    #[test]
    fn codec_panel_reads_every_codec_and_the_unknown_remainder_with_counts_and_shares()
    -> Result<(), &'static str> {
        use crfty_core::VideoCodec;

        let codecs = [
            (Some(VideoCodec::H264), 9),
            (Some(VideoCodec::Other("mpeg2video".to_owned())), 4),
            (Some(VideoCodec::Hevc), 2),
            (None, 5),
        ];
        let data = Statistics {
            native: Box::new(unsized_conversions(
                codecs
                    .into_iter()
                    .flat_map(|(codec, count)| std::iter::repeat_n(codec, count)),
            )?),
            imported: None,
        };
        let mut view = StatisticsView::default();
        let harness = Harness::builder()
            .with_size(egui::vec2(1280., 900.))
            .build_ui(|ui| {
                view.dashboard(ui, Some(&data), true);
            });
        harness.get_by_label("Source codecs");
        for (name, count, share) in [
            ("H.264", "9", "45.0%"),
            ("mpeg2video", "4", "20.0%"),
            ("HEVC", "2", "10.0%"),
            ("Unknown", "5", "25.0%"),
        ] {
            let row = harness.get_by_label(name).rect();
            let beside = |text: &str| {
                harness.query_all_by_label(text).any(|node| {
                    let rect = node.rect();
                    rect.left() > row.right() && row.y_range().contains(rect.center().y)
                })
            };
            assert!(beside(count), "{name} count {count}");
            assert!(beside(share), "{name} share {share}");
        }
        Ok(())
    }

    #[test]
    fn dashboard_keeps_charts_legible_across_window_sizes() {
        let fit = |w, h| Dashboard::fit(egui::vec2(w, h), 16., 28., 4.);
        let small = fit(756., 330.);
        assert!(small.paired);
        assert_eq!(small.trend, small.histogram);
        let desktop = fit(1896., 880.);
        assert!(!desktop.paired);
        assert!(desktop.histogram > small.histogram);
        assert!(fit(780., 1900.).trend < 340.);
        assert!(fit(3816., 1950.).trend > desktop.trend);
    }

    #[test]
    fn grid_steps_round_up_across_scales() {
        assert_eq!(grid_step(0.), 1.);
        assert_eq!(grid_step(0.18), 0.2);
        assert_eq!(grid_step(210.), 250.);
        assert_eq!(grid_step(49.), 50.);
    }

    #[test]
    fn net_savings_show_growth_and_omit_the_percentage_without_input_or_sizes()
    -> Result<(), &'static str> {
        for (sized, input, output, expected) in [
            (1, 2_000_000_000, 3_000_000_000, "−1.00 GB  (-50.0%)"),
            (1, 0, 1_000_000_000, "−1.00 GB"),
            (0, 0, 0, MISSING),
        ] {
            let mut data = unsized_conversion()?;
            data.sized_converted_files = sized;
            data.total_input_bytes = input;
            data.total_output_bytes = output;
            data.total_reduction_bytes = input as i64 - output as i64;
            let harness = Harness::builder()
                .with_size(egui::vec2(780., 520.))
                .build_ui(|ui| summary(ui, &data));
            assert!(harness.query_all_by_label(expected).next().is_some());
        }
        Ok(())
    }

    #[test]
    fn chart_dates_use_calendar_days_without_an_extra_offset() {
        assert_eq!(day_label(0), "1970-01-01");
        assert_eq!(day_label(-1), "1969-12-31");
        assert!(day_label(i64::MAX).is_empty());
    }
}

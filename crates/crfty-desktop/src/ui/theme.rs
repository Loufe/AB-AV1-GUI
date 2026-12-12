use eframe::egui::{self, Color32, FontId, Stroke, TextStyle};

const fn rgb(hex: u32) -> Color32 {
    let [_, r, g, b] = hex.to_be_bytes();
    Color32::from_rgb(r, g, b)
}

pub(super) const BRAND: Color32 = rgb(0xe57539);
pub(super) const ON_BRAND: Color32 = rgb(0x181d24);

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub(crate) canvas: Color32,
    pub(crate) surface: Color32,
    pub(crate) raised: Color32,
    pub(crate) line: Color32,
    pub(crate) text: Color32,
    pub(crate) muted: Color32,
    pub(crate) accent: Color32,
    pub(crate) active: Color32,
    pub(crate) success: Color32,
    pub(crate) warning: Color32,
    pub(crate) danger: Color32,
    selected: Color32,
    hover: Color32,
}

const DARK: Palette = Palette {
    canvas: rgb(0x15191f),
    surface: rgb(0x202630),
    raised: rgb(0x2a323e),
    line: rgb(0x3c4655),
    text: rgb(0xeaf0f6),
    muted: rgb(0xa5b2c2),
    accent: rgb(0xff985c),
    active: rgb(0x71beff),
    success: rgb(0x62d4ad),
    warning: rgb(0xf5c56b),
    danger: rgb(0xff8585),
    selected: rgb(0x334965),
    hover: rgb(0x364051),
};
const LIGHT: Palette = Palette {
    canvas: rgb(0xf3f5f7),
    surface: rgb(0xffffff),
    raised: rgb(0xf8fafc),
    line: rgb(0xcbd4df),
    text: rgb(0x192431),
    muted: rgb(0x526173),
    accent: rgb(0xa83f08),
    active: rgb(0x0063a8),
    success: rgb(0x007355),
    warning: rgb(0x895600),
    danger: rgb(0xba303d),
    selected: rgb(0xd4e8fd),
    hover: rgb(0xe5ecf5),
};

pub(crate) fn palette(ui: &egui::Ui) -> Palette {
    if ui.visuals().dark_mode { DARK } else { LIGHT }
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Density {
    #[default]
    Standard,
    Compact,
}

fn report_scale(size: egui::Vec2) -> f32 {
    // Logical points already include system DPI. Grow more slowly than the window
    // so manual zoom and Compact density still affect the report.
    (size.x / 1440.).min(size.y / 800.).sqrt().clamp(1., 1.75)
}

pub(crate) fn report_style(ui: &mut egui::Ui) {
    let scale = report_scale(ui.available_size());
    if scale <= 1. {
        return;
    }
    let style = ui.style_mut();
    for font in style.text_styles.values_mut() {
        font.size = (font.size * scale).round();
    }
    style.spacing.item_spacing *= scale;
    style.spacing.interact_size.y *= scale;
    style.spacing.window_margin *= scale;
    style.spacing.icon_width *= scale;
}

pub(crate) fn metric_size(ui: &egui::Ui, count: usize) -> f32 {
    let body = TextStyle::Body.resolve(ui.style()).size;
    (ui.available_width() / count as f32 / 7.).clamp(body, body * 2.)
}

impl Density {
    pub(super) fn row_height(self) -> f32 {
        match self {
            Self::Standard => 28.,
            Self::Compact => 24.,
        }
    }

    pub(crate) fn margin(self) -> i8 {
        match self {
            Self::Standard => 12,
            Self::Compact => 8,
        }
    }

    pub(crate) fn apply(self, ctx: &egui::Context) {
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique("density"), self));
        let (body, gap, height) = match self {
            Self::Standard => (14., 6., 28.),
            Self::Compact => (13., 4., 24.),
        };
        table_theme(ctx, body);
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(gap, gap - 2.);
            style.spacing.button_padding = egui::vec2(gap + 1., 3.);
            style.spacing.interact_size.y = height;
            style.spacing.window_margin = egui::Margin::same(self.margin());
            for (kind, size) in [
                (TextStyle::Body, body),
                (TextStyle::Button, body),
                (TextStyle::Heading, 21.),
                (TextStyle::Small, 12.),
            ] {
                style.text_styles.insert(kind, FontId::proportional(size));
            }
            let v = &mut style.visuals;
            let p = if v.dark_mode { DARK } else { LIGHT };
            v.panel_fill = p.canvas;
            v.window_fill = p.surface;
            v.window_stroke = Stroke::new(1., p.line);
            v.window_corner_radius = 7.into();
            v.menu_corner_radius = 5.into();
            v.extreme_bg_color = p.surface;
            v.weak_text_color = Some(p.muted);
            v.hyperlink_color = p.active;
            v.error_fg_color = p.danger;
            v.warn_fg_color = p.warning;
            v.faint_bg_color = p.surface;
            v.selection.bg_fill = p.selected;
            v.selection.stroke = Stroke::new(1.5, p.active);
            let w = &mut v.widgets;
            for (widget, fill, edge) in [
                (&mut w.noninteractive, p.surface, p.line),
                (&mut w.inactive, p.raised, p.line),
                (&mut w.hovered, p.hover, p.accent),
                (&mut w.active, p.selected, p.active),
                (&mut w.open, p.selected, p.active),
            ] {
                widget.bg_fill = fill;
                widget.weak_bg_fill = fill;
                widget.bg_stroke = Stroke::new(1., edge);
                widget.fg_stroke = Stroke::new(1.5, p.text);
                widget.corner_radius = 5.into();
                widget.expansion = 0.;
            }
        });
    }

    pub(crate) fn current(ctx: &egui::Context) -> Self {
        ctx.data(|data| data.get_temp(egui::Id::unique("density")))
            .unwrap_or_default()
    }
}

fn table_theme(ctx: &egui::Context, body: f32) {
    use fastframe_ui::{Look, PerSize, Theme, metrics::Corner};
    let mut theme = Theme::neutral();
    for (colors, p) in [(&mut theme.dark, DARK), (&mut theme.light, LIGHT)] {
        colors.background = p.canvas;
        colors.foreground = p.text;
        colors.muted_foreground = p.muted;
        colors.border = p.line;
        colors.ring = p.active;
        colors.primary.background = BRAND;
        colors.table.background = p.canvas;
        colors.table.hover = p.hover;
        colors.table.active = p.selected;
        colors.table.active_border = p.active;
        colors.table.even = p.surface;
        colors.table.head = p.raised;
        colors.table.head_foreground = p.text;
        colors.table.row_border = p.line.gamma_multiply(0.4);
    }
    let look = Look::fastframe().with_theme(theme).with_shape(|shape| {
        shape.controls.text_sizes = PerSize::new(body, body, body, body);
        shape.metrics.table.radius = Corner::Points(5.);
        shape.focus_ring.width = 1.;
        shape.focus_ring.offset = 0.;
    });
    fastframe_ui::set_look(ctx, look);
}

#[cfg(test)]
mod tests {
    use super::*;
    fn luminance(c: Color32) -> f32 {
        let [r, g, b, _] = egui::Rgba::from(c).to_array();
        0.2126 * r + 0.7152 * g + 0.0722 * b + 0.05
    }
    #[test]
    fn report_typography_respects_logical_size() {
        assert_eq!(report_scale(egui::vec2(780., 520.)), 1.);
        assert_eq!(report_scale(egui::vec2(3440., 720.)), 1.);
        let hd = report_scale(egui::vec2(1920., 1080.));
        let uhd = report_scale(egui::vec2(3840., 2160.));
        assert!(1. < hd && hd < uhd && uhd < hd * 2.);
    }

    #[test]
    fn text_contrast() {
        for p in [DARK, LIGHT] {
            for fg in [
                p.text, p.muted, p.accent, p.active, p.success, p.warning, p.danger,
            ] {
                for bg in [p.canvas, p.surface] {
                    let ratio = luminance(fg) / luminance(bg);
                    assert!(ratio.max(ratio.recip()) >= 4.5, "{fg:?} on {bg:?}");
                }
            }
        }
        assert!(luminance(BRAND) / luminance(ON_BRAND) >= 4.5);
    }
}

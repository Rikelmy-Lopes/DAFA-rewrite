//! Shared widget helpers built from theme tokens.

use dafa_core::features::downloads::model::state::DownloadState;
use eframe::egui::{self, Button, Color32, RichText};

use crate::theme::Theme;

/// Semantic colour for a download state.
#[must_use]
pub fn state_color(state: DownloadState, theme: &Theme) -> Color32 {
    match state {
        DownloadState::Completed => theme.palette.success,
        DownloadState::Pausing | DownloadState::Paused => theme.palette.warning,
        DownloadState::Failed => theme.palette.danger,
        DownloadState::Running => theme.palette.accent,
        DownloadState::Added | DownloadState::Queued | DownloadState::Cancelled => {
            theme.palette.muted
        }
    }
}

/// Primary action button.
pub fn primary_button(text: impl Into<String>) -> Button<'static> {
    Button::new(RichText::new(text.into()).strong())
}

/// Toolbar glyphs drawn with the painter instead of a font.
#[derive(Debug, Clone, Copy)]
pub enum ToolbarIcon {
    /// Back arrow.
    Back,
    /// Forward arrow.
    Forward,
    /// Reload arrow.
    Reload,
}

/// Square toolbar button with a drawn glyph and a catalog tooltip.
pub fn toolbar_button(
    ui: &mut egui::Ui,
    icon: ToolbarIcon,
    tooltip: &str,
    theme: &Theme,
) -> egui::Response {
    let side = theme.typography.title;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
    let visuals = ui.style().interact(&response);
    let corner = egui::CornerRadius::same(theme.shape.corner);
    ui.painter().rect(
        rect,
        corner,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let stroke = egui::Stroke::new(
        theme.shape.border * theme.metrics.glyphs.stroke_scale,
        visuals.fg_stroke.color,
    );
    match icon {
        ToolbarIcon::Back => paint_chevron(ui.painter(), rect.center(), theme, stroke, -1.0),
        ToolbarIcon::Forward => paint_chevron(ui.painter(), rect.center(), theme, stroke, 1.0),
        ToolbarIcon::Reload => paint_reload(ui.painter(), rect.center(), theme, stroke),
    }
    response.on_hover_text(tooltip)
}

fn paint_chevron(
    painter: &egui::Painter,
    center: egui::Pos2,
    theme: &Theme,
    stroke: egui::Stroke,
    direction: f32,
) {
    let glyphs = &theme.metrics.glyphs;
    let reach = glyphs.reach;
    let tip = center + egui::vec2(reach * direction, 0.0);
    let wing = egui::vec2(
        -reach * glyphs.chevron_wing_x * direction,
        reach * glyphs.chevron_wing_y,
    );
    painter.line_segment([tip, center + wing], stroke);
    painter.line_segment([tip, center + egui::vec2(wing.x, -wing.y)], stroke);
}

fn paint_reload(painter: &egui::Painter, center: egui::Pos2, theme: &Theme, stroke: egui::Stroke) {
    let glyphs = &theme.metrics.glyphs;
    let reach = glyphs.reach;
    let radius = reach * glyphs.reload_radius;
    painter.circle_stroke(center, radius, stroke);
    let angle = glyphs.reload_angle;
    let point = center + egui::vec2(radius * angle.cos(), radius * angle.sin());
    let tangent = egui::vec2(-angle.sin(), angle.cos());
    let normal = egui::vec2(-tangent.y, tangent.x);
    let head = reach * glyphs.reload_head;
    let tip = point + tangent * head;
    painter.line_segment([tip, point + normal * head], stroke);
    painter.line_segment([tip, point - normal * head], stroke);
}

/// Icon shown in a download overflow menu, painted with the theme painter.
#[derive(Debug, Clone, Copy)]
pub enum RowIcon {
    /// Start, resume or retry.
    Play,
    /// Pause.
    Pause,
    /// Cancel.
    #[allow(dead_code)]
    Cancel,
    /// Remove.
    #[allow(dead_code)]
    Remove,
}

/// Size of an overflow-menu icon button.
#[must_use]
pub fn icon_button_size(theme: &Theme) -> f32 {
    theme.spacing.lg
}

/// Square icon button with a painted glyph and a catalog tooltip.
pub fn icon_button(
    ui: &mut egui::Ui,
    icon: RowIcon,
    tooltip: &str,
    theme: &Theme,
    enabled: bool,
) -> egui::Response {
    let side = icon_button_size(theme);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(side, side), sense);
    let visuals = if enabled {
        ui.style().interact(&response)
    } else {
        &ui.visuals().widgets.inactive
    };
    let corner = egui::CornerRadius::same(theme.shape.corner);
    ui.painter().rect(
        rect,
        corner,
        visuals.bg_fill,
        visuals.bg_stroke,
        egui::StrokeKind::Inside,
    );
    let stroke = egui::Stroke::new(
        theme.shape.border * theme.metrics.glyphs.stroke_scale,
        visuals.fg_stroke.color,
    );
    paint_row_icon(ui.painter(), rect.center(), stroke, icon, side * 0.35);
    response.on_hover_text(tooltip)
}

fn paint_row_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    stroke: egui::Stroke,
    icon: RowIcon,
    r: f32,
) {
    match icon {
        RowIcon::Play => {
            let pts = [
                center + egui::vec2(-r * 0.35, -r),
                center + egui::vec2(-r * 0.35, r),
                center + egui::vec2(r, 0.0),
            ];
            painter.add(egui::Shape::convex_polygon(
                pts.to_vec(),
                stroke.color,
                stroke,
            ));
        }
        RowIcon::Pause => {
            let bar_w = r * 0.28;
            let bar_h = r * 1.5;
            let gap = r * 0.5;
            for offset in [-gap, gap] {
                let rect = egui::Rect::from_center_size(
                    center + egui::vec2(offset, 0.0),
                    egui::vec2(bar_w, bar_h),
                );
                painter.rect_filled(rect, egui::CornerRadius::same(0), stroke.color);
            }
        }
        RowIcon::Cancel => {
            let d = r * 1.25;
            painter.line_segment(
                [center + egui::vec2(-d, -d), center + egui::vec2(d, d)],
                stroke,
            );
            painter.line_segment(
                [center + egui::vec2(-d, d), center + egui::vec2(d, -d)],
                stroke,
            );
        }
        RowIcon::Remove => paint_trash(painter, center, stroke, r),
    }
}

fn paint_trash(painter: &egui::Painter, center: egui::Pos2, stroke: egui::Stroke, r: f32) {
    let color = stroke.color;
    let width = r * 1.3;
    let height = r * 1.5;
    let left = center.x - width / 2.0;
    let right = center.x + width / 2.0;
    let top = center.y - height / 2.0;
    let bottom = center.y + height / 2.0;
    let taper = width * 0.22;
    let body = [
        egui::pos2(left + taper, top),
        egui::pos2(right - taper, top),
        egui::pos2(right, bottom),
        egui::pos2(left, bottom),
    ];
    painter.add(egui::Shape::convex_polygon(
        body.to_vec(),
        Color32::TRANSPARENT,
        stroke,
    ));
    let lid_h = r * 0.28;
    let lid = egui::Rect::from_center_size(
        egui::pos2(center.x, top + lid_h / 2.0),
        egui::vec2(width * 1.15, lid_h),
    );
    painter.rect_filled(lid, egui::CornerRadius::same(0), color);
}

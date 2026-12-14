//! Browser screen: address bar and webview placement.

use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::{primary_button, toolbar_button, ToolbarIcon};
use crate::viewmodel::ViewModel;

/// Renders the browser controls and returns the rectangle reserved for the webview.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) -> Option<egui::Rect> {
    let back = view_model.t("browser.back");
    let forward = view_model.t("browser.forward");
    let reload = view_model.t("browser.reload");
    let capture = view_model.t("browser.capture");
    let placeholder = view_model.t("browser.url.placeholder");

    ui.horizontal(|ui| {
        if toolbar_button(ui, ToolbarIcon::Back, &back, theme).clicked() {
            view_model.go_back();
        }
        if toolbar_button(ui, ToolbarIcon::Forward, &forward, theme).clicked() {
            view_model.go_forward();
        }
        if toolbar_button(ui, ToolbarIcon::Reload, &reload, theme).clicked() {
            view_model.reload();
        }
        ui.add_space(theme.spacing.xs);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.add(primary_button(capture)).clicked() {
                view_model.download_current_page();
            }
            let field = egui::TextEdit::singleline(view_model.browser_input_mut())
                .hint_text(placeholder)
                .desired_width(ui.available_width());
            let response = ui.add(field);
            if response.gained_focus() || response.clicked() {
                view_model.focus_parent();
            }
            if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                view_model.navigate();
            }
        });
    });

    ui.add_space(theme.spacing.sm);

    if !view_model.webview_enabled() {
        empty_panel(ui, &view_model.t("browser.webview_disabled"), theme);
        return None;
    }

    let rect = ui.available_rect_before_wrap();
    if view_model.webview_failed() {
        empty_panel(ui, &view_model.t("browser.webview_unavailable"), theme);
        return None;
    }
    if rect.height() > theme.spacing.xl {
        ui.allocate_rect(rect, egui::Sense::hover());
    }

    (rect.height() > theme.spacing.xl).then_some(rect)
}

fn empty_panel(ui: &mut egui::Ui, message: &str, theme: &Theme) {
    egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            ui.label(RichText::new(message).color(theme.palette.muted));
        });
}

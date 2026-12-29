//! Browser screen: address bar, history column and webview placement.

use dafa_core::features::browser::history::HistoryEntry;
use eframe::egui::{self, RichText};
use time::UtcOffset;

use crate::format::{domain, format_hour_minute};
use crate::theme::Theme;
use crate::ui::common::{primary_button, toolbar_button, ToolbarIcon};
use crate::ui::dialogs::file_finder;
use crate::viewmodel::ViewModel;

/// Renders the browser controls and returns the rectangle reserved for the webview.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) -> Option<egui::Rect> {
    let back = view_model.translate("browser.back");
    let forward = view_model.translate("browser.forward");
    let reload = view_model.translate("browser.reload");
    let find_files = view_model.file_finder_label();
    let history = view_model.translate("browser.history");
    let placeholder = view_model.translate("browser.url.placeholder");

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
        if ui
            .selectable_label(view_model.history_open(), history)
            .clicked()
        {
            view_model.toggle_history();
        }
        ui.add_space(theme.spacing.xs);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let available = view_model.webview_enabled() && !view_model.webview_failed();
            if ui
                .add_enabled(available, primary_button(find_files))
                .clicked()
            {
                if view_model.file_finder_open() {
                    ui.ctx().send_viewport_cmd_to(
                        file_finder::viewport_id(),
                        egui::ViewportCommand::Focus,
                    );
                } else {
                    view_model.open_file_finder();
                }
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
        empty_panel(ui, &view_model.translate("browser.webview_disabled"), theme);
        return None;
    }

    if view_model.webview_failed() {
        empty_panel(
            ui,
            &view_model.translate("browser.webview_unavailable"),
            theme,
        );
        return None;
    }

    let mut reserved = None;
    ui.horizontal_top(|ui| {
        if view_model.history_open() {
            history_column(ui, view_model, theme);
        }
        let rect = ui.available_rect_before_wrap();
        if rect.height() > theme.spacing.xl {
            ui.allocate_rect(rect, egui::Sense::hover());
            reserved = Some(rect);
        }
    });
    reserved
}

fn history_column(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    let entries = view_model.history_entries().to_vec();
    let empty = view_model.translate("browser.history.empty");
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    egui::Frame::new()
        .fill(theme.palette.surface)
        .stroke(egui::Stroke::new(theme.shape.border, theme.palette.border))
        .corner_radius(egui::CornerRadius::same(theme.shape.corner))
        .inner_margin(theme.spacing.sm)
        .show(ui, |ui| {
            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_width(theme.metrics.history_width);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_height(ui.available_height())
                    .show(ui, |ui| {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            if entries.is_empty() {
                                ui.label(RichText::new(empty).color(theme.palette.muted));
                                return;
                            }
                            for entry in &entries {
                                let visited = format_hour_minute(entry.visited_at, offset);
                                if history_row(ui, entry, &visited, theme) {
                                    view_model.navigate_to(&entry.url);
                                }
                                ui.add_space(theme.spacing.xs);
                            }
                        });
                    });
            });
        });
    ui.add_space(theme.spacing.sm);
}

fn history_row(ui: &mut egui::Ui, entry: &HistoryEntry, visited: &str, theme: &Theme) -> bool {
    let site = domain(&entry.url);
    let title = entry
        .title
        .as_deref()
        .filter(|title| !title.is_empty())
        .unwrap_or(&site);
    ui.scope(|ui| {
        ui.set_width(ui.available_width());
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(visited)
                            .size(theme.typography.small)
                            .color(theme.palette.muted),
                    )
                    .selectable(false),
                );
                ui.add(
                    egui::Label::new(RichText::new(title).strong())
                        .truncate()
                        .selectable(false),
                );
            });
            ui.add(
                egui::Label::new(
                    RichText::new(&site)
                        .size(theme.typography.small)
                        .color(theme.palette.muted),
                )
                .truncate()
                .selectable(false),
            );
        });
    })
    .response
    .interact(egui::Sense::click())
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(&entry.url)
    .clicked()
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

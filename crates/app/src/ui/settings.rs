//! Settings screen: preferences with save as the only primary action.

use dafa_core::features::settings::model::{LogLevel, Theme as CoreTheme};
use eframe::egui::{self, RichText};

use crate::theme::Theme;
use crate::ui::common::primary_button;
use crate::viewmodel::ViewModel;

/// Largest concurrent download count offered in the form.
const MAX_CONCURRENT_LIMIT: u32 = 32;

/// Largest segment count offered in the form.
const SEGMENT_LIMIT: u32 = 32;

/// Renders the settings form.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.md);

    let theme_label = view_model.t("settings.theme");
    let system = view_model.t("settings.theme.system");
    let light = view_model.t("settings.theme.light");
    let dark = view_model.t("settings.theme.dark");
    let max_concurrent = view_model.t("settings.max_concurrent");
    let segments = view_model.t("settings.segments");
    let webview = view_model.t("settings.webview");
    let log_label = view_model.t("settings.log_level");
    let log_error = view_model.t("settings.log_level.error");
    let log_warn = view_model.t("settings.log_level.warn");
    let log_info = view_model.t("settings.log_level.info");
    let log_debug = view_model.t("settings.log_level.debug");
    let log_trace = view_model.t("settings.log_level.trace");
    let save = view_model.t("settings.save");
    let cancel = view_model.t("dialog.cancel");

    let draft = view_model.draft_config_mut();

    egui::Grid::new("settings.form")
        .num_columns(2)
        .spacing([theme.spacing.lg, theme.spacing.md])
        .show(ui, |ui| {
            ui.label(theme_label);
            ui.horizontal(|ui| {
                ui.radio_value(&mut draft.theme, CoreTheme::System, system);
                ui.radio_value(&mut draft.theme, CoreTheme::Light, light);
                ui.radio_value(&mut draft.theme, CoreTheme::Dark, dark);
            });
            ui.end_row();

            ui.label(max_concurrent);
            ui.add(
                egui::DragValue::new(&mut draft.max_concurrent_downloads)
                    .range(1..=MAX_CONCURRENT_LIMIT),
            );
            ui.end_row();

            ui.label(segments);
            ui.add(egui::DragValue::new(&mut draft.segment_count).range(1..=SEGMENT_LIMIT));
            ui.end_row();

            ui.label(webview);
            ui.checkbox(&mut draft.webview_enabled, "");
            ui.end_row();

            ui.label(log_label);
            egui::ComboBox::from_id_salt("settings.log_level")
                .selected_text(log_level_label(
                    draft.log_level,
                    &[
                        (LogLevel::Error, &log_error),
                        (LogLevel::Warn, &log_warn),
                        (LogLevel::Info, &log_info),
                        (LogLevel::Debug, &log_debug),
                        (LogLevel::Trace, &log_trace),
                    ],
                ))
                .show_ui(ui, |ui| {
                    for (level, label) in [
                        (LogLevel::Error, &log_error),
                        (LogLevel::Warn, &log_warn),
                        (LogLevel::Info, &log_info),
                        (LogLevel::Debug, &log_debug),
                        (LogLevel::Trace, &log_trace),
                    ] {
                        ui.selectable_value(&mut draft.log_level, level, label);
                    }
                });
            ui.end_row();
        });

    ui.add_space(theme.spacing.lg);
    ui.horizontal(|ui| {
        if ui.add(primary_button(save)).clicked() {
            view_model.save_settings();
        }
        if ui.button(cancel).clicked() {
            view_model.reset_draft();
        }
    });

    ui.add_space(theme.spacing.md);
    ui.label(RichText::new(view_model.t("settings.restart_hint")).color(theme.palette.muted));
}

fn log_level_label<'a>(level: LogLevel, options: &[(LogLevel, &'a String); 5]) -> &'a str {
    options
        .iter()
        .find(|(candidate, _)| *candidate == level)
        .map(|(_, label)| label.as_str())
        .unwrap_or_default()
}

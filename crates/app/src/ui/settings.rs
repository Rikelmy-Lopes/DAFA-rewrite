//! Settings screen: preferences with save as the only primary action.

use dafa_core::features::settings::model::{LogLevel, Theme as CoreTheme};
use eframe::egui::{self, RichText};

use crate::format::format_speed;
use crate::theme::Theme;
use crate::ui::common::primary_button;
use crate::viewmodel::ViewModel;

/// Largest concurrent download count offered in the form.
const MAX_CONCURRENT_LIMIT: u32 = 32;

/// Largest segment count offered in the form.
const SEGMENT_LIMIT: u32 = 32;

/// Global speed limits offered in the form, in bytes per second.
const SPEED_LIMITS: [u64; 13] = [
    0,
    128 * 1024,
    512 * 1024,
    1024 * 1024,
    2 * 1024 * 1024,
    3 * 1024 * 1024,
    4 * 1024 * 1024,
    5 * 1024 * 1024,
    10 * 1024 * 1024,
    20 * 1024 * 1024,
    25 * 1024 * 1024,
    50 * 1024 * 1024,
    100 * 1024 * 1024,
];

/// Renders the settings form.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.md);

    let theme_label = view_model.t("settings.theme");
    let system = view_model.t("settings.theme.system");
    let light = view_model.t("settings.theme.light");
    let dark = view_model.t("settings.theme.dark");
    let max_concurrent = view_model.t("settings.max_concurrent");
    let speed = view_model.t("settings.max_download_speed");
    let unlimited = view_model.t("settings.speed.unlimited");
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

            ui.label(speed);
            let mut index = nearest_speed_index(draft.max_download_speed);
            let response = ui.add(
                egui::Slider::new(&mut index, 0..=SPEED_LIMITS.len() - 1)
                    .custom_formatter(|value, _| {
                        speed_text(SPEED_LIMITS[speed_index(value)], &unlimited)
                    })
                    .custom_parser(|text| {
                        let text = text.trim();
                        SPEED_LIMITS
                            .iter()
                            .position(|limit| speed_text(*limit, &unlimited) == text)
                            .map(|position| position as f64)
                    }),
            );
            if response.changed() {
                draft.max_download_speed = SPEED_LIMITS[index];
            }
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

/// Returns the label for a global speed limit; zero means unlimited.
fn speed_text(bytes_per_second: u64, unlimited: &str) -> String {
    if bytes_per_second == 0 {
        unlimited.to_owned()
    } else {
        format_speed(bytes_per_second)
    }
}

/// Returns the speed option closest to a configured value.
fn nearest_speed_index(bytes_per_second: u64) -> usize {
    SPEED_LIMITS
        .iter()
        .enumerate()
        .min_by_key(|(_, limit)| limit.abs_diff(bytes_per_second))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// Returns the speed option selected by the slider value.
fn speed_index(value: f64) -> usize {
    let rounded = value.round();
    if rounded.is_finite() && rounded >= 0.0 {
        (rounded as usize).min(SPEED_LIMITS.len() - 1)
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_speed_means_unlimited() {
        assert_eq!(speed_text(0, "Unlimited"), "Unlimited");
    }

    #[test]
    fn positive_speed_uses_binary_units_per_second() {
        assert_eq!(speed_text(128 * 1024, "Unlimited"), "128 KB/s");
        assert_eq!(speed_text(1024 * 1024, "Unlimited"), "1 MB/s");
    }

    #[test]
    fn options_are_sorted_and_unique() {
        let mut sorted = SPEED_LIMITS.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        assert_eq!(sorted.as_slice(), SPEED_LIMITS.as_slice());
        assert_eq!(SPEED_LIMITS.len(), 13);
    }

    #[test]
    fn slider_index_maps_to_its_speed_option() {
        assert_eq!(speed_index(0.0), 0);
        assert_eq!(speed_index(3.4), 3);
        assert_eq!(speed_index(999.0), SPEED_LIMITS.len() - 1);
        assert_eq!(speed_index(f64::NAN), 0);
    }

    #[test]
    fn configured_speed_selects_the_nearest_option() {
        assert_eq!(nearest_speed_index(0), 0);
        assert_eq!(nearest_speed_index(1024 * 1024), 3);
        assert_eq!(nearest_speed_index(900 * 1024), 3);
        assert_eq!(nearest_speed_index(130 * 1024), 1);
    }
}

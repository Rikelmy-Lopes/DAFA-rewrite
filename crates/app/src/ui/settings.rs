//! Settings screen: preferences with save as the only primary action.

use dafa_core::features::settings::model::{
    LogLevel, Theme as CoreTheme, MAX_CONCURRENT_DOWNLOADS_RANGE, SEGMENT_COUNT_RANGE, SPEED_LIMITS,
};
use eframe::egui::{self, RichText};

use crate::format::format_speed;
use crate::theme::Theme;
use crate::ui::common::primary_button;
use crate::viewmodel::ViewModel;

/// Renders the settings form.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel, theme: &Theme) {
    ui.add_space(theme.spacing.md);

    let theme_label = view_model.translate("settings.theme");
    let system = view_model.translate("settings.theme.system");
    let light = view_model.translate("settings.theme.light");
    let dark = view_model.translate("settings.theme.dark");
    let max_concurrent = view_model.translate("settings.max_concurrent");
    let speed = view_model.translate("settings.max_download_speed");
    let unlimited = view_model.translate("settings.speed.unlimited");
    let segments = view_model.translate("settings.segment_count");
    let webview = view_model.translate("settings.webview");
    let log_label = view_model.translate("settings.log_level");
    let log_levels = LogLevel::ALL.map(|level| (level, view_model.translate(&level.label_key())));
    let show_library_logs = view_model.translate("settings.show_library_logs");
    let save = view_model.translate("settings.save");
    let cancel = view_model.translate("dialog.cancel");

    let draft = view_model.draft_config_mut();

    egui::Grid::new("settings.form")
        .num_columns(2)
        .spacing([theme.spacing.lg, theme.spacing.md])
        .show(ui, |ui| {
            ui.label(theme_label);
            egui::ComboBox::from_id_salt("settings.theme")
                .selected_text(match draft.theme {
                    CoreTheme::System => system.as_str(),
                    CoreTheme::Light => light.as_str(),
                    CoreTheme::Dark => dark.as_str(),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut draft.theme, CoreTheme::System, &system);
                    ui.selectable_value(&mut draft.theme, CoreTheme::Light, &light);
                    ui.selectable_value(&mut draft.theme, CoreTheme::Dark, &dark);
                });
            ui.end_row();

            ui.label(max_concurrent);
            ui.horizontal(|ui| {
                ui.add(
                    egui::Slider::new(
                        &mut draft.max_concurrent_downloads,
                        MAX_CONCURRENT_DOWNLOADS_RANGE,
                    )
                    .show_value(false),
                );
                ui.label(draft.max_concurrent_downloads.to_string());
            });
            ui.end_row();

            ui.label(segments);
            segment_slider(ui, &mut draft.segment_count);
            ui.end_row();

            ui.label(speed);
            let mut index = nearest_speed_index(draft.max_download_speed);
            ui.horizontal(|ui| {
                let response = ui.add(
                    egui::Slider::new(&mut index, 0..=SPEED_LIMITS.len() - 1).show_value(false),
                );
                ui.label(speed_text(SPEED_LIMITS[index], &unlimited));
                if response.changed() {
                    draft.max_download_speed = SPEED_LIMITS[index];
                }
            });
            ui.end_row();

            ui.label(webview);
            ui.checkbox(&mut draft.webview_enabled, "");
            ui.end_row();

            ui.label(log_label);
            let selected_level_label = log_levels
                .iter()
                .find(|(level, _)| *level == draft.log_level)
                .map(|(_, label)| label.as_str())
                .unwrap_or_default();
            egui::ComboBox::from_id_salt("settings.log_level")
                .selected_text(selected_level_label)
                .show_ui(ui, |ui| {
                    for (level, label) in log_levels {
                        ui.selectable_value(&mut draft.log_level, level, label);
                    }
                });
            ui.end_row();
            ui.label(show_library_logs);
            ui.checkbox(&mut draft.show_library_logs, "");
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
    ui.label(
        RichText::new(view_model.translate("settings.runtime_hint")).color(theme.palette.muted),
    );
}

/// Shows the segment count control shared by Settings and the download dialog.
pub(super) fn segment_slider(ui: &mut egui::Ui, count: &mut u32) {
    ui.horizontal(|ui| {
        ui.add(egui::Slider::new(count, SEGMENT_COUNT_RANGE).show_value(false));
        ui.label(count.to_string());
    });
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
    fn configured_speed_selects_the_nearest_option() {
        assert_eq!(SPEED_LIMITS[nearest_speed_index(0)], 0);
        assert_eq!(SPEED_LIMITS[nearest_speed_index(1024 * 1024)], 1024 * 1024);
        assert_eq!(SPEED_LIMITS[nearest_speed_index(900 * 1024)], 1024 * 1024);
        assert_eq!(SPEED_LIMITS[nearest_speed_index(130 * 1024)], 128 * 1024);
    }
}

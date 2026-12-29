//! Confirmation dialog shown before a captured URL is queued.

use eframe::egui::{self, RichText};

use crate::format::{format_total_size, format_video_duration};
use crate::theme::Theme;
use crate::ui::common::primary_button;
use crate::viewmodel::PendingDownload;

/// Text shown by the download confirmation dialog.
#[derive(Debug, Clone)]
pub struct DownloadLabels {
    /// Window title.
    pub title: String,
    /// URL field label.
    pub url: String,
    /// File-name field label.
    pub file_name: String,
    /// Extension field label.
    pub extension: String,
    /// Size field label.
    pub size: String,
    /// Label for the video resolution field.
    pub resolution: String,
    /// Label for the video duration field.
    pub duration: String,
    /// Resolution display pattern.
    pub resolution_value: String,
    /// Label for the subtitle selector.
    pub subtitles: String,
    /// Label for downloading without subtitles.
    pub subtitle_none: String,
    /// Manifest error to show in the dialog.
    pub preview_error: Option<String>,
    /// Label for this download's segment count.
    pub segments: String,
    /// Destination field label.
    pub location: String,
    /// Copy button label.
    pub copy: String,
    /// Folder picker button label.
    pub change_folder: String,
    /// Dismiss button label.
    pub cancel: String,
    /// Add-to-list button label.
    pub add: String,
    /// Start-download button label.
    pub start: String,
    /// Placeholder shown while metadata loads.
    pub loading: String,
    /// Placeholder shown when the server reports no size.
    pub size_unknown: String,
}

/// What the user chose in the dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadDecision {
    /// The dialog is still open.
    None,
    /// The user dismissed the dialog.
    Cancel,
    /// The user added the download without starting it.
    Add,
    /// The user queued and started the download.
    Start,
    /// The user asked for another destination folder.
    ChangeFolder,
}

/// Renders the dialog content and returns the user's decision.
pub fn show(
    ui: &mut egui::Ui,
    pending: &mut PendingDownload,
    labels: &DownloadLabels,
    theme: &Theme,
    focus: bool,
) -> DownloadDecision {
    let mut decision = DownloadDecision::None;
    let resolving = pending.is_resolving();
    let is_retry = pending.video_retry().is_some();
    let editable = !resolving && !is_retry;
    egui::Frame::new()
        .fill(theme.palette.surface)
        .inner_margin(theme.spacing.lg)
        .show(ui, |ui| {
            field_label(ui, &labels.url, theme);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(&labels.copy).clicked() {
                        ui.ctx().copy_text(pending.url.clone());
                    }
                    let mut url = pending.url.clone();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut url).desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(theme.spacing.xs);

            ui.horizontal(|ui| {
                let extension_width = theme.metrics.dialogs.download_extension_width;
                let name_width = (ui.available_width() - extension_width - theme.spacing.sm)
                    .max(theme.metrics.dialogs.download_name_min_width);
                ui.vertical(|ui| {
                    field_label(ui, &labels.file_name, theme);
                    let mut name = pending.file_name.clone();
                    // While the probe is in flight the name is not final yet:
                    // it may still gain collision numbering, so edits are off.
                    let name_response = ui.add_enabled(
                        editable,
                        egui::TextEdit::singleline(&mut name)
                            .desired_width(name_width)
                            .hint_text(labels.file_name.clone()),
                    );
                    if focus && editable {
                        name_response.request_focus();
                    }
                    if name_response.changed() {
                        pending.set_file_name(&name);
                    }
                });
                ui.add_space(theme.spacing.sm);
                ui.vertical(|ui| {
                    field_label(ui, &labels.extension, theme);
                    let mut extension = pending.extension().to_owned();
                    let extension_response = ui.add_enabled(
                        editable && !pending.is_video(),
                        egui::TextEdit::singleline(&mut extension).desired_width(extension_width),
                    );
                    if extension_response.changed() {
                        pending.set_extension(&extension);
                    }
                });
            });
            ui.add_space(theme.spacing.xs);

            if pending.is_video() {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| show_resolution(ui, pending, labels, theme));
                    ui.vertical(|ui| show_subtitles(ui, pending, labels, theme));
                });
            }
            if pending.shows_duration() {
                field_label(ui, &labels.duration, theme);
                ui.label(format_video_duration(pending.duration()));
                ui.add_space(theme.spacing.xs);
            }
            field_label(ui, &labels.size, theme);
            ui.horizontal(|ui| {
                if resolving {
                    ui.spinner();
                    ui.label(RichText::new(&labels.loading).color(theme.palette.muted));
                } else if let Some(error) = &labels.preview_error {
                    ui.label(RichText::new(error).color(theme.palette.danger));
                } else {
                    ui.label(RichText::new(size_text(
                        pending.size_bytes(),
                        pending.is_video(),
                        &labels.size_unknown,
                    )));
                }
            });
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.segments, theme);
            ui.scope(|ui| {
                // Reserve two digits so dragging past 9 doesn't resize the track.
                let value_width = ui
                    .painter()
                    .layout_no_wrap(
                        "88".into(),
                        egui::TextStyle::Body.resolve(ui.style()),
                        theme.palette.text,
                    )
                    .size()
                    .x;
                ui.spacing_mut().slider_width =
                    (ui.available_width() - value_width - ui.spacing().item_spacing.x).max(0.0);
                // The default rail matches the dialog surface.
                ui.visuals_mut().widgets.inactive.bg_fill = theme.palette.muted;
                ui.add_enabled_ui(!is_retry, |ui| {
                    crate::ui::settings::segment_slider(ui, &mut pending.segment_count);
                });
            });
            ui.add_space(theme.spacing.xs);

            field_label(ui, &labels.location, theme);
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!is_retry, egui::Button::new(&labels.change_folder))
                        .clicked()
                    {
                        decision = DownloadDecision::ChangeFolder;
                    }
                    let mut location = pending.directory.display().to_string();
                    ui.add_enabled(
                        false,
                        egui::TextEdit::singleline(&mut location).desired_width(f32::INFINITY),
                    );
                });
            });
            ui.add_space(theme.spacing.sm);

            ui.horizontal(|ui| {
                if ui.button(&labels.cancel).clicked() {
                    decision = DownloadDecision::Cancel;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(pending.can_confirm(), primary_button(&labels.start))
                        .clicked()
                    {
                        decision = DownloadDecision::Start;
                    }
                    ui.add_space(theme.spacing.xs);
                    if !is_retry
                        && ui
                            .add_enabled(pending.can_confirm(), egui::Button::new(&labels.add))
                            .clicked()
                    {
                        decision = DownloadDecision::Add;
                    }
                });
            });
        });

    decision
}

fn show_resolution(
    ui: &mut egui::Ui,
    pending: &mut PendingDownload,
    labels: &DownloadLabels,
    theme: &Theme,
) {
    let Some((options, selected)) = pending.video_resolution() else {
        return;
    };
    let mut heights = options.iter().filter_map(|option| option.resolution);
    let Some(first) = heights.next() else {
        return;
    };
    let value = |height: u32| {
        labels
            .resolution_value
            .replace("{height}", &height.to_string())
    };
    field_label(ui, &labels.resolution, theme);
    if heights.clone().next().is_none() {
        ui.label(value(first));
        return;
    }
    egui::ComboBox::from_id_salt("video-resolution")
        .selected_text(selected.map(value).unwrap_or_default())
        .show_ui(ui, |ui| {
            for height in std::iter::once(first).chain(heights) {
                ui.selectable_value(selected, Some(height), value(height));
            }
        });
}

fn field_label(ui: &mut egui::Ui, text: &str, theme: &Theme) {
    ui.label(RichText::new(text).small().color(theme.palette.muted));
}

fn show_subtitles(
    ui: &mut egui::Ui,
    pending: &mut PendingDownload,
    labels: &DownloadLabels,
    theme: &Theme,
) {
    let Some((options, selected)) = pending.video_subtitles() else {
        return;
    };
    let label = |option: &dafa_core::features::video_downloads::SubtitleOption| {
        option.language.as_ref().map_or_else(
            || option.name.clone(),
            |language| format!("{} ({language})", option.name),
        )
    };
    let selected_text = options
        .iter()
        .find(|option| Some(&option.url) == selected.as_ref())
        .map_or_else(|| labels.subtitle_none.clone(), label);
    field_label(ui, &labels.subtitles, theme);
    egui::ComboBox::from_id_salt("video-subtitles")
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, &labels.subtitle_none);
            for option in options {
                ui.selectable_value(selected, Some(option.url.clone()), label(option));
            }
        });
}

/// Renders a byte count, or the fallback when the size is unknown.
fn size_text(size_bytes: Option<u64>, estimated: bool, unknown: &str) -> String {
    size_bytes
        .map(|bytes| format_total_size(bytes, estimated))
        .unwrap_or_else(|| unknown.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_text_formats_known_sizes() {
        assert_eq!(size_text(Some(1_500), false, "Unknown"), "1.46 KB");
    }

    #[test]
    fn size_text_falls_back_when_the_size_is_unknown() {
        assert_eq!(size_text(None, false, "Unknown"), "Unknown");
    }
}

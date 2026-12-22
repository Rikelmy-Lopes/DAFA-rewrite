//! File finder modal controls and results.

use std::{borrow::Cow, num::NonZeroU32};

use dafa_core::features::file_finder::{ManifestKind, ScanCoverage};
use dafa_core::features::video_downloads::HlsRole;
use eframe::egui;
use url::Url;

use crate::viewmodel::ViewModel;

/// Shows the file finder and handles changes to filters or the selected URL.
pub fn show(view_model: &mut ViewModel, context: &egui::Context) {
    let mut settings = view_model.file_finder_settings();
    let mut depth = settings.depth.get();
    let mut selected = None;
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("file-finder")).show(context, |ui| {
        let size = context.content_rect().size();
        ui.set_width((size.x * 0.8).min(600.0));
        ui.heading(view_model.file_finder_label());
        ui.checkbox(
            &mut settings.images,
            view_model.translate("browser.find_files.images"),
        );
        ui.checkbox(
            &mut settings.files,
            view_model.translate("browser.find_files.files"),
        );
        ui.checkbox(
            &mut settings.videos,
            view_model.translate("browser.find_files.videos"),
        );
        ui.horizontal(|ui| {
            let label = ui.label(view_model.translate("browser.find_files.depth"));
            ui.add(
                egui::DragValue::new(&mut depth)
                    .range(1..=u32::MAX)
                    .update_while_editing(false),
            )
            .labelled_by(label.id)
            .on_hover_text(view_model.translate("browser.find_files.depth_help"));
        });
        ui.separator();
        selected = show_results(ui, view_model, size.y * 0.5);
        ui.separator();
        close = ui
            .button(view_model.translate("browser.find_files.close"))
            .clicked();
    });

    if let Some(depth) = NonZeroU32::new(depth) {
        settings.depth = depth;
    }
    view_model.set_file_finder_settings(settings);
    if let Some((url, with_audio)) = selected {
        view_model.download_found_file(url, with_audio);
    } else if close || modal.should_close() {
        view_model.close_file_finder();
    }
}

fn show_results(ui: &mut egui::Ui, view_model: &ViewModel, height: f32) -> Option<(String, bool)> {
    let settings = view_model.file_finder_settings();
    if !settings.images && !settings.files && !settings.videos {
        ui.label(view_model.translate("browser.find_files.no_filters"));
        return None;
    }
    if view_model.file_scan_in_progress() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(view_model.translate("browser.find_files.scanning"));
        });
    }
    let results = view_model.file_scan_results()?;
    let status = match results.coverage {
        ScanCoverage::Failed => Some("browser.find_files.failed"),
        ScanCoverage::Partial => Some("browser.find_files.partial"),
        ScanCoverage::Complete if results.urls.is_empty() => Some("browser.find_files.empty"),
        ScanCoverage::Complete => None,
    };
    if let Some(status) = status {
        ui.label(view_model.translate(status));
    }
    let row_height = ui
        .text_style_height(&egui::TextStyle::Body)
        .max(ui.spacing().interact_size.y);
    let layout = egui::Layout::top_down_justified(egui::Align::Min);
    ui.with_layout(layout, |ui| {
        egui::ScrollArea::vertical()
            .max_height(height)
            .auto_shrink([false, true])
            .show_rows(ui, row_height, results.urls.len(), |ui, rows| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let mut selected = None;
                for url in &results.urls[rows] {
                    let action = ui.horizontal(|ui| match results.manifest_kind(url) {
                        Some(ManifestKind::Hls) => show_hls_result(ui, view_model, url),
                        kind => {
                            let label = url_label(url);
                            let label = if kind == Some(ManifestKind::Dash) {
                                Cow::Owned(
                                    view_model
                                        .translate("browser.find_files.dash_manifest")
                                        .replace("{url}", &label),
                                )
                            } else {
                                label
                            };
                            ui.link(label).on_hover_text(url).clicked().then_some(false)
                        }
                    });
                    if let Some(with_audio) = action.inner {
                        selected = Some((url.clone(), with_audio));
                    }
                }
                selected
            })
            .inner
    })
    .inner
}

fn show_hls_result(ui: &mut egui::Ui, view_model: &ViewModel, url: &str) -> Option<bool> {
    let role = view_model.hls_role(url);
    let key = match role {
        HlsRole::Master(Some(_)) => "browser.find_files.hls_master_audio",
        HlsRole::Master(None) => "browser.find_files.hls_master",
        HlsRole::Media(_) => "browser.find_files.hls_media",
        HlsRole::Audio => "browser.find_files.hls_audio",
        HlsRole::Subtitles => "browser.find_files.hls_subtitles",
        HlsRole::Unknown => "browser.find_files.hls_manifest",
    };
    let mut kind = view_model.translate(key);
    if let HlsRole::Master(Some(name)) = role {
        kind = kind.replace("{language}", name);
    }
    let label = format!("{kind}: {}", url_label(url));
    if matches!(role, HlsRole::Audio | HlsRole::Subtitles) {
        ui.label(label).on_hover_text(url);
        return None;
    }
    let with_audio = matches!(role, HlsRole::Media(Some(_)))
        && ui
            .button(view_model.translate("browser.find_files.hls_download_with_audio"))
            .clicked();
    let direct = ui.link(label).on_hover_text(url).clicked();
    (with_audio || direct).then_some(with_audio)
}

fn url_label(url: &str) -> Cow<'_, str> {
    const ORIGIN_CHARS: usize = 30;
    const FILENAME_CHARS: usize = 23;
    const LABEL_CHARS: usize = ORIGIN_CHARS + 3 + FILENAME_CHARS;

    if url.chars().nth(LABEL_CHARS).is_none() {
        return Cow::Borrowed(url);
    }
    let Ok(parsed) = Url::parse(url) else {
        return Cow::Borrowed(url);
    };
    let origin = parsed.origin().ascii_serialization();
    let filename = parsed
        .path_segments()
        .and_then(|mut segments| segments.rfind(|segment| !segment.is_empty()))
        .unwrap_or_default();
    // Keep the extension visible when the filename is long.
    let start = filename
        .char_indices()
        .rev()
        .nth(FILENAME_CHARS - 1)
        .map_or(0, |(index, _)| index);
    let filename = &filename[start..];
    Cow::Owned(format!("{origin:.ORIGIN_CHARS$}...{filename}"))
}

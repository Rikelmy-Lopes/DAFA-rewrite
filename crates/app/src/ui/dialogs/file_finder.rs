//! File finder modal controls and results.

use std::{borrow::Cow, num::NonZeroU32};

use dafa_core::features::file_finder::{ManifestKind, ScanCoverage};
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
    if let Some(url) = selected {
        view_model.download_found_file(url);
    } else if close || modal.should_close() {
        view_model.close_file_finder();
    }
}

fn show_results(ui: &mut egui::Ui, view_model: &ViewModel, height: f32) -> Option<String> {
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
    let row_height = ui.text_style_height(&egui::TextStyle::Body);
    let layout = egui::Layout::top_down_justified(egui::Align::Min);
    ui.with_layout(layout, |ui| {
        egui::ScrollArea::vertical()
            .max_height(height)
            .auto_shrink([false, true])
            .show_rows(ui, row_height, results.urls.len(), |ui, rows| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                let mut selected = None;
                for url in &results.urls[rows] {
                    let label = url_label(url);
                    let manifest_key = match results.manifest_kind(url) {
                        Some(ManifestKind::Hls) => Some("browser.find_files.hls_manifest"),
                        Some(ManifestKind::Dash) => Some("browser.find_files.dash_manifest"),
                        None => None,
                    };
                    let label = match manifest_key {
                        Some(key) => Cow::Owned(view_model.translate(key).replace("{url}", &label)),
                        None => label,
                    };
                    if ui.link(label).on_hover_text(url).clicked() {
                        selected = Some(url.clone());
                    }
                }
                selected
            })
            .inner
    })
    .inner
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

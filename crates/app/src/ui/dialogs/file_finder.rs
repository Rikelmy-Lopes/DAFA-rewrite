//! File finder modal controls and results.

use std::num::NonZeroU32;

use dafa_core::features::file_finder::{ManifestKind, ScanCoverage};
use dafa_core::features::video_downloads::HlsRole;
use eframe::egui;

use crate::{
    theme::Theme,
    viewmodel::{preview_name, ViewModel},
};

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
        ui.horizontal_wrapped(|ui| {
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
        });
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
    let theme = Theme::for_dark(ui.visuals().dark_mode);
    let row_height = ui.text_style_height(&egui::TextStyle::Small)
        + ui.text_style_height(&egui::TextStyle::Body)
        + 3.0 * theme.spacing.xs;
    egui::ScrollArea::vertical()
        .max_height(height)
        .auto_shrink([false, true])
        .show_rows(ui, row_height, results.urls.len(), |ui, rows| {
            let mut selected = None;
            for url in &results.urls[rows] {
                let (detail, downloadable) = match results.manifest_kind(url) {
                    Some(ManifestKind::Hls) => hls_detail(view_model, url),
                    Some(ManifestKind::Dash) => (
                        Some(view_model.translate("browser.find_files.dash_manifest")),
                        true,
                    ),
                    None => (None, true),
                };
                let mut filename = preview_name(url);
                if let Some(detail) = detail {
                    filename = format!("{filename} · {detail}");
                }
                if show_result(ui, &theme, url, &filename, row_height, downloadable) {
                    selected = Some(url.clone());
                }
            }
            selected
        })
        .inner
}

fn show_result(
    ui: &mut egui::Ui,
    theme: &Theme,
    url: &str,
    filename: &str,
    row_height: f32,
    downloadable: bool,
) -> bool {
    let sense = if downloadable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), sense);
    let mut border = theme.palette.border;
    if downloadable {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, filename));
        if response.contains_pointer() || response.has_focus() {
            border = theme.palette.accent;
        }
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::same(theme.shape.corner),
        egui::Stroke::new(theme.shape.border, border),
        egui::StrokeKind::Inside,
    );
    let content = rect.shrink2(egui::vec2(theme.spacing.md, theme.spacing.xs));
    let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(content));
    row_ui.spacing_mut().item_spacing.y = theme.spacing.xs;
    row_ui.add(
        egui::Label::new(egui::RichText::new(url).small().color(theme.palette.muted))
            .truncate()
            .selectable(false),
    );
    row_ui.add(egui::Label::new(filename).truncate().selectable(false));
    response
        .on_hover_text(format!("{url}\n{filename}"))
        .clicked()
}

fn hls_detail(view_model: &ViewModel, url: &str) -> (Option<String>, bool) {
    let role = view_model.hls_role(url);
    let key = match role {
        HlsRole::Master(Some(_)) => "browser.find_files.hls_master_audio",
        HlsRole::Master(None) => "browser.find_files.hls_master",
        HlsRole::Media(_) => "browser.find_files.hls_media",
        HlsRole::Audio => "browser.find_files.hls_audio",
        HlsRole::Subtitles => "browser.find_files.hls_subtitles",
        HlsRole::Unknown => "browser.find_files.hls_manifest",
    };
    let mut detail = view_model.translate(key);
    if let HlsRole::Master(Some(name)) = role {
        detail = detail.replace("{language}", name);
    }
    (
        Some(detail),
        !matches!(role, HlsRole::Audio | HlsRole::Subtitles),
    )
}

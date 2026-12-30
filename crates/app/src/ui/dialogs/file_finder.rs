//! File finder window controls and results.

use std::num::NonZeroU32;

use dafa_core::features::downloads::model::filename::preview_filename;
use dafa_core::features::file_finder::{file_kind, FileKind, ManifestKind, ScanCoverage};
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::features::video_downloads::{is_video_url, HlsRole};
use eframe::egui::{self, text::LayoutJob, TextFormat, TextStyle};

use crate::{format::format_video_duration, theme::Theme, viewmodel::ViewModel};

/// Identifies the native file finder window.
pub fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("file-finder")
}

/// Shows the file finder and handles changes to filters or the selected URL.
pub fn show(ui: &mut egui::Ui, view_model: &mut ViewModel) {
    let close = egui::Panel::bottom("file-finder-footer")
        .resizable(false)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let close = ui
                    .button(view_model.translate("browser.find_files.close"))
                    .clicked();
                if ui
                    .button(view_model.translate("browser.find_files.clear"))
                    .clicked()
                {
                    view_model.clear_file_finder();
                    ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
                }
                close
            })
            .inner
        })
        .inner;
    let mut settings = view_model.file_finder_settings();
    let selected = egui::CentralPanel::default()
        .show(ui, |ui| {
            show_filters(ui, view_model, &mut settings);
            view_model.set_file_finder_settings(settings);
            ui.separator();
            show_results(ui, view_model)
        })
        .inner;

    if let Some(url) = selected {
        view_model.download_found_file(url);
    } else if close
        || ui.input(|input| input.viewport().close_requested())
        || ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        view_model.close_file_finder();
    }
}

fn show_filters(ui: &mut egui::Ui, view_model: &ViewModel, settings: &mut FileFinderSettings) {
    let mut depth = settings.depth.get();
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
    if let Some(depth) = NonZeroU32::new(depth) {
        settings.depth = depth;
    }
}

fn show_results(ui: &mut egui::Ui, view_model: &ViewModel) -> Option<String> {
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
    let subtitles = view_model.found_subtitles();
    let status = match results.coverage {
        ScanCoverage::Failed => Some("browser.find_files.failed"),
        ScanCoverage::Partial => Some("browser.find_files.partial"),
        ScanCoverage::Complete if results.urls.is_empty() && subtitles.is_empty() => {
            Some("browser.find_files.empty")
        }
        ScanCoverage::Complete => None,
    };
    if let Some(status) = status {
        ui.label(view_model.translate(status));
    }
    let theme = Theme::for_dark(ui.visuals().dark_mode);
    let small_height = ui.text_style_height(&egui::TextStyle::Small);
    let row_height =
        small_height + ui.text_style_height(&egui::TextStyle::Body) + 3.0 * theme.spacing.xs;
    let video_row_extra = small_height + theme.spacing.xs;
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut selected = None;
            for url in &results.urls {
                if subtitles.contains_key(url.as_str()) {
                    continue;
                }
                let (detail, downloadable, may_omit_audio) = match results.manifest_kind(url) {
                    Some(ManifestKind::Hls) => hls_detail(view_model, url),
                    Some(ManifestKind::Dash) => (
                        Some(view_model.translate("browser.find_files.dash_manifest")),
                        true,
                        false,
                    ),
                    None => (None, true, false),
                };
                let mut filename = preview_filename(url);
                if let Some(detail) = detail {
                    filename = format!("{filename} · {detail}");
                }
                let is_video = results.manifest_kind(url).is_some() || is_video_url(url);
                let kind = if matches!(view_model.hls_role(url), HlsRole::Audio) {
                    FileKind::Audio
                } else if matches!(view_model.hls_role(url), HlsRole::Subtitles) {
                    FileKind::Text
                } else if is_video {
                    FileKind::Video
                } else {
                    file_kind(url)
                };
                let duration = is_video.then(|| {
                    let value = format_video_duration(view_model.video_duration(url));
                    view_model
                        .translate("browser.find_files.duration_value")
                        .replace("{duration}", &value)
                });
                let row_height = row_height + if is_video { video_row_extra } else { 0.0 };
                let warning = may_omit_audio
                    .then(|| view_model.translate("browser.find_files.hls_may_omit_audio"));
                let title = result_title(ui, &theme, &filename, warning.as_deref());
                if show_result(
                    ui,
                    &theme,
                    url,
                    title,
                    row_height,
                    downloadable,
                    (duration.as_deref(), kind, view_model),
                ) {
                    selected = Some(url.clone());
                }
            }
            for (url, option) in subtitles {
                let detail = view_model.translate("browser.find_files.hls_subtitles");
                let filename = format!("{} · {detail}", option.name);
                let title = result_title(ui, &theme, &filename, None);
                if show_result(
                    ui,
                    &theme,
                    url,
                    title,
                    row_height,
                    true,
                    (None, FileKind::Text, view_model),
                ) {
                    selected = Some(url.to_owned());
                }
            }
            selected
        })
        .inner
}

fn result_title(ui: &egui::Ui, theme: &Theme, filename: &str, warning: Option<&str>) -> LayoutJob {
    let mut title = LayoutJob::default();
    let font = TextStyle::Body.resolve(ui.style());
    title.append(
        filename,
        0.0,
        TextFormat::simple(font.clone(), theme.palette.text),
    );
    if let Some(warning) = warning {
        title.append(
            " · ",
            0.0,
            TextFormat::simple(font.clone(), theme.palette.text),
        );
        title.append(
            warning,
            0.0,
            TextFormat::simple(font, theme.palette.warning),
        );
    }
    title
}

fn show_result(
    ui: &mut egui::Ui,
    theme: &Theme,
    url: &str,
    title: LayoutJob,
    row_height: f32,
    downloadable: bool,
    details: (Option<&str>, FileKind, &ViewModel),
) -> bool {
    let (duration, kind, view_model) = details;
    let sense = if downloadable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), sense);
    let mut border = theme.palette.border;
    if downloadable {
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, &title.text));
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
    let mut content = rect.shrink2(egui::vec2(theme.spacing.md, theme.spacing.xs));
    let icon_size = theme.typography.title;
    let icon_rect = egui::Rect::from_center_size(
        egui::pos2(content.left() + icon_size / 2.0, content.center().y),
        egui::vec2(icon_size, icon_size),
    );
    let (icon, key) = result_icon(kind);
    egui::Image::new(icon)
        .tint(theme.palette.text)
        .paint_at(ui, icon_rect);
    content.min.x = (icon_rect.right() + theme.spacing.sm).min(content.max.x);
    let mut row_ui = ui.new_child(egui::UiBuilder::new().max_rect(content));
    row_ui.spacing_mut().item_spacing.y = theme.spacing.xs;
    row_ui.add(
        egui::Label::new(egui::RichText::new(url).small().color(theme.palette.muted))
            .truncate()
            .selectable(false),
    );
    let hover_text = format!("{}\n{url}\n{}", view_model.translate(key), title.text);
    row_ui.add(egui::Label::new(title).truncate().selectable(false));
    if let Some(duration) = duration {
        row_ui.add(
            egui::Label::new(
                egui::RichText::new(duration)
                    .small()
                    .color(theme.palette.muted),
            )
            .truncate()
            .selectable(false),
        );
    }
    response.on_hover_text(hover_text).clicked()
}

fn result_icon(kind: FileKind) -> (egui::ImageSource<'static>, &'static str) {
    match kind {
        FileKind::File => (
            egui::include_image!("../../../assets/lucide/file.svg"),
            "browser.find_files.kind.file",
        ),
        FileKind::Text => (
            egui::include_image!("../../../assets/lucide/file-text.svg"),
            "browser.find_files.kind.text",
        ),
        FileKind::Document => (
            egui::include_image!("../../../assets/lucide/file-type.svg"),
            "browser.find_files.kind.document",
        ),
        FileKind::Archive => (
            egui::include_image!("../../../assets/lucide/file-archive.svg"),
            "browser.find_files.kind.archive",
        ),
        FileKind::Image => (
            egui::include_image!("../../../assets/lucide/file-image.svg"),
            "browser.find_files.kind.image",
        ),
        FileKind::Video => (
            egui::include_image!("../../../assets/lucide/video.svg"),
            "browser.find_files.kind.video",
        ),
        FileKind::Audio => (
            egui::include_image!("../../../assets/lucide/headphones.svg"),
            "browser.find_files.kind.audio",
        ),
    }
}

fn hls_detail(view_model: &ViewModel, url: &str) -> (Option<String>, bool, bool) {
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
        role.is_downloadable(),
        matches!(role, HlsRole::Media(_)),
    )
}

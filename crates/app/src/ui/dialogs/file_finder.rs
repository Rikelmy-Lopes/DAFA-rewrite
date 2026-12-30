//! File finder window controls and results.

use std::num::NonZeroU32;

use dafa_core::features::downloads::model::filename::preview_filename;
use dafa_core::features::file_finder::{FileKind, FileResult, FileResultKind, ScanCoverage};
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::features::video_downloads::HlsRole;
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
    let coverage = view_model.file_scan_coverage()?;
    let results = view_model.file_scan_results();
    let status = match coverage {
        ScanCoverage::Failed => Some("browser.find_files.failed"),
        ScanCoverage::Partial => Some("browser.find_files.partial"),
        ScanCoverage::Complete if results.len() == 0 => Some("browser.find_files.empty"),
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
            for result in results {
                let (filename, downloadable, warning) = result_label(view_model, &result);
                let duration = result_duration(view_model, &result);
                let row_height = row_height
                    + if duration.is_some() {
                        video_row_extra
                    } else {
                        0.0
                    };
                let title = result_title(ui, &theme, &filename, warning.as_deref());
                if show_result(
                    ui,
                    &theme,
                    result.url,
                    title,
                    row_height,
                    downloadable,
                    (duration.as_deref(), result.file_kind, view_model),
                ) {
                    selected = Some(result.url.to_owned());
                }
            }
            selected
        })
        .inner
}

fn result_label(view_model: &ViewModel, result: &FileResult<'_>) -> (String, bool, Option<String>) {
    let (detail, downloadable, warning) = match &result.kind {
        FileResultKind::Hls(role) => (
            hls_detail(view_model, role),
            role.is_downloadable(),
            matches!(role, HlsRole::Media(_))
                .then(|| view_model.translate("browser.find_files.hls_may_omit_audio")),
        ),
        FileResultKind::Dash => (
            view_model.translate("browser.find_files.dash_manifest"),
            true,
            None,
        ),
        FileResultKind::Subtitle(option) => {
            let detail = view_model.translate("browser.find_files.hls_subtitles");
            return (format!("{} · {detail}", option.name), true, None);
        }
        FileResultKind::File | FileResultKind::Video => {
            return (preview_filename(result.url), true, None);
        }
    };
    let filename = preview_filename(result.url);
    (format!("{filename} · {detail}"), downloadable, warning)
}

fn result_duration(view_model: &ViewModel, result: &FileResult<'_>) -> Option<String> {
    if !matches!(
        result.kind,
        FileResultKind::Video | FileResultKind::Hls(_) | FileResultKind::Dash
    ) {
        return None;
    }
    let value = format_video_duration(result.duration);
    Some(
        view_model
            .translate("browser.find_files.duration_value")
            .replace("{duration}", &value),
    )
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

fn hls_detail(view_model: &ViewModel, role: &HlsRole<'_>) -> String {
    let key = match role {
        HlsRole::Master(Some(_)) => "browser.find_files.hls_master_audio",
        HlsRole::Master(None) => "browser.find_files.hls_master",
        HlsRole::Media(_) => "browser.find_files.hls_media",
        HlsRole::Audio => "browser.find_files.hls_audio",
        HlsRole::Subtitles => "browser.find_files.hls_subtitles",
        HlsRole::Unknown => "browser.find_files.hls_manifest",
    };
    let detail = view_model.translate(key);
    if let HlsRole::Master(Some(name)) = role {
        return detail.replace("{language}", name);
    }
    detail
}

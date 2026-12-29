//! Dialog windows and their actions.

use eframe::egui;

use dafa_core::features::downloads::commands::EnqueueMode;

use crate::app::viewport::dialog_viewport;
use crate::theme::Theme;
use crate::ui::dialogs::download::{self, DownloadDecision, DownloadLabels};
use crate::ui::dialogs::file_finder;
use crate::ui::dialogs::manual_url::{self, ManualUrlDecision, ManualUrlLabels};
use crate::viewmodel::ViewModel;

/// Shows every open dialog.
pub fn show_overlays(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    download_labels: &DownloadLabels,
    manual_labels: &ManualUrlLabels,
) {
    if view_model.file_finder_open() {
        show_file_finder(view_model, context, theme);
    }
    if view_model.manual_url_dialog_open() {
        show_manual_dialog(view_model, context, theme, manual_labels);
    }
    if view_model.pending_download().is_some() {
        show_download_dialog(view_model, context, theme, download_labels);
    }
}

fn show_file_finder(view_model: &mut ViewModel, context: &egui::Context, theme: &Theme) {
    let title = view_model.file_finder_label();
    context.show_viewport_immediate(
        file_finder::viewport_id(),
        dialog_viewport(context, &title, theme.metrics.dialogs.file_finder),
        |ui, _class| file_finder::show(ui, view_model),
    );
    if !view_model.file_finder_open() {
        context.request_repaint();
    }
}

fn show_manual_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &ManualUrlLabels,
) {
    let focus = view_model.take_manual_focus();
    let previous_url = view_model.manual_url_mut().clone();
    let invalid = view_model.manual_url_invalid();
    let mut decision = ManualUrlDecision::None;
    let mut open = view_model.manual_url_dialog_open();

    egui::Window::new(&labels.title)
        .open(&mut open)
        .resizable(false)
        .collapsible(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(context, |ui| {
            egui::Frame::new()
                .fill(theme.palette.surface)
                .inner_margin(theme.spacing.lg)
                .show(ui, |ui| {
                    decision = manual_url::show(
                        ui,
                        view_model.manual_url_mut(),
                        labels,
                        theme,
                        focus,
                        invalid,
                    );
                });
        });

    if view_model.manual_url_mut().as_str() != previous_url.as_str() {
        view_model.clear_manual_url_invalid();
    }

    match decision {
        ManualUrlDecision::Ok => view_model.submit_manual_url(),
        ManualUrlDecision::Cancel => view_model.cancel_manual_url(),
        ManualUrlDecision::None if !open => view_model.cancel_manual_url(),
        ManualUrlDecision::None => {}
    }
}

fn show_download_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &DownloadLabels,
) {
    let Some(mut pending) = view_model.pending_download().cloned() else {
        return;
    };
    let focus = view_model.take_download_focus();
    let mut decision = DownloadDecision::None;
    let mut close_requested = false;
    let mut size = theme.metrics.dialogs.download;
    if pending.shows_duration() {
        size.y += theme.metrics.dialogs.download_video_extra_height;
    }
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("download-dialog"),
        dialog_viewport(context, &labels.title, size).with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                decision = download::show(ui, &mut pending, labels, theme, focus);
            });
        },
    );
    view_model.update_pending_download(pending);

    match decision {
        DownloadDecision::Add => view_model.confirm_pending_download(EnqueueMode::Hold),
        DownloadDecision::Start => view_model.confirm_pending_download(EnqueueMode::Start),
        DownloadDecision::ChangeFolder => view_model.choose_folder(),
        DownloadDecision::Cancel => view_model.cancel_pending_download(),
        DownloadDecision::None if close_requested => view_model.cancel_pending_download(),
        DownloadDecision::None => {}
    }
}

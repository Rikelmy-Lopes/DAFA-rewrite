//! Native dialog windows and their actions.

use eframe::egui;

use crate::app::viewport::dialog_viewport;
use crate::theme::Theme;
use crate::ui::download_dialog::{self, DownloadDecision, DownloadLabels};
use crate::ui::manual_url_dialog::{self, ManualUrlDecision, ManualUrlLabels};
use crate::viewmodel::ViewModel;

/// Shows every open dialog in its own native window, above the webview.
pub fn show_overlays(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    download_labels: &DownloadLabels,
    manual_labels: &ManualUrlLabels,
) {
    if view_model.manual_url_dialog_open() {
        show_manual_dialog(view_model, context, theme, manual_labels);
    }
    if view_model.pending_download().is_some() {
        show_download_dialog(view_model, context, theme, download_labels);
    }
}

fn show_manual_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &ManualUrlLabels,
) {
    let focus = view_model.take_manual_focus();
    let mut decision = ManualUrlDecision::None;
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("manual-url-dialog"),
        dialog_viewport(context, &labels.title, theme.metrics.dialogs.manual_url)
            .with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                decision =
                    manual_url_dialog::show(ui, view_model.manual_url_mut(), labels, theme, focus);
            });
        },
    );

    match decision {
        ManualUrlDecision::Ok => view_model.submit_manual_url(),
        ManualUrlDecision::Cancel => view_model.cancel_manual_url(),
        ManualUrlDecision::None if close_requested => view_model.cancel_manual_url(),
        ManualUrlDecision::None => {}
    }
}

fn show_download_dialog(
    view_model: &mut ViewModel,
    context: &egui::Context,
    theme: &Theme,
    labels: &DownloadLabels,
) {
    let Some(pending) = view_model.pending_download().cloned() else {
        return;
    };
    let location = view_model.downloads_dir().display().to_string();
    let mut decision = DownloadDecision::None;
    let mut close_requested = false;
    context.show_viewport_immediate(
        egui::ViewportId::from_hash_of("download-dialog"),
        dialog_viewport(context, &labels.title, theme.metrics.dialogs.download)
            .with_resizable(false),
        |ui, _class| {
            close_requested = ui.input(|input| input.viewport().close_requested());
            egui::Frame::central_panel(ui.style()).show(ui, |ui| {
                decision = download_dialog::show(
                    ui,
                    &pending.url,
                    &pending.preview_name,
                    &location,
                    labels,
                    theme,
                );
            });
        },
    );

    match decision {
        DownloadDecision::Confirm => view_model.confirm_pending_download(),
        DownloadDecision::Cancel => view_model.cancel_pending_download(),
        DownloadDecision::None if close_requested => view_model.cancel_pending_download(),
        DownloadDecision::None => {}
    }
}

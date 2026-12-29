//! eframe application shell and webview orchestration.

use std::sync::Arc;

use dafa_core::features::settings::logging::LoggingController;
use dafa_core::logging::format_error_chain;
use eframe::egui::{self, RichText};
use tokio::runtime::Runtime;

use crate::compose::Bootstrap;
use crate::theme::{self, Theme};
use crate::ui;
use crate::ui::dialogs::download::DownloadLabels;
use crate::ui::dialogs::manual_url::ManualUrlLabels;
use crate::viewmodel::{Screen, ToastKind, ViewModel};
use crate::webview::BrowserWebView;

mod browser;
mod dialogs;
mod viewport;

/// Root application state owned by the UI thread.
pub struct DafaApp {
    view_model: ViewModel,
    webview: Option<BrowserWebView>,
    _runtime: Runtime,
    _logging: Arc<LoggingController>,
}

impl DafaApp {
    /// Builds the application from the composition root.
    pub fn new(context: &eframe::CreationContext<'_>, bootstrap: Bootstrap) -> Self {
        egui_extras::install_image_loaders(&context.egui_ctx);
        let Bootstrap {
            catalog: _,
            view_model,
            runtime,
            logging,
        } = bootstrap;
        let view_model = ViewModel::new(context.egui_ctx.clone(), view_model);
        Self {
            view_model,
            webview: None,
            _runtime: runtime,
            _logging: logging,
        }
    }

    fn navigation(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        ui.horizontal(|ui| {
            for (screen, key) in [
                (Screen::Downloads, "nav.downloads"),
                (Screen::Browser, "nav.browser"),
                (Screen::Settings, "nav.settings"),
            ] {
                let selected = self.view_model.screen() == screen;
                let clicked = ui
                    .selectable_label(
                        selected,
                        RichText::new(self.view_model.translate(key)).strong(),
                    )
                    .clicked();
                if screen == Screen::Browser && self.view_model.webview_loading() {
                    ui.spinner();
                }
                if clicked {
                    self.view_model.set_screen(screen);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(toast) = self.view_model.toast() {
                    let color = match toast.kind {
                        ToastKind::Success => theme.palette.success,
                        ToastKind::Error => theme.palette.danger,
                    };
                    let message = self.view_model.translate(&toast.key);
                    ui.label(RichText::new(message).color(color).strong());
                }
            });
        });
    }

    fn sync_webview(
        &mut self,
        context: &egui::Context,
        frame: &mut eframe::Frame,
        browser_rect: Option<egui::Rect>,
    ) {
        browser::sync_webview(
            &mut self.view_model,
            &mut self.webview,
            context,
            frame,
            browser_rect,
        );
    }

    fn show_overlays(
        &mut self,
        context: &egui::Context,
        theme: &Theme,
        labels: &DownloadLabels,
        manual_labels: &ManualUrlLabels,
    ) {
        dialogs::show_overlays(&mut self.view_model, context, theme, labels, manual_labels);
    }
}

impl eframe::App for DafaApp {
    /// Stops active work and persists state before the window closes.
    fn on_exit(&mut self) {
        if let Err(error) = self.view_model.shutdown() {
            tracing::error!(
                error = %format_error_chain(&error),
                "download queue could not be persisted at shutdown"
            );
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.view_model.poll();
        let theme = theme::apply(ui.ctx(), self.view_model.current_config().theme);

        let labels = DownloadLabels {
            title: self.view_model.translate("download.dialog.title"),
            url: self.view_model.translate("download.dialog.url"),
            file_name: self.view_model.translate("download.dialog.file_name"),
            extension: self.view_model.translate("download.dialog.extension"),
            size: self.view_model.translate("download.dialog.size"),
            resolution: self.view_model.translate("download.dialog.resolution"),
            subtitles: self.view_model.translate("download.dialog.subtitles"),
            subtitle_none: self.view_model.translate("download.dialog.subtitle_none"),
            duration: self.view_model.translate("download.dialog.duration"),
            resolution_value: self
                .view_model
                .translate("download.dialog.resolution_value"),
            preview_error: self
                .view_model
                .pending_download()
                .and_then(crate::viewmodel::PendingDownload::preview_error)
                .map(|key| self.view_model.translate(key)),
            segments: self.view_model.translate("settings.segment_count"),
            location: self.view_model.translate("download.dialog.location"),
            copy: self.view_model.translate("download.dialog.copy"),
            change_folder: self.view_model.translate("download.dialog.change_folder"),
            add: self.view_model.translate("download.dialog.add"),
            start: self.view_model.translate("download.dialog.start"),
            loading: self.view_model.translate("download.dialog.loading"),
            size_unknown: self.view_model.translate("download.dialog.size_unknown"),
            cancel: self.view_model.translate("dialog.cancel"),
        };
        let manual_labels = ManualUrlLabels {
            title: self.view_model.translate("download.url_dialog.title"),
            url: self.view_model.translate("download.url_dialog.url"),
            placeholder: self.view_model.translate("download.url_dialog.placeholder"),
            ok: self.view_model.translate("download.url_dialog.ok"),
            cancel: self.view_model.translate("dialog.cancel"),
            invalid: self.view_model.translate("download.url_dialog.invalid"),
        };

        self.navigation(ui, &theme);
        ui.separator();

        let mut browser_rect = None;
        egui::CentralPanel::default().show(ui, |ui| match self.view_model.screen() {
            Screen::Browser => {
                browser_rect = ui::browser::show(ui, &mut self.view_model, &theme);
            }
            Screen::Downloads => {
                ui::downloads::show(ui, &mut self.view_model, &theme);
            }
            Screen::Settings => {
                ui::settings::show(ui, &mut self.view_model, &theme);
            }
        });

        self.sync_webview(ui.ctx(), frame, browser_rect);
        self.show_overlays(ui.ctx(), &theme, &labels, &manual_labels);
    }

    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        Theme::for_dark(visuals.dark_mode)
            .palette
            .background
            .to_normalized_gamma_f32()
    }
}

//! Native webview synchronization and browser commands.

use eframe::egui;

use crate::viewmodel::{BrowserCommand, ViewModel};
use crate::webview::BrowserWebView;

/// Creates, shows, moves or hides the webview and applies pending browser commands.
pub fn sync_webview(
    view_model: &mut ViewModel,
    webview: &mut Option<BrowserWebView>,
    context: &egui::Context,
    frame: &mut eframe::Frame,
    browser_rect: Option<egui::Rect>,
) {
    let enabled = view_model.webview_enabled();

    let visible = enabled
        && view_model.screen() == crate::viewmodel::Screen::Browser
        && browser_rect.is_some()
        && !view_model.webview_failed();

    if !visible {
        let commands = view_model.take_browser_commands();
        apply_browser_commands(webview, commands);
        if let Some(webview) = webview {
            if webview.hide().unwrap_or(false) {
                context.request_repaint();
            }
        }
        if !enabled && webview.take().is_some() {
            view_model.reset_file_scan();
        }
        return;
    }

    let Some(rect) = browser_rect else {
        return;
    };
    let scale = context.pixels_per_point();
    if webview.is_none() {
        let initial = view_model.current_url().to_owned();
        match BrowserWebView::create(
            frame,
            rect,
            scale,
            &initial,
            view_model.webview_data_dir(),
            view_model.browser_sender(),
            view_model.file_scan_input(),
        ) {
            Ok(created) => *webview = Some(created),
            Err(error) => {
                tracing::error!(%error, "webview could not be created");
                view_model.report_webview_failure();
                return;
            }
        }
    }

    let commands = view_model.take_browser_commands();
    apply_browser_commands(webview, commands);
    if let Some(webview) = webview {
        let result = if view_model.file_finder_open() {
            webview.hide()
        } else {
            webview.show(rect, scale)
        };
        match result {
            Ok(repaint) => {
                if repaint {
                    context.request_repaint();
                }
            }
            Err(error) => {
                tracing::error!(%error, "webview bounds could not be updated");
            }
        }
    }
}

/// Applies queued browser intents to the native webview.
pub fn apply_browser_commands(webview: &mut Option<BrowserWebView>, commands: Vec<BrowserCommand>) {
    let Some(webview) = webview else {
        return;
    };
    for command in commands {
        let result = match command {
            BrowserCommand::Navigate(url) => webview.navigate(&url),
            BrowserCommand::Back => webview.back(),
            BrowserCommand::Forward => webview.forward(),
            BrowserCommand::Reload => webview.reload(),
            BrowserCommand::FetchTitle(url) => webview.fetch_title(&url),
            BrowserCommand::FindFiles { scan, settings } => webview.find_files(scan, settings),
            BrowserCommand::FocusParent => {
                webview.focus_parent();
                Ok(())
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, "browser command failed");
        }
    }
}

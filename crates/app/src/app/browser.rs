//! Native webview synchronization and browser commands.

use std::time::Instant;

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
    let now = Instant::now();
    #[cfg(target_os = "linux")]
    crate::webview::pump_events();
    let enabled = view_model.webview_enabled();

    let visible = enabled
        && view_model.screen() == crate::viewmodel::Screen::Browser
        && browser_rect.is_some()
        && !view_model.webview_failed();

    if !visible {
        if !enabled || prepare_webview(webview, view_model, now) {
            let commands = view_model.take_browser_commands();
            apply_browser_commands(webview, commands);
        }
        if let Some(webview) = webview {
            webview.poll_file_scan(view_model.file_scan(), now);
            if webview.hide().unwrap_or(false) {
                context.request_repaint();
            }
        }
        if !enabled && webview.take().is_some() {
            view_model.reset_file_finder();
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
        ) {
            Ok(created) => *webview = Some(created),
            Err(error) => {
                tracing::error!(%error, "webview could not be created");
                let scan = view_model.file_scan();
                if let Some(id) = scan.next(now) {
                    scan.dispatch_failed(id);
                }
                view_model.report_webview_failure();
                return;
            }
        }
    }

    if !prepare_webview(webview, view_model, now) {
        return;
    }
    let commands = view_model.take_browser_commands();
    let navigating = commands.iter().any(|command| {
        matches!(
            command,
            BrowserCommand::Navigate(_)
                | BrowserCommand::Back
                | BrowserCommand::Forward
                | BrowserCommand::Reload
        )
    });
    apply_browser_commands(webview, commands);
    if let Some(webview) = webview {
        webview.poll_file_scan(view_model.file_scan(), now);
        if !navigating && !view_model.webview_loading() {
            let settings = view_model.file_finder_settings();
            let scan = view_model.file_scan();
            if let Some(id) = scan.next(now) {
                webview.find_files(scan, id, settings);
            }
        }
        match webview.show(rect, scale) {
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

fn prepare_webview(
    webview: &mut Option<BrowserWebView>,
    view_model: &mut ViewModel,
    now: Instant,
) -> bool {
    let Some(view) = webview else {
        return true;
    };
    match view.prepare(view_model.file_finder_settings().videos, now) {
        Ok(ready) => ready,
        Err(error) => {
            tracing::error!(%error, "webview could not load the initial page");
            *webview = None;
            let scan = view_model.file_scan();
            if let Some(id) = scan.next(now) {
                scan.dispatch_failed(id);
            }
            view_model.report_webview_failure();
            false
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
            BrowserCommand::ClearFileFinder => {
                webview.clear_file_capture();
                Ok(())
            }
            BrowserCommand::FetchTitle(url) => webview.fetch_title(&url),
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

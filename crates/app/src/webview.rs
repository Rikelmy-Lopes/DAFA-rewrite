//! Embedded wry browser owned by the UI thread.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_frames;

use std::cell::Cell;
use std::path::Path;
use std::sync::mpsc::Sender;

use dafa_core::features::file_finder::FILE_FINDER_SCRIPT;
use dafa_core::features::settings::model::FileFinderSettings;
use eframe::egui;
use tokio::sync::mpsc::UnboundedSender;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

use crate::viewmodel::{BrowserMessage, ScanInput};

/// Horizontal offset that keeps a collapsed webview outside the parent client area.
const HIDDEN_X: i32 = -100_000;

/// Address loaded the first time the browser tab appears.
const DEFAULT_URL: &str = "https://www.google.com";

/// One native child webview owned by the UI thread.
pub struct BrowserWebView {
    view: WebView,
    _context: WebContext,
    messages: Sender<BrowserMessage>,
    last_bounds: Cell<Option<Rect>>,
    on_screen: Cell<bool>,
}

impl BrowserWebView {
    /// Creates a child webview over the given egui rectangle.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the webview cannot be built.
    pub fn create(
        frame: &eframe::Frame,
        rect: egui::Rect,
        scale: f32,
        initial_url: &str,
        data_dir: &Path,
        messages: Sender<BrowserMessage>,
        scan_input: UnboundedSender<ScanInput>,
    ) -> Result<Self, String> {
        let download_messages = messages.clone();
        let view_messages = messages.clone();
        let bounds = bounds(rect, scale);
        let mut context = WebContext::new(Some(data_dir.to_path_buf()));
        #[cfg(target_os = "windows")]
        let frame_input = scan_input.clone();
        let frame_scan = include_str!("webview/frame_scan.js");
        let script = format!(
            "(() => {{\n{FILE_FINDER_SCRIPT}\n{frame_scan}\ninstallFrameScanner(fileFinder);\n}})();"
        );
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_initialization_script_for_main_only(script, false)
            .with_ipc_handler(move |request| {
                let _ = scan_input.send(ScanInput::Message(request.into_body()));
            })
            .with_bounds(bounds)
            .with_focused(false)
            .with_download_started_handler(move |url, _destination| {
                let _ = download_messages.send(BrowserMessage::DownloadRequested(url));
                false
            })
            .with_on_page_load_handler(move |event, url| match event {
                PageLoadEvent::Started => {
                    let _ = messages.send(BrowserMessage::LoadStarted);
                }
                PageLoadEvent::Finished => {
                    let _ = messages.send(BrowserMessage::Loaded(url));
                }
            });
        let view = builder
            .build_as_child(frame)
            .map_err(|error| error.to_string())?;
        #[cfg(target_os = "windows")]
        if let Err(error) = windows_frames::subscribe(&view, frame_input) {
            tracing::warn!(%error, "webview frame scanning is unavailable");
        }
        view.load_url(if initial_url.is_empty() {
            DEFAULT_URL
        } else {
            initial_url
        })
        .map_err(|error| error.to_string())?;
        Ok(Self {
            view,
            _context: context,
            messages: view_messages,
            last_bounds: Cell::new(Some(bounds)),
            on_screen: Cell::new(true),
        })
    }

    /// Moves the webview onto the given rectangle. Returns true when it was hidden.
    ///
    /// The webview is never toggled invisible: WebView2 paints a black surface
    /// when it is hidden, which then covers the egui overlay.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the bounds cannot be applied.
    pub fn show(&self, rect: egui::Rect, scale: f32) -> Result<bool, String> {
        let was_hidden = !self.on_screen.get();
        let bounds = bounds(rect, scale);
        if was_hidden || self.last_bounds.get() != Some(bounds) {
            self.view
                .set_bounds(bounds)
                .map_err(|error| error.to_string())?;
            self.last_bounds.set(Some(bounds));
        }
        self.on_screen.set(true);
        Ok(was_hidden)
    }

    /// Parks the webview outside the parent client area. Returns true when moved.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the bounds cannot be applied.
    pub fn hide(&self) -> Result<bool, String> {
        if !self.on_screen.get() {
            return Ok(false);
        }
        let current = self
            .last_bounds
            .get()
            .or_else(|| self.view.bounds().ok())
            .unwrap_or_default();
        self.view
            .set_bounds(offscreen_bounds(current))
            .map_err(|error| error.to_string())?;
        self.on_screen.set(false);
        self.last_bounds.set(None);
        Ok(true)
    }

    /// Returns keyboard focus to the egui parent window.
    pub fn focus_parent(&self) {
        if let Err(error) = self.view.focus_parent() {
            tracing::warn!(
                error = %error,
                "keyboard focus could not be returned from the webview"
            );
        }
    }

    /// Loads an address.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the address is rejected.
    pub fn navigate(&self, url: &str) -> Result<(), String> {
        self.view.load_url(url).map_err(|error| error.to_string())
    }

    /// Starts an asynchronous scan in the current document.
    pub fn find_files(&self, scan: u32, settings: FileFinderSettings) -> Result<(), String> {
        let options = serde_json::to_string(&settings).map_err(|error| error.to_string())?;
        self.view
            .evaluate_script(&format!("window.__dafaFindFiles?.({scan}, {options});"))
            .map_err(|error| error.to_string())
    }

    /// Reads the document title of the loaded page.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the script cannot run.
    pub fn fetch_title(&self, url: &str) -> Result<(), String> {
        let messages = self.messages.clone();
        let url = url.to_owned();
        self.view
            .evaluate_script_with_callback("document.title", move |result| {
                let Ok(title) = serde_json::from_str::<String>(&result) else {
                    return;
                };
                if !title.is_empty() {
                    let _ = messages.send(BrowserMessage::Title {
                        url: url.clone(),
                        title,
                    });
                }
            })
            .map_err(|error| error.to_string())
    }

    /// Navigates back in history.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the script cannot run.
    pub fn back(&self) -> Result<(), String> {
        self.view
            .evaluate_script("history.back();")
            .map_err(|error| error.to_string())
    }

    /// Navigates forward in history.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the script cannot run.
    pub fn forward(&self) -> Result<(), String> {
        self.view
            .evaluate_script("history.forward();")
            .map_err(|error| error.to_string())
    }

    /// Reloads the current page.
    ///
    /// # Errors
    ///
    /// Returns the platform error text when the script cannot run.
    pub fn reload(&self) -> Result<(), String> {
        self.view
            .evaluate_script("location.reload();")
            .map_err(|error| error.to_string())
    }
}

fn bounds(rect: egui::Rect, scale: f32) -> Rect {
    let x = (rect.min.x * scale).round() as i32;
    let y = (rect.min.y * scale).round() as i32;
    let width = (rect.width() * scale).round().max(1.0) as u32;
    let height = (rect.height() * scale).round().max(1.0) as u32;
    Rect {
        position: PhysicalPosition::new(x, y).into(),
        size: PhysicalSize::new(width, height).into(),
    }
}

/// Keeps the original size so the page does not reflow, but parks it off-screen.
fn offscreen_bounds(bounds: Rect) -> Rect {
    Rect {
        position: PhysicalPosition::new(HIDDEN_X, 0).into(),
        size: bounds.size,
    }
}

#[cfg(test)]
mod tests {
    use wry::dpi::{PhysicalSize, Position, Size};

    use super::*;

    fn physical_rect(width: u32, height: u32) -> Rect {
        Rect {
            position: PhysicalPosition::new(40, 60).into(),
            size: PhysicalSize::new(width, height).into(),
        }
    }

    #[test]
    fn offscreen_bounds_move_the_window_outside_the_client_area() {
        let hidden = offscreen_bounds(physical_rect(640, 480));

        match hidden.position {
            Position::Physical(position) => assert!(position.x < 0),
            Position::Logical(_) => panic!("expected physical position"),
        }
    }

    #[test]
    fn offscreen_bounds_keep_the_size_to_avoid_a_page_reflow() {
        let bounds = physical_rect(640, 480);
        let hidden = offscreen_bounds(bounds);

        assert_eq!(hidden.size, Size::Physical(PhysicalSize::new(640, 480)));
        assert_eq!(bounds.size, hidden.size);
    }
}

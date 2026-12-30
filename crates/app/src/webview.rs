//! Embedded wry browser owned by the UI thread.

mod file_scan;
#[cfg(target_os = "linux")]
mod linux_scan;
#[cfg(target_os = "linux")]
mod linux_streams;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_frames;
#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_streams;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::Sender;
use std::time::Instant;

use dafa_core::features::file_finder::{FileScan, ManifestCapture, ScanId};
use dafa_core::features::settings::model::FileFinderSettings;
use eframe::egui;
use wry::dpi::{PhysicalPosition, PhysicalSize};
use wry::{PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

use self::file_scan::{Document, ScanReplies};
use crate::viewmodel::BrowserMessage;

/// Horizontal offset that keeps a collapsed webview outside the parent client area.
const HIDDEN_X: i32 = -100_000;

/// Address loaded the first time the browser tab appears.
const DEFAULT_URL: &str = "https://www.google.com";

/// Advances the GTK event loop that WebKitGTK requires alongside winit.
#[cfg(target_os = "linux")]
pub fn pump_events() {
    if !gtk::is_initialized_main_thread() {
        return;
    }
    while gtk::events_pending() {
        gtk::main_iteration_do(false);
    }
}

/// One native child webview owned by the UI thread.
pub struct BrowserWebView {
    view: WebView,
    _context: WebContext,
    messages: Sender<BrowserMessage>,
    document: Rc<Document>,
    #[cfg(target_os = "windows")]
    frames: windows_frames::Frames,
    #[cfg(target_os = "windows")]
    collector_binding: String,
    manifests: Rc<RefCell<ManifestCapture>>,
    initial_url: Option<String>,
    #[cfg(target_os = "windows")]
    stream_setup: Option<(Rc<Cell<u8>>, Instant)>,
    scan_replies: Option<ScanReplies>,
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
    ) -> Result<Self, String> {
        let download_messages = messages.clone();
        let view_messages = messages.clone();
        let bounds = bounds(rect, scale);
        #[cfg(target_os = "linux")]
        gtk::init().map_err(|error| error.to_string())?;
        let mut context = WebContext::new(Some(data_dir.to_path_buf()));
        let document = Rc::new(Document::new(Rc::default()));
        let navigating = Rc::clone(&document);
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_bounds(bounds)
            .with_focused(false)
            .with_download_started_handler(move |url, _destination| {
                let _ = download_messages.send(BrowserMessage::DownloadRequested(url));
                false
            })
            .with_on_page_load_handler(move |event, url| match event {
                PageLoadEvent::Started => {
                    navigating.loading();
                    let _ = messages.send(BrowserMessage::LoadStarted);
                }
                PageLoadEvent::Finished => {
                    navigating.loaded();
                    let _ = messages.send(BrowserMessage::Loaded(url));
                }
            });
        #[cfg(target_os = "windows")]
        let collector_binding = format!("__dafa_{}", uuid::Uuid::new_v4().simple());
        #[cfg(target_os = "windows")]
        let builder = builder.with_initialization_script_for_main_only(
            file_scan::initialization_script(&collector_binding),
            false,
        );
        let view = builder
            .build_as_child(frame)
            .map_err(|error| error.to_string())?;
        #[cfg(target_os = "windows")]
        let frames = windows_frames::Frames::default();
        #[cfg(target_os = "windows")]
        if let Err(error) = frames.subscribe(&view, &document) {
            tracing::warn!(%error, "webview frame scanning is unavailable");
        }
        let manifests = Rc::new(RefCell::new(ManifestCapture::default()));
        #[cfg(target_os = "linux")]
        linux_streams::subscribe(&view, &manifests);
        #[cfg(target_os = "windows")]
        let stream_setup = match windows_streams::subscribe(&view, &manifests) {
            Ok(pending) => Some((pending, Instant::now() + std::time::Duration::from_secs(2))),
            Err(error) => {
                tracing::warn!(%error, "webview stream observation is unavailable");
                None
            }
        };
        Ok(Self {
            view,
            _context: context,
            messages: view_messages,
            document,
            #[cfg(target_os = "windows")]
            frames,
            #[cfg(target_os = "windows")]
            collector_binding,
            manifests,
            initial_url: Some(if initial_url.is_empty() {
                DEFAULT_URL.into()
            } else {
                initial_url.into()
            }),
            #[cfg(target_os = "windows")]
            stream_setup,
            scan_replies: None,
            last_bounds: Cell::new(Some(bounds)),
            on_screen: Cell::new(true),
        })
    }

    /// Sets the Videos filter and starts the first page once observers are ready.
    ///
    /// # Errors
    ///
    /// Returns the platform error if the initial URL cannot be loaded.
    pub fn prepare(&mut self, videos: bool, now: Instant) -> Result<bool, String> {
        self.manifests.borrow_mut().set_enabled(videos);
        #[cfg(not(target_os = "windows"))]
        let _ = now;
        #[cfg(target_os = "windows")]
        if let Some((pending, deadline)) = self.stream_setup.as_ref() {
            if pending.get() > 0 && now < *deadline {
                return Ok(false);
            }
            if pending.replace(0) > 0 {
                tracing::warn!("webview stream observation setup timed out");
            }
            self.stream_setup = None;
        }
        if let Some(url) = self.initial_url.take() {
            self.navigate(&url)?;
        }
        Ok(true)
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

    /// Clears retained network media for the current page.
    pub fn clear_file_capture(&self) {
        self.manifests.borrow_mut().clear();
    }

    /// Starts native scan work and reports whether the adapter accepted it.
    pub fn find_files(&mut self, scan: &mut FileScan, id: ScanId, settings: FileFinderSettings) {
        if self.document.is_busy() {
            scan.dispatch_deferred(id, Instant::now());
            return;
        }
        #[cfg(target_os = "windows")]
        let result = self.frames.scan(
            &self.view,
            &self.document,
            id,
            settings.into(),
            &self.collector_binding,
        );
        #[cfg(target_os = "linux")]
        let result = linux_scan::scan(&self.view, &self.document, id, settings.into());
        match result {
            Ok(replies) => {
                scan.accepted(id, replies.slots.len(), replies.accepted);
                self.scan_replies = Some(replies);
            }
            Err(error) => {
                tracing::debug!(%error, "file scan dispatch failed");
                scan.dispatch_failed(id);
            }
        }
    }

    /// Delivers at most one reply per native callback and advances the core deadline.
    pub fn poll_file_scan(&mut self, scan: &mut FileScan, now: Instant) {
        if let Some(replies) = &self.scan_replies {
            if scan.awaiting(replies.id) {
                if replies.slots.first().is_some_and(|slot| !slot.is_current()) {
                    scan.reset();
                } else {
                    for (index, slot) in replies.slots.iter().enumerate() {
                        if !slot.is_current() {
                            scan.invalidate_reply(replies.id, index);
                        } else if let Some((received, files)) = slot.take() {
                            scan.reply(replies.id, index, received, files);
                        }
                    }
                }
            }
            scan.advance(now);
            if !scan.awaiting(replies.id) {
                self.scan_replies = None;
            }
        }
        if self.document.is_ready() {
            scan.sync_manifests(&self.manifests.borrow());
        }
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

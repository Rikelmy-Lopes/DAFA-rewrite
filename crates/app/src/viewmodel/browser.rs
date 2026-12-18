//! Browser navigation, history and webview messages.

use super::{BrowserCommand, BrowserMessage, HistoryEntry, ViewModel};
use dafa_core::features::browser::url::resolve_address;
use dafa_core::logging::format_error_chain;
use std::sync::{mpsc::Sender, Arc};

/// Browser tab state.
#[derive(Debug, Default)]
pub(super) struct BrowserState {
    pub(super) input: String,
    pub(super) current_url: String,
    pub(super) commands: Vec<BrowserCommand>,
    pub(super) failed: bool,
    pub(super) loading: bool,
}

impl ViewModel {
    /// Returns the address field mutably.
    pub fn browser_input_mut(&mut self) -> &mut String {
        &mut self.browser.input
    }

    /// Returns the last loaded page URL.
    #[must_use]
    pub fn current_url(&self) -> &str {
        &self.browser.current_url
    }

    /// Returns whether the embedded browser is enabled.
    #[must_use]
    pub fn webview_enabled(&self) -> bool {
        self.current_config.webview_enabled
    }

    /// Returns whether the webview failed to start.
    #[must_use]
    pub fn webview_failed(&self) -> bool {
        self.browser.failed
    }

    /// Returns whether the current page is loading.
    #[must_use]
    pub fn webview_loading(&self) -> bool {
        self.browser.loading
    }

    /// Returns the visited pages, newest first.
    #[must_use]
    pub fn history_entries(&self) -> &[HistoryEntry] {
        &self.history
    }

    /// Returns whether the history column is shown.
    #[must_use]
    pub fn history_open(&self) -> bool {
        self.history_open
    }

    /// Shows or hides the history column.
    pub fn toggle_history(&mut self) {
        self.history_open = !self.history_open;
    }

    /// Returns the directory that holds the embedded browser profile.
    #[must_use]
    pub fn webview_data_dir(&self) -> &std::path::Path {
        &self.webview_data_dir
    }

    /// Navigates to a visited page and closes the history column.
    pub fn navigate_to(&mut self, url: &str) {
        let Some(url) = resolve_address(url) else {
            return;
        };
        self.browser.input = url.clone();
        self.browser.commands.push(BrowserCommand::Navigate(url));
        self.history_open = false;
    }

    /// Queues navigation to the address field.
    pub fn navigate(&mut self) {
        let Some(url) = resolve_address(&self.browser.input) else {
            return;
        };
        self.browser.input = url.clone();
        self.browser.commands.push(BrowserCommand::Navigate(url));
    }

    /// Queues a back navigation.
    pub fn go_back(&mut self) {
        self.browser.commands.push(BrowserCommand::Back);
    }

    /// Queues a forward navigation.
    pub fn go_forward(&mut self) {
        self.browser.commands.push(BrowserCommand::Forward);
    }

    /// Queues a reload.
    pub fn reload(&mut self) {
        self.browser.commands.push(BrowserCommand::Reload);
    }

    /// Queues a request to return focus to the parent window.
    pub fn focus_parent(&mut self) {
        self.browser.commands.push(BrowserCommand::FocusParent);
    }

    /// Opens the confirmation dialog for the current page URL.
    pub fn download_current_page(&mut self) {
        let url = self.browser.current_url.clone();
        if url.is_empty() {
            return;
        }
        self.push_pending(url);
    }

    /// Returns and clears pending webview commands.
    pub fn take_browser_commands(&mut self) -> Vec<BrowserCommand> {
        std::mem::take(&mut self.browser.commands)
    }

    /// Returns a sender for webview callbacks.
    #[must_use]
    pub fn browser_sender(&self) -> Sender<BrowserMessage> {
        self.browser_sender.clone()
    }

    /// Marks the webview as unavailable after a creation or navigation failure.
    pub fn report_webview_failure(&mut self) {
        self.browser.failed = true;
    }

    pub(super) fn poll_browser_messages(&mut self) {
        while let Ok(message) = self.browser_messages.try_recv() {
            match message {
                BrowserMessage::LoadStarted => self.browser.loading = true,
                BrowserMessage::Loaded(url) => {
                    self.browser.loading = false;
                    self.browser.input.clone_from(&url);
                    self.browser.current_url = url;
                    self.record_visit();
                    let url = self.browser.current_url.clone();
                    self.browser.commands.push(BrowserCommand::FetchTitle(url));
                }
                BrowserMessage::Title { url, title } => {
                    if self.history_service.update_title(&url, &title) {
                        self.history = self.history_service.entries();
                        self.persist_history();
                    }
                }
                BrowserMessage::DownloadRequested(url) => self.push_pending(url),
            }
        }
    }

    fn record_visit(&mut self) {
        let url = self.browser.current_url.clone();
        if self.history_service.record(&url, None) {
            self.history = self.history_service.entries();
            self.persist_history();
        }
    }

    fn persist_history(&self) {
        let history = Arc::clone(&self.history_service);
        self.runtime.spawn_blocking(move || {
            if let Err(error) = history.persist() {
                tracing::warn!(
                    error = %format_error_chain(&error),
                    "browser history could not be saved"
                );
            }
        });
    }
}

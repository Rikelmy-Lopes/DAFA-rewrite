//! Browser navigation, history and webview messages.

use super::file_finder::FileFinder;
use super::{BrowserCommand, BrowserHistory, BrowserMessage, HistoryEntry, ViewModel};
use dafa_core::features::browser::url::resolve_address;
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::logging::format_error_chain;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

/// Browser tab state.
pub(super) struct BrowserState {
    pub(super) input: String,
    pub(super) current_url: String,
    pub(super) current_title: Option<String>,
    pub(super) commands: Vec<BrowserCommand>,
    pub(super) failed: bool,
    pub(super) loading: bool,
    pub(super) finder: FileFinder,
    history_service: Arc<BrowserHistory>,
    history: Vec<HistoryEntry>,
    history_open: bool,
    webview_data_dir: PathBuf,
    messages: mpsc::Receiver<BrowserMessage>,
    sender: mpsc::Sender<BrowserMessage>,
}

impl BrowserState {
    pub(super) fn new(
        history_service: Arc<BrowserHistory>,
        webview_data_dir: PathBuf,
        settings: FileFinderSettings,
    ) -> Self {
        let (sender, messages) = mpsc::channel();
        Self {
            input: String::new(),
            current_url: String::new(),
            current_title: None,
            commands: Vec::new(),
            failed: false,
            loading: false,
            finder: FileFinder::new(settings),
            history: history_service.entries(),
            history_service,
            history_open: false,
            webview_data_dir,
            messages,
            sender,
        }
    }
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
        self.current_config().webview_enabled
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
        &self.browser.history
    }

    /// Returns whether the history column is shown.
    #[must_use]
    pub fn history_open(&self) -> bool {
        self.browser.history_open
    }

    /// Shows or hides the history column.
    pub fn toggle_history(&mut self) {
        self.browser.history_open = !self.browser.history_open;
    }

    /// Returns the directory that holds the embedded browser profile.
    #[must_use]
    pub fn webview_data_dir(&self) -> &std::path::Path {
        &self.browser.webview_data_dir
    }

    /// Navigates to a visited page and closes the history column.
    pub fn navigate_to(&mut self, url: &str) {
        let Some(url) = resolve_address(url) else {
            return;
        };
        self.browser.input = url.clone();
        self.queue_navigation(BrowserCommand::Navigate(url));
        self.browser.history_open = false;
    }

    /// Queues navigation to the address field.
    pub fn navigate(&mut self) {
        let Some(url) = resolve_address(&self.browser.input) else {
            return;
        };
        self.browser.input = url.clone();
        self.queue_navigation(BrowserCommand::Navigate(url));
    }

    /// Queues a back navigation.
    pub fn go_back(&mut self) {
        self.queue_navigation(BrowserCommand::Back);
    }

    /// Queues a forward navigation.
    pub fn go_forward(&mut self) {
        self.queue_navigation(BrowserCommand::Forward);
    }

    /// Queues a reload.
    pub fn reload(&mut self) {
        self.queue_navigation(BrowserCommand::Reload);
    }

    fn queue_navigation(&mut self, command: BrowserCommand) {
        self.browser.finder.reset();
        self.browser.finder.refresh();
        self.browser.commands.push(command);
    }

    /// Queues a request to return focus to the parent window.
    pub fn focus_parent(&mut self) {
        self.browser.commands.push(BrowserCommand::FocusParent);
    }

    /// Returns and clears pending webview commands.
    pub fn take_browser_commands(&mut self) -> Vec<BrowserCommand> {
        std::mem::take(&mut self.browser.commands)
    }

    /// Returns a sender for webview callbacks.
    #[must_use]
    pub fn browser_sender(&self) -> mpsc::Sender<BrowserMessage> {
        self.browser.sender.clone()
    }

    /// Marks the webview as unavailable after a creation or navigation failure.
    pub fn report_webview_failure(&mut self) {
        self.browser.failed = true;
    }

    pub(super) fn poll_browser_messages(&mut self) {
        for _ in 0..32 {
            let Ok(message) = self.browser.messages.try_recv() else {
                break;
            };
            match message {
                BrowserMessage::LoadStarted => {
                    self.browser.loading = true;
                    self.browser.current_title = None;
                    self.browser.finder.reset();
                }
                BrowserMessage::Loaded(url) => {
                    self.browser.loading = false;
                    self.browser.input.clone_from(&url);
                    self.browser.current_url = url;
                    self.browser.current_title = None;
                    self.record_visit();
                    let url = self.browser.current_url.clone();
                    self.browser.commands.push(BrowserCommand::FetchTitle(url));
                    self.browser.finder.refresh();
                }
                BrowserMessage::Title { url, title } => {
                    if self.browser.history_service.update_title(&url, &title) {
                        self.browser.history = self.browser.history_service.entries();
                        self.persist_history();
                    }
                    if url == self.browser.current_url {
                        for pending in &mut self.pending {
                            pending.apply_page_title(&title);
                        }
                        self.browser.current_title = Some(title);
                    }
                }
                BrowserMessage::DownloadRequested(url) => {
                    self.push_pending_with_title(url, None, self.browser.current_title.clone());
                }
            }
        }
    }

    fn record_visit(&mut self) {
        let url = self.browser.current_url.clone();
        if self.browser.history_service.record(&url, None) {
            self.browser.history = self.browser.history_service.entries();
            self.persist_history();
        }
    }

    fn persist_history(&self) {
        let history = Arc::clone(&self.browser.history_service);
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

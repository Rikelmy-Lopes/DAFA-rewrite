//! Screen state, command dispatch and event polling for the interface.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dafa_core::dispatch::{Command, CommandError, CommandId, Dispatcher, EventSubscription};
use dafa_core::features::browser::history::{BrowserHistory, HistoryEntry};
use dafa_core::features::browser::url::resolve_address;
use dafa_core::features::downloads::commands::{
    CancelDownload, EnqueueDownload, EnqueueMode, PauseDownload, RemoveDownload, RemoveDownloads,
    RemoveFiles, ResumeDownload, RetryDownload,
};
use dafa_core::features::downloads::events::{DownloadCompleted, DownloadFailed, QueueChanged};
use dafa_core::features::downloads::model::filename::{filename_from_url, FALLBACK_FILENAME};
use dafa_core::features::downloads::model::state::DownloadState;
use dafa_core::features::downloads::service::{DownloadPreview, DownloadView, DownloadsService};
use dafa_core::features::downloads::url::parse_source;
use dafa_core::features::settings::commands::{
    SetLogLevel, SetMaxConcurrentDownloads, SetMaxDownloadSpeed, SetSegmentCount, SetTheme,
    SetWebviewEnabled,
};
use dafa_core::features::settings::events::{ConfigWarning, SettingsChanged};
use dafa_core::features::settings::model::SettingsSnapshot;
use dafa_core::i18n::Catalog;
use dafa_core::ids::DownloadId;
use dafa_core::logging::format_error_chain;
use eframe::egui;
use url::Url;

use crate::open;

/// Transient feedback lifetime.
const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// Interval between UI polls while idle.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Interval between progress refreshes while a download is running.
const PROGRESS_REFRESH_INTERVAL: Duration = Duration::from_millis(1000);

/// Collects selectable download ids; pausing rows cannot be selected.
fn selectable_ids(
    downloads: impl Iterator<Item = (DownloadId, DownloadState)>,
) -> HashSet<DownloadId> {
    downloads
        .filter(|(_, state)| *state != DownloadState::Pausing)
        .map(|(id, _)| id)
        .collect()
}

/// Returns whether every selectable download is currently selected.
fn all_selected(selected: &HashSet<DownloadId>, selectable: &HashSet<DownloadId>) -> bool {
    !selectable.is_empty() && selectable.iter().all(|id| selected.contains(id))
}

/// Selects every selectable download, or clears them when all are selected.
fn toggle_all(selected: &mut HashSet<DownloadId>, selectable: &HashSet<DownloadId>) {
    if selectable.is_empty() {
        return;
    }
    if all_selected(selected, selectable) {
        for id in selectable {
            selected.remove(id);
        }
    } else {
        selected.extend(selectable.iter().copied());
    }
}

/// Throttles live progress reads so the interface polls at most once per interval.
struct ProgressPoll {
    interval: Duration,
    last: Option<Instant>,
}

impl ProgressPoll {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
        }
    }

    /// Returns whether progress should be read now, and arms the next window.
    fn should_refresh(&mut self, running: bool, now: Instant) -> bool {
        if !running {
            return false;
        }
        if let Some(last) = self.last {
            if now.saturating_duration_since(last) < self.interval {
                return false;
            }
        }
        self.last = Some(now);
        true
    }

    /// Forces the next refresh to be due immediately.
    fn reset(&mut self) {
        self.last = None;
    }
}

/// Screens reachable from the top navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    /// Download queue and lifecycle actions.
    Downloads,
    /// Embedded browser and URL capture.
    Browser,
    /// User preferences.
    Settings,
}

/// Browser intents applied to the native webview.
#[derive(Debug, Clone)]
pub enum BrowserCommand {
    /// Load an address.
    Navigate(String),
    /// Go back in history.
    Back,
    /// Go forward in history.
    Forward,
    /// Reload the current page.
    Reload,
    /// Read the document title of a loaded page.
    FetchTitle(String),
    /// Return keyboard focus to the parent window.
    FocusParent,
}

/// Messages reported by webview callbacks.
#[derive(Debug, Clone)]
pub enum BrowserMessage {
    /// A page started loading.
    LoadStarted,
    /// A page finished loading with its final address.
    Loaded(String),
    /// A loaded page reported its document title.
    Title {
        /// Address of the page that reported the title.
        url: String,
        /// Document title.
        title: String,
    },
    /// The page started a download.
    DownloadRequested(String),
}

/// One transient message shown in the navigation bar.
#[derive(Debug, Clone)]
pub struct Toast {
    /// Catalog key of the message.
    pub key: String,
    /// Message severity.
    pub kind: ToastKind,
    shown_at: Instant,
}

/// Message severity for transient feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Positive outcome.
    Success,
    /// Failure or warning.
    Error,
}

/// A captured link waiting for user confirmation.
#[derive(Debug, Clone)]
pub struct PendingDownload {
    /// Source URL.
    pub url: String,
    /// Destination directory chosen by the user.
    pub directory: PathBuf,
    /// Editable file name without the extension.
    pub file_name: String,
    /// Editable extension without the leading dot.
    pub extension: String,
    /// Total size reported by the server.
    pub size_bytes: Option<u64>,
    /// Segment count selected for this download.
    pub segment_count: u32,
    resolving: bool,
    focus: bool,
    /// Identifies the preview request that owns the current state.
    token: u64,
}

impl PendingDownload {
    fn from_url(url: String, directory: PathBuf, token: u64, segment_count: u32) -> Self {
        let (file_name, extension) = split_extension(&preview_name(&url));
        Self {
            url,
            directory,
            file_name,
            extension,
            size_bytes: None,
            segment_count,
            resolving: true,
            focus: true,
            token,
        }
    }

    /// Returns whether the source metadata is still being resolved.
    #[must_use]
    pub fn is_resolving(&self) -> bool {
        self.resolving
    }

    /// Replaces the editable file name.
    pub fn set_file_name(&mut self, name: &str) {
        self.file_name = name.to_owned();
    }

    /// Replaces the editable extension, dropping any leading dot.
    pub fn set_extension(&mut self, extension: &str) {
        self.extension = extension.trim().trim_start_matches('.').to_owned();
    }

    /// Returns the full filename the download would use.
    #[must_use]
    pub fn filename(&self) -> String {
        if self.extension.is_empty() {
            self.file_name.clone()
        } else {
            format!("{}.{}", self.file_name, self.extension)
        }
    }

    fn apply_preview(&mut self, preview: &DownloadPreview) {
        let (file_name, extension) = split_extension(&preview.filename);
        self.file_name = file_name;
        self.extension = extension;
        self.size_bytes = preview.total_size;
        self.resolving = false;
    }

    fn fail_preview(&mut self) {
        self.resolving = false;
    }
}

/// One action available on a download row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadAction {
    /// Pause a queued or running download.
    Pause(DownloadId),
    /// Resume a paused download.
    Resume(DownloadId),
    /// Retry a failed download.
    Retry(DownloadId),
    /// Cancel a download and keep its partial data.
    Cancel(DownloadId),
    /// Remove a download and delete its data.
    Remove(DownloadId),
    /// Open the completed file.
    OpenFile(DownloadId),
    /// Reveal the completed file in the file manager.
    OpenFolder(DownloadId),
}

impl DownloadAction {
    /// Returns the catalog keys when the action is destructive.
    #[must_use]
    pub fn confirmation(self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Self::Cancel(_) => Some((
                "downloads.cancel_confirm.title",
                "downloads.cancel_confirm.body",
                "downloads.cancel_confirm.confirm",
            )),
            Self::Remove(_) => Some((
                "downloads.remove_confirm.title",
                "downloads.remove_confirm.body",
                "downloads.remove_confirm.confirm",
            )),
            Self::Pause(_)
            | Self::Resume(_)
            | Self::Retry(_)
            | Self::OpenFile(_)
            | Self::OpenFolder(_) => None,
        }
    }
}

/// Result of one background preview request.
#[derive(Debug)]
struct PreviewOutcome {
    token: u64,
    result: Result<DownloadPreview, CommandError>,
}

/// Manual URL dialog state.
#[derive(Debug, Default)]
struct ManualUrl {
    open: bool,
    url: String,
    focus: bool,
    invalid: bool,
}

/// Browser tab state.
#[derive(Debug, Default)]
struct BrowserState {
    input: String,
    current_url: String,
    commands: Vec<BrowserCommand>,
    failed: bool,
    loading: bool,
}

/// Result of one dispatched command.
struct CommandOutcome {
    command: CommandId,
    result: Result<(), CommandError>,
    success_key: Option<&'static str>,
}

/// Startup information handed to the view model.
#[derive(Debug, Clone, Default)]
pub struct Startup {
    /// Catalog keys for recoverable startup problems.
    pub warnings: Vec<&'static str>,
}

/// Dependencies assembled by the composition root.
pub struct ViewModelDeps {
    /// Command router.
    pub dispatcher: Dispatcher,
    /// Handle used to run commands in the background.
    pub runtime: tokio::runtime::Handle,
    /// Shared text catalog.
    pub catalog: Arc<Catalog>,
    /// Event subscription.
    pub events: EventSubscription,
    /// Loaded configuration.
    pub snapshot: SettingsSnapshot,
    /// Download service used for snapshots and refresh.
    pub downloads: Arc<DownloadsService>,
    /// Directory that receives finished files.
    pub downloads_dir: PathBuf,
    /// Visited-page history shared with the browser feature.
    pub history: Arc<BrowserHistory>,
    /// Directory that holds the embedded browser profile.
    pub webview_data_dir: PathBuf,
    /// Startup warnings.
    pub startup: Startup,
}

/// All mutable interface state owned by the UI thread.
pub struct ViewModel {
    screen: Screen,
    runtime: tokio::runtime::Handle,
    catalog: Arc<Catalog>,
    events: EventSubscription,
    downloads_service: Arc<DownloadsService>,
    downloads: Vec<DownloadView>,
    progress_poll: ProgressPoll,
    downloads_dir: PathBuf,
    current_config: SettingsSnapshot,
    draft_config: SettingsSnapshot,
    browser: BrowserState,
    history_service: Arc<BrowserHistory>,
    history: Vec<HistoryEntry>,
    history_open: bool,
    webview_data_dir: PathBuf,
    browser_messages: Receiver<BrowserMessage>,
    browser_sender: Sender<BrowserMessage>,
    pending: VecDeque<PendingDownload>,
    preview_sender: Sender<PreviewOutcome>,
    preview_outcomes: Receiver<PreviewOutcome>,
    preview_tokens: u64,
    folder_sender: Sender<(u64, Option<PathBuf>)>,
    folder_choices: Receiver<(u64, Option<PathBuf>)>,
    folder_picker_open: bool,
    manual_url: ManualUrl,
    menu: Option<DownloadId>,
    selected: HashSet<DownloadId>,
    selection_dialog_open: bool,
    confirmation: Option<DownloadAction>,
    confirmation_anchor: Option<egui::Pos2>,
    outcomes: Receiver<CommandOutcome>,
    command_sender: tokio::sync::mpsc::UnboundedSender<(Box<dyn Command>, Option<&'static str>)>,
    toast: Option<Toast>,
    context: egui::Context,
}

impl ViewModel {
    /// Builds the view model and drains the restored queue.
    #[must_use]
    pub fn new(context: egui::Context, deps: ViewModelDeps) -> Self {
        let mut downloads = deps.downloads.downloads();
        downloads.reverse();
        let (outcome_sender, outcomes) = mpsc::channel();
        let (browser_sender, browser_messages) = mpsc::channel();
        let (preview_sender, preview_outcomes) = mpsc::channel();
        let (folder_sender, folder_choices) = mpsc::channel();
        let (command_sender, mut command_receiver) =
            tokio::sync::mpsc::unbounded_channel::<(Box<dyn Command>, Option<&'static str>)>();
        let history = deps.history.entries();
        let worker_dispatcher = deps.dispatcher.clone();
        let worker_outcomes = outcome_sender.clone();
        deps.runtime.spawn(async move {
            // One worker keeps every command in order, so settings commands that
            // read, modify and save the same file never overwrite each other.
            while let Some((command, success_key)) = command_receiver.recv().await {
                let command_id = command.id();
                let result = worker_dispatcher.dispatch(command.as_ref()).await;
                let outcome = CommandOutcome {
                    command: command_id,
                    result,
                    success_key,
                };
                if worker_outcomes.send(outcome).is_err() {
                    tracing::warn!("command outcome receiver is closed");
                    break;
                }
            }
        });
        let mut view_model = Self {
            screen: Screen::Downloads,
            runtime: deps.runtime,
            catalog: deps.catalog,
            events: deps.events,
            downloads_service: deps.downloads,
            downloads,
            progress_poll: ProgressPoll::new(PROGRESS_REFRESH_INTERVAL),
            downloads_dir: deps.downloads_dir,
            current_config: deps.snapshot.clone(),
            draft_config: deps.snapshot,
            browser: BrowserState::default(),
            history_service: deps.history,
            history,
            history_open: false,
            webview_data_dir: deps.webview_data_dir,
            browser_messages,
            browser_sender,
            pending: VecDeque::new(),
            preview_sender,
            preview_outcomes,
            preview_tokens: 0,
            folder_sender,
            folder_choices,
            folder_picker_open: false,
            manual_url: ManualUrl::default(),
            menu: None,
            selected: HashSet::new(),
            selection_dialog_open: false,
            confirmation: None,
            confirmation_anchor: None,
            outcomes,
            command_sender,
            toast: None,
            context,
        };
        if let Some(key) = deps.startup.warnings.first() {
            view_model.show_toast(key, ToastKind::Error);
        }
        view_model
    }

    /// Translates a catalog key for the active locale.
    #[must_use]
    pub fn translate(&self, key: &str) -> String {
        match self.catalog.translate(key) {
            Ok(text) => text.to_owned(),
            Err(error) => {
                tracing::warn!(%error, key, "catalog key is missing");
                key.to_owned()
            }
        }
    }

    /// Returns the active screen.
    #[must_use]
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// Switches screens.
    pub fn set_screen(&mut self, screen: Screen) {
        self.screen = screen;
        if screen == Screen::Downloads {
            self.progress_poll.reset();
        }
    }

    /// Returns the download queue in display order.
    #[must_use]
    pub fn downloads(&self) -> &[DownloadView] {
        &self.downloads
    }

    /// Returns the transient message, if any.
    #[must_use]
    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// Returns the loaded configuration.
    #[must_use]
    pub fn current_config(&self) -> &SettingsSnapshot {
        &self.current_config
    }

    /// Returns the editable configuration draft mutably.
    pub fn draft_config_mut(&mut self) -> &mut SettingsSnapshot {
        &mut self.draft_config
    }

    /// Discards draft edits.
    pub fn reset_draft(&mut self) {
        self.draft_config = self.current_config.clone();
    }

    /// Persists every draft field that changed.
    pub fn save_settings(&mut self) {
        let draft = self.draft_config.clone();
        let current = self.current_config.clone();
        let mut commands: Vec<Box<dyn Command>> = Vec::new();
        if draft.theme != current.theme {
            commands.push(Box::new(SetTheme { theme: draft.theme }));
        }
        if draft.webview_enabled != current.webview_enabled {
            commands.push(Box::new(SetWebviewEnabled {
                value: draft.webview_enabled,
            }));
        }
        if draft.max_concurrent_downloads != current.max_concurrent_downloads {
            commands.push(Box::new(SetMaxConcurrentDownloads {
                value: draft.max_concurrent_downloads,
            }));
        }
        if draft.max_download_speed != current.max_download_speed {
            commands.push(Box::new(SetMaxDownloadSpeed {
                value: draft.max_download_speed,
            }));
        }
        if draft.segment_count != current.segment_count {
            commands.push(Box::new(SetSegmentCount {
                value: draft.segment_count,
            }));
        }
        if draft.log_level != current.log_level {
            commands.push(Box::new(SetLogLevel {
                level: draft.log_level,
            }));
        }
        if commands.is_empty() {
            self.show_toast("settings.saved", ToastKind::Success);
            return;
        }
        let last = commands.len() - 1;
        for (index, command) in commands.into_iter().enumerate() {
            let success_key = (index == last).then_some("settings.saved");
            self.dispatch(command, success_key);
        }
    }

    /// Returns the id of the download whose menu is open.
    #[must_use]
    pub fn download_menu_open(&self) -> Option<DownloadId> {
        self.menu
    }

    /// Opens the action menu for one download.
    pub fn open_download_menu(&mut self, id: DownloadId) {
        self.menu = Some(id);
    }

    /// Closes the action menu.
    pub fn close_download_menu(&mut self) {
        self.menu = None;
    }

    /// Returns whether one download is selected.
    #[must_use]
    pub fn is_selected(&self, id: DownloadId) -> bool {
        self.selected.contains(&id)
    }

    /// Adds or removes one download from the selection.
    pub fn toggle_selection(&mut self, id: DownloadId) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        if self.selected.is_empty() {
            self.selection_dialog_open = false;
        }
    }

    /// Returns whether at least one download is selected.
    #[must_use]
    pub fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    /// Returns whether every selectable download is selected.
    #[must_use]
    pub fn all_selected(&self) -> bool {
        all_selected(&self.selected, &self.selectable_ids())
    }

    /// Returns whether any download can be selected.
    #[must_use]
    pub fn has_selectable_downloads(&self) -> bool {
        !self.selectable_ids().is_empty()
    }

    /// Selects every selectable download, or deselects all of them.
    pub fn toggle_all_selection(&mut self) {
        let selectable = self.selectable_ids();
        toggle_all(&mut self.selected, &selectable);
        if self.selected.is_empty() {
            self.selection_dialog_open = false;
        }
    }

    fn selectable_ids(&self) -> HashSet<DownloadId> {
        selectable_ids(
            self.downloads
                .iter()
                .map(|download| (download.id, download.state)),
        )
    }

    /// Returns full destination paths for selected downloads in display order.
    #[must_use]
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.downloads
            .iter()
            .filter(|download| self.selected.contains(&download.id))
            .map(|download| download.destination.clone())
            .collect()
    }

    /// Opens the removal confirmation for the current selection.
    pub fn open_selection_dialog(&mut self) {
        if !self.has_selection() {
            return;
        }
        self.confirmation = None;
        self.confirmation_anchor = None;
        self.selection_dialog_open = true;
    }

    /// Returns whether the selection removal dialog is open.
    #[must_use]
    pub fn selection_dialog_open(&self) -> bool {
        self.selection_dialog_open
    }

    /// Closes the selection removal dialog.
    pub fn dismiss_selection_dialog(&mut self) {
        self.selection_dialog_open = false;
    }

    /// Removes every selected download with the chosen file policy.
    pub fn confirm_selection(&mut self, files: RemoveFiles) {
        self.selection_dialog_open = false;
        let ids: Vec<DownloadId> = self
            .downloads
            .iter()
            .filter(|download| self.selected.contains(&download.id))
            .map(|download| download.id)
            .collect();
        self.selected.clear();
        if ids.is_empty() {
            return;
        }
        self.dispatch(Box::new(RemoveDownloads { ids, files }), None);
    }

    /// Returns the pending destructive confirmation.
    #[must_use]
    pub fn confirmation(&self) -> Option<DownloadAction> {
        self.confirmation
    }

    /// Returns the screen position of the control that opened the confirmation.
    #[must_use]
    pub fn confirmation_anchor(&self) -> Option<egui::Pos2> {
        self.confirmation_anchor
    }

    /// Records where the confirmation dialog should be anchored.
    pub fn set_confirmation_anchor(&mut self, anchor: egui::Pos2) {
        self.confirmation_anchor = Some(anchor);
    }

    /// Confirms the pending destructive action.
    pub fn confirm_action(&mut self) {
        self.confirmation_anchor = None;
        if let Some(action) = self.confirmation.take() {
            self.perform_action(action);
        }
    }

    /// Dismisses the pending destructive action.
    pub fn dismiss_confirmation(&mut self) {
        self.confirmation = None;
        self.confirmation_anchor = None;
    }

    /// Runs an action, asking first when it is destructive.
    pub fn request_action(&mut self, action: DownloadAction) {
        match action {
            DownloadAction::OpenFile(_) | DownloadAction::OpenFolder(_) => {
                self.perform_action(action);
            }
            _ if action.confirmation().is_some() => self.confirmation = Some(action),
            _ => self.perform_action(action),
        }
    }

    /// Opens the manual URL dialog.
    pub fn open_manual_url_dialog(&mut self) {
        self.manual_url.open = true;
        self.manual_url.url.clear();
        self.manual_url.focus = true;
        self.manual_url.invalid = false;
    }

    /// Returns whether the manual URL dialog is open.
    #[must_use]
    pub fn manual_url_dialog_open(&self) -> bool {
        self.manual_url.open
    }

    /// Returns the manual URL field mutably.
    pub fn manual_url_mut(&mut self) -> &mut String {
        &mut self.manual_url.url
    }

    /// Returns true once after the manual dialog opens.
    pub fn take_manual_focus(&mut self) -> bool {
        std::mem::take(&mut self.manual_url.focus)
    }

    /// Returns whether the last manual URL submission was rejected.
    #[must_use]
    pub fn manual_url_invalid(&self) -> bool {
        self.manual_url.invalid
    }

    /// Clears the validation state after the URL text is edited.
    pub fn clear_manual_url_invalid(&mut self) {
        self.manual_url.invalid = false;
    }

    /// Moves the entered URL into the confirmation dialog.
    pub fn submit_manual_url(&mut self) {
        let url = self.manual_url.url.trim();
        if parse_source(url).is_err() {
            self.manual_url.invalid = true;
            return;
        }
        self.manual_url.open = false;
        self.manual_url.invalid = false;
        self.push_pending(url.to_owned());
    }

    /// Closes the manual URL dialog without queueing.
    pub fn cancel_manual_url(&mut self) {
        self.manual_url.open = false;
        self.manual_url.invalid = false;
    }

    /// Returns the captured link waiting for confirmation.
    #[must_use]
    pub fn pending_download(&self) -> Option<&PendingDownload> {
        self.pending.front()
    }

    /// Queues the pending link with the chosen destination.
    pub fn confirm_pending_download(&mut self, mode: EnqueueMode) {
        let Some(pending) = self.pending.front() else {
            return;
        };
        if pending.is_resolving() {
            return;
        }
        let filename = pending.filename();
        if filename.trim().is_empty() {
            return;
        }
        let command = EnqueueDownload {
            url: pending.url.clone(),
            directory: Some(pending.directory.clone()),
            filename: Some(filename),
            segment_count: Some(pending.segment_count),
            mode,
        };
        self.pending.pop_front();
        let success_key = match mode {
            EnqueueMode::Hold => "download.dialog.added",
            EnqueueMode::Start => "browser.capture.success",
        };
        self.dispatch(Box::new(command), Some(success_key));
    }

    /// Discards the pending link.
    pub fn cancel_pending_download(&mut self) {
        self.pending.pop_front();
    }

    /// Returns and clears the one-shot focus request for the file name.
    pub fn take_download_focus(&mut self) -> bool {
        match self.pending.front_mut() {
            Some(pending) if !pending.is_resolving() => std::mem::take(&mut pending.focus),
            _ => false,
        }
    }

    /// Writes dialog edits back to the pending download.
    pub fn update_pending_download(&mut self, pending: PendingDownload) {
        if let Some(current) = self.pending.front_mut() {
            if current.token == pending.token {
                *current = pending;
            }
        }
    }

    /// Opens the native folder picker for the pending destination.
    pub fn choose_folder(&mut self) {
        if self.folder_picker_open {
            return;
        }
        let Some(pending) = self.pending.front() else {
            return;
        };
        let start = pending.directory.clone();
        let token = pending.token;
        let sender = self.folder_sender.clone();
        self.folder_picker_open = true;
        self.runtime.spawn(async move {
            let choice = rfd::AsyncFileDialog::new()
                .set_directory(start)
                .pick_folder()
                .await
                .map(|handle| handle.path().to_path_buf());
            let _ = sender.send((token, choice));
        });
    }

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

    /// Refreshes snapshots from every background source.
    pub fn poll(&mut self) {
        self.poll_browser_messages();
        self.poll_events();
        self.poll_outcomes();
        self.poll_previews();
        self.poll_folder_choices();
        self.poll_progress();
        self.expire_toast();
        self.context.request_repaint_after(POLL_INTERVAL);
    }

    /// Stops every transfer and persists the queue before the window closes.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the queue cannot be written.
    pub fn shutdown(&self) -> Result<(), dafa_core::features::downloads::error::DownloadError> {
        self.runtime.block_on(self.downloads_service.shutdown());
        self.downloads_service.flush()
    }

    fn poll_browser_messages(&mut self) {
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

    fn poll_events(&mut self) {
        while let Some(event) = self.events.try_recv() {
            let any = event.as_any();
            if let Some(changed) = any.downcast_ref::<SettingsChanged>() {
                self.apply_snapshot(changed.snapshot.clone());
            } else if let Some(warning) = any.downcast_ref::<ConfigWarning>() {
                self.show_toast(&warning.key, ToastKind::Error);
            } else if let Some(failed) = any.downcast_ref::<DownloadFailed>() {
                self.show_toast(&failed.message_key, ToastKind::Error);
                self.refresh_downloads();
            } else if any.downcast_ref::<DownloadCompleted>().is_some() {
                self.show_toast("downloads.state.completed", ToastKind::Success);
                self.refresh_downloads();
            } else if any.downcast_ref::<QueueChanged>().is_some() {
                self.refresh_downloads();
            }
        }
    }

    fn poll_progress(&mut self) {
        let running = self.screen == Screen::Downloads
            && self.downloads.iter().any(|download| {
                matches!(
                    download.state,
                    DownloadState::Running | DownloadState::Pausing
                )
            });
        if self.progress_poll.should_refresh(running, Instant::now()) {
            self.refresh_downloads();
        }
    }

    fn poll_outcomes(&mut self) {
        while let Ok(outcome) = self.outcomes.try_recv() {
            match outcome.result {
                Ok(()) => {
                    if let Some(key) = outcome.success_key {
                        self.show_toast(key, ToastKind::Success);
                    }
                }
                Err(error) => {
                    tracing::error!(
                        command = %outcome.command,
                        error = %format_error_chain(&error),
                        "command failed"
                    );
                    let key = command_error_key(&error).to_owned();
                    self.show_toast(&key, ToastKind::Error);
                }
            }
        }
    }

    fn poll_previews(&mut self) {
        let mut failures: Vec<String> = Vec::new();
        while let Ok(outcome) = self.preview_outcomes.try_recv() {
            let Some(pending) = self
                .pending
                .iter_mut()
                .find(|pending| pending.token == outcome.token)
            else {
                continue;
            };
            match outcome.result {
                Ok(preview) => pending.apply_preview(&preview),
                Err(error) => {
                    tracing::warn!(
                        error = %format_error_chain(&error),
                        "download preview failed"
                    );
                    failures.push(command_error_key(&error).to_owned());
                    pending.fail_preview();
                }
            }
        }
        for key in failures {
            self.show_toast(&key, ToastKind::Error);
        }
    }

    fn poll_folder_choices(&mut self) {
        while let Ok((token, choice)) = self.folder_choices.try_recv() {
            self.folder_picker_open = false;
            let Some(directory) = choice else {
                continue;
            };
            let belongs_to_pending = self
                .pending
                .front()
                .is_some_and(|pending| pending.token == token);
            if !belongs_to_pending {
                continue;
            }
            let unchanged = match self.pending.front() {
                Some(pending) => pending.directory == directory,
                None => true,
            };
            if unchanged {
                continue;
            }
            if let Some(pending) = self.pending.front_mut() {
                pending.directory = directory;
            }
        }
    }

    fn apply_snapshot(&mut self, snapshot: SettingsSnapshot) {
        self.current_config = snapshot.clone();
        self.draft_config = snapshot;
    }

    fn refresh_downloads(&mut self) {
        let mut downloads = self.downloads_service.downloads();
        downloads.reverse();
        self.downloads = downloads;
        let selectable = self.selectable_ids();
        self.selected.retain(|id| selectable.contains(id));
        if self.selected.is_empty() {
            self.selection_dialog_open = false;
        }
    }

    fn perform_action(&mut self, action: DownloadAction) {
        match action {
            DownloadAction::Pause(id) => self.dispatch(Box::new(PauseDownload { id }), None),
            DownloadAction::Resume(id) => self.dispatch(Box::new(ResumeDownload { id }), None),
            DownloadAction::Retry(id) => self.dispatch(Box::new(RetryDownload { id }), None),
            DownloadAction::Cancel(id) => self.dispatch(Box::new(CancelDownload { id }), None),
            DownloadAction::Remove(id) => self.dispatch(Box::new(RemoveDownload { id }), None),
            DownloadAction::OpenFile(id) => self.open_download(id, false),
            DownloadAction::OpenFolder(id) => self.open_download(id, true),
        }
    }

    fn open_download(&mut self, id: DownloadId, folder: bool) {
        let Some(download) = self.downloads.iter().find(|item| item.id == id) else {
            return;
        };
        let result = if folder {
            open::open_folder(&download.destination)
        } else {
            open::open_path(&download.file_path())
        };
        if let Err(error) = result {
            tracing::warn!(
                id = %id,
                path = %download.file_path().display(),
                error = %format_error_chain(&error),
                "download could not be opened"
            );
            self.show_toast("error.open", ToastKind::Error);
        }
    }

    fn dispatch(&self, command: Box<dyn Command>, success_key: Option<&'static str>) {
        let id = command.id();
        if self.command_sender.send((command, success_key)).is_err() {
            tracing::warn!(command = %id, "command queue receiver is closed");
        }
    }

    fn push_pending(&mut self, url: String) {
        if self.pending.iter().any(|pending| pending.url == url) {
            return;
        }
        let token = self.next_preview_token();
        self.pending.push_back(PendingDownload::from_url(
            url,
            self.downloads_dir.clone(),
            token,
            self.current_config.segment_count,
        ));
        self.request_preview(token);
    }

    fn next_preview_token(&mut self) -> u64 {
        self.preview_tokens = self.preview_tokens.wrapping_add(1);
        self.preview_tokens
    }

    fn request_preview(&self, token: u64) {
        let Some(pending) = self.pending.iter().find(|pending| pending.token == token) else {
            return;
        };
        let url = pending.url.clone();
        let directory = pending.directory.clone();
        let service = Arc::clone(&self.downloads_service);
        let sender = self.preview_sender.clone();
        self.runtime.spawn(async move {
            let result = service.preview(&url, &directory).await;
            let _ = sender.send(PreviewOutcome { token, result });
        });
    }

    fn show_toast(&mut self, key: &str, kind: ToastKind) {
        self.toast = Some(Toast {
            key: key.to_owned(),
            kind,
            shown_at: Instant::now(),
        });
    }

    fn expire_toast(&mut self) {
        let expired = self
            .toast
            .as_ref()
            .is_some_and(|toast| toast.shown_at.elapsed() > TOAST_LIFETIME);
        if expired {
            self.toast = None;
        }
    }
}

/// Returns the filename a URL suggests, for the confirmation preview.
fn preview_name(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| filename_from_url(&parsed))
        .unwrap_or_else(|| FALLBACK_FILENAME.to_owned())
}

/// Splits a filename into its stem and extension.
fn split_extension(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            (stem.to_owned(), extension.to_owned())
        }
        _ => (name.to_owned(), String::new()),
    }
}

/// Maps a command failure to its catalog key.
fn command_error_key(error: &CommandError) -> &str {
    match error {
        CommandError::Unknown(_) => "errors.dispatch.unknown_command",
        CommandError::Rejected { message_key, .. } | CommandError::Handler { message_key, .. } => {
            message_key
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dafa_core::dispatch::CommandId;

    #[test]
    fn preview_uses_the_last_path_segment() {
        assert_eq!(
            preview_name("https://example.test/files/report.pdf"),
            "report.pdf"
        );
    }

    #[test]
    fn preview_falls_back_when_the_url_has_no_file_name() {
        assert_eq!(preview_name("not a url"), FALLBACK_FILENAME);
        assert_eq!(preview_name("https://example.test/"), FALLBACK_FILENAME);
    }

    #[test]
    fn extension_is_split_from_the_stem() {
        assert_eq!(
            split_extension("archive.rar"),
            ("archive".to_owned(), "rar".to_owned())
        );
        assert_eq!(
            split_extension("archive.tar.gz"),
            ("archive.tar".to_owned(), "gz".to_owned())
        );
    }

    #[test]
    fn names_without_an_extension_stay_whole() {
        assert_eq!(
            split_extension("archive"),
            ("archive".to_owned(), String::new())
        );
        assert_eq!(
            split_extension(".hidden"),
            (".hidden".to_owned(), String::new())
        );
        assert_eq!(
            split_extension("archive."),
            ("archive.".to_owned(), String::new())
        );
    }

    #[test]
    fn edited_name_and_extension_form_the_filename() {
        let mut pending = PendingDownload::from_url(
            "https://example.test/file.bin".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
        );

        pending.set_file_name("renamed");
        pending.set_extension(".rar");

        assert_eq!(pending.filename(), "renamed.rar");
    }

    #[test]
    fn empty_extension_leaves_the_name_unchanged() {
        let mut pending = PendingDownload::from_url(
            "https://example.test/file".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
        );

        pending.set_file_name("renamed");
        pending.set_extension("");

        assert_eq!(pending.filename(), "renamed");
    }

    #[test]
    fn unknown_command_maps_to_its_catalog_key() {
        let error = CommandError::Unknown(CommandId::new("test.unknown"));

        assert_eq!(command_error_key(&error), "errors.dispatch.unknown_command");
    }

    #[test]
    fn rejected_command_maps_to_the_carried_key() {
        let error = CommandError::rejected("errors.browser.invalid_url", "detail");

        assert_eq!(command_error_key(&error), "errors.browser.invalid_url");
    }

    #[test]
    fn progress_poll_refreshes_once_per_second_while_running() {
        let start = Instant::now();
        let mut poll = ProgressPoll::new(PROGRESS_REFRESH_INTERVAL);

        assert!(poll.should_refresh(true, start));
        assert!(!poll.should_refresh(true, start + Duration::from_millis(999)));
        assert!(poll.should_refresh(true, start + Duration::from_millis(1000)));
    }

    #[test]
    fn progress_poll_stops_when_no_download_is_running() {
        let start = Instant::now();
        let mut poll = ProgressPoll::new(PROGRESS_REFRESH_INTERVAL);

        assert!(!poll.should_refresh(false, start));
        assert!(poll.should_refresh(true, start + Duration::from_millis(1000)));
        assert!(!poll.should_refresh(false, start + Duration::from_millis(2000)));
    }

    #[test]
    fn destructive_actions_require_confirmation() {
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(4));

        assert!(DownloadAction::Cancel(id).confirmation().is_some());
        assert!(DownloadAction::Remove(id).confirmation().is_some());
        assert!(DownloadAction::Pause(id).confirmation().is_none());
    }

    #[test]
    fn selectable_ids_excludes_pausing_downloads() {
        let selectable = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let pausing = DownloadId::from_uuid(uuid::Uuid::from_u128(2));
        let ids = selectable_ids(
            [
                (selectable, DownloadState::Running),
                (pausing, DownloadState::Pausing),
            ]
            .into_iter(),
        );

        assert!(ids.contains(&selectable));
        assert!(!ids.contains(&pausing));
    }

    #[test]
    fn toggle_all_selects_every_selectable_download() {
        let first = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let second = DownloadId::from_uuid(uuid::Uuid::from_u128(2));
        let ids = HashSet::from([first, second]);
        let mut selected = HashSet::from([first]);

        toggle_all(&mut selected, &ids);

        assert_eq!(selected, ids);
    }

    #[test]
    fn toggle_all_clears_selection_when_every_download_is_selected() {
        let ids = HashSet::from([
            DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            DownloadId::from_uuid(uuid::Uuid::from_u128(2)),
        ]);
        let mut selected = ids.clone();

        toggle_all(&mut selected, &ids);

        assert!(selected.is_empty());
    }
}

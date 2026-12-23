//! Screen state, command dispatch and event polling for the interface.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dafa_core::dispatch::{Command, CommandError, CommandId, Dispatcher, EventSubscription};
use dafa_core::features::browser::history::{BrowserHistory, HistoryEntry};
use dafa_core::features::downloads::commands::{
    CancelDownload, EnqueueDownload, EnqueueMode, PauseDownload, RemoveDownloads, RemoveFiles,
    ResumeDownload, RetryDownload,
};
use dafa_core::features::downloads::model::filename::{filename_from_url, FALLBACK_FILENAME};
use dafa_core::features::downloads::model::state::DownloadState;
use dafa_core::features::downloads::service::{DownloadPreview, DownloadView, DownloadsService};
use dafa_core::features::downloads::url::parse_source;
use dafa_core::features::settings::model::SettingsSnapshot;
use dafa_core::i18n::Catalog;
use dafa_core::ids::DownloadId;
use dafa_core::logging::format_error_chain;
use eframe::egui;
use url::Url;

use crate::open;

mod browser;
mod confirmation;
mod downloads;
mod file_finder;
mod notifications;
mod pending;
mod polling;
mod selection;
mod settings;

use browser::BrowserState;
use downloads::DownloadsState;
pub use notifications::{Toast, ToastKind};
pub use pending::PendingDownload;
use settings::SettingsState;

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
#[derive(Debug)]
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
    /// Remove a download and delete its destination file.
    DeleteFiles(DownloadId),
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
            Self::DeleteFiles(_) => Some((
                "downloads.delete_confirm.title",
                "downloads.delete_confirm.single_body",
                "downloads.delete_confirm.delete",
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
    downloads: DownloadsState,
    browser: BrowserState,
    settings: SettingsState,
    runtime: tokio::runtime::Handle,
    catalog: Arc<Catalog>,
    events: EventSubscription,
    downloads_service: Arc<DownloadsService>,
    downloads_dir: PathBuf,
    pending: VecDeque<PendingDownload>,
    preview_sender: Sender<PreviewOutcome>,
    preview_outcomes: Receiver<PreviewOutcome>,
    preview_tokens: u64,
    folder_sender: Sender<(u64, Option<PathBuf>)>,
    folder_choices: Receiver<(u64, Option<PathBuf>)>,
    folder_picker_open: bool,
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
        let (preview_sender, preview_outcomes) = mpsc::channel();
        let (folder_sender, folder_choices) = mpsc::channel();
        let (command_sender, mut command_receiver) =
            tokio::sync::mpsc::unbounded_channel::<(Box<dyn Command>, Option<&'static str>)>();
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
        let browser = BrowserState::new(
            deps.history,
            deps.webview_data_dir,
            deps.snapshot.file_finder,
        );
        let mut view_model = Self {
            screen: Screen::Downloads,
            runtime: deps.runtime,
            catalog: deps.catalog,
            events: deps.events,
            downloads_service: deps.downloads,
            downloads: DownloadsState::new(downloads),
            downloads_dir: deps.downloads_dir,
            settings: SettingsState::new(deps.snapshot),
            browser,
            pending: VecDeque::new(),
            preview_sender,
            preview_outcomes,
            preview_tokens: 0,
            folder_sender,
            folder_choices,
            folder_picker_open: false,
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
            self.downloads.progress_poll.reset();
        }
    }

    /// Returns the download queue in display order.
    #[must_use]
    pub fn downloads(&self) -> &[DownloadView] {
        &self.downloads.rows
    }

    /// Returns the id of the download whose menu is open.
    #[must_use]
    pub fn download_menu_open(&self) -> Option<DownloadId> {
        self.downloads.menu
    }

    /// Opens the action menu for one download.
    pub fn open_download_menu(&mut self, id: DownloadId) {
        self.downloads.menu = Some(id);
    }

    /// Closes the action menu.
    pub fn close_download_menu(&mut self) {
        self.downloads.menu = None;
    }

    /// Opens the manual URL dialog.
    pub fn open_manual_url_dialog(&mut self) {
        self.downloads.manual_url.open = true;
        self.downloads.manual_url.url.clear();
        self.downloads.manual_url.focus = true;
        self.downloads.manual_url.invalid = false;
    }

    /// Returns whether the manual URL dialog is open.
    #[must_use]
    pub fn manual_url_dialog_open(&self) -> bool {
        self.downloads.manual_url.open
    }

    /// Returns the manual URL field mutably.
    pub fn manual_url_mut(&mut self) -> &mut String {
        &mut self.downloads.manual_url.url
    }

    /// Returns true once after the manual dialog opens.
    pub fn take_manual_focus(&mut self) -> bool {
        std::mem::take(&mut self.downloads.manual_url.focus)
    }

    /// Returns whether the last manual URL submission was rejected.
    #[must_use]
    pub fn manual_url_invalid(&self) -> bool {
        self.downloads.manual_url.invalid
    }

    /// Clears the validation state after the URL text is edited.
    pub fn clear_manual_url_invalid(&mut self) {
        self.downloads.manual_url.invalid = false;
    }

    /// Moves the entered URL into the confirmation dialog.
    pub fn submit_manual_url(&mut self) {
        let url = self.downloads.manual_url.url.trim();
        if parse_source(url).is_err() {
            self.downloads.manual_url.invalid = true;
            return;
        }
        self.downloads.manual_url.open = false;
        self.downloads.manual_url.invalid = false;
        self.push_pending(url.to_owned(), None);
    }

    /// Closes the manual URL dialog without queueing.
    pub fn cancel_manual_url(&mut self) {
        self.downloads.manual_url.open = false;
        self.downloads.manual_url.invalid = false;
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
        if !pending.can_confirm() {
            return;
        }
        if let Some((id, resolution)) = pending.video_retry() {
            let command = dafa_core::features::downloads::commands::RetryVideoDownload {
                id,
                resolution,
                estimated_bytes: pending.size_bytes(),
            };
            self.pending.pop_front();
            self.dispatch(Box::new(command), None);
            return;
        }
        let filename = pending.filename();
        if filename.trim().is_empty() {
            return;
        }
        let command = EnqueueDownload {
            url: pending.url.clone(),
            video: pending.video().cloned(),
            video_estimated_bytes: pending.video().and_then(|_| pending.size_bytes()),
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
                current.absorb_edits(pending);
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

    /// Refreshes snapshots from every background source.
    pub fn poll(&mut self) {
        self.poll_browser_messages();
        self.poll_inspections();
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

    fn refresh_downloads(&mut self) {
        let mut downloads = self.downloads_service.downloads();
        downloads.reverse();
        self.downloads.rows = downloads;
        let selectable = self.selectable_ids();
        let selection = &mut self.downloads.selection;
        selection.selected.retain(|id| selectable.contains(id));
        if selection.selected.is_empty() {
            selection.dialog_open = false;
        }
    }

    fn perform_action(&mut self, action: DownloadAction) {
        match action {
            DownloadAction::Pause(id) => self.dispatch(Box::new(PauseDownload { id }), None),
            DownloadAction::Resume(id) => self.dispatch(Box::new(ResumeDownload { id }), None),
            DownloadAction::Retry(id) => self.retry_download(id),
            DownloadAction::Cancel(id) => self.dispatch(Box::new(CancelDownload { id }), None),
            DownloadAction::Remove(id) => self.dispatch(
                Box::new(RemoveDownloads {
                    ids: vec![id],
                    files: RemoveFiles::KeepDestination,
                }),
                None,
            ),
            DownloadAction::DeleteFiles(id) => self.dispatch(
                Box::new(RemoveDownloads {
                    ids: vec![id],
                    files: RemoveFiles::DeleteDestination,
                }),
                None,
            ),
            DownloadAction::OpenFile(id) => self.open_download(id, false),
            DownloadAction::OpenFolder(id) => self.open_download(id, true),
        }
    }

    fn retry_download(&mut self, id: DownloadId) {
        let reselect = self
            .downloads
            .rows
            .iter()
            .find(|download| {
                download.id == id
                    && download.video.is_some()
                    && download.last_error.as_deref() == Some("errors.video.resolution_unavailable")
            })
            .cloned();
        if let Some(download) = reselect {
            self.choose_video_resolution(&download);
        } else {
            self.dispatch(Box::new(RetryDownload { id }), None);
        }
    }

    fn open_download(&mut self, id: DownloadId, folder: bool) {
        let Some(download) = self.downloads.rows.iter().find(|item| item.id == id) else {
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
}

/// Returns the filename a URL suggests before resolving the download.
pub(crate) fn preview_name(url: &str) -> String {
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
            None,
        );

        pending.set_file_name("renamed");
        pending.set_extension(".rar");

        assert_eq!(pending.filename(), "renamed.rar");
    }

    #[test]
    fn dialog_edits_do_not_restore_a_consumed_focus_request() {
        let mut current = PendingDownload::from_url(
            "https://example.test/file.bin".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
        );
        let mut stale_copy = current.clone();
        stale_copy.set_extension("rar");
        current.focus = false;

        current.absorb_edits(stale_copy);

        assert_eq!(current.filename(), "file.rar");
        assert!(!current.focus);
    }

    #[test]
    fn empty_extension_leaves_the_name_unchanged() {
        let mut pending = PendingDownload::from_url(
            "https://example.test/file".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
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

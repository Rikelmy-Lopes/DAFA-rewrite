//! File finder preferences, scan scheduling and background reply processing.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use dafa_core::features::file_finder::{FileScan, ScanCoverage, ScanMessage, ScanResults};
use dafa_core::features::settings::commands::SetFileFinder;
use dafa_core::features::settings::model::FileFinderSettings;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{sleep_until, Instant as Deadline};

use super::{BrowserCommand, BrowserMessage, ViewModel};

const CHANGE_DELAY: Duration = Duration::from_millis(200);
const SCAN_TIMEOUT: Duration = Duration::from_secs(2);

/// Work sent to the file scan worker.
pub(crate) enum ScanInput {
    /// Accept replies for a new scan.
    Start(u32),
    /// Decode a message from the webview.
    Message(String),
}

pub(super) struct FileFinder {
    settings: FileFinderSettings,
    open: bool,
    sequence: u32,
    running: Option<u32>,
    scheduled: Option<Instant>,
    results: Option<ScanResults>,
    input: UnboundedSender<ScanInput>,
}

impl FileFinder {
    pub(super) fn new(
        settings: FileFinderSettings,
        runtime: &tokio::runtime::Handle,
        messages: Sender<BrowserMessage>,
    ) -> Self {
        let (input, receiver) = mpsc::unbounded_channel();
        runtime.spawn(scan_worker(receiver, messages));
        Self {
            settings,
            open: false,
            sequence: 0,
            running: None,
            scheduled: None,
            results: None,
            input,
        }
    }

    pub(super) fn reset(&mut self) {
        self.running = None;
        self.scheduled = None;
        self.results = None;
    }

    pub(super) fn refresh_now(&mut self) {
        if self.settings.images {
            self.scheduled = Some(Instant::now());
        }
    }

    pub(super) fn document_changed(&mut self, depth: u32) {
        if self.settings.images && (1..=self.settings.depth.get()).contains(&depth) {
            self.scheduled
                .get_or_insert_with(|| Instant::now() + CHANGE_DELAY);
        }
    }

    pub(super) fn apply_results(&mut self, scan: u32, results: ScanResults) {
        if self.running == Some(scan) {
            self.running = None;
            self.results = Some(results);
        }
    }

    pub(super) fn next_scan(&mut self) -> Option<BrowserCommand> {
        if self.running.is_some() || self.scheduled? > Instant::now() {
            return None;
        }
        self.scheduled = None;
        self.sequence = self.sequence.wrapping_add(1);
        if self.input.send(ScanInput::Start(self.sequence)).is_err() {
            self.results = Some(ScanResults {
                urls: Vec::new(),
                coverage: ScanCoverage::Failed,
            });
            return None;
        }
        self.running = Some(self.sequence);
        Some(BrowserCommand::FindFiles {
            scan: self.sequence,
            settings: self.settings,
        })
    }
}

impl ViewModel {
    /// Opens the file finder for the current document.
    pub fn open_file_finder(&mut self) {
        let finder = &mut self.browser.finder;
        finder.open = true;
        if finder.running.is_none() && finder.results.is_none() {
            finder.refresh_now();
        }
        self.focus_parent();
    }

    /// Closes the file finder.
    pub fn close_file_finder(&mut self) {
        self.browser.finder.open = false;
    }

    /// Returns whether the file finder modal is shown.
    pub fn file_finder_open(&self) -> bool {
        self.browser.finder.open
    }

    /// Returns the active file finder filters and frame depth.
    pub fn file_finder_settings(&self) -> FileFinderSettings {
        self.browser.finder.settings
    }

    /// Changes the file finder preferences and schedules a refresh.
    pub fn set_file_finder_settings(&mut self, settings: FileFinderSettings) {
        let finder = &mut self.browser.finder;
        if finder.settings == settings {
            return;
        }
        finder.settings = settings;
        finder.reset();
        finder.refresh_now();
        self.dispatch(Box::new(SetFileFinder { value: settings }), None);
    }

    /// Returns the latest completed scan, if any.
    pub fn file_scan_results(&self) -> Option<&ScanResults> {
        self.browser.finder.results.as_ref()
    }

    /// Returns the localized file finder label with the current result count.
    pub fn file_finder_label(&self) -> String {
        let count = self
            .file_scan_results()
            .map_or(0, |results| results.urls.len());
        self.translate("browser.find_files")
            .replace("{count}", &count.to_string())
    }

    /// Returns whether a file scan is pending or running.
    pub fn file_scan_in_progress(&self) -> bool {
        let finder = &self.browser.finder;
        finder.running.is_some() || finder.scheduled.is_some()
    }

    /// Opens the existing download dialog for a selected result.
    pub fn download_found_file(&mut self, url: String) {
        self.close_file_finder();
        self.push_pending(url);
    }

    /// Supplies the native webview with the background scan channel.
    pub(crate) fn file_scan_input(&self) -> UnboundedSender<ScanInput> {
        self.browser.finder.input.clone()
    }

    /// Clears results from an unloaded browser.
    pub fn reset_file_scan(&mut self) {
        self.browser.finder.reset();
    }
}

struct ActiveScan {
    id: u32,
    deadline: Deadline,
    scan: FileScan,
}

async fn scan_worker(mut receiver: UnboundedReceiver<ScanInput>, messages: Sender<BrowserMessage>) {
    let mut active: Option<ActiveScan> = None;
    loop {
        let input = if let Some(current) = &active {
            tokio::select! {
                biased;
                () = sleep_until(current.deadline) => {
                    finish_scan(&mut active, &messages);
                    continue;
                }
                input = receiver.recv() => input,
            }
        } else {
            receiver.recv().await
        };
        match input {
            Some(ScanInput::Start(id)) => {
                active = Some(ActiveScan {
                    id,
                    deadline: Deadline::now() + SCAN_TIMEOUT,
                    scan: FileScan::new(id),
                });
            }
            Some(ScanInput::Message(raw)) => {
                let Ok(message) = serde_json::from_str(&raw) else {
                    continue;
                };
                if let ScanMessage::Dirty { depth } = message {
                    let _ = messages.send(BrowserMessage::FilesChanged(depth));
                } else if active
                    .as_mut()
                    .is_some_and(|current| current.scan.receive(message))
                {
                    finish_scan(&mut active, &messages);
                }
            }
            None => break,
        }
    }
}

fn finish_scan(active: &mut Option<ActiveScan>, messages: &Sender<BrowserMessage>) {
    if let Some(current) = active.take() {
        let _ = messages.send(BrowserMessage::FileScanFinished(
            current.id,
            current.scan.finish(),
        ));
    }
}

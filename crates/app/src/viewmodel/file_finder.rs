//! File finder modal and preference intents.

use std::time::Instant;

use dafa_core::features::file_finder::{FileScan, ManifestKind, ScanResults};
use dafa_core::features::settings::commands::SetFileFinder;
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::features::video_downloads::{VideoFormat, VideoSource};

use super::ViewModel;

pub(super) struct FileFinder {
    pub(super) settings: FileFinderSettings,
    pub(super) scan: FileScan,
    open: bool,
}

impl FileFinder {
    pub(super) fn new(settings: FileFinderSettings) -> Self {
        Self {
            settings,
            scan: FileScan::default(),
            open: false,
        }
    }

    pub(super) fn refresh(&mut self) {
        if self.settings.images || self.settings.files || self.settings.videos {
            self.scan.refresh(Instant::now());
        }
    }
}

impl ViewModel {
    /// Opens the file finder for the current document.
    pub fn open_file_finder(&mut self) {
        let finder = &mut self.browser.finder;
        finder.open = true;
        if finder.settings.images || finder.settings.files || finder.settings.videos {
            finder.scan.reopen(Instant::now());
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
        finder.scan.reset();
        finder.refresh();
        self.dispatch(Box::new(SetFileFinder { value: settings }), None);
    }

    /// Returns the latest completed scan, if any.
    pub fn file_scan_results(&self) -> Option<&ScanResults> {
        self.browser.finder.scan.results()
    }

    /// Returns the localized file finder label with the current result count.
    pub fn file_finder_label(&self) -> String {
        let count = self
            .file_scan_results()
            .map_or(0, |results| results.urls.len());
        self.translate("browser.find_files")
            .replace("{count}", &count.to_string())
    }

    /// Returns whether a user-visible file scan is pending or running.
    pub fn file_scan_in_progress(&self) -> bool {
        self.browser.finder.scan.in_progress()
    }

    /// Opens the existing download dialog for a selected result.
    pub fn download_found_file(&mut self, url: String) {
        let source = self.file_scan_results().and_then(|results| {
            let format = match results.manifest_kind(&url)? {
                ManifestKind::Hls => VideoFormat::Hls,
                ManifestKind::Dash => VideoFormat::Dash,
            };
            Some(VideoSource {
                format,
                resolution: None,
                origin: results.manifest_origin(&url).cloned(),
            })
        });
        self.close_file_finder();
        self.push_pending(url, source);
    }

    /// Gives the composition root access to the headless scan session.
    pub(crate) fn file_scan(&mut self) -> &mut FileScan {
        &mut self.browser.finder.scan
    }
}

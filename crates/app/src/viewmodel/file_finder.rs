//! File finder modal and preference intents.

use std::{sync::Arc, time::Instant};

use dafa_core::features::file_finder::{
    FileResult, FileScan, InspectionRequest, ManifestInspection, ManifestKind, ScanCoverage,
};
use dafa_core::features::settings::commands::SetFileFinder;
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::features::video_downloads::ManifestInspector;
use tokio::{runtime::Handle, task::JoinSet};

use super::{BrowserCommand, ViewModel};

type InspectionTask = (InspectionRequest, Option<ManifestInspection>);

pub(super) struct FileFinder {
    pub(super) settings: FileFinderSettings,
    pub(super) scan: FileScan,
    open: bool,
    inspector: Arc<dyn ManifestInspector>,
    inspections: JoinSet<InspectionTask>,
}

impl FileFinder {
    pub(super) fn new(settings: FileFinderSettings, inspector: Arc<dyn ManifestInspector>) -> Self {
        Self {
            settings,
            scan: FileScan::default(),
            open: false,
            inspector,
            inspections: JoinSet::new(),
        }
    }

    pub(super) fn refresh(&mut self) {
        if self.settings.images || self.settings.files || self.settings.videos {
            self.scan.refresh(Instant::now());
        }
    }

    pub(super) fn reset(&mut self) {
        self.scan.reset();
        self.inspections = JoinSet::new();
    }

    fn poll_inspections(&mut self, runtime: &Handle) {
        while let Some(result) = self.inspections.try_join_next() {
            match result {
                Ok((request, result)) => {
                    self.scan.complete_inspection(request, result);
                }
                Err(error) => tracing::warn!(%error, "manifest inspection task stopped"),
            }
        }
        if !self.open || !self.settings.videos {
            return;
        }
        for request in self.scan.reserve_inspections(self.inspections.len()) {
            let inspector = Arc::clone(&self.inspector);
            self.inspections.spawn_on(
                async move {
                    let result = inspect_manifest(inspector.as_ref(), &request).await;
                    (request, result)
                },
                runtime,
            );
        }
    }
}

async fn inspect_manifest(
    inspector: &dyn ManifestInspector,
    request: &InspectionRequest,
) -> Option<ManifestInspection> {
    let url = request.url();
    let origin = request.origin();
    match request.kind() {
        ManifestKind::Hls => inspector
            .inspect_hls(url, origin)
            .await
            .map_err(|error| tracing::debug!(%error, "could not inspect HLS playlist"))
            .ok()
            .map(ManifestInspection::Hls),
        ManifestKind::Dash => inspector
            .inspect_dash(url, origin)
            .await
            .map_err(|error| tracing::debug!(%error, "could not inspect DASH manifest"))
            .ok()
            .flatten()
            .map(ManifestInspection::Dash),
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
    }

    /// Closes the file finder.
    pub fn close_file_finder(&mut self) {
        self.browser.finder.open = false;
    }

    /// Clears scanned files and queues a reset of the native network capture.
    pub fn clear_file_finder(&mut self) {
        self.browser.finder.reset();
        self.browser.commands.push(BrowserCommand::ClearFileFinder);
    }

    /// Returns whether the file finder window is shown.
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
        finder.refresh();
        self.dispatch(Box::new(SetFileFinder { value: settings }), None);
    }

    /// Returns the latest completed scan's coverage, if any.
    pub fn file_scan_coverage(&self) -> Option<ScanCoverage> {
        self.browser.finder.scan.results().map(|scan| scan.coverage)
    }

    /// Returns the distinct resources shown in File Finder.
    pub fn file_scan_results(&self) -> impl ExactSizeIterator<Item = FileResult<'_>> {
        self.browser.finder.scan.distinct_results()
    }

    /// Returns the localized file finder label with the current result count.
    pub fn file_finder_label(&self) -> String {
        let count = self.file_scan_results().len();
        self.translate("browser.find_files")
            .replace("{count}", &count.to_string())
    }

    /// Returns whether a user-visible file scan is pending or running.
    pub fn file_scan_in_progress(&self) -> bool {
        self.browser.finder.scan.in_progress()
    }

    pub(super) fn poll_inspections(&mut self) {
        self.browser.finder.poll_inspections(&self.runtime);
    }

    /// Opens the download dialog for the selected URL.
    pub fn download_found_file(&mut self, url: String) {
        let scan = &self.browser.finder.scan;
        let source = scan
            .subtitle_source(&url)
            .or_else(|| scan.video_source(&url));
        self.close_file_finder();
        self.push_pending_with_title(url, source, self.browser.current_title.clone());
    }

    /// Gives the composition root access to the headless scan session.
    pub(crate) fn file_scan(&mut self) -> &mut FileScan {
        &mut self.browser.finder.scan
    }

    /// Clears results when the native browser is removed.
    pub(crate) fn reset_file_finder(&mut self) {
        self.browser.finder.reset();
    }
}

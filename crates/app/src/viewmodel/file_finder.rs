//! File finder modal and preference intents.

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use dafa_core::features::downloads::service::DownloadsService;
use dafa_core::features::file_finder::{FileScan, ManifestKind, ScanResults};
use dafa_core::features::settings::commands::SetFileFinder;
use dafa_core::features::settings::model::FileFinderSettings;
use dafa_core::features::video_downloads::{HlsPlaylist, HlsRole, VideoFormat, VideoSource};
use dafa_core::ports::net::HttpOrigin;
use tokio::{runtime::Handle, task::JoinSet};
use url::Url;

use super::ViewModel;

type InspectionTask = (
    String,
    Option<HttpOrigin>,
    Option<HlsPlaylist>,
    Option<Duration>,
);

pub(super) struct FileFinder {
    pub(super) settings: FileFinderSettings,
    pub(super) scan: FileScan,
    open: bool,
    playlists: BTreeMap<String, Inspection>,
    inspections: JoinSet<InspectionTask>,
}

struct Inspection {
    origin: Option<HttpOrigin>,
    playlist: Option<HlsPlaylist>,
    duration: Option<Duration>,
}

impl FileFinder {
    pub(super) fn new(settings: FileFinderSettings) -> Self {
        Self {
            settings,
            scan: FileScan::default(),
            open: false,
            playlists: BTreeMap::new(),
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
        self.playlists.clear();
        self.inspections = JoinSet::new();
    }

    fn poll_inspections(&mut self, service: &Arc<DownloadsService>, runtime: &Handle) {
        const CONCURRENT_INSPECTIONS: usize = 4;

        while let Some(result) = self.inspections.try_join_next() {
            match result {
                Ok((url, origin, playlist, duration)) => {
                    if let Some(entry) = self.playlists.get_mut(&url).filter(|e| e.origin == origin)
                    {
                        entry.playlist = playlist;
                        entry.duration = duration;
                    }
                }
                Err(error) => tracing::warn!(%error, "manifest inspection task stopped"),
            }
        }
        let Some(results) = self
            .scan
            .results()
            .filter(|_| self.open && self.settings.videos)
        else {
            return;
        };
        self.playlists.retain(|url, entry| {
            matches!(
                results.manifest_kind(url),
                Some(ManifestKind::Hls | ManifestKind::Dash)
            ) && results.manifest_origin(url) == entry.origin.as_ref()
        });
        for raw in &results.urls {
            if self.inspections.len() >= CONCURRENT_INSPECTIONS {
                break;
            }
            let Some(kind) = results.manifest_kind(raw) else {
                continue;
            };
            if self.playlists.contains_key(raw) {
                continue;
            }
            let Ok(url) = Url::parse(raw) else {
                continue;
            };
            let origin = results.manifest_origin(raw).cloned();
            self.playlists.insert(
                raw.clone(),
                Inspection {
                    origin: origin.clone(),
                    playlist: None,
                    duration: None,
                },
            );
            let service = Arc::clone(service);
            let raw = raw.clone();
            self.inspections.spawn_on(
                async move {
                    let (playlist, duration) = match kind {
                        ManifestKind::Hls => match service.inspect_hls(&url, origin.as_ref()).await
                        {
                            Ok(playlist) => {
                                let duration = playlist.duration();
                                (Some(playlist), duration)
                            }
                            Err(error) => {
                                tracing::debug!(%error, "could not inspect HLS playlist");
                                (None, None)
                            }
                        },
                        ManifestKind::Dash => {
                            let duration = service
                                .inspect_dash(&url, origin.as_ref())
                                .await
                                .map_err(|error| {
                                    tracing::debug!(%error, "could not inspect DASH manifest")
                                })
                                .ok()
                                .flatten();
                            (None, duration)
                        }
                    };
                    (raw, origin, playlist, duration)
                },
                runtime,
            );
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
        finder.reset();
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

    pub(super) fn poll_inspections(&mut self) {
        self.browser
            .finder
            .poll_inspections(&self.downloads_service, &self.runtime);
    }

    /// Returns a manifest result's inspected media duration.
    pub fn video_duration(&self, url: &str) -> Option<Duration> {
        self.browser
            .finder
            .playlists
            .get(url)
            .and_then(|entry| entry.duration)
    }

    /// Returns an inspected HLS result's role and its verified master, when available.
    pub fn hls_role(&self, url: &str) -> HlsRole<'_> {
        let playlists = &self.browser.finder.playlists;
        HlsPlaylist::role(
            url,
            playlists.get(url).and_then(|entry| entry.playlist.as_ref()),
            playlists
                .iter()
                .filter_map(|(url, entry)| Some((url.as_str(), entry.playlist.as_ref()?))),
        )
    }

    /// Opens the download dialog for the selected URL.
    pub fn download_found_file(&mut self, url: String) {
        let source = self.file_scan_results().and_then(|results| {
            let format = match results.manifest_kind(&url)? {
                ManifestKind::Hls => VideoFormat::Hls,
                ManifestKind::Dash => VideoFormat::Dash,
            };
            Some(found_video_source(
                format,
                results.manifest_origin(&url).cloned(),
                self.hls_role(&url),
            ))
        });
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

fn found_video_source(
    format: VideoFormat,
    origin: Option<HttpOrigin>,
    role: HlsRole<'_>,
) -> VideoSource {
    VideoSource {
        format,
        resolution: None,
        origin,
        hls_variant: None,
        audio_only: matches!(role, HlsRole::Audio),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_rendition_results_are_marked_audio_only() {
        let source = found_video_source(VideoFormat::Hls, None, HlsRole::Audio);

        assert!(source.audio_only);
    }

    #[test]
    fn video_results_are_not_marked_audio_only() {
        let source = found_video_source(VideoFormat::Hls, None, HlsRole::Media(None));

        assert!(!source.audio_only);
    }
}

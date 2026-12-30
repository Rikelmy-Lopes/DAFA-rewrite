//! Selection and caching of manifest inspections for the current scan.

use std::{
    collections::{btree_map::Entry, BTreeMap},
    time::Duration,
};

use url::Url;

use crate::features::video_downloads::{
    HlsPlaylist, HlsRole, SubtitleOption, VideoOutputKind, VideoSource,
};
use crate::ports::net::HttpOrigin;

use super::subtitle_json::SubtitleFormat;
use super::{FileScan, ManifestKind, ScanResults};

const CONCURRENT_INSPECTIONS: usize = 4;

/// An inspection reserved for execution by the caller.
#[derive(Clone)]
pub struct InspectionRequest {
    sequence: u64,
    url: Url,
    kind: ManifestKind,
    origin: Option<HttpOrigin>,
}

impl InspectionRequest {
    /// Returns the manifest URL to inspect.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// Returns the manifest format to inspect.
    pub fn kind(&self) -> ManifestKind {
        self.kind
    }

    /// Returns the browser origin to use for inspection.
    pub fn origin(&self) -> Option<&HttpOrigin> {
        self.origin.as_ref()
    }

    fn matches(&self, results: &ScanResults) -> bool {
        let url = self.url.as_str();
        results.manifest_kind(url) == Some(self.kind)
            && results.manifest_origin(url) == self.origin()
    }
}

/// Metadata obtained by inspecting a manifest.
pub enum ManifestInspection {
    /// An inspected HLS playlist.
    Hls(HlsPlaylist),
    /// The duration declared by an inspected DASH manifest.
    Dash(Duration),
}

pub(super) struct Inspection {
    request: InspectionRequest,
    result: Option<ManifestInspection>,
}

impl FileScan {
    /// Reserves uninspected manifests up to the limit, counting tasks still running in the caller.
    pub fn reserve_inspections(&mut self, running: usize) -> Vec<InspectionRequest> {
        let Some(results) = self.merged.as_ref().or(self.results.as_ref()) else {
            return Vec::new();
        };
        self.inspections
            .retain(|_, entry| entry.request.matches(results));

        let slots = CONCURRENT_INSPECTIONS.saturating_sub(running);
        let mut requests = Vec::new();
        for raw in &results.urls {
            if requests.len() == slots {
                break;
            }
            let Some(kind) = results.manifest_kind(raw) else {
                continue;
            };
            if self.inspections.contains_key(raw) {
                continue;
            }
            let Ok(url) = Url::parse(raw) else {
                continue;
            };
            self.inspection_sequence = self.inspection_sequence.wrapping_add(1);
            let request = InspectionRequest {
                sequence: self.inspection_sequence,
                url,
                kind,
                origin: results.manifest_origin(raw).cloned(),
            };
            self.inspections.insert(
                raw.clone(),
                Inspection {
                    request: request.clone(),
                    result: None,
                },
            );
            requests.push(request);
        }
        requests
    }

    /// Records metadata only for a reservation that still matches the current scan.
    pub fn complete_inspection(
        &mut self,
        request: InspectionRequest,
        result: Option<ManifestInspection>,
    ) {
        let current = self
            .results()
            .is_some_and(|results| request.matches(results));
        let Entry::Occupied(mut entry) = self.inspections.entry(request.url.into()) else {
            return;
        };
        if entry.get().request.sequence != request.sequence {
            return;
        }
        if current {
            entry.get_mut().result = result;
        } else {
            // Let a manifest be inspected again if it returns to the scan.
            entry.remove();
        }
    }

    /// Returns the current manifest's inspected duration.
    pub fn video_duration(&self, url: &str) -> Option<Duration> {
        match self.current_inspection(self.inspections.get(url)?)? {
            ManifestInspection::Hls(playlist) => playlist.duration(),
            ManifestInspection::Dash(duration) => Some(*duration),
        }
    }

    /// Returns the HLS role using only inspections that still match the scan.
    pub fn hls_role(&self, url: &str) -> HlsRole<'_> {
        HlsPlaylist::role(
            url,
            self.inspections
                .get(url)
                .and_then(|entry| self.hls_playlist(entry)),
            self.inspections
                .iter()
                .filter_map(|(url, entry)| Some((url.as_str(), self.hls_playlist(entry)?))),
        )
    }

    /// Lists distinct subtitle resources found in HLS playlists or API responses.
    pub fn subtitle_results(&self) -> BTreeMap<&str, (&SubtitleOption, Option<&HttpOrigin>)> {
        let mut subtitles = BTreeMap::new();
        let Some(results) = self.results() else {
            return subtitles;
        };
        for (master_url, entry) in &self.inspections {
            let Some(playlist) = self.hls_playlist(entry) else {
                continue;
            };
            for option in playlist.subtitle_options() {
                let url = option.url.as_str();
                let origin = results
                    .manifest_origin(url)
                    .or_else(|| results.manifest_origin(master_url));
                subtitles.entry(url).or_insert((option, origin));
            }
        }
        for (url, entry) in &results.json_subtitles {
            subtitles
                .entry(url)
                .and_modify(|(_, origin)| *origin = origin.or(entry.origin.as_ref()))
                .or_insert((&entry.option, entry.origin.as_ref()));
        }
        subtitles
    }

    /// Builds a WebVTT download source for a subtitle result. SubRip uses a direct download.
    pub fn subtitle_source(&self, url: &str) -> Option<VideoSource> {
        if self
            .results()?
            .json_subtitles
            .get(url)
            .is_some_and(|entry| entry.format == SubtitleFormat::SubRip)
        {
            return None;
        }
        let (_, origin) = self.subtitle_results().remove(url)?;
        Some(VideoSource::subtitle(origin.cloned()))
    }

    /// Builds a video source for a manifest selected in File Finder.
    pub fn video_source(&self, url: &str) -> Option<VideoSource> {
        let results = self.results()?;
        let format = results.manifest_kind(url)?;
        let output_kind = if format == ManifestKind::Hls && self.hls_role(url).is_audio_only() {
            VideoOutputKind::Audio
        } else {
            VideoOutputKind::Video
        };
        Some(VideoSource {
            origin: results.manifest_origin(url).cloned(),
            output_kind,
            ..VideoSource::new(format)
        })
    }

    fn current_inspection<'a>(&self, entry: &'a Inspection) -> Option<&'a ManifestInspection> {
        if entry.request.matches(self.results()?) {
            entry.result.as_ref()
        } else {
            None
        }
    }

    fn hls_playlist<'a>(&self, entry: &'a Inspection) -> Option<&'a HlsPlaylist> {
        match self.current_inspection(entry)? {
            ManifestInspection::Hls(playlist) => Some(playlist),
            ManifestInspection::Dash(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::file_finder::ManifestCapture;

    const URL: &str = "https://example.test/stream";
    const DURATION: Duration = Duration::from_secs(30);

    fn capture() -> ManifestCapture {
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        capture.set_available(true);
        capture.commit_document();
        capture
    }

    #[test]
    fn finds_subtitle_declared_by_master_without_a_captured_subtitle_request() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        capture.observe_with_origin(
            capture.document().unwrap(),
            URL,
            "application/vnd.apple.mpegurl",
            Some(origin.clone()),
        );
        scan.sync_manifests(&capture);
        let request = scan.reserve_inspections(0).pop().unwrap();
        let master = HlsPlaylist::parse(
            Url::parse("https://cdn.example/redirected/master").unwrap(),
            b"#EXTM3U\n\
              #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",URI=\"en.m3u8\"\n\
              #EXT-X-STREAM-INF:BANDWIDTH=100,SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();

        scan.complete_inspection(request, Some(ManifestInspection::Hls(master)));

        let subtitles = scan.subtitle_results();
        assert_eq!(subtitles.len(), 1);
        let (option, request_origin) = subtitles["https://cdn.example/redirected/en.m3u8"];
        assert_eq!(option.name, "English");
        assert_eq!(request_origin, Some(&origin));
    }

    #[test]
    fn publishes_api_only_subtitles_once_per_url_with_their_download_source() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        let document = capture.document().unwrap();
        let vtt = "https://cdn.example/pt.vtt?token=1";
        let srt = "https://cdn.example/pt-eu.srt";

        capture.observe_json(
            document,
            URL,
            br#"{"tracks":[
                {"url":"https://cdn.example/pt.vtt?token=1","language":"pt","display":"Portuguese"},
                {"url":"https://cdn.example/pt.vtt?token=1#duplicate"},
                {"url":"https://cdn.example/pt-eu.srt","language":"pt","display":"European Portuguese"}
            ]}"#,
            Some(origin.clone()),
        );
        scan.sync_manifests(&capture);

        let subtitles = scan.subtitle_results();
        assert_eq!(subtitles.len(), 2);
        assert_eq!(subtitles[vtt].0.name, "Portuguese");
        assert_eq!(subtitles[vtt].0.language.as_deref(), Some("pt"));
        assert_eq!(
            scan.subtitle_source(vtt),
            Some(VideoSource::subtitle(Some(origin)))
        );
        assert_eq!(scan.subtitle_source(srt), None);
    }

    #[test]
    fn discards_api_subtitles_after_navigation_and_ignores_late_bodies() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let document = capture.document().unwrap();
        let body = br#"["https://cdn.example/pt.vtt"]"#;
        capture.observe_json(document, URL, body, None);
        scan.sync_manifests(&capture);
        assert_eq!(scan.subtitle_results().len(), 1);

        capture.commit_document();
        capture.observe_json(document, URL, body, None);
        scan.sync_manifests(&capture);

        assert!(scan.subtitle_results().is_empty());
    }

    #[test]
    fn reserves_only_free_slots_and_does_not_repeat_attempts() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let document = capture.document().unwrap();
        for index in 0..5 {
            capture.observe(document, &format!("{URL}/{index}.m3u8"), "");
        }
        scan.sync_manifests(&capture);

        let first = scan.reserve_inspections(0);
        assert_eq!(first.len(), 4);
        assert!(scan.reserve_inspections(4).is_empty());
        scan.complete_inspection(first.into_iter().next().unwrap(), None);
        let next = scan.reserve_inspections(3);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].url().path(), "/stream/4.m3u8");
        assert!(scan.reserve_inspections(0).is_empty());
    }

    #[test]
    fn changed_origin_invalidates_cached_metadata_and_rejects_old_completions() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let document = capture.document().unwrap();
        capture.observe(document, URL, "application/dash+xml");
        scan.sync_manifests(&capture);
        let old = scan.reserve_inspections(0).pop().unwrap();
        scan.complete_inspection(old.clone(), Some(ManifestInspection::Dash(DURATION)));
        assert_eq!(scan.video_duration(URL), Some(DURATION));

        let origin = HttpOrigin::parse("https://player.example").unwrap();
        capture.observe_with_origin(document, URL, "application/dash+xml", Some(origin.clone()));
        scan.sync_manifests(&capture);
        assert_eq!(scan.video_duration(URL), None);
        let current = scan.reserve_inspections(0).pop().unwrap();
        assert_eq!(current.origin(), Some(&origin));

        scan.complete_inspection(old, Some(ManifestInspection::Dash(DURATION)));
        assert_eq!(scan.video_duration(URL), None);
        scan.complete_inspection(current, Some(ManifestInspection::Dash(DURATION)));
        assert_eq!(scan.video_duration(URL), Some(DURATION));
        assert_eq!(scan.video_source(URL).unwrap().origin, Some(origin));
    }

    #[test]
    fn format_change_replaces_the_reservation_for_the_same_url() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let document = capture.document().unwrap();
        capture.observe(document, URL, "application/dash+xml");
        scan.sync_manifests(&capture);
        let old = scan.reserve_inspections(0).pop().unwrap();

        capture.observe(document, URL, "application/vnd.apple.mpegurl");
        scan.sync_manifests(&capture);
        scan.complete_inspection(old, Some(ManifestInspection::Dash(DURATION)));

        assert_eq!(scan.video_duration(URL), None);
        assert_eq!(
            scan.reserve_inspections(0).pop().unwrap().kind(),
            ManifestKind::Hls
        );
    }
}

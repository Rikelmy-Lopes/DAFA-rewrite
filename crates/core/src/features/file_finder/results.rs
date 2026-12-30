//! Validation and aggregation of document candidates.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use crate::features::video_downloads::{HlsRole, SubtitleOption};
use crate::http_url::parse_http_url;
use crate::ports::net::HttpOrigin;

use super::subtitle_json::JsonSubtitle;
use super::{file_kind, FileKind, FileScan, ManifestCapture, ManifestKind};

/// Candidate URLs from a successfully scanned document.
#[derive(Debug)]
pub struct DocumentFiles {
    /// Untrusted strings collected from the DOM.
    pub urls: Vec<String>,
    /// Whether collection stopped early or skipped requested frames.
    pub partial: bool,
}

/// Coverage of a finished scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanCoverage {
    /// The requested sources were scanned without known gaps.
    Complete,
    /// Some results may be missing from a scan that yielded usable data.
    Partial,
    /// No document could be scanned and no network media was found.
    Failed,
}

/// A distinct resource found by the scan or a later manifest inspection.
pub struct FileResult<'a> {
    /// Absolute URL of the resource.
    pub url: &'a str,
    /// Resource kind and any subtitle or playlist metadata.
    pub kind: FileResultKind<'a>,
    /// Inferred file type, including any known playlist role.
    pub file_kind: FileKind,
    /// Duration from a completed manifest inspection, if available.
    pub duration: Option<Duration>,
}

/// How File Finder identified a resource.
pub enum FileResultKind<'a> {
    /// Direct link without a video extension.
    File,
    /// Direct link with a video extension.
    Video,
    /// HLS playlist with its currently known role.
    Hls(HlsRole<'a>),
    /// DASH manifest.
    Dash,
    /// Standalone subtitle track, with its name and language metadata.
    Subtitle(&'a SubtitleOption),
}

impl FileScan {
    /// Lists distinct results in URL order, with subtitle tracks in their own group at the end.
    pub fn distinct_results(&self) -> impl ExactSizeIterator<Item = FileResult<'_>> {
        let subtitles = self.subtitle_results();
        let entries = self
            .results()
            .into_iter()
            .flat_map(|results| &results.urls)
            .filter(|url| !subtitles.contains_key(url.as_str()))
            .map(|url| (url.as_str(), None))
            .chain(
                subtitles
                    .iter()
                    .map(|(&url, &(option, _))| (url, Some(option))),
            )
            .collect::<Vec<_>>();
        // The toolbar only needs the count; resolve playlist roles when rendering rows.
        entries.into_iter().map(|(url, subtitle)| match subtitle {
            Some(option) => FileResult {
                url,
                kind: FileResultKind::Subtitle(option),
                file_kind: FileKind::Text,
                duration: None,
            },
            None => self.classify_result(url),
        })
    }

    fn classify_result<'a>(&'a self, url: &'a str) -> FileResult<'a> {
        let manifest = self
            .results()
            .and_then(|results| results.manifest_kind(url));
        let url_kind = file_kind(url);
        let role = self.hls_role(url);
        let file_kind = match role {
            HlsRole::Audio => FileKind::Audio,
            HlsRole::Subtitles => FileKind::Text,
            _ if manifest.is_some() => FileKind::Video,
            _ => url_kind,
        };
        let kind = match manifest {
            Some(ManifestKind::Hls) => FileResultKind::Hls(role),
            Some(ManifestKind::Dash) => FileResultKind::Dash,
            None if url_kind == FileKind::Video => FileResultKind::Video,
            None => FileResultKind::File,
        };
        FileResult {
            url,
            kind,
            file_kind,
            duration: self.video_duration(url),
        }
    }
}

/// Deduplicated results and coverage for one scan.
#[derive(Clone, Debug)]
pub struct ScanResults {
    /// Absolute download URLs, sorted for stable display.
    pub urls: Vec<String>,
    /// How much of the requested sources could be scanned.
    pub coverage: ScanCoverage,
    manifests: BTreeMap<String, (ManifestKind, Option<HttpOrigin>)>,
    pub(super) json_subtitles: BTreeMap<String, JsonSubtitle>,
}

impl ScanResults {
    /// Returns the manifest format for a detected stream URL.
    pub fn manifest_kind(&self, url: &str) -> Option<ManifestKind> {
        self.manifests.get(url).map(|(kind, _)| *kind)
    }

    /// Returns the browser origin attributed to a manifest response, if any.
    pub fn manifest_origin(&self, url: &str) -> Option<&HttpOrigin> {
        self.manifests.get(url)?.1.as_ref()
    }

    pub(super) fn with_manifests(dom: Option<&Self>, capture: &ManifestCapture) -> Option<Self> {
        let has_network_results =
            !capture.manifests.is_empty() || !capture.json_subtitles.is_empty();
        if !capture.enabled || (dom.is_none() && !has_network_results) {
            return None;
        }
        let mut merged = dom.cloned().unwrap_or_else(|| combine(std::iter::empty()));
        merged.manifests.extend(
            capture
                .manifests
                .iter()
                .map(|(url, manifest)| (url.clone(), (manifest.kind, manifest.origin.clone()))),
        );
        merged.json_subtitles.clone_from(&capture.json_subtitles);
        if (merged.coverage == ScanCoverage::Failed && has_network_results)
            || (merged.coverage == ScanCoverage::Complete && capture.gap().is_some())
        {
            if merged.coverage == ScanCoverage::Failed {
                tracing::debug!("file scan kept network results after the DOM scan failed");
            }
            merged.coverage = ScanCoverage::Partial;
        }
        let mut urls = BTreeSet::new();
        for url in merged.urls {
            let base = url.split_once('#').map_or(url.as_str(), |(base, _)| base);
            if capture.manifests.contains_key(base) {
                continue;
            }
            if let Some(kind) = parse_http_url(base)
                .as_ref()
                .and_then(ManifestKind::from_url)
            {
                merged.manifests.insert(base.to_owned(), (kind, None));
                urls.insert(base.to_owned());
            } else if !merged.json_subtitles.contains_key(base) {
                urls.insert(url);
            }
        }
        urls.extend(capture.manifests.keys().cloned());
        merged.urls = urls.into_iter().collect();
        Some(merged)
    }
}

pub(super) fn combine(replies: impl IntoIterator<Item = Option<DocumentFiles>>) -> ScanResults {
    let mut succeeded = false;
    let mut partial = false;
    let mut urls = BTreeSet::new();
    for reply in replies {
        let Some(files) = reply else {
            partial = true;
            continue;
        };
        succeeded = true;
        partial |= files.partial;
        urls.extend(
            files
                .urls
                .iter()
                .filter_map(|raw| parse_http_url(raw))
                .map(String::from),
        );
    }
    let coverage = match (succeeded, partial) {
        (false, _) => ScanCoverage::Failed,
        (true, true) => ScanCoverage::Partial,
        (true, false) => ScanCoverage::Complete,
    };
    ScanResults {
        urls: urls.into_iter().collect(),
        coverage,
        manifests: BTreeMap::new(),
        json_subtitles: BTreeMap::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::file_finder::{ManifestCaptureGap, ManifestInspection};
    use crate::features::video_downloads::HlsPlaylist;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tracing_subscriber::prelude::*;
    use url::Url;

    #[test]
    fn lists_distinct_resources_with_playlist_roles_and_subtitle_metadata() {
        let image = "https://example.test/logo.png";
        let master = "https://example.test/master.m3u8";
        let audio = "https://example.test/rendition";
        let track = "https://example.test/subtitles.m3u8";
        let api_track = "https://cdn.example/portuguese.srt";
        let mut scan = FileScan {
            results: Some(combine([Some(DocumentFiles {
                urls: vec![image.into()],
                partial: false,
            })])),
            ..FileScan::default()
        };
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        capture.set_available(true);
        capture.commit_document();
        let document = capture.document().unwrap();
        for url in [master, audio, track] {
            capture.observe(document, url, "application/vnd.apple.mpegurl");
        }
        capture.observe_json(
            document,
            master,
            br#"[{"url":"https://cdn.example/portuguese.srt","display":"Portuguese"}]"#,
            None,
        );
        scan.sync_manifests(&capture);
        let request = scan
            .reserve_inspections(0)
            .into_iter()
            .find(|request| request.url().as_str() == master)
            .unwrap();
        let playlist = HlsPlaylist::parse(
            Url::parse(master).unwrap(),
            b"#EXTM3U\n\
              #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",DEFAULT=YES,URI=\"rendition\"\n\
              #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",URI=\"subtitles.m3u8\"\n\
              #EXT-X-STREAM-INF:BANDWIDTH=100,AUDIO=\"a\",SUBTITLES=\"s\"\nvideo.m3u8\n",
        )
        .unwrap();
        scan.complete_inspection(request, Some(ManifestInspection::Hls(playlist)));

        let results = scan.distinct_results();
        assert_eq!(results.len(), 5);
        let results = results.collect::<Vec<_>>();

        let displayed = results
            .iter()
            .map(|result| (result.url, result.file_kind))
            .collect::<Vec<_>>();
        assert_eq!(
            displayed,
            [
                (image, FileKind::Image),
                (master, FileKind::Video),
                (audio, FileKind::Audio),
                (api_track, FileKind::Text),
                (track, FileKind::Text),
            ]
        );
        assert!(matches!(
            results[2].kind,
            FileResultKind::Hls(HlsRole::Audio)
        ));
        assert!(matches!(
            results[3].kind,
            FileResultKind::Subtitle(option) if option.name == "Portuguese"
        ));
        assert!(matches!(
            results[4].kind,
            FileResultKind::Subtitle(option) if option.name == "English"
        ));
    }

    #[test]
    fn network_manifest_keeps_the_attributed_origin_after_merge() {
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        capture.set_available(true);
        capture.commit_document();
        let document = capture.document().unwrap();
        let url = "https://cdn.example/manifest";
        let origin = HttpOrigin::parse("https://player.example").unwrap();
        capture.observe_with_origin(document, url, "application/dash+xml", Some(origin.clone()));
        capture.observe(document, url, "application/dash+xml");

        let results = ScanResults::with_manifests(None, &capture).unwrap();

        assert_eq!(results.manifest_origin(url), Some(&origin));
    }

    #[test]
    fn frame_swap_stays_partial_without_logging_on_each_refresh() {
        struct GapEvents(Arc<AtomicUsize>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for GapEvents {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if event.metadata().fields().field("reason").is_some() {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let events = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(GapEvents(Arc::clone(&events)));
        tracing::subscriber::with_default(subscriber, || {
            let mut capture = ManifestCapture::default();
            capture.set_enabled(true);
            capture.set_available(true);
            capture.commit_document();
            capture.mark_incomplete(ManifestCaptureGap::FrameSwap);
            for _ in 0..3 {
                let dom = combine([Some(DocumentFiles {
                    urls: vec!["https://example.test/logo.png".into()],
                    partial: false,
                })]);
                let merged = ScanResults::with_manifests(Some(&dom), &capture).unwrap();

                assert_eq!(merged.coverage, ScanCoverage::Partial);
                assert_eq!(merged.urls, dom.urls);
            }
        });

        assert_eq!(events.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn combines_frames_and_validates_untrusted_urls() {
        let results = combine([
            Some(DocumentFiles {
                urls: vec![
                    "https://frame.test/image.png".into(),
                    "https://host.test/logo.png".into(),
                ],
                partial: false,
            }),
            Some(DocumentFiles {
                urls: vec![
                    "https://HOST.test/logo.png".into(),
                    "data:image/png;base64,AA".into(),
                ],
                partial: false,
            }),
        ]);

        assert_eq!(results.coverage, ScanCoverage::Complete);
        assert_eq!(
            results.urls,
            ["https://frame.test/image.png", "https://host.test/logo.png"]
        );
    }

    #[test]
    fn truncated_success_is_partial_even_with_no_urls() {
        let results = combine([Some(DocumentFiles {
            urls: Vec::new(),
            partial: true,
        })]);

        assert_eq!(results.coverage, ScanCoverage::Partial);
    }
}

//! Validation and aggregation of document candidates.

use std::collections::{BTreeMap, BTreeSet};

use crate::http_url::parse_http_url;
use crate::ports::net::HttpOrigin;

use super::subtitle_json::JsonSubtitle;
use super::{ManifestCapture, ManifestKind};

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
    use crate::features::file_finder::ManifestCaptureGap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tracing_subscriber::prelude::*;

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

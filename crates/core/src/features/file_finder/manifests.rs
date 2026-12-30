//! Bounded collection of network media for one document.

use std::collections::BTreeMap;

use url::Url;

use crate::http_url::parse_http_url;
use crate::ports::net::HttpOrigin;

use super::subtitle_json::{visit_tracks, JsonSubtitle, MAX_SUBTITLE_JSON_BYTES};
use super::ManifestKind;

const MAX_MANIFESTS: usize = 64;
const MAX_URL_BYTES: usize = 4096;
const MAX_JSON_RESPONSES: usize = 128;
const MAX_JSON_SUBTITLES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Manifest {
    pub(super) kind: ManifestKind,
    pub(super) origin: Option<HttpOrigin>,
    from_content_type: bool,
}

fn classify(raw: &str, content_type: &str) -> Option<(Url, Manifest)> {
    let mut url = parse_http_url(raw)?;
    let mime = ManifestKind::from_content_type(content_type);
    let kind = mime.or_else(|| ManifestKind::from_url(&url))?;
    url.set_fragment(None);
    Some((
        url,
        Manifest {
            kind,
            origin: None,
            from_content_type: mime.is_some(),
        },
    ))
}

/// Identifies one document and capture period, including across filter changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureId(u64);

/// Explains why the native observer may have missed manifests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManifestCaptureGap {
    /// The native observer could not start.
    ObserverUnavailable,
    /// The response could not be linked to the current document.
    UnattributedResponse,
    /// The browser moved a frame outside the observed target.
    FrameSwap,
    /// The observer reached its tracked-frame limit.
    FrameLimit,
    /// The observer reached its in-flight request limit.
    RequestLimit,
    /// A browser event exceeded the size limit.
    EventSizeLimit,
    /// A candidate URL exceeded the length limit.
    UrlSizeLimit,
    /// The observer reached its manifest count limit.
    ManifestLimit,
    /// A JSON response body could not be read within the capture limits.
    JsonBodyUnavailable,
    /// The observer reached its JSON response count limit.
    JsonResponseLimit,
    /// The observer reached its JSON subtitle count limit.
    JsonSubtitleLimit,
}

/// Collects validated response candidates from a native browser observer.
#[derive(Default)]
pub struct ManifestCapture {
    pub(super) enabled: bool,
    available: bool,
    committed: bool,
    id: u64,
    pub(super) version: u64,
    pub(super) manifests: BTreeMap<String, Manifest>,
    pub(super) json_subtitles: BTreeMap<String, JsonSubtitle>,
    json_responses: usize,
    gap: Option<ManifestCaptureGap>,
}

impl ManifestCapture {
    /// Pauses or resumes collection without discarding results for the document.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.id = self.id.wrapping_add(1);
            self.changed();
        }
    }

    /// Records whether the platform observer is ready to supply responses.
    pub fn set_available(&mut self, available: bool) {
        if self.available != available {
            self.available = available;
            self.clear();
        }
    }

    /// Starts collection for a newly committed top-level document.
    pub fn commit_document(&mut self) {
        self.committed = true;
        self.clear();
    }

    /// Returns the identity to attach to observations for the current document.
    pub fn document(&self) -> Option<CaptureId> {
        (self.enabled && self.available && self.committed).then_some(CaptureId(self.id))
    }

    /// Returns whether a previously attributed observation is still current.
    pub fn accepts(&self, document: CaptureId) -> bool {
        self.document() == Some(document)
    }

    /// Reserves one bounded JSON response read for the current capture period.
    pub fn begin_json_response(&mut self, document: CaptureId, size: u64) -> bool {
        if !self.accepts(document) {
            return false;
        }
        if size > MAX_SUBTITLE_JSON_BYTES as u64 {
            self.mark_incomplete(ManifestCaptureGap::JsonBodyUnavailable);
            return false;
        }
        if self.json_responses >= MAX_JSON_RESPONSES {
            self.mark_incomplete(ManifestCaptureGap::JsonResponseLimit);
            return false;
        }
        self.json_responses += 1;
        true
    }

    /// Records subtitle tracks in a JSON response attributed to the current document.
    pub fn observe_json(
        &mut self,
        document: CaptureId,
        url: &str,
        body: &[u8],
        origin: Option<HttpOrigin>,
    ) {
        if !self.accepts(document) {
            return;
        }
        if body.len() > MAX_SUBTITLE_JSON_BYTES {
            self.omit_json_body(document);
            return;
        }
        let mut changed = false;
        let mut limited = false;
        visit_tracks(url, body, |option, format| {
            let key = option.url.as_str();
            if self.json_subtitles.contains_key(key) {
                return;
            }
            if self.json_subtitles.len() >= MAX_JSON_SUBTITLES {
                limited = true;
                return;
            }
            self.json_subtitles.insert(
                key.to_owned(),
                JsonSubtitle {
                    option,
                    origin: origin.clone(),
                    format,
                },
            );
            changed = true;
        });
        if changed {
            self.changed();
        }
        if limited {
            self.mark_incomplete(ManifestCaptureGap::JsonSubtitleLimit);
        }
    }

    /// Records a JSON body read failure only if its capture period is still current.
    pub fn omit_json_body(&mut self, document: CaptureId) {
        if self.accepts(document) {
            self.mark_incomplete(ManifestCaptureGap::JsonBodyUnavailable);
        }
    }

    /// Records a manifest response attributed to the active document.
    pub fn observe(&mut self, document: CaptureId, raw: &str, content_type: &str) {
        self.observe_with_origin(document, raw, content_type, None);
    }

    /// Records a manifest and its attributed browser origin.
    pub fn observe_with_origin(
        &mut self,
        document: CaptureId,
        raw: &str,
        content_type: &str,
        origin: Option<HttpOrigin>,
    ) {
        if !self.accepts(document) {
            return;
        }
        if raw.len() > MAX_URL_BYTES {
            self.mark_incomplete(ManifestCaptureGap::UrlSizeLimit);
            return;
        }
        let Some((url, mut manifest)) = classify(raw, content_type) else {
            return;
        };
        if url.as_str().len() > MAX_URL_BYTES {
            self.mark_incomplete(ManifestCaptureGap::UrlSizeLimit);
            return;
        }
        if self.manifests.len() >= MAX_MANIFESTS && !self.manifests.contains_key(url.as_str()) {
            self.mark_incomplete(ManifestCaptureGap::ManifestLimit);
            return;
        }
        let previous = self.manifests.get(url.as_str());
        manifest.origin = origin.or_else(|| previous.and_then(|entry| entry.origin.clone()));
        if let Some(previous) = previous.filter(|entry| entry.from_content_type) {
            if !manifest.from_content_type {
                manifest.kind = previous.kind;
                manifest.from_content_type = true;
            }
        }
        if previous != Some(&manifest) {
            self.manifests.insert(url.into(), manifest);
            self.changed();
        }
    }

    /// Marks incomplete coverage when an observed manifest cannot be attributed.
    pub fn omit_response(&mut self, raw: &str, content_type: &str) {
        if self.document().is_none() {
            return;
        }
        if raw.len() > MAX_URL_BYTES {
            self.mark_incomplete(ManifestCaptureGap::UrlSizeLimit);
        } else if classify(raw, content_type).is_some() {
            self.mark_incomplete(ManifestCaptureGap::UnattributedResponse);
        }
    }

    /// Records the first coverage gap for the current capture period.
    pub fn mark_incomplete(&mut self, reason: ManifestCaptureGap) {
        if self.document().is_some() && self.gap.is_none() {
            self.gap = Some(reason);
            self.changed();
            tracing::debug!(?reason, "file scan network coverage is incomplete");
        }
    }

    pub(super) fn gap(&self) -> Option<ManifestCaptureGap> {
        if self.enabled && !self.available {
            return Some(ManifestCaptureGap::ObserverUnavailable);
        }
        self.gap
    }

    /// Drops retained results and rejects observations from before the clear.
    pub fn clear(&mut self) {
        self.id = self.id.wrapping_add(1);
        self.manifests.clear();
        self.json_subtitles.clear();
        self.json_responses = 0;
        self.gap = None;
        self.changed();
    }

    fn changed(&mut self) {
        self.version = self.version.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture() -> ManifestCapture {
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        capture.set_available(true);
        capture.commit_document();
        capture
    }

    #[test]
    fn ignores_oversized_json_bodies_even_with_a_subtitle_url() {
        let mut capture = capture();
        let document = capture.document().unwrap();
        let mut body = br#"["https://cdn.example/sub.vtt"]"#.to_vec();
        body.resize(MAX_SUBTITLE_JSON_BYTES + 1, b' ');

        capture.observe_json(document, "https://player.example/api", &body, None);

        assert!(capture.json_subtitles.is_empty());
        assert_eq!(capture.gap(), Some(ManifestCaptureGap::JsonBodyUnavailable));
    }

    #[test]
    fn classifies_case_insensitive_paths_and_preserves_signed_queries() {
        let (url, manifest) =
            classify("https://example.test/live.M3U8?sig=abc%2B123#part", "").unwrap();

        assert_eq!(manifest.kind, ManifestKind::Hls);
        assert_eq!(url.as_str(), "https://example.test/live.M3U8?sig=abc%2B123");
        assert_eq!(
            classify("https://example.test/live.MPD", "")
                .unwrap()
                .1
                .kind,
            ManifestKind::Dash
        );
    }

    #[test]
    fn recognizes_manifest_mime_types_on_extensionless_urls() {
        for mime in [
            "Application/Vnd.Apple.Mpegurl; charset=UTF-8",
            "application/x-mpegurl",
            "audio/mpegurl",
            "audio/x-mpegurl",
        ] {
            assert_eq!(
                classify("https://example.test/live", mime).unwrap().1.kind,
                ManifestKind::Hls
            );
        }
        assert_eq!(
            classify("https://example.test/live", "application/dash+xml")
                .unwrap()
                .1
                .kind,
            ManifestKind::Dash
        );
    }

    #[test]
    fn recognizes_hls_url_when_served_as_jpeg() {
        let (_, manifest) = classify("https://example.test/master.m3u8", "image/jpeg").unwrap();

        assert_eq!(manifest.kind, ManifestKind::Hls);
    }

    #[test]
    fn recognized_mime_type_wins_over_conflicting_extension() {
        let mut capture = capture();
        let id = capture.document().unwrap();
        let url = "https://example.test/live.m3u8";
        capture.observe(id, url, "");
        capture.observe(id, url, "application/dash+xml");
        capture.observe(id, url, "application/octet-stream");

        assert_eq!(capture.manifests[url].kind, ManifestKind::Dash);
    }

    #[test]
    fn ignores_non_http_urls_segments_and_query_only_extensions() {
        for raw in [
            "blob:https://example.test/live.m3u8",
            "https://example.test/video.ts",
            "https://example.test/video.m4s",
            "https://example.test/live?name=playlist.m3u8",
            "https://example.test/live.mpd/segment",
        ] {
            assert!(classify(raw, "application/octet-stream").is_none());
        }
    }

    #[test]
    fn deduplicates_fragments_but_keeps_distinct_signed_urls() {
        let mut capture = capture();
        let id = capture.document().unwrap();
        capture.observe(id, "https://example.test/live.mpd?sig=1#first", "");
        capture.observe(id, "https://example.test/live.mpd?sig=1#second", "");
        capture.observe(id, "https://example.test/live.mpd?sig=2", "");

        assert_eq!(capture.manifests.len(), 2);
    }

    #[test]
    fn rejects_responses_from_prior_documents_and_capture_periods() {
        let mut capture = capture();
        let old = capture.document().unwrap();
        capture.commit_document();
        let before_filter = capture.document().unwrap();
        capture.set_enabled(false);
        capture.set_enabled(true);
        let current = capture.document().unwrap();

        capture.observe(old, "https://example.test/old.mpd", "");
        capture.observe(before_filter, "https://example.test/previous.mpd", "");
        capture.observe(current, "https://example.test/current.mpd", "");

        assert_eq!(capture.manifests.len(), 1);
        assert!(capture
            .manifests
            .contains_key("https://example.test/current.mpd"));
    }

    #[test]
    fn bounds_retained_manifest_count_and_url_length() {
        let mut capture = capture();
        let id = capture.document().unwrap();
        let long = format!(
            "https://example.test/live.mpd?sig={}",
            "a".repeat(MAX_URL_BYTES)
        );
        capture.observe(id, &long, "");
        assert_eq!(capture.gap(), Some(ManifestCaptureGap::UrlSizeLimit));
        assert!(capture.manifests.is_empty());

        capture.commit_document();
        let id = capture.document().unwrap();
        for index in 0..=MAX_MANIFESTS {
            capture.observe(id, &format!("https://example.test/{index}.mpd"), "");
        }
        assert_eq!(capture.gap(), Some(ManifestCaptureGap::ManifestLimit));
        assert_eq!(capture.manifests.len(), MAX_MANIFESTS);
    }

    #[test]
    fn keeps_the_first_manifest_gap_until_the_document_changes() {
        let mut capture = capture();
        capture.mark_incomplete(ManifestCaptureGap::FrameSwap);
        capture.omit_response("https://example.test/live.mpd", "");

        assert_eq!(capture.gap(), Some(ManifestCaptureGap::FrameSwap));
        capture.commit_document();
        assert_eq!(capture.gap(), None);
        capture.omit_response("https://example.test/live.mpd", "");
        assert_eq!(
            capture.gap(),
            Some(ManifestCaptureGap::UnattributedResponse)
        );
    }
}

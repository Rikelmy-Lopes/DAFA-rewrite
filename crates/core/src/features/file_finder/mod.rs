//! Headless scan scheduling and validation of candidates from browser documents.

mod file_kind;
mod frame_targets;
mod inspections;
mod manifests;
mod results;
mod subtitle_json;

pub use crate::file_extensions::FileKind;
pub use crate::manifest_format::VideoFormat as ManifestKind;
pub use file_kind::file_kind;
pub use frame_targets::FrameTargets;
pub use inspections::{InspectionRequest, ManifestInspection};
pub use manifests::{CaptureId, ManifestCapture, ManifestCaptureGap};
pub use results::{DocumentFiles, FileResult, FileResultKind, ScanCoverage, ScanResults};
pub use subtitle_json::{is_subtitle_json_mime, MAX_SUBTITLE_JSON_BYTES};

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use inspections::Inspection;
use results::combine;

const SCAN_TIMEOUT: Duration = Duration::from_secs(2);
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);

/// Identifies one dispatch, even after navigation or a filter change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanId(u64);

/// Maximum number of documents requested in one scan, including the main page.
pub const MAX_DOCUMENTS: usize = 16;

enum Reply {
    Pending,
    Missing,
    Found(DocumentFiles),
}

enum Phase {
    Queued(ScanId),
    Running {
        id: ScanId,
        deadline: Instant,
        replies: Vec<Reply>,
    },
}

/// Owns the lifecycle and last result for the current page and filters.
#[derive(Default)]
pub struct FileScan {
    sequence: u64,
    phase: Option<Phase>,
    scheduled: Option<Instant>,
    results: Option<ScanResults>,
    merged: Option<ScanResults>,
    capture_version: Option<u64>,
    inspections: BTreeMap<String, Inspection>,
    inspection_sequence: u64,
}

impl FileScan {
    /// Invalidates outstanding work and clears the previous document's results.
    pub fn reset(&mut self) {
        self.phase = None;
        self.scheduled = None;
        self.set_results(None);
        self.inspections.clear();
    }

    /// Makes a scan due as soon as the adapter can dispatch it.
    pub fn refresh(&mut self, now: Instant) {
        self.scheduled = Some(now);
    }

    /// Requests a fresh result when reopening after a failure or before the first scan.
    pub fn reopen(&mut self, now: Instant) {
        if self.phase.is_none()
            && self
                .results
                .as_ref()
                .is_none_or(|result| result.coverage == ScanCoverage::Failed)
        {
            self.set_results(None);
            self.refresh(now);
        }
    }

    /// Discards a frame result when its document changes before publication.
    pub fn invalidate_reply(&mut self, id: ScanId, slot: usize) {
        if let Some(Phase::Running {
            id: running,
            replies,
            ..
        }) = &mut self.phase
        {
            if *running == id {
                if let Some(entry) = replies
                    .get_mut(slot)
                    .filter(|entry| !matches!(entry, Reply::Missing))
                {
                    tracing::debug!(
                        ?id,
                        slot,
                        "file scan frame changed before results were published"
                    );
                    *entry = Reply::Missing;
                }
            }
        }
    }

    /// Reserves a dispatch without starting its timeout.
    pub fn next(&mut self, now: Instant) -> Option<ScanId> {
        if self.phase.is_some() || self.scheduled? > now {
            return None;
        }
        self.scheduled = None;
        self.sequence = self.sequence.wrapping_add(1);
        let id = ScanId(self.sequence);
        self.phase = Some(Phase::Queued(id));
        Some(id)
    }

    /// Starts the timeout after the adapter accepts the scan and declares its reply slots.
    pub fn accepted(&mut self, id: ScanId, documents: usize, now: Instant) {
        if !matches!(self.phase, Some(Phase::Queued(waiting)) if waiting == id) {
            return;
        }
        if !(1..=MAX_DOCUMENTS).contains(&documents) {
            self.dispatch_failed(id);
            return;
        }
        self.phase = Some(Phase::Running {
            id,
            deadline: now + SCAN_TIMEOUT,
            replies: (0..documents).map(|_| Reply::Pending).collect(),
        });
    }

    /// Requeues a dispatch while the adapter is still finishing an older scan.
    pub fn dispatch_deferred(&mut self, id: ScanId, now: Instant) {
        if matches!(self.phase, Some(Phase::Queued(waiting)) if waiting == id) {
            self.phase = None;
            self.scheduled.get_or_insert(now);
        }
    }

    /// Reports rejection by the adapter immediately.
    pub fn dispatch_failed(&mut self, id: ScanId) {
        if matches!(self.phase, Some(Phase::Queued(waiting)) if waiting == id) {
            self.phase = None;
            self.set_results(Some(combine(std::iter::empty())));
        }
    }

    /// Records one verified reply before its deadline; `None` means that document failed.
    pub fn reply(
        &mut self,
        id: ScanId,
        slot: usize,
        received: Instant,
        files: Option<DocumentFiles>,
    ) {
        if let Some(Phase::Running {
            id: running,
            deadline,
            replies,
        }) = &mut self.phase
        {
            if *running == id && received < *deadline {
                if let Some(entry @ Reply::Pending) = replies.get_mut(slot) {
                    if files.is_none() {
                        tracing::debug!(?id, slot, "file scan frame returned no usable reply");
                    }
                    *entry = files.map_or(Reply::Missing, Reply::Found);
                }
            }
        }
    }

    /// Publishes completed or expired results and schedules sampling of later DOM changes.
    pub fn advance(&mut self, now: Instant) {
        let Some(Phase::Running {
            id,
            deadline,
            replies,
        }) = &self.phase
        else {
            return;
        };
        let pending = replies
            .iter()
            .filter(|reply| matches!(reply, Reply::Pending))
            .count();
        if now < *deadline && pending > 0 {
            return;
        }
        if pending > 0 {
            tracing::debug!(
                ?id,
                pending,
                "file scan timed out waiting for frame replies"
            );
        }
        if let Some(Phase::Running { replies, .. }) = self.phase.take() {
            let results = combine(replies.into_iter().map(|reply| match reply {
                Reply::Found(files) => Some(files),
                Reply::Missing | Reply::Pending => None,
            }));
            if self.scheduled.is_none() && results.coverage != ScanCoverage::Failed {
                self.scheduled = Some(now + REFRESH_INTERVAL);
            }
            self.set_results(Some(results));
        }
    }

    /// Publishes network media updates without scheduling another DOM scan.
    pub fn sync_manifests(&mut self, capture: &ManifestCapture) {
        if self.capture_version != Some(capture.version) {
            self.capture_version = Some(capture.version);
            self.merged = ScanResults::with_manifests(self.results.as_ref(), capture);
        }
    }

    fn set_results(&mut self, results: Option<ScanResults>) {
        self.results = results;
        self.merged = None;
        self.capture_version = None;
    }

    /// Returns whether the dispatch can still receive replies.
    pub fn awaiting(&self, id: ScanId) -> bool {
        matches!(self.phase, Some(Phase::Running { id: running, .. }) if running == id)
    }

    /// Returns the latest completed result.
    pub fn results(&self) -> Option<&ScanResults> {
        self.merged.as_ref().or(self.results.as_ref())
    }

    /// Reports initial or retried work without showing a spinner during background refreshes.
    pub fn in_progress(&self) -> bool {
        self.results().is_none() && (self.phase.is_some() || self.scheduled.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(scan: &mut FileScan, now: Instant, documents: usize) -> ScanId {
        scan.refresh(now);
        let id = scan.next(now).unwrap();
        scan.accepted(id, documents, now);
        id
    }

    fn files(url: &str) -> Option<DocumentFiles> {
        Some(DocumentFiles {
            urls: vec![url.into()],
            partial: false,
        })
    }

    fn capture() -> ManifestCapture {
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        capture.set_available(true);
        capture.commit_document();
        capture
    }

    #[test]
    fn playback_updates_a_completed_scan_without_dispatching_again() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let mut capture = capture();
        let id = start(&mut scan, now, 1);
        scan.reply(id, 0, now, files("https://example.test/logo.png"));
        scan.advance(now);
        scan.sync_manifests(&capture);
        assert_eq!(scan.results().unwrap().urls.len(), 1);

        capture.observe(
            capture.document().unwrap(),
            "https://example.test/live",
            "application/dash+xml",
        );
        scan.sync_manifests(&capture);

        let results = scan.results().unwrap();
        assert_eq!(results.urls.len(), 2);
        assert_eq!(
            results.manifest_kind("https://example.test/live"),
            Some(ManifestKind::Dash)
        );
        assert_eq!(scan.next(now), None);
    }

    #[test]
    fn response_format_wins_when_a_direct_link_duplicates_a_network_result() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let mut capture = capture();
        let id = start(&mut scan, now, 1);
        scan.reply(
            id,
            0,
            now,
            files("https://example.test/live.m3u8?sig=1#start"),
        );
        scan.advance(now);
        scan.sync_manifests(&capture);
        let url = "https://example.test/live.m3u8?sig=1";
        assert_eq!(
            scan.results().unwrap().manifest_kind(url),
            Some(ManifestKind::Hls)
        );

        capture.observe(capture.document().unwrap(), url, "application/dash+xml");
        scan.sync_manifests(&capture);

        let results = scan.results().unwrap();
        assert_eq!(results.urls, [url]);
        assert_eq!(results.manifest_kind(url), Some(ManifestKind::Dash));
    }

    #[test]
    fn keeps_network_results_when_dom_scan_fails() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let mut capture = capture();
        capture.observe(
            capture.document().unwrap(),
            "https://example.test/live.mpd",
            "",
        );
        let id = start(&mut scan, now, 1);
        scan.reply(id, 0, now, None);
        scan.advance(now);
        scan.sync_manifests(&capture);

        let results = scan.results().unwrap();
        assert_eq!(results.coverage, ScanCoverage::Partial);
        assert_eq!(results.urls, ["https://example.test/live.mpd"]);
    }

    #[test]
    fn videos_filter_hides_captured_media_until_reenabled() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let url = "https://example.test/live.mpd";
        let subtitle = "https://example.test/sub.vtt";
        let document = capture.document().unwrap();
        capture.observe(document, url, "");
        capture.observe_json(
            document,
            "https://example.test/api",
            br#"["https://example.test/sub.vtt"]"#,
            None,
        );
        scan.sync_manifests(&capture);
        assert_eq!(scan.results().unwrap().urls, [url]);
        assert!(scan.subtitle_results().contains_key(subtitle));

        capture.set_enabled(false);
        scan.sync_manifests(&capture);
        assert!(scan.results().is_none());
        assert!(scan.subtitle_results().is_empty());
        capture.set_enabled(true);
        scan.sync_manifests(&capture);
        assert_eq!(scan.results().unwrap().urls, [url]);
        assert!(scan.subtitle_results().contains_key(subtitle));
    }

    #[test]
    fn navigation_removes_published_manifests() {
        let mut scan = FileScan::default();
        let mut capture = capture();
        let url = "https://example.test/live.mpd";
        capture.observe(capture.document().unwrap(), url, "");
        scan.sync_manifests(&capture);
        assert_eq!(scan.results().unwrap().urls, [url]);

        capture.commit_document();
        scan.reset();
        scan.sync_manifests(&capture);
        assert!(scan.results().is_none());
    }

    #[test]
    fn clearing_results_discards_pending_work_and_accepts_fresh_network_media() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let mut capture = capture();
        let document = capture.document().unwrap();
        let old = "https://example.test/old.mpd";
        capture.observe(document, old, "");
        capture.observe_json(
            document,
            "https://example.test/api",
            br#"["https://example.test/sub.vtt"]"#,
            None,
        );
        let id = start(&mut scan, now, 1);
        scan.sync_manifests(&capture);

        scan.reset();
        capture.clear();
        scan.reply(id, 0, now, files("https://example.test/stale.png"));
        capture.observe(document, old, "");
        scan.advance(now);
        scan.sync_manifests(&capture);

        assert!(scan.results().is_none());
        assert!(scan.subtitle_results().is_empty());
        assert!(scan.next(now + REFRESH_INTERVAL).is_none());

        let fresh = "https://example.test/fresh.mpd";
        capture.observe(capture.document().unwrap(), fresh, "");
        scan.sync_manifests(&capture);
        assert_eq!(scan.results().unwrap().urls, [fresh]);
    }

    #[test]
    fn reports_dom_results_as_partial_when_capture_is_unavailable() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let mut capture = ManifestCapture::default();
        capture.set_enabled(true);
        let id = start(&mut scan, now, 1);
        scan.reply(id, 0, now, files("https://example.test/live.m3u8"));
        scan.advance(now);
        scan.sync_manifests(&capture);

        let results = scan.results().unwrap();
        assert_eq!(results.coverage, ScanCoverage::Partial);
        assert_eq!(
            results.manifest_kind(&results.urls[0]),
            Some(ManifestKind::Hls)
        );
    }

    #[test]
    fn queued_dispatch_does_not_consume_timeout() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        scan.refresh(now);
        let id = scan.next(now).unwrap();
        let accepted = now + 2 * SCAN_TIMEOUT;
        scan.advance(accepted);
        scan.accepted(id, 1, accepted);
        scan.reply(id, 0, accepted, files("https://example.test/a.png"));
        scan.advance(accepted);

        assert_eq!(scan.results().unwrap().coverage, ScanCoverage::Complete);
    }

    #[test]
    fn navigation_discards_stale_replies_and_unexpected_slots() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let stale = start(&mut scan, now, 1);
        scan.reset();
        let current = start(&mut scan, now, 1);

        scan.reply(stale, 0, now, files("https://old.test/a.png"));
        scan.reply(current, 1, now, files("https://unexpected.test/a.png"));
        scan.reply(current, 0, now, files("https://current.test/a.png"));
        scan.reply(current, 0, now, files("https://duplicate.test/a.png"));
        scan.advance(now);

        assert_eq!(scan.results().unwrap().urls, ["https://current.test/a.png"]);
    }

    #[test]
    fn timeout_keeps_timely_frames_and_ignores_late_ones() {
        let now = Instant::now();
        let expires = now + SCAN_TIMEOUT;
        let mut scan = FileScan::default();
        let id = start(&mut scan, now, 2);

        scan.reply(id, 1, expires, files("https://late.test/a.png"));
        scan.reply(id, 0, now, files("https://current.test/a.png"));
        scan.advance(expires);

        let results = scan.results().unwrap();
        assert_eq!(results.coverage, ScanCoverage::Partial);
        assert_eq!(results.urls, ["https://current.test/a.png"]);
    }

    #[test]
    fn frame_navigation_invalidates_even_a_reply_already_received() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let id = start(&mut scan, now, 2);

        scan.reply(id, 1, now, files("https://old-frame.test/a.png"));
        scan.invalidate_reply(id, 1);
        scan.reply(id, 0, now, files("https://main.test/a.png"));
        scan.advance(now);

        let results = scan.results().unwrap();
        assert_eq!(results.coverage, ScanCoverage::Partial);
        assert_eq!(results.urls, ["https://main.test/a.png"]);
    }

    #[test]
    fn successful_scans_schedule_one_later_snapshot() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let first = start(&mut scan, now, 2);
        scan.reply(first, 1, now, files("https://example.test/a.png"));
        scan.reply(first, 0, now, files("https://example.test/a.png"));
        scan.advance(now);

        assert_eq!(scan.results().unwrap().urls, ["https://example.test/a.png"]);
        assert!(scan.next(now).is_none());
        let refresh = now + REFRESH_INTERVAL;
        assert_ne!(scan.next(refresh).unwrap(), first);
        assert!(scan.next(refresh).is_none());
    }

    #[test]
    fn a_scan_with_no_successful_replies_fails_immediately() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let id = start(&mut scan, now, 1);

        scan.reply(id, 0, now, None);
        scan.advance(now);

        assert_eq!(scan.results().unwrap().coverage, ScanCoverage::Failed);
    }

    #[test]
    fn reopening_retries_a_rejected_dispatch_without_waiting_for_timeout() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        scan.refresh(now);
        let rejected = scan.next(now).unwrap();

        scan.dispatch_failed(rejected);
        assert_eq!(scan.results().unwrap().coverage, ScanCoverage::Failed);
        scan.reopen(now);

        assert_ne!(scan.next(now).unwrap(), rejected);
    }

    #[test]
    fn filter_change_retries_when_the_previous_scan_keeps_the_adapter_busy() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let old = start(&mut scan, now, 1);
        scan.reset();
        scan.refresh(now);
        let deferred = scan.next(now).unwrap();

        scan.dispatch_deferred(deferred, now);
        assert!(scan.in_progress());
        let retry = scan.next(now).unwrap();
        scan.accepted(retry, 1, now);
        scan.reply(old, 0, now, files("https://example.test/old.png"));
        scan.reply(retry, 0, now, files("https://example.test/new.zip"));
        scan.advance(now);

        assert_eq!(
            scan.results().unwrap().urls,
            ["https://example.test/new.zip"]
        );
    }

    #[test]
    fn reopening_retries_a_scan_that_timed_out_without_results() {
        let now = Instant::now();
        let mut scan = FileScan::default();
        let expired = start(&mut scan, now, 1);
        let expires = now + SCAN_TIMEOUT;

        scan.advance(expires);
        scan.reopen(expires);

        assert_ne!(scan.next(expires).unwrap(), expired);
    }
}

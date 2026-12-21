//! File finder feature: detects file URLs and combines replies from browser documents.

use std::collections::{BTreeSet, HashMap};

use serde::Deserialize;

use crate::features::downloads::url::parse_source;

/// JavaScript that defines the `fileFinder` DOM detector for browser adapters.
pub const FILE_FINDER_SCRIPT: &str = include_str!("file_finder.js");

/// A message from the injected file finder script.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScanMessage {
    /// A document loaded or its file candidates changed.
    Dirty {
        /// Document level, where the main page is level one.
        depth: u32,
    },
    /// The main document enumerated the frames to scan.
    Plan {
        /// Scan that requested enumeration.
        scan: u32,
        /// Number of expected replies, including the main document.
        frames: u32,
        /// Whether frame enumeration was incomplete.
        partial: bool,
    },
    /// A document finished its scan.
    Frame {
        /// Scan that requested these results.
        scan: u32,
        /// Index assigned during enumeration; zero is the main document.
        frame: u32,
        /// Candidate URLs, or `None` if collection failed.
        urls: Option<Vec<String>>,
    },
}

/// Coverage of a finished scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanCoverage {
    /// All requested documents replied successfully.
    Complete,
    /// At least one document replied successfully, with missing coverage.
    Partial,
    /// No document could be scanned.
    Failed,
}

/// Deduplicated results and coverage for one scan.
#[derive(Debug)]
pub struct ScanResults {
    /// Absolute download URLs, sorted for stable display.
    pub urls: Vec<String>,
    /// How much of the requested frame tree was scanned.
    pub coverage: ScanCoverage,
}

/// Accumulates replies for one scan until complete or timed out.
pub struct FileScan {
    id: u32,
    plan: Option<(u32, bool)>,
    replies: HashMap<u32, Option<Vec<String>>>,
}

impl FileScan {
    /// Starts an empty scan with the given ID.
    pub fn new(id: u32) -> Self {
        Self {
            id,
            plan: None,
            replies: HashMap::new(),
        }
    }

    /// Records a matching reply and reports whether all expected frames have replied.
    pub fn receive(&mut self, message: ScanMessage) -> bool {
        match message {
            ScanMessage::Plan {
                scan,
                frames,
                partial,
            } if scan == self.id && frames > 0 && self.plan.is_none() => {
                self.replies.retain(|index, _| *index < frames);
                self.plan = Some((frames, partial));
            }
            ScanMessage::Frame { scan, frame, urls }
                if scan == self.id && self.plan.map_or(true, |(count, _)| frame < count) =>
            {
                self.replies.entry(frame).or_insert(urls);
            }
            _ => return false,
        }
        self.all_replied()
    }

    /// Builds results from the replies that arrived.
    pub fn finish(self) -> ScanResults {
        let all_succeeded = self.all_replied()
            && self.plan.is_some_and(|(_, partial)| !partial)
            && self.replies.values().all(Option::is_some);
        let mut successful = self.replies.into_values().flatten().peekable();
        let coverage = if all_succeeded {
            ScanCoverage::Complete
        } else if successful.peek().is_some() {
            ScanCoverage::Partial
        } else {
            ScanCoverage::Failed
        };
        let urls: BTreeSet<_> = successful
            .flatten()
            .filter_map(|raw| parse_source(&raw).ok())
            .map(String::from)
            .collect();
        ScanResults {
            urls: urls.into_iter().collect(),
            coverage,
        }
    }

    fn all_replied(&self) -> bool {
        self.plan
            .is_some_and(|(frames, _)| self.replies.len() == frames as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combines_out_of_order_frames_and_deduplicates_download_urls() {
        let mut scan = FileScan::new(1);
        assert!(!scan.receive(ScanMessage::Frame {
            scan: 1,
            frame: 1,
            urls: Some(vec![
                "https://frame.test/image.png".into(),
                "https://host.test/logo.png".into(),
            ]),
        }));
        assert!(!scan.receive(plan(2)));
        assert!(scan.receive(ScanMessage::Frame {
            scan: 1,
            frame: 0,
            urls: Some(vec![
                "https://HOST.test/logo.png".into(),
                "data:image/png;base64,AA".into(),
            ]),
        }));

        let results = scan.finish();
        assert_eq!(results.coverage, ScanCoverage::Complete);
        assert_eq!(
            results.urls,
            ["https://frame.test/image.png", "https://host.test/logo.png"]
        );
    }

    #[test]
    fn missing_frames_give_partial_results_even_if_stale_replies_arrive() {
        let mut scan = FileScan::new(1);
        scan.receive(plan(2));
        scan.receive(ScanMessage::Frame {
            scan: 1,
            frame: 0,
            urls: Some(vec!["https://host.test/logo.png".into()]),
        });
        assert!(!scan.receive(ScanMessage::Frame {
            scan: 0,
            frame: 1,
            urls: Some(vec!["https://stale.test/image.png".into()]),
        }));

        let results = scan.finish();
        assert_eq!(results.coverage, ScanCoverage::Partial);
        assert_eq!(results.urls, ["https://host.test/logo.png"]);
    }

    #[test]
    fn a_scan_with_no_successful_replies_fails() {
        let mut scan = FileScan::new(1);
        scan.receive(plan(1));
        assert!(scan.receive(ScanMessage::Frame {
            scan: 1,
            frame: 0,
            urls: None,
        }));

        assert_eq!(scan.finish().coverage, ScanCoverage::Failed);
    }

    fn plan(frames: u32) -> ScanMessage {
        ScanMessage::Plan {
            scan: 1,
            frames,
            partial: false,
        }
    }
}

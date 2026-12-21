//! Validation and aggregation of document candidates.

use std::collections::BTreeSet;

use crate::features::downloads::url::parse_source;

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
    /// All requested documents were scanned without truncation.
    Complete,
    /// At least one document was scanned, with missing coverage.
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
                .into_iter()
                .filter_map(|raw| parse_source(&raw).ok())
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

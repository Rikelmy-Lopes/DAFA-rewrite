//! Browser capture model.

use time::OffsetDateTime;

/// One link captured from the embedded webview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedLink {
    /// Captured URL.
    pub url: String,
    /// Page title supplied by the webview, when available.
    pub title: Option<String>,
}

impl CapturedLink {
    /// Creates a captured link.
    ///
    /// The service stamps the capture time in `LinkCaptured` when it accepts
    /// the link.
    #[must_use]
    pub fn new(url: impl Into<String>, title: Option<String>) -> Self {
        Self {
            url: url.into(),
            title,
        }
    }

    /// Returns the URL text.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// Captured link together with the time the service accepted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedLink {
    /// Captured link value.
    pub link: CapturedLink,
    /// Time the service accepted the link.
    pub captured_at: OffsetDateTime,
}

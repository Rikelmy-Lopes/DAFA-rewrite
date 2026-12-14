//! Events published by the browser feature.

use std::any::Any;

use time::OffsetDateTime;

use crate::dispatch::Event;

/// Event `LinkCaptured`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCaptured {
    /// Captured URL.
    pub url: String,
    /// Page title supplied by the webview, when available.
    pub title: Option<String>,
    /// Time the service accepted the link.
    pub captured_at: OffsetDateTime,
}

impl Event for LinkCaptured {
    fn name(&self) -> &'static str {
        "LinkCaptured"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Event `LinkRejected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkRejected {
    /// Rejected URL text.
    pub url: String,
    /// Catalog key that describes the rejection.
    pub message_key: String,
}

impl Event for LinkRejected {
    fn name(&self) -> &'static str {
        "LinkRejected"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_report_stable_names() {
        let captured = LinkCaptured {
            url: "https://example.test/file.bin".to_owned(),
            title: Some("Example".to_owned()),
            captured_at: OffsetDateTime::from_unix_timestamp(1_000).expect("time"),
        };
        let rejected = LinkRejected {
            url: "ftp://example.test/file.bin".to_owned(),
            message_key: "errors.browser.unsupported_scheme".to_owned(),
        };

        assert_eq!(captured.name(), "LinkCaptured");
        assert_eq!(rejected.name(), "LinkRejected");
    }
}

//! Commands owned by the browser feature.

use std::any::Any;

use crate::dispatch::{Command, CommandId};

/// Captures a link from the embedded webview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureLink {
    /// Captured URL.
    pub url: String,
    /// Page title supplied by the webview, when available.
    pub title: Option<String>,
}

impl CaptureLink {
    /// Stable command identifier.
    pub const ID: CommandId = CommandId::new("browser.capture_link");
}

impl Command for CaptureLink {
    fn id(&self) -> CommandId {
        Self::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_id_is_stable() {
        let command = CaptureLink {
            url: "https://example.test/file.bin".to_owned(),
            title: None,
        };

        assert_eq!(command.id(), CaptureLink::ID);
        assert_eq!(CaptureLink::ID.as_str(), "browser.capture_link");
    }
}

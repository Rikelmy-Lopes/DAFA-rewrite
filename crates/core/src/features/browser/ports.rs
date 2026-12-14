//! Ports owned by the browser feature.

use crate::dispatch::BoxFuture;
use crate::features::browser::model::CapturedLink;
use crate::features::downloads::error::DownloadError;

/// Receives messages pushed by the embedded webview.
pub trait BrowserBridge: Send + Sync {
    /// Drains the captured links that arrived since the last call.
    fn drain(&self) -> Vec<CapturedLink>;
}

/// Sends a validated link to the downloads feature.
pub trait DownloadSink: Send + Sync {
    /// Enqueues a download for the link.
    fn enqueue<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), DownloadError>>;
}

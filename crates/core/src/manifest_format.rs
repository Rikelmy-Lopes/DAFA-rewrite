//! Shared HLS and DASH manifest classification.

use serde::{Deserialize, Serialize};
use url::Url;

/// Supported manifest formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoFormat {
    /// HTTP Live Streaming.
    Hls,
    /// Dynamic Adaptive Streaming over HTTP.
    Dash,
}

impl VideoFormat {
    /// Identifies a manifest by the extension of its URL path.
    #[must_use]
    pub fn from_url(url: &Url) -> Option<Self> {
        let (_, extension) = url.path().rsplit_once('.')?;
        if extension.eq_ignore_ascii_case("m3u8") {
            Some(Self::Hls)
        } else if extension.eq_ignore_ascii_case("mpd") {
            Some(Self::Dash)
        } else {
            None
        }
    }

    /// Identifies a manifest by its HTTP media type.
    #[must_use]
    pub fn from_content_type(content_type: &str) -> Option<Self> {
        let media_type = content_type.split(';').next()?.trim();
        if media_type.eq_ignore_ascii_case("application/dash+xml") {
            return Some(Self::Dash);
        }
        [
            "application/vnd.apple.mpegurl",
            "application/x-mpegurl",
            "audio/mpegurl",
            "audio/x-mpegurl",
        ]
        .iter()
        .any(|hls| media_type.eq_ignore_ascii_case(hls))
        .then_some(Self::Hls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_type_identifies_extensionless_manifests() {
        assert_eq!(
            VideoFormat::from_content_type("application/vnd.apple.mpegurl; charset=utf-8"),
            Some(VideoFormat::Hls)
        );
        assert_eq!(
            VideoFormat::from_content_type("application/dash+xml"),
            Some(VideoFormat::Dash)
        );
        assert_eq!(VideoFormat::from_content_type("video/mp4"), None);
    }
}

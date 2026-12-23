//! Native on-demand HLS and DASH downloads.

mod dash;
mod engine;
mod hls;
mod hls_inspection;
mod keys;
mod manifest;
mod mux;
mod staging;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::logging::redact_url;
use crate::ports::net::{ByteRange, HttpError, HttpOrigin};

pub use engine::{VideoEngine, VideoProgress, VideoRequest};
pub use hls_inspection::{HlsPlaylist, HlsRole};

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

/// Video source and the resolution selected in the dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoSource {
    /// Manifest format.
    pub format: VideoFormat,
    /// Selected vertical resolution, or no declared resolution.
    pub resolution: Option<u32>,
    /// Browser origin observed by File Finder, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<HttpOrigin>,
    /// Exact child playlist required when downloading a matched HLS variant with audio.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_variant: Option<Url>,
    /// Whether the selected source contains only an audio track.
    #[serde(default)]
    pub audio_only: bool,
}

impl VideoSource {
    /// Returns the extension matching the output container's content.
    #[must_use]
    pub const fn file_extension(&self) -> &'static str {
        if self.audio_only {
            "m4a"
        } else {
            "mp4"
        }
    }
}

/// A selectable video variant and its manifest-derived size estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoOption {
    /// Vertical resolution, if declared by the manifest.
    pub resolution: Option<u32>,
    /// Estimated output size in bytes, when the manifest provides enough data.
    pub estimated_bytes: Option<u64>,
    /// Media duration, when the manifest provides enough data.
    pub duration: Option<std::time::Duration>,
}

/// Returns whether a URL path has a recognized video file or manifest extension.
#[must_use]
pub fn is_video_url(url: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "3g2", "3gp", "asf", "avi", "divx", "f4v", "flv", "m2ts", "m3u8", "m4v", "mkv", "mov",
        "mp4", "mpd", "mpeg", "mpg", "mts", "ogv", "rm", "rmvb", "ts", "vob", "webm", "wmv",
    ];
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some((_, extension)) = url.path().rsplit_once('.') else {
        return false;
    };
    EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

/// Why the video could not be prepared or transferred.
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    /// HTTP request failed.
    #[error("could not read {resource} at {endpoint}")]
    Http {
        /// Kind of resource requested.
        resource: &'static str,
        /// URL with query, fragment and credentials removed.
        endpoint: String,
        /// HTTP failure reported by the adapter.
        #[source]
        source: HttpError,
    },
    /// Response metadata did not match the requested media.
    #[error("invalid media response at {endpoint}: {detail}")]
    InvalidResponse {
        /// URL with query, fragment and credentials removed.
        endpoint: String,
        /// Why the response was rejected.
        detail: String,
    },
    /// Manifest or segment was malformed.
    #[error("invalid video manifest or segment")]
    Invalid,
    /// The input uses an unsupported format or feature.
    #[error("unsupported video format")]
    Unsupported,
    /// The server did not provide an accessible HLS key.
    #[error("could not read HLS key at {endpoint}: {source}")]
    KeyAccess {
        /// Redacted key endpoint.
        endpoint: String,
        /// HTTP failure reported by the adapter.
        #[source]
        source: HttpError,
    },
    /// A previously selected resolution is no longer offered.
    #[error("selected video resolution is unavailable")]
    ResolutionUnavailable,
    /// Staged files or the output could not be accessed.
    #[error("video storage: {0}")]
    Storage(#[from] std::io::Error),
    /// The tracks could not be written to MP4.
    #[error("could not assemble MP4")]
    Mux(#[source] hls_transmux::Error),
    /// The encrypted tracks could not be decrypted or assembled.
    #[error("could not assemble encrypted HLS")]
    KeyedMux(#[source] Box<hls_transmux::KeyedSessionError>),
    /// The MP4 writer reported an unsupported input.
    #[error("could not assemble MP4")]
    UnsupportedMux(#[source] hls_transmux::Error),
    /// The worker stopped after a pause or cancel request.
    #[error("video transfer cancelled")]
    Cancelled,
}

impl VideoError {
    fn http(resource: &'static str, url: &Url, source: HttpError) -> Self {
        Self::Http {
            resource,
            endpoint: redact_url(url),
            source,
        }
    }

    fn invalid_response(url: &Url, detail: String) -> Self {
        Self::InvalidResponse {
            endpoint: redact_url(url),
            detail,
        }
    }

    /// Returns the translation key for the failure.
    #[must_use]
    pub const fn message_key(&self) -> &'static str {
        match self {
            Self::Http { .. } => "errors.download.transfer",
            Self::KeyAccess { .. } => "errors.video.key_access",
            Self::Invalid | Self::InvalidResponse { .. } => "errors.video.invalid",
            Self::Unsupported | Self::UnsupportedMux(_) => "errors.video.unsupported",
            Self::ResolutionUnavailable => "errors.video.resolution_unavailable",
            Self::Storage(_) => "errors.download.storage",
            Self::Mux(_) | Self::KeyedMux(_) => "errors.video.mux",
            Self::Cancelled => "errors.download.cancelled",
        }
    }
}

const MAX_SEGMENTS: usize = 100_000;
const MAX_MEDIA_URL_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Resource {
    url: Url,
    range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MediaSegment {
    resource: Resource,
    duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<SegmentKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SegmentKey {
    url: Url,
    iv: [u8; 16],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Track {
    init: Option<Resource>,
    segments: Vec<MediaSegment>,
}

impl Track {
    fn resources(&self) -> impl Iterator<Item = &Resource> {
        self.init
            .iter()
            .chain(self.segments.iter().map(|segment| &segment.resource))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Plan {
    resolution: Option<u32>,
    video: Track,
    audio: Option<Track>,
}

#[derive(Default)]
struct Discovery {
    options: Vec<VideoOption>,
    selected: Option<Plan>,
}

impl Discovery {
    fn has_resolution(&self, resolution: Option<u32>) -> bool {
        self.options
            .iter()
            .any(|option| option.resolution == resolution)
    }
}

/// Converts a declared bitrate and media duration to an estimated byte count.
fn estimated_bytes(bits_per_second: u64, duration: f64) -> Option<u64> {
    if bits_per_second == 0 || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let bits = bits_per_second as f64 * duration;
    if !bits.is_finite() || bits <= 0.0 || bits > u64::MAX as f64 * 8.0 {
        return None;
    }
    Some((bits / 8.0).ceil() as u64)
}

/// Sums segment durations for one track.
fn track_duration(track: &Track) -> f64 {
    track.segments.iter().map(|segment| segment.duration).sum()
}

/// Converts positive finite seconds to a media duration.
fn video_duration(seconds: f64) -> Option<std::time::Duration> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    std::time::Duration::try_from_secs_f64(seconds).ok()
}

/// Uses the longest track duration as the plan's presentation duration.
fn plan_duration(plan: &Plan) -> Option<std::time::Duration> {
    let seconds = track_duration(&plan.video).max(plan.audio.as_ref().map_or(0.0, track_duration));
    video_duration(seconds)
}

/// Sums exact byte ranges when every resource in the track declares one.
fn ranged_bytes(track: &Track) -> Option<u64> {
    let init = track
        .init
        .as_ref()
        .and_then(|resource| resource.range)
        .map_or(0, |range| range.len());
    track.segments.iter().try_fold(init, |total, segment| {
        total.checked_add(segment.resource.range?.len())
    })
}

fn join(base: &Url, path: &str) -> Result<Url, VideoError> {
    if path.len() > MAX_MEDIA_URL_BYTES {
        return Err(VideoError::Unsupported);
    }
    let url = base.join(path).map_err(|_| VideoError::Invalid)?;
    if url.as_str().len() > MAX_MEDIA_URL_BYTES {
        return Err(VideoError::Unsupported);
    }
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(VideoError::Invalid);
    }
    Ok(url)
}

fn supported_codecs(codecs: &str) -> bool {
    codecs.split(',').all(|codec| {
        let codec = codec.trim().split('.').next().unwrap_or_default();
        matches!(codec, "avc1" | "avc3" | "hvc1" | "hev1" | "mp4a")
    })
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

    #[test]
    fn recognizes_video_file_and_manifest_urls() {
        assert!(is_video_url("https://example.test/movie.mp4?token=secret"));
        assert!(is_video_url("https://example.test/stream.M3U8"));
        assert!(!is_video_url("https://example.test/archive.zip"));
        assert!(!is_video_url("not a url"));
    }
}

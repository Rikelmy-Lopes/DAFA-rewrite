//! Native on-demand HLS and DASH downloads.

mod dash;
mod engine;
mod hls;
mod hls_inspection;
mod keys;
mod manifest;
mod mux;
mod ports;
mod staging;
mod subtitles;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::file_extensions::{extension_kind, FileKind};
use crate::logging::redact_url;
use crate::ports::net::{ByteRange, HttpError, HttpOrigin};

pub use crate::manifest_format::VideoFormat;
pub use engine::{VideoEngine, VideoProgress, VideoRequest};
pub use hls_inspection::{HlsPlaylist, HlsRole};
pub use ports::{ManifestInspector, ResourceWriter, VideoFuture, VideoStaging, VideoTransfer};
pub use staging::FsVideoStaging;
pub use subtitles::{SubtitleOption, SUBTITLE_EXTENSION};

/// Output container extensions supported for video downloads.
pub const OUTPUT_EXTENSIONS: [&str; 2] = ["mp4", "m4a"];

/// The kind of file a media source produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SavedOutputFlags", into = "SavedOutputFlags")]
pub enum VideoOutputKind {
    /// An MP4 video.
    Video,
    /// An M4A audio file.
    Audio,
    /// A standalone WebVTT subtitle file.
    Subtitle,
}

// Keep the queue format readable by older versions.
#[derive(Serialize, Deserialize)]
struct SavedOutputFlags {
    audio_only: bool,
    #[serde(default)]
    subtitle_only: bool,
}

impl From<SavedOutputFlags> for VideoOutputKind {
    fn from(flags: SavedOutputFlags) -> Self {
        if flags.subtitle_only {
            Self::Subtitle
        } else if flags.audio_only {
            Self::Audio
        } else {
            Self::Video
        }
    }
}

impl From<VideoOutputKind> for SavedOutputFlags {
    fn from(kind: VideoOutputKind) -> Self {
        Self {
            audio_only: kind == VideoOutputKind::Audio,
            subtitle_only: kind == VideoOutputKind::Subtitle,
        }
    }
}

/// Media source and the resolution selected in the dialog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoSource {
    /// Manifest format.
    pub format: VideoFormat,
    /// Selected vertical resolution, or no declared resolution.
    pub resolution: Option<u32>,
    /// Browser origin observed by File Finder, if available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<HttpOrigin>,
    /// Exact child playlist required when downloading a matched HLS variant with audio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hls_variant: Option<Url>,
    /// The kind of file to produce.
    #[serde(flatten)]
    pub output_kind: VideoOutputKind,
}

impl VideoSource {
    /// Creates a source without an explicit variant or resolution selection.
    #[must_use]
    pub const fn new(format: VideoFormat) -> Self {
        Self {
            format,
            resolution: None,
            origin: None,
            hls_variant: None,
            output_kind: VideoOutputKind::Video,
        }
    }

    /// Creates a standalone subtitle source with its browser request context.
    #[must_use]
    pub fn subtitle(origin: Option<HttpOrigin>) -> Self {
        Self {
            origin,
            output_kind: VideoOutputKind::Subtitle,
            ..Self::new(VideoFormat::Hls)
        }
    }

    /// Returns whether this source downloads a standalone subtitle.
    #[must_use]
    pub const fn is_subtitle(&self) -> bool {
        matches!(self.output_kind, VideoOutputKind::Subtitle)
    }

    /// Returns whether the source can provide a media duration.
    #[must_use]
    pub const fn supports_duration(&self) -> bool {
        !self.is_subtitle()
    }

    /// Returns whether a subtitle rendition can be queued with this source.
    #[must_use]
    pub const fn supports_companion_subtitles(&self) -> bool {
        matches!(self.format, VideoFormat::Hls)
            && matches!(self.output_kind, VideoOutputKind::Video)
    }

    /// Returns the extension matching the output container's content.
    #[must_use]
    pub const fn file_extension(&self) -> &'static str {
        match self.output_kind {
            VideoOutputKind::Video => OUTPUT_EXTENSIONS[0],
            VideoOutputKind::Audio => OUTPUT_EXTENSIONS[1],
            VideoOutputKind::Subtitle => SUBTITLE_EXTENSION,
        }
    }
}

/// A selectable video variant and its manifest-derived size estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoOption {
    /// Vertical resolution, if declared by the manifest.
    pub resolution: Option<u32>,
    /// Estimated output size in bytes, when the manifest provides enough data.
    pub estimated_bytes: Option<u64>,
    /// Media duration, when the manifest provides enough data.
    pub duration: Option<std::time::Duration>,
    /// Subtitle renditions declared by this variant.
    pub subtitles: Vec<SubtitleOption>,
}

impl VideoOption {
    /// Selects the highest declared resolution, falling back to an undeclared one.
    pub(crate) fn preferred(options: &[Self]) -> Option<&Self> {
        options.iter().max_by_key(|option| option.resolution)
    }

    /// Finds the option for the selected resolution, including an undeclared resolution.
    #[must_use]
    pub fn for_resolution(options: &[Self], resolution: Option<u32>) -> Option<&Self> {
        options
            .iter()
            .find(|option| option.resolution == resolution)
    }
}

/// Returns whether the known source or direct URL can have a media duration.
#[must_use]
pub fn supports_media_duration(url: &str, source: Option<&VideoSource>) -> bool {
    source.map_or_else(|| is_video_url(url), VideoSource::supports_duration)
}

/// Returns whether a URL path has a recognized video file or manifest extension.
#[must_use]
pub fn is_video_url(url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        return false;
    };
    let Some((_, extension)) = url.path().rsplit_once('.') else {
        return false;
    };
    extension_kind(extension) == Some(FileKind::Video)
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
// The muxer reads one whole resource at a time.
const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Resource {
    url: Url,
    range: Option<ByteRange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MediaSegment {
    resource: Resource,
    duration: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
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

/// Selected track layout stored with resumable media checkpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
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
    use crate::file_extensions::LinkFilter;

    #[test]
    fn media_duration_support_follows_the_source_when_known() {
        let direct_video = "https://example.test/movie.mp4";
        let archive = "https://example.test/archive.zip";
        let manifest = VideoSource::new(VideoFormat::Hls);
        let subtitle = VideoSource::subtitle(None);

        assert!(supports_media_duration(direct_video, None));
        assert!(!supports_media_duration(archive, None));
        assert!(supports_media_duration(archive, Some(&manifest)));
        assert!(!supports_media_duration(direct_video, Some(&subtitle)));
    }

    #[test]
    fn selected_resolution_provides_its_own_duration() {
        let options = [None, Some(480), Some(720)].map(|resolution| VideoOption {
            resolution,
            estimated_bytes: None,
            duration: resolution.map(|height| std::time::Duration::from_secs(u64::from(height))),
            subtitles: Vec::new(),
        });

        assert_eq!(
            VideoOption::for_resolution(&options, Some(480)).and_then(|option| option.duration),
            Some(std::time::Duration::from_secs(480))
        );
        assert_eq!(
            VideoOption::for_resolution(&options, None),
            Some(&options[0])
        );
        assert_eq!(VideoOption::for_resolution(&options, Some(1080)), None);
    }

    #[test]
    fn only_hls_video_supports_companion_subtitles() {
        assert!(VideoSource::new(VideoFormat::Hls).supports_companion_subtitles());
        assert!(!VideoSource::new(VideoFormat::Dash).supports_companion_subtitles());
        assert!(!VideoSource {
            output_kind: VideoOutputKind::Audio,
            ..VideoSource::new(VideoFormat::Hls)
        }
        .supports_companion_subtitles());
        assert!(!VideoSource::subtitle(None).supports_companion_subtitles());
    }

    #[test]
    fn recognizes_video_file_and_manifest_urls() {
        for extension in LinkFilter::Video.extensions() {
            let url = format!(
                "https://example.test/media.{}?download=1#preview",
                extension.to_ascii_uppercase()
            );

            assert!(is_video_url(&url), "{url}");
        }
    }

    #[test]
    fn excludes_non_video_paths_and_invalid_urls() {
        for url in [
            "https://example.test/archive.zip",
            "https://example.test/index.html?name=movie.mp4",
            "https://example.test/movie.mp4/child",
            "not a url",
        ] {
            assert!(!is_video_url(url), "{url}");
        }
    }
}

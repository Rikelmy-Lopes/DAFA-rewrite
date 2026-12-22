//! Presentation state for a captured download.

use std::sync::Arc;

use dafa_core::dispatch::CommandError;
use dafa_core::features::downloads::service::{DownloadPreviewKind, DownloadView};
use dafa_core::features::video_downloads::{VideoFormat, VideoSource};
use dafa_core::ids::DownloadId;

use super::{preview_name, split_extension, DownloadPreview, PathBuf, PreviewOutcome, ViewModel};

const VIDEO_EXTENSION: &str = "mp4";

#[derive(Debug, Clone)]
enum PendingKind {
    File(PendingFile),
    Video(PendingVideo),
}

#[derive(Debug, Clone)]
struct PendingFile {
    extension: String,
    size_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
struct PendingVideo {
    source: VideoSource,
    resolutions: Vec<u32>,
    preview_error: Option<String>,
    retry: Option<DownloadId>,
}

/// A captured link waiting for user confirmation.
#[derive(Debug, Clone)]
pub struct PendingDownload {
    /// Source URL.
    pub url: String,
    /// Destination directory chosen by the user.
    pub directory: PathBuf,
    /// Editable file name without the extension.
    pub file_name: String,
    /// Segment count selected for this download.
    pub segment_count: u32,
    kind: PendingKind,
    resolving: bool,
    pub(super) focus: bool,
    /// Identifies the preview request that owns the current state.
    pub(super) token: u64,
}

impl PendingDownload {
    pub(super) fn from_url(
        url: String,
        directory: PathBuf,
        token: u64,
        segment_count: u32,
        video_source: Option<VideoSource>,
    ) -> Self {
        let (file_name, extension) = split_extension(&preview_name(&url));
        let kind = match video_source {
            Some(source) => PendingKind::Video(PendingVideo::new(source, None)),
            None => PendingKind::File(PendingFile {
                extension,
                size_bytes: None,
            }),
        };
        Self::new(url, directory, file_name, segment_count, token, kind)
    }

    fn new(
        url: String,
        directory: PathBuf,
        file_name: String,
        segment_count: u32,
        token: u64,
        kind: PendingKind,
    ) -> Self {
        Self {
            url,
            directory,
            file_name,
            segment_count,
            kind,
            resolving: true,
            focus: true,
            token,
        }
    }

    /// Returns whether the source metadata is still being resolved.
    #[must_use]
    pub fn is_resolving(&self) -> bool {
        self.resolving
    }

    /// Whether the item can be queued from this dialog.
    #[must_use]
    pub fn can_confirm(&self) -> bool {
        !self.resolving && self.preview_error().is_none() && !self.file_name.trim().is_empty()
    }

    /// Whether the output format requires the MP4 extension.
    #[must_use]
    pub fn is_video(&self) -> bool {
        matches!(self.kind, PendingKind::Video(_))
    }

    pub(super) fn video(&self) -> Option<&VideoSource> {
        match &self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => Some(&video.source),
        }
    }

    /// Returns the current suffix without a leading dot.
    pub(crate) fn extension(&self) -> &str {
        match &self.kind {
            PendingKind::File(file) => &file.extension,
            PendingKind::Video(_) => VIDEO_EXTENSION,
        }
    }

    /// Returns the size reported by a direct-file preview.
    pub(crate) fn size_bytes(&self) -> Option<u64> {
        match &self.kind {
            PendingKind::File(file) => file.size_bytes,
            PendingKind::Video(_) => None,
        }
    }

    /// Returns the catalog key for a failed video preview.
    pub(crate) fn preview_error(&self) -> Option<&str> {
        match &self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => video.preview_error.as_deref(),
        }
    }

    /// Returns the download ID and chosen resolution for a video retry.
    pub(crate) fn video_retry(&self) -> Option<(DownloadId, Option<u32>)> {
        match &self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => Some((video.retry?, video.source.resolution)),
        }
    }

    /// Returns the offered video resolutions and the editable selection.
    pub(crate) fn video_resolution(&mut self) -> Option<(&[u32], &mut Option<u32>)> {
        match &mut self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => Some((&video.resolutions, &mut video.source.resolution)),
        }
    }

    /// Replaces the editable file name.
    pub fn set_file_name(&mut self, name: &str) {
        self.file_name = name.to_owned();
    }

    /// Replaces the editable extension, dropping any leading dot.
    pub fn set_extension(&mut self, extension: &str) {
        if let PendingKind::File(file) = &mut self.kind {
            file.extension = extension.trim().trim_start_matches('.').to_owned();
        }
    }

    /// Returns the full filename the download would use.
    #[must_use]
    pub fn filename(&self) -> String {
        let extension = self.extension();
        if extension.is_empty() {
            self.file_name.clone()
        } else {
            format!("{}.{extension}", self.file_name)
        }
    }

    pub(super) fn apply_preview(&mut self, preview: DownloadPreview) -> Result<(), CommandError> {
        let (file_name, extension) = split_extension(&preview.filename);
        match (&mut self.kind, preview.kind) {
            (PendingKind::File(file), DownloadPreviewKind::File { total_size }) => {
                self.file_name = file_name;
                file.extension = extension;
                file.size_bytes = total_size;
            }
            (PendingKind::Video(video), DownloadPreviewKind::Video { resolutions }) => {
                if video.retry.is_none() {
                    self.file_name = file_name;
                }
                video.source.resolution = resolutions.last().copied();
                video.resolutions = resolutions;
            }
            _ => {
                return Err(CommandError::handler(
                    "errors.dispatch.handler",
                    "download preview kind does not match the pending download",
                ));
            }
        }
        self.resolving = false;
        Ok(())
    }

    pub(super) fn fail_preview(&mut self, key: &str) {
        if let PendingKind::Video(video) = &mut self.kind {
            video.preview_error = Some(key.to_owned());
        }
        self.resolving = false;
    }

    /// Copies dialog edits while keeping the one-shot focus flag owned by the view model.
    pub(super) fn absorb_edits(&mut self, mut edited: Self) {
        edited.focus = self.focus;
        *self = edited;
    }
}

impl PendingVideo {
    fn new(source: VideoSource, retry: Option<DownloadId>) -> Self {
        Self {
            source,
            resolutions: Vec::new(),
            preview_error: None,
            retry,
        }
    }
}

impl ViewModel {
    pub(super) fn push_pending(&mut self, url: String, video_source: Option<VideoSource>) {
        if self.pending.iter().any(|pending| pending.url == url) {
            return;
        }
        let token = self.next_preview_token();
        let video_source = video_source.or_else(|| {
            super::parse_source(&url)
                .ok()
                .as_ref()
                .and_then(VideoFormat::from_url)
                .map(|format| VideoSource {
                    format,
                    resolution: None,
                    origin: None,
                    hls_variant: None,
                })
        });
        self.pending.push_back(PendingDownload::from_url(
            url,
            self.downloads_dir.clone(),
            token,
            self.current_config().segment_count,
            video_source,
        ));
        self.request_preview(token);
    }

    pub(super) fn choose_video_resolution(&mut self, download: &DownloadView) {
        let Some(source) = download.video.clone() else {
            return;
        };
        if self.pending.iter().any(|pending| {
            pending
                .video_retry()
                .is_some_and(|(id, _)| id == download.id)
        }) {
            return;
        }
        let token = self.next_preview_token();
        let directory = download
            .destination
            .parent()
            .map_or_else(|| self.downloads_dir.clone(), std::path::Path::to_path_buf);
        let (file_name, _) = split_extension(&download.filename);
        let pending = PendingDownload::new(
            download.source_url.clone(),
            directory,
            file_name,
            download.segments_max,
            token,
            PendingKind::Video(PendingVideo::new(source, Some(download.id))),
        );
        self.pending.push_back(pending);
        self.request_preview(token);
    }

    fn next_preview_token(&mut self) -> u64 {
        self.preview_tokens = self.preview_tokens.wrapping_add(1);
        self.preview_tokens
    }

    pub(super) fn request_preview(&self, token: u64) {
        let Some(pending) = self.pending.iter().find(|pending| pending.token == token) else {
            return;
        };
        let url = pending.url.clone();
        let directory = pending.directory.clone();
        let source = pending.video().cloned();
        let service = Arc::clone(&self.downloads_service);
        let sender = self.preview_sender.clone();
        self.runtime.spawn(async move {
            let result = service
                .preview_with_source(&url, &directory, source.as_ref())
                .await;
            let _ = sender.send(PreviewOutcome { token, result });
        });
    }
}

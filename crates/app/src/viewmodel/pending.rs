//! Presentation state for a captured download.

use std::sync::Arc;

use dafa_core::dispatch::CommandError;
use dafa_core::features::downloads::model::filename::{
    filename_from_title, preview_filename, select_filename, split_extension, FilenameCandidates,
    FilenameMedia, SelectedFilename,
};
use dafa_core::features::downloads::service::{DownloadPreviewKind, DownloadView};
use dafa_core::features::video_downloads::{
    is_video_url, SubtitleOption, VideoFormat, VideoOption, VideoSource,
};
use dafa_core::ids::DownloadId;
use url::Url;

use super::{DownloadPreview, PathBuf, PreviewOutcome, ViewModel};

#[derive(Debug, Clone)]
enum PendingKind {
    File(PendingFile),
    Video(Box<PendingVideo>),
}

#[derive(Debug, Clone)]
struct PendingFile {
    extension: String,
    size_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
struct PendingVideo {
    source: VideoSource,
    options: Vec<VideoOption>,
    subtitle: Option<Url>,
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
    title_name: Option<String>,
    resolved_name: Option<String>,
    name_edited: bool,
    resolving: bool,
    pub(super) focus: bool,
    /// Identifies the preview request that owns the current state.
    pub(super) token: u64,
}

impl PendingDownload {
    #[cfg(test)]
    pub(super) fn from_url(
        url: String,
        directory: PathBuf,
        token: u64,
        segment_count: u32,
        video_source: Option<VideoSource>,
    ) -> Self {
        Self::from_url_with_title(url, directory, token, segment_count, video_source, None)
    }

    pub(super) fn from_url_with_title(
        url: String,
        directory: PathBuf,
        token: u64,
        segment_count: u32,
        video_source: Option<VideoSource>,
        page_title: Option<String>,
    ) -> Self {
        let url_name = preview_filename(&url);
        let title_name = page_title.filter(|title| filename_from_title(title).is_some());
        let media = video_source.as_ref().map_or(FilenameMedia::File, |source| {
            FilenameMedia::Video(source.file_extension())
        });
        let selected = select_filename(
            media,
            FilenameCandidates {
                url: &url_name,
                title: title_name.as_deref(),
                resolved: None,
                current: &url_name,
            },
            false,
        );
        let kind = match video_source {
            Some(source) => PendingKind::Video(Box::new(PendingVideo::new(source, None))),
            None => PendingKind::File(PendingFile {
                extension: selected.extension,
                size_bytes: None,
            }),
        };
        let mut pending = Self::new(url, directory, selected.stem, segment_count, token, kind);
        pending.title_name = title_name;
        pending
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
            title_name: None,
            resolved_name: None,
            name_edited: false,
            resolving: true,
            focus: true,
            token,
        }
    }

    pub(super) fn apply_page_title(&mut self, title: &str) {
        if self.title_name.is_some() || filename_from_title(title).is_none() {
            return;
        }
        self.title_name = Some(title.to_owned());
        let selected = self.select_name();
        self.file_name = selected.stem;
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
            PendingKind::Video(video) => video.source.file_extension(),
        }
    }

    /// Returns the reported file size or the selected video's estimate.
    pub(crate) fn size_bytes(&self) -> Option<u64> {
        match &self.kind {
            PendingKind::File(file) => file.size_bytes,
            PendingKind::Video(video) => video
                .options
                .iter()
                .find(|option| option.resolution == video.source.resolution)
                .and_then(|option| option.estimated_bytes),
        }
    }

    /// Returns the selected video duration when the manifest provides one.
    pub(crate) fn duration(&self) -> Option<std::time::Duration> {
        match &self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => video
                .options
                .iter()
                .find(|option| option.resolution == video.source.resolution)
                .and_then(|option| option.duration),
        }
    }

    /// Returns whether the dialog shows a duration field for this item.
    pub(crate) fn shows_duration(&self) -> bool {
        self.video()
            .map_or_else(|| is_video_url(&self.url), |source| !source.subtitle_only)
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
    pub(crate) fn video_resolution(&mut self) -> Option<(&[VideoOption], &mut Option<u32>)> {
        match &mut self.kind {
            PendingKind::File(_) => None,
            PendingKind::Video(video) => Some((&video.options, &mut video.source.resolution)),
        }
    }

    /// Returns the subtitle choices for the chosen resolution and resets stale selections.
    pub(crate) fn video_subtitles(&mut self) -> Option<(&[SubtitleOption], &mut Option<Url>)> {
        let PendingKind::Video(video) = &mut self.kind else {
            return None;
        };
        if video.source.audio_only || video.retry.is_some() {
            return None;
        }
        let options = video
            .options
            .iter()
            .find(|option| option.resolution == video.source.resolution)
            .map_or(&[][..], |option| option.subtitles.as_slice());
        if !options
            .iter()
            .any(|option| Some(&option.url) == video.subtitle.as_ref())
        {
            video.subtitle = None;
        }
        (!options.is_empty()).then_some((options, &mut video.subtitle))
    }

    pub(super) fn selected_subtitle(&self) -> Option<Url> {
        let PendingKind::Video(video) = &self.kind else {
            return None;
        };
        video.subtitle.clone()
    }

    /// Replaces the editable file name.
    pub fn set_file_name(&mut self, name: &str) {
        self.file_name = name.to_owned();
        self.name_edited = true;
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

    fn select_name(&self) -> SelectedFilename {
        let current = self.filename();
        let url_name = preview_filename(&self.url);
        select_filename(
            self.media(),
            FilenameCandidates {
                url: &url_name,
                title: self.title_name.as_deref(),
                resolved: self.resolved_name.as_deref(),
                current: &current,
            },
            self.name_edited,
        )
    }

    fn media(&self) -> FilenameMedia {
        match &self.kind {
            PendingKind::File(_) => FilenameMedia::File,
            PendingKind::Video(video) => FilenameMedia::Video(video.source.file_extension()),
        }
    }

    pub(super) fn apply_preview(&mut self, preview: DownloadPreview) -> Result<(), CommandError> {
        match preview.kind {
            DownloadPreviewKind::File { total_size } => {
                if !matches!(self.kind, PendingKind::File(_)) {
                    return Err(CommandError::handler(
                        "errors.dispatch.handler",
                        "download preview kind does not match the pending download",
                    ));
                }
                self.resolved_name = Some(preview.filename);
                let selected = self.select_name();
                self.file_name = selected.stem;
                if let PendingKind::File(file) = &mut self.kind {
                    file.extension = selected.extension;
                    file.size_bytes = total_size;
                }
            }
            DownloadPreviewKind::Video { source, options } => {
                let retry = self.video_retry().map(|(id, _)| id);
                self.resolved_name = Some(preview.filename);
                let mut video = PendingVideo::new(source, retry);
                video.options = options;
                self.kind = PendingKind::Video(Box::new(video));
                if retry.is_none() {
                    let selected = self.select_name();
                    self.file_name = selected.stem;
                }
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
            options: Vec::new(),
            subtitle: None,
            preview_error: None,
            retry,
        }
    }
}

impl ViewModel {
    pub(super) fn push_pending(&mut self, url: String, video_source: Option<VideoSource>) {
        self.push_pending_with_title(url, video_source, None);
    }

    pub(super) fn push_pending_with_title(
        &mut self,
        url: String,
        video_source: Option<VideoSource>,
        page_title: Option<String>,
    ) {
        if self.pending.iter().any(|pending| pending.url == url) {
            return;
        }
        let token = self.next_preview_token();
        let video_source = video_source.or_else(|| {
            super::parse_source(&url)
                .ok()
                .as_ref()
                .and_then(VideoFormat::from_url)
                .map(VideoSource::new)
        });
        self.pending.push_back(PendingDownload::from_url_with_title(
            url,
            self.downloads_dir.clone(),
            token,
            self.current_config().segment_count,
            video_source,
            page_title,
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
            PendingKind::Video(Box::new(PendingVideo::new(source, Some(download.id)))),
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

#[cfg(test)]
mod tests {
    use dafa_core::features::downloads::service::{DownloadPreview, DownloadPreviewKind};

    use super::*;

    #[test]
    fn video_preview_upgrades_an_extensionless_file_pending() {
        let mut pending = PendingDownload::from_url(
            "https://example.test/playlist/1".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
        );
        let source = VideoSource {
            format: VideoFormat::Hls,
            resolution: Some(480),
            origin: None,
            hls_variant: None,
            audio_only: false,
            subtitle_only: false,
        };
        let preview = DownloadPreview {
            filename: "1.mp4".to_owned(),
            kind: DownloadPreviewKind::Video {
                source,
                options: [480, 720]
                    .map(|height| VideoOption {
                        resolution: Some(height),
                        estimated_bytes: None,
                        duration: Some(std::time::Duration::from_secs(u64::from(height))),
                        subtitles: Vec::new(),
                    })
                    .to_vec(),
            },
        };

        pending.apply_preview(preview).expect("video preview");

        assert!(pending.is_video());
        assert_eq!(pending.filename(), "1.mp4");
        assert_eq!(
            pending.video().and_then(|source| source.resolution),
            Some(480)
        );
        assert_eq!(
            pending.duration(),
            Some(std::time::Duration::from_secs(480))
        );
    }

    #[test]
    fn video_preview_keeps_an_edited_name() {
        let mut pending = PendingDownload::from_url(
            "https://example.test/playlist/1".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
        );
        pending.set_file_name("Custom");
        let preview = DownloadPreview {
            filename: "1.mp4".to_owned(),
            kind: DownloadPreviewKind::Video {
                source: VideoSource {
                    format: VideoFormat::Hls,
                    resolution: None,
                    origin: None,
                    hls_variant: None,
                    audio_only: false,
                    subtitle_only: false,
                },
                options: Vec::new(),
            },
        };

        pending.apply_preview(preview).expect("video preview");

        assert_eq!(pending.filename(), "Custom.mp4");
    }

    #[test]
    fn direct_video_file_shows_an_empty_duration() {
        let pending = PendingDownload::from_url(
            "https://example.test/movie.mp4".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
        );

        assert!(pending.shows_duration());
        assert_eq!(pending.duration(), None);
    }

    #[test]
    fn other_files_do_not_show_a_duration() {
        let pending = PendingDownload::from_url(
            "https://example.test/archive.zip".to_owned(),
            PathBuf::from("downloads"),
            1,
            4,
            None,
        );

        assert!(!pending.shows_duration());
    }
}

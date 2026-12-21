//! Presentation state for a captured download.

use std::sync::Arc;

use super::{preview_name, split_extension, DownloadPreview, PathBuf, PreviewOutcome, ViewModel};

/// A captured link waiting for user confirmation.
#[derive(Debug, Clone)]
pub struct PendingDownload {
    /// Source URL.
    pub url: String,
    /// Destination directory chosen by the user.
    pub directory: PathBuf,
    /// Editable file name without the extension.
    pub file_name: String,
    /// Editable extension without the leading dot.
    pub extension: String,
    /// Total size reported by the server.
    pub size_bytes: Option<u64>,
    /// Segment count selected for this download.
    pub segment_count: u32,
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
    ) -> Self {
        let (file_name, extension) = split_extension(&preview_name(&url));
        Self {
            url,
            directory,
            file_name,
            extension,
            size_bytes: None,
            segment_count,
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

    /// Replaces the editable file name.
    pub fn set_file_name(&mut self, name: &str) {
        self.file_name = name.to_owned();
    }

    /// Replaces the editable extension, dropping any leading dot.
    pub fn set_extension(&mut self, extension: &str) {
        self.extension = extension.trim().trim_start_matches('.').to_owned();
    }

    /// Returns the full filename the download would use.
    #[must_use]
    pub fn filename(&self) -> String {
        if self.extension.is_empty() {
            self.file_name.clone()
        } else {
            format!("{}.{}", self.file_name, self.extension)
        }
    }

    pub(super) fn apply_preview(&mut self, preview: &DownloadPreview) {
        let (file_name, extension) = split_extension(&preview.filename);
        self.file_name = file_name;
        self.extension = extension;
        self.size_bytes = preview.total_size;
        self.resolving = false;
    }

    pub(super) fn fail_preview(&mut self) {
        self.resolving = false;
    }

    /// Copies dialog edits while keeping the one-shot focus flag owned by the view model.
    pub(super) fn absorb_edits(&mut self, mut edited: Self) {
        edited.focus = self.focus;
        *self = edited;
    }
}

impl ViewModel {
    pub(super) fn push_pending(&mut self, url: String) {
        if self.pending.iter().any(|pending| pending.url == url) {
            return;
        }
        let token = self.next_preview_token();
        self.pending.push_back(PendingDownload::from_url(
            url,
            self.downloads_dir.clone(),
            token,
            self.current_config().segment_count,
        ));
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
        let service = Arc::clone(&self.downloads_service);
        let sender = self.preview_sender.clone();
        self.runtime.spawn(async move {
            let result = service.preview(&url, &directory).await;
            let _ = sender.send(PreviewOutcome { token, result });
        });
    }
}

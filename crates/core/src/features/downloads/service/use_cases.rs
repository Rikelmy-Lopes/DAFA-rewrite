//! Download command use cases and state transitions.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::dispatch::{CommandError, CommandEvents};
use crate::features::downloads::commands::{
    EnqueueDownload, EnqueueMode, RemoveDownloads, RemoveFiles, RetryVideoDownload,
};
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::events::{
    DownloadCancelled, DownloadPaused, DownloadQueued, DownloadRemoved, DownloadResumed,
};
use crate::features::downloads::filename_resolver::{
    resolve_available_filename, resolve_target_with_metadata, resolve_video_with_subtitle,
    ResolvedTarget,
};
use crate::features::downloads::model::download::{Download, RetryAction};
use crate::features::downloads::model::filename::{
    filename_from_url, is_valid_explicit_filename, split_extension,
};
use crate::features::downloads::model::progress::Progress;
use crate::features::downloads::model::state::{DownloadState, TransitionError};
use crate::features::downloads::service::runner::{
    checkpoint_bytes, queue_changed, start_ready, Shared,
};
use crate::features::downloads::service::{DownloadPreview, DownloadPreviewKind, DownloadsService};
use crate::features::downloads::url::parse_source;
use crate::features::video_downloads::{
    HlsPlaylist, VideoError, VideoFormat, VideoOption, VideoSource, SUBTITLE_EXTENSION,
};
use crate::ids::DownloadId;
use crate::logging::{format_error_chain, redact_url};
use crate::ports::net::{HeadResponse, HttpOrigin};
use url::Url;

/// Resolved source payload for a new download.
enum DownloadSource {
    File(ResolvedTarget),
    Video {
        source: VideoSource,
        estimated_bytes: Option<u64>,
    },
}

/// File cleanup selected for one removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemovalPolicy {
    /// Existing row action: completed files are deleted, partial data is deleted.
    Row,
    /// Keep a completed destination; delete temporary data.
    KeepDestination,
    /// Delete the destination and temporary data.
    DeleteDestination,
}

impl DownloadsService {
    /// Reads HLS playlist metadata for File Finder without queueing a download.
    ///
    /// Returns an error when playlist metadata cannot be read.
    pub async fn inspect_hls(
        &self,
        url: &Url,
        origin: Option<&HttpOrigin>,
    ) -> Result<HlsPlaylist, VideoError> {
        self.shared.video.inspect_hls(url, origin).await
    }

    /// Reads DASH manifest duration metadata for File Finder without queueing.
    ///
    /// Returns an error when manifest metadata cannot be read.
    pub async fn inspect_dash(
        &self,
        url: &Url,
        origin: Option<&HttpOrigin>,
    ) -> Result<Option<std::time::Duration>, VideoError> {
        self.shared.video.inspect_dash(url, origin).await
    }

    /// Returns every destination and incomplete path currently owned by the
    /// queue.
    fn occupied_paths(&self) -> Result<HashSet<PathBuf>, DownloadError> {
        let Ok(queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        Ok(queue
            .ordered()
            .iter()
            .flat_map(|download| [download.destination.clone(), download.part_path()])
            .collect())
    }

    /// Resolves the filename and size a link would use without queueing it.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CommandError`] when the URL is invalid or the server
    /// metadata cannot be read.
    pub async fn preview(
        &self,
        url: &str,
        directory: &Path,
    ) -> Result<DownloadPreview, CommandError> {
        self.preview_with_source(url, directory, None).await
    }

    /// Probes a link with the manifest format and origin observed by File Finder.
    ///
    /// # Errors
    ///
    /// Returns a typed error when source or destination metadata cannot be read.
    pub async fn preview_with_source(
        &self,
        url: &str,
        directory: &Path,
        source: Option<&VideoSource>,
    ) -> Result<DownloadPreview, CommandError> {
        let url = parse_source(url)?;
        let occupied = self.occupied_paths().map_err(command_error)?;
        if let Some(source) = source.filter(|source| source.subtitle_only) {
            let filename = self.resolve_queue_filename(
                None,
                &video_filename(&url, SUBTITLE_EXTENSION),
                directory,
                &occupied,
            )?;
            return Ok(DownloadPreview {
                filename,
                kind: DownloadPreviewKind::Video {
                    source: source.clone(),
                    options: Vec::new(),
                },
            });
        }
        let (format, head) = self
            .classify_source(&url, source.map(|source| source.format))
            .await?;
        if let Some(format) = format {
            let options = self
                .shared
                .video
                .options(
                    &url,
                    format,
                    source.and_then(|source| source.origin.as_ref()),
                    source.and_then(|source| source.hls_variant.as_ref()),
                )
                .await
                .map_err(video_error)?;
            let mut source = source.cloned().unwrap_or_else(|| VideoSource::new(format));
            if source.resolution.is_none() {
                source.resolution =
                    VideoOption::preferred(&options).and_then(|option| option.resolution);
            }
            let filename = resolve_available_filename(
                &video_filename(&url, source.file_extension()),
                directory,
                &*self.shared.probe,
                &occupied,
            )
            .map_err(command_error)?;
            return Ok(DownloadPreview {
                filename,
                kind: DownloadPreviewKind::Video { source, options },
            });
        }
        let target = self
            .resolve_direct_file(&url, directory, &occupied, head)
            .await?;
        Ok(DownloadPreview {
            filename: target.filename,
            kind: DownloadPreviewKind::File {
                total_size: target.total_size,
            },
        })
    }

    async fn resolve_direct_file(
        &self,
        url: &Url,
        directory: &Path,
        occupied: &HashSet<PathBuf>,
        head: Option<HeadResponse>,
    ) -> Result<ResolvedTarget, CommandError> {
        resolve_target_with_metadata(
            self.shared.http.as_ref(),
            url,
            directory,
            self.shared.probe.as_ref(),
            occupied,
            head,
        )
        .await
        .map_err(|error| {
            tracing::warn!(
                url = %redact_url(url),
                directory = %directory.display(),
                error = %format_error_chain(&error),
                "download destination could not be resolved"
            );
            CommandError::rejected(error.message_key(), error.to_string())
        })
    }

    pub(super) async fn enqueue(
        &self,
        command: &EnqueueDownload,
        events: CommandEvents<'_>,
    ) -> Result<(), CommandError> {
        if command
            .filename
            .as_deref()
            .is_some_and(|name| !is_valid_explicit_filename(name))
        {
            return Err(DownloadError::InvalidFilename.into());
        }
        let url = parse_source(&command.url)?;
        let directory = command
            .directory
            .clone()
            .unwrap_or_else(|| self.shared.directory.clone());
        let occupied = self.occupied_paths().map_err(command_error)?;
        // The HEAD runs outside the gate so one unresponsive server cannot stall
        // every later enqueue. The gate is taken only for the queue mutation.
        let (format, head) = self
            .classify_source(&url, command.video.as_ref().map(|source| source.format))
            .await?;
        let (video, estimated_bytes) = match (&command.video, format) {
            (Some(source), _) => (Some(source.clone()), command.video_estimated_bytes),
            (None, Some(format)) => self
                .discover_video(&url, format)
                .await?
                .map_or((None, None), |(source, bytes)| (Some(source), bytes)),
            (None, None) => (None, None),
        };
        let companion = command
            .companion_subtitle
            .as_ref()
            .map(|url| parse_source(url.as_str()))
            .transpose()?;
        if companion.is_some()
            && !video.as_ref().is_some_and(|source| {
                source.format == VideoFormat::Hls && !source.subtitle_only && !source.audio_only
            })
        {
            return Err(DownloadError::InvalidValue(
                "a subtitle rendition requires an HLS video".to_owned(),
            )
            .into());
        }
        let video_extension = video.as_ref().map_or("mp4", VideoSource::file_extension);
        let target = if video.is_some() {
            ResolvedTarget {
                filename: video_filename(&url, video_extension),
                total_size: None,
                supports_ranges: false,
                representation: None,
            }
        } else {
            self.resolve_direct_file(&url, &directory, &occupied, head)
                .await?
        };
        let _enqueue = self.shared.enqueue_gate.lock().await;
        // Re-read the queue because another enqueue may have finished while the
        // HEAD was in flight.
        let occupied = self.occupied_paths().map_err(command_error)?;
        let id = self.shared.ids.next_id();
        let video_name = command
            .filename
            .as_deref()
            .filter(|_| video.is_some())
            .map(|name| with_extension(name, video_extension));
        if video_name
            .as_deref()
            .is_some_and(|name| !is_valid_explicit_filename(name))
        {
            return Err(DownloadError::InvalidFilename.into());
        }
        let requested = video_name.as_deref().or(command.filename.as_deref());
        let filename = if companion.is_some() {
            resolve_video_with_subtitle(
                requested.unwrap_or(&target.filename),
                &directory,
                &*self.shared.probe,
                &occupied,
            )?
        } else {
            self.resolve_queue_filename(requested, &target.filename, &directory, &occupied)?
        };
        let subtitle = companion
            .map(|url| {
                let (stem, _) = split_extension(&filename);
                self.create_download(
                    self.shared.ids.next_id(),
                    url,
                    &directory,
                    format!("{stem}.{SUBTITLE_EXTENSION}"),
                    command,
                    DownloadSource::Video {
                        source: VideoSource::subtitle(
                            video.as_ref().and_then(|source| source.origin.clone()),
                        ),
                        estimated_bytes: None,
                    },
                )
            })
            .transpose()?;
        let subtitle_id = subtitle.as_ref().map(|download| download.id);
        let source = match video {
            Some(source) => DownloadSource::Video {
                source,
                estimated_bytes,
            },
            None => DownloadSource::File(target),
        };
        let download = self.create_download(id, url, &directory, filename, command, source)?;
        tracing::info!(
            id = %id,
            url = %redact_url(&download.source_url),
            filename = %download.filename,
            destination = %download.destination.display(),
            state = ?download.state,
            "adding download to queue"
        );
        {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()).into());
            };
            queue.add(download);
            if let Some(subtitle) = subtitle {
                queue.add(subtitle);
            }
            if let Err(error) = self.shared.save_queue(&queue) {
                queue.remove(id);
                if let Some(id) = subtitle_id {
                    queue.remove(id);
                }
                return Err(command_error(error));
            }
            // A worker can admit queued items as soon as this lock is released.
            events.publish(DownloadQueued { id });
            if let Some(id) = subtitle_id {
                events.publish(DownloadQueued { id });
            }
            events.publish(queue_changed(&queue));
        }
        if command.mode == EnqueueMode::Start {
            start_ready(&self.shared);
        }
        Ok(())
    }

    fn resolve_queue_filename(
        &self,
        requested: Option<&str>,
        suggested: &str,
        directory: &Path,
        occupied: &HashSet<PathBuf>,
    ) -> Result<String, CommandError> {
        let base = requested.unwrap_or(suggested);
        Ok(resolve_available_filename(
            base,
            directory,
            &*self.shared.probe,
            occupied,
        )?)
    }

    fn create_download(
        &self,
        id: DownloadId,
        url: Url,
        directory: &Path,
        filename: String,
        command: &EnqueueDownload,
        source: DownloadSource,
    ) -> Result<Download, CommandError> {
        let destination = directory.join(&filename);
        let mut download = Download::new(
            id,
            url,
            destination,
            filename,
            command
                .segment_count
                .unwrap_or_else(|| self.shared.segment_count.load(Ordering::Relaxed))
                .max(1),
            self.shared.clock.now(),
        );
        match source {
            DownloadSource::File(target) => {
                download.progress = Progress::new(target.total_size);
                download.supports_ranges = target.supports_ranges;
                download.representation = target.representation;
            }
            DownloadSource::Video {
                source,
                estimated_bytes,
            } => {
                download.progress = Progress::estimated(estimated_bytes);
                download.video = Some(source);
            }
        }
        if command.mode == EnqueueMode::Start {
            if let Err(error) =
                download.transition_to(DownloadState::Queued, self.shared.clock.now())
            {
                return Err(command_error(DownloadError::InvalidTransition(error)));
            }
        }
        Ok(download)
    }

    async fn classify_source(
        &self,
        url: &Url,
        format: Option<VideoFormat>,
    ) -> Result<(Option<VideoFormat>, Option<HeadResponse>), CommandError> {
        if let Some(format) = format.or_else(|| VideoFormat::from_url(url)) {
            return Ok((Some(format), None));
        }
        let head = self.shared.http.head(url).await.map_err(|error| {
            CommandError::rejected(
                "errors.download.transfer",
                format!("HEAD {}: {}", redact_url(url), format_error_chain(&error)),
            )
        })?;
        let format = head
            .content_type
            .as_deref()
            .and_then(VideoFormat::from_content_type);
        Ok((format, Some(head)))
    }

    async fn discover_video(
        &self,
        url: &Url,
        format: VideoFormat,
    ) -> Result<Option<(VideoSource, Option<u64>)>, CommandError> {
        let options = self
            .shared
            .video
            .options(url, format, None, None)
            .await
            .map_err(video_error)?;
        Ok(VideoOption::preferred(&options).map(|option| {
            let mut source = VideoSource::new(format);
            source.resolution = option.resolution;
            (source, option.estimated_bytes)
        }))
    }

    pub(super) fn pause(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        self.transition(
            id,
            events,
            |previous| match previous {
                DownloadState::Running => Ok(DownloadState::Pausing),
                DownloadState::Queued => Ok(DownloadState::Paused),
                _ => Err(DownloadError::InvalidTransition(TransitionError {
                    from: previous,
                    to: DownloadState::Paused,
                })),
            },
            |shared, download, _previous| {
                if download.state == DownloadState::Pausing {
                    shared.request_cancel(id);
                } else {
                    events.publish(DownloadPaused { id });
                }
            },
        )?;
        tracing::info!(id = %id, "download paused");
        Ok(())
    }

    pub(super) fn resume(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        self.transition(
            id,
            events,
            |_| Ok(DownloadState::Queued),
            |_shared, _download, _previous| {
                events.publish(DownloadResumed { id });
            },
        )?;
        tracing::info!(id = %id, "download resumed");
        start_ready(&self.shared);
        Ok(())
    }

    pub(super) fn cancel(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        self.transition(
            id,
            events,
            |_| Ok(DownloadState::Cancelled),
            |shared, _download, _previous| {
                shared.request_cancel(id);
                events.publish(DownloadCancelled { id });
            },
        )?;
        tracing::info!(id = %id, cancelled_by_user = true, "download cancelled");
        Ok(())
    }

    pub(super) fn retry(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        self.transition(
            id,
            events,
            |_| Ok(DownloadState::Queued),
            |shared, download, _previous| {
                let checkpoint = checkpoint_bytes(shared, download);
                let total = download.progress.total();
                let elapsed = download.progress.elapsed();
                let speed = download.progress.speed();
                if let Err(error) = download.progress.reset(checkpoint, total, elapsed, speed) {
                    tracing::warn!(
                        id = %id,
                        error = %format_error_chain(&error),
                        "retry progress could not be reset"
                    );
                }
                download.last_error = None;
                download.retry_action = RetryAction::Retry;
                shared.forget_cancel(id);
                events.publish(DownloadQueued { id });
            },
        )?;
        tracing::info!(id = %id, "download queued for retry from its saved offset");
        start_ready(&self.shared);
        Ok(())
    }

    pub(super) fn retry_video(
        &self,
        command: &RetryVideoDownload,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        let id = command.id;
        {
            let mut queue = self
                .shared
                .queue
                .lock()
                .map_err(|_| DownloadError::Storage("queue lock poisoned".to_owned()))?;
            let download = queue.get_mut(id).ok_or(DownloadError::NotFound(id))?;
            let mut video = download
                .video
                .clone()
                .ok_or_else(|| DownloadError::InvalidValue("not a video download".to_owned()))?;
            if download.state != DownloadState::Failed {
                return Err(DownloadError::InvalidValue(
                    "video download has not failed".to_owned(),
                ));
            }
            let previous = download.clone();
            download
                .transition_to(DownloadState::Queued, self.shared.clock.now())
                .map_err(DownloadError::InvalidTransition)?;
            video.resolution = command.resolution;
            download.video = Some(video);
            download.progress = Progress::estimated(command.estimated_bytes);
            download.last_error = None;
            download.retry_action = RetryAction::Retry;
            if let Err(error) = self.shared.save_queue(&queue) {
                if let Some(download) = queue.get_mut(id) {
                    *download = previous;
                }
                return Err(error);
            }
            events.publish(DownloadQueued { id });
            events.publish(queue_changed(&queue));
        }
        start_ready(&self.shared);
        Ok(())
    }

    pub(super) async fn remove(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        self.remove_with_policy(id, RemovalPolicy::Row, events)
            .await
    }

    pub(super) async fn remove_selected(
        &self,
        command: &RemoveDownloads,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        let policy = match command.files {
            RemoveFiles::KeepDestination => RemovalPolicy::KeepDestination,
            RemoveFiles::DeleteDestination => RemovalPolicy::DeleteDestination,
        };
        for id in &command.ids {
            self.remove_with_policy(*id, policy, events).await?;
        }
        Ok(())
    }

    async fn remove_with_policy(
        &self,
        id: DownloadId,
        policy: RemovalPolicy,
        events: CommandEvents<'_>,
    ) -> Result<(), DownloadError> {
        // Keep enqueue from reusing the destination until its files are cleaned up.
        let _enqueue = self.shared.enqueue_gate.lock().await;
        let (download, finished) = {
            let Ok(mut queue) = self.shared.queue.lock() else {
                return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
            };
            let Some(download) = queue.get(id) else {
                return Err(DownloadError::NotFound(id));
            };
            if !download.state.can_remove() {
                return Err(DownloadError::InvalidTransition(TransitionError {
                    from: download.state,
                    to: DownloadState::Cancelled,
                }));
            }
            // Preparation registers the worker under this same queue lock.
            let download = queue.remove(id).ok_or(DownloadError::NotFound(id))?;
            let finished = match self.shared.detach_run(id, download.video.is_some(), || {
                self.shared.save_queue(&queue)
            }) {
                Ok(finished) => finished,
                Err(error) => {
                    queue.add(download);
                    return Err(error);
                }
            };
            (download, finished)
        };
        if let Some(finished) = finished {
            if let Err(error) = finished.await {
                tracing::warn!(id = %id, %error, "download task ended without reporting completion");
            }
        }
        self.delete_removed_files(&download, policy);
        if download.video.is_some() {
            self.shared.remove_video_staging(id).await;
        }
        self.shared.bandwidth.unregister(id);
        tracing::info!(id = %id, "download removed");
        events.publish(DownloadRemoved { id });
        events.publish(self.shared.queue_changed());
        start_ready(&self.shared);
        Ok(())
    }

    fn delete_removed_files(&self, download: &Download, policy: RemovalPolicy) {
        let id = download.id;
        let delete_destination = match policy {
            RemovalPolicy::Row => download.state == DownloadState::Completed,
            RemovalPolicy::KeepDestination => false,
            RemovalPolicy::DeleteDestination => true,
        };
        let delete_partial = match policy {
            RemovalPolicy::Row => download.state != DownloadState::Completed,
            RemovalPolicy::KeepDestination | RemovalPolicy::DeleteDestination => true,
        };
        if delete_destination {
            self.delete_file(
                id,
                &download.destination,
                "destination file could not be deleted",
            );
        }
        if delete_partial {
            self.delete_file(
                id,
                &download.part_path(),
                "partial download could not be deleted",
            );
        }
        if let Err(error) = self.shared.segments.delete(id) {
            tracing::warn!(
                id = %id,
                error = %format_error_chain(&error),
                "segment state could not be deleted"
            );
        }
    }

    pub(super) fn delete_file(&self, id: DownloadId, path: &Path, message: &'static str) {
        if let Err(error) = self.shared.storage.delete(path) {
            tracing::warn!(
                id = %id,
                path = %path.display(),
                error = %format_error_chain(&error),
                reason = message,
                "download file could not be deleted"
            );
        }
    }

    pub(super) fn set_bandwidth_limit(
        &self,
        id: DownloadId,
        limit: Option<u64>,
    ) -> Result<(), DownloadError> {
        if limit == Some(0) {
            return Err(DownloadError::InvalidValue(
                "a per-download bandwidth limit must be positive".to_owned(),
            ));
        }
        let Ok(mut queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        let Some(download) = queue.get_mut(id) else {
            return Err(DownloadError::NotFound(id));
        };
        let running = download.state == DownloadState::Running;
        download.bandwidth_limit = limit;
        download.updated_at = self.shared.clock.now();
        if running {
            self.shared.bandwidth.set_download_limit(id, limit);
        }
        self.shared.save_queue(&queue)
    }

    fn transition(
        &self,
        id: DownloadId,
        events: CommandEvents<'_>,
        next_state: impl FnOnce(DownloadState) -> Result<DownloadState, DownloadError>,
        after: impl FnOnce(&Shared, &mut Download, DownloadState),
    ) -> Result<(), DownloadError> {
        let Ok(mut queue) = self.shared.queue.lock() else {
            return Err(DownloadError::Storage("queue lock poisoned".to_owned()));
        };
        let now = self.shared.clock.now();
        let Some(download) = queue.get_mut(id) else {
            return Err(DownloadError::NotFound(id));
        };
        let previous = download.state;
        let next = next_state(previous)?;
        download.transition_to(next, now)?;
        after(&self.shared, download, previous);
        if let Err(error) = self.shared.save_queue(&queue) {
            tracing::warn!(
                id = %id,
                state = ?next,
                error = %format_error_chain(&error),
                "download state could not be saved"
            );
        }
        events.publish(queue_changed(&queue));
        Ok(())
    }
}

fn video_filename(url: &Url, extension: &str) -> String {
    filename_from_url(url).map_or_else(
        || format!("video.{extension}"),
        |name| with_extension(&name, extension),
    )
}

fn with_extension(name: &str, extension: &str) -> String {
    Path::new(name)
        .with_extension(extension)
        .to_string_lossy()
        .into_owned()
}

fn video_error(error: VideoError) -> CommandError {
    CommandError::rejected(error.message_key(), format_error_chain(&error))
}

pub(super) fn command_error(error: DownloadError) -> CommandError {
    match &error {
        DownloadError::NotFound(_) => {
            CommandError::rejected(error.message_key(), error.to_string())
        }
        DownloadError::InvalidTransition(_)
        | DownloadError::InvalidValue(_)
        | DownloadError::InvalidFilename => {
            CommandError::rejected(error.message_key(), error.to_string())
        }
        _ => CommandError::handler(error.message_key(), error.to_string()),
    }
}

impl From<DownloadError> for CommandError {
    fn from(error: DownloadError) -> Self {
        command_error(error)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{mpsc, Semaphore};

    use super::*;
    use crate::features::downloads::commands::{
        CancelDownload, PauseDownload, RemoveDownload, ResumeDownload, RetryDownload,
        SetDownloadBandwidthLimit,
    };
    use crate::features::downloads::model::segment::{split, MIN_SEGMENT_SIZE};
    use crate::features::downloads::ports::SegmentLoad;
    use crate::features::downloads::ports::SegmentPersistence;
    use crate::features::downloads::service::test_support::*;
    use crate::ports::fs::StoragePort;

    fn enqueue_hls_with_subtitle() -> EnqueueDownload {
        let mut command = enqueue("https://example.test/movie.m3u8");
        command.video = Some(VideoSource::new(VideoFormat::Hls));
        command.companion_subtitle = Some(Url::parse("https://example.test/english.m3u8").unwrap());
        command
    }

    #[tokio::test]
    async fn subtitle_collision_selects_one_available_stem_for_both_downloads() {
        let fixture = video_fixture();
        fixture
            .probe
            .existing
            .lock()
            .unwrap()
            .insert(PathBuf::from("downloads").join("movie.vtt.part"));
        let mut command = enqueue_hls_with_subtitle();
        command.mode = EnqueueMode::Hold;

        fixture.service.apply(&command).await.unwrap();

        let rows = fixture.service.downloads();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].filename, "movie-1.mp4");
        assert_eq!(rows[1].filename, "movie-1.vtt");
        assert_ne!(rows[0].id, rows[1].id);
        assert!(rows.iter().all(|row| row.state == DownloadState::Added));
        assert!(rows[1].video.as_ref().unwrap().subtitle_only);
        assert_eq!(fixture.state.saves.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn deleting_either_download_keeps_the_other_file_and_row() {
        for removed_index in [0, 1] {
            let fixture = video_fixture();
            fixture
                .service
                .apply(&enqueue_hls_with_subtitle())
                .await
                .unwrap();
            fixture.service.wait_for_idle().await;
            let rows = fixture.service.downloads();
            let removed = &rows[removed_index];
            let kept = &rows[1 - removed_index];
            assert_eq!(removed.state, DownloadState::Completed);
            assert_eq!(kept.state, DownloadState::Completed);

            fixture
                .service
                .apply(&RemoveDownloads {
                    ids: vec![removed.id],
                    files: RemoveFiles::DeleteDestination,
                })
                .await
                .unwrap();

            assert!(fixture.service.download(removed.id).is_none());
            assert!(fixture.storage.contents(&removed.destination).is_none());
            assert_eq!(fixture.service.download(kept.id).unwrap().state, kept.state);
            assert!(fixture.storage.contents(&kept.destination).is_some());
        }
    }

    #[tokio::test]
    async fn either_download_can_complete_when_the_other_fails() {
        for subtitle_fails in [true, false] {
            let fixture = video_fixture();
            let mut command = enqueue_hls_with_subtitle();
            let unavailable = "https://example.test/unavailable.m3u8";
            if subtitle_fails {
                command.companion_subtitle = Some(Url::parse(unavailable).unwrap());
            } else {
                command.url = unavailable.to_owned();
            }

            fixture.service.apply(&command).await.unwrap();
            fixture.service.wait_for_idle().await;

            for download in fixture.service.downloads() {
                let expected = if download.source_url == unavailable {
                    DownloadState::Failed
                } else {
                    DownloadState::Completed
                };
                assert_eq!(download.state, expected);
            }
        }
    }

    #[tokio::test]
    async fn a_failed_queue_save_leaves_neither_download_added() {
        let fixture = video_fixture();
        fixture.state.fail_save.store(true, Ordering::SeqCst);

        assert!(fixture
            .service
            .apply(&enqueue_hls_with_subtitle())
            .await
            .is_err());
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn subtitle_only_confirmation_adds_one_vtt_download() {
        let fixture = video_fixture();
        let mut command = enqueue("https://example.test/english.m3u8");
        command.video = Some(VideoSource::subtitle(None));
        command.mode = EnqueueMode::Hold;

        fixture.service.apply(&command).await.unwrap();

        let rows = fixture.service.downloads();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].filename, "english.vtt");
    }

    #[tokio::test]
    async fn enqueue_resolves_filename_queues_and_completes() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut events = fixture.events.subscribe();

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");

        let running = fixture.service.downloads();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].filename, "file.bin");
        assert_eq!(running[0].state, DownloadState::Running);
        assert!(fixture.state.saves.load(Ordering::SeqCst) >= 2);

        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(view.downloaded, 5);
        assert_eq!(view.total, Some(5));
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
        let names = drain(&mut events);
        assert!(names.contains(&"DownloadQueued".to_owned()));
        assert!(names.contains(&"DownloadStarted".to_owned()));
        assert!(names.contains(&"DownloadCompleted".to_owned()));
        assert!(names.contains(&"QueueChanged".to_owned()));
    }

    #[tokio::test]
    async fn video_waits_for_the_same_slot_as_a_direct_download() {
        let (signal, mut started) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let http = MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, gate.clone());
        let fixture = fixture(http, 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue direct file");
        started.recv().await.expect("direct download started");
        let mut video = enqueue("https://example.test/watch");
        video.video = Some(VideoSource {
            format: VideoFormat::Dash,
            resolution: Some(720),
            origin: None,
            hls_variant: None,
            audio_only: false,
            subtitle_only: false,
        });
        video.video_estimated_bytes = Some(720_000);

        fixture.service.apply(&video).await.expect("enqueue video");
        let waiting = fixture.service.downloads()[1].clone();
        assert_eq!(waiting.state, DownloadState::Queued);
        assert_eq!(waiting.filename, "watch.mp4");
        assert_eq!(waiting.total, Some(720_000));
        assert!(waiting.total_estimated);
        assert_eq!(fixture.http.requests.lock().unwrap().len(), 1);

        gate.add_permits(2);
        fixture.service.wait_for_idle().await;
        let finished = fixture.service.downloads();
        assert_eq!(finished[0].state, DownloadState::Completed);
        assert_eq!(
            finished[1].last_error.as_deref(),
            Some("errors.video.invalid")
        );
    }

    #[tokio::test]
    async fn stalled_head_does_not_block_other_enqueues() {
        let (started, mut head_started) = mpsc::unbounded_channel();
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()])
                .blocking_head("https://example.test/slow.bin", started),
            1,
        );
        let slow_service = fixture.service.clone();
        let slow = tokio::spawn(async move {
            slow_service
                .apply(&enqueue("https://example.test/slow.bin"))
                .await
        });
        let blocked = head_started.recv().await.expect("slow HEAD started");
        assert_eq!(blocked, "https://example.test/slow.bin");

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            fixture
                .service
                .apply(&enqueue("https://example.test/fast.bin")),
        )
        .await;
        slow.abort();

        assert!(result.is_ok(), "second enqueue waited for the stalled HEAD");
        result.expect("timeout").expect("enqueue");
        assert!(fixture
            .service
            .downloads()
            .iter()
            .any(|view| view.filename == "fast.bin"));
    }

    #[tokio::test]
    async fn preview_reports_the_resolved_filename_and_size_without_queueing() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .probe
            .existing
            .lock()
            .expect("lock")
            .insert(PathBuf::from("chosen").join("file.bin"));

        let preview = fixture
            .service
            .preview("https://example.test/file.bin", Path::new("chosen"))
            .await
            .expect("preview");

        assert_eq!(preview.filename, "file-1.bin");
        assert_eq!(
            preview.kind,
            DownloadPreviewKind::File {
                total_size: Some(5),
            }
        );
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn preview_and_enqueue_each_send_one_head_for_a_direct_file() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let url = "https://example.test/file.bin";
        fixture
            .service
            .preview(url, Path::new("chosen"))
            .await
            .expect("preview");
        assert_eq!(fixture.http.head_requests.load(Ordering::Relaxed), 1);

        let mut command = enqueue(url);
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        assert_eq!(fixture.http.head_requests.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn hls_inspection_returns_the_injected_error() {
        let fixture = video_fixture();
        let url = Url::parse("https://example.test/stream.m3u8").expect("URL");

        let result = fixture.service.inspect_hls(&url, None).await;

        assert!(matches!(result, Err(VideoError::Unsupported)));
    }

    #[tokio::test]
    async fn dash_inspection_returns_the_injected_duration() {
        let fixture = video_fixture();
        let url = Url::parse("https://example.test/stream.mpd").expect("URL");

        let duration = fixture
            .service
            .inspect_dash(&url, None)
            .await
            .expect("DASH");

        assert_eq!(duration, VIDEO_OPTION.duration);
    }

    #[tokio::test]
    async fn preview_returns_the_injected_video_options() {
        let fixture = video_fixture();

        let preview = fixture
            .service
            .preview("https://example.test/stream.mpd", Path::new("chosen"))
            .await
            .expect("video preview");

        assert!(matches!(
            preview.kind,
            DownloadPreviewKind::Video { options, .. } if options == vec![VIDEO_OPTION]
        ));
    }

    #[tokio::test]
    async fn enqueue_uses_the_injected_video_size_estimate() {
        let fixture = video_fixture();
        let mut command = enqueue("https://example.test/stream.mpd");
        command.mode = EnqueueMode::Hold;

        fixture
            .service
            .apply(&command)
            .await
            .expect("enqueue video");

        assert_eq!(
            fixture.service.downloads()[0].total,
            VIDEO_OPTION.estimated_bytes
        );
    }

    #[tokio::test]
    async fn media_playlist_without_a_declared_height_still_has_a_video_preview() {
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\npart.m4s\n#EXT-X-ENDLIST\n";
        let fixture = fixture(MemoryHttp::new(vec![manifest.to_vec()]), 1);

        let preview = fixture
            .service
            .preview("https://example.test/stream.m3u8", Path::new("chosen"))
            .await
            .expect("video preview");

        assert_eq!(
            preview,
            DownloadPreview {
                filename: "stream.mp4".to_owned(),
                kind: DownloadPreviewKind::Video {
                    source: VideoSource {
                        format: VideoFormat::Hls,
                        resolution: None,
                        origin: None,
                        hls_variant: None,
                        audio_only: false,
                        subtitle_only: false,
                    },
                    options: vec![VideoOption {
                        resolution: None,
                        estimated_bytes: None,
                        duration: Some(std::time::Duration::from_secs(1)),
                        subtitles: Vec::new(),
                    }],
                },
            }
        );
    }

    #[tokio::test]
    async fn video_preview_selects_the_same_default_as_discovery() {
        let fixture = fixture(MemoryHttp::new(vec![DASH_CHOICES.to_vec()]), 1);
        let url = "https://example.test/stream.mpd";
        let preview = fixture
            .service
            .preview(url, Path::new("chosen"))
            .await
            .unwrap();
        let (discovered, _) = fixture
            .service
            .discover_video(&Url::parse(url).unwrap(), VideoFormat::Dash)
            .await
            .unwrap()
            .unwrap();
        let DownloadPreviewKind::Video { source, .. } = preview.kind else {
            panic!("expected video preview");
        };
        assert_eq!(source.resolution, Some(1080));
        assert_eq!(source, discovered);
    }

    const DASH_CHOICES: &[u8] = br#"<MPD mediaPresentationDuration="PT6S">
      <Period><AdaptationSet mimeType="video/mp4">
        <SegmentTemplate duration="2" initialization="$RepresentationID$/init.mp4"
          media="$RepresentationID$/$Number$.m4s"/>
        <Representation id="high" height="1080" bandwidth="2000"/>
        <Representation id="low" height="480" bandwidth="1000"/>
      </AdaptationSet></Period>
    </MPD>"#;

    #[tokio::test]
    async fn video_preview_preserves_an_explicit_resolution() {
        let fixture = fixture(MemoryHttp::new(vec![DASH_CHOICES.to_vec()]), 1);
        let source = VideoSource {
            resolution: Some(480),
            ..VideoSource::new(VideoFormat::Dash)
        };
        let preview = fixture
            .service
            .preview_with_source(
                "https://example.test/stream.mpd",
                Path::new("chosen"),
                Some(&source),
            )
            .await
            .unwrap();
        let DownloadPreviewKind::Video {
            source: selected, ..
        } = preview.kind
        else {
            panic!("expected video preview");
        };
        assert_eq!(selected, source);
    }

    #[tokio::test]
    async fn audio_only_source_preview_uses_the_m4a_extension() {
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\npart.m4s\n#EXT-X-ENDLIST\n";
        let fixture = fixture(MemoryHttp::new(vec![manifest.to_vec()]), 1);
        let source = VideoSource {
            format: VideoFormat::Hls,
            resolution: None,
            origin: None,
            hls_variant: None,
            audio_only: true,
            subtitle_only: false,
        };

        let preview = fixture
            .service
            .preview_with_source(
                "https://example.test/song.m3u8",
                Path::new("chosen"),
                Some(&source),
            )
            .await
            .expect("audio preview");

        assert_eq!(preview.filename, "song.m4a");
        assert_eq!(
            preview.kind,
            DownloadPreviewKind::Video {
                source,
                options: vec![VideoOption {
                    resolution: None,
                    estimated_bytes: None,
                    duration: Some(std::time::Duration::from_secs(1)),
                    subtitles: Vec::new(),
                }],
            }
        );
    }

    #[tokio::test]
    async fn audio_only_enqueue_uses_the_m4a_extension() {
        let fixture = fixture(MemoryHttp::new(vec![]), 1);
        let mut command = enqueue("https://example.test/song.m3u8");
        command.mode = EnqueueMode::Hold;
        command.video = Some(VideoSource {
            format: VideoFormat::Hls,
            resolution: None,
            origin: None,
            hls_variant: None,
            audio_only: true,
            subtitle_only: false,
        });
        command.filename = Some("song.mp3".to_owned());

        fixture
            .service
            .apply(&command)
            .await
            .expect("enqueue audio");

        assert_eq!(fixture.service.downloads()[0].filename, "song.m4a");
    }

    #[tokio::test]
    async fn extensionless_playlist_preview_includes_the_estimate() {
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n#EXT-X-BYTERANGE:8192@0\npart.m4s\n#EXT-X-ENDLIST\n";
        let mut http = MemoryHttp::new(vec![manifest.to_vec()]);
        http.content_type = Some("application/vnd.apple.mpegurl".to_owned());
        let fixture = fixture(http, 1);

        let preview = fixture
            .service
            .preview(
                "https://example.test/playlist/794326?token=secret",
                Path::new("chosen"),
            )
            .await
            .expect("video preview");

        assert_eq!(
            preview.kind,
            DownloadPreviewKind::Video {
                source: VideoSource {
                    format: VideoFormat::Hls,
                    resolution: None,
                    origin: None,
                    hls_variant: None,
                    audio_only: false,
                    subtitle_only: false,
                },
                options: vec![VideoOption {
                    resolution: None,
                    estimated_bytes: Some(8192),
                    duration: Some(std::time::Duration::from_secs(1)),
                    subtitles: Vec::new(),
                }],
            }
        );
    }

    #[tokio::test]
    async fn extensionless_playlist_enqueues_as_a_video_without_a_source_hint() {
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n\
            #EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\npart.m4s\n#EXT-X-ENDLIST\n";
        let mut http = MemoryHttp::new(vec![manifest.to_vec()]);
        http.content_type = Some("application/vnd.apple.mpegurl".to_owned());
        let fixture = fixture(http, 1);
        let mut command = enqueue("https://example.test/playlist/794326?token=secret");
        command.mode = EnqueueMode::Hold;

        fixture
            .service
            .apply(&command)
            .await
            .expect("enqueue video");

        let downloads = fixture.service.downloads();
        assert_eq!(
            downloads[0].video.as_ref().map(|source| source.format),
            Some(VideoFormat::Hls)
        );
    }

    #[tokio::test]
    async fn held_video_has_a_size_estimate_before_transfer() {
        let manifest = b"#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:4\n\
            #EXTINF:4,\n#EXT-X-BYTERANGE:8192@0\nmedia.ts\n#EXT-X-ENDLIST\n";
        let fixture = fixture(MemoryHttp::new(vec![manifest.to_vec()]), 1);
        let mut command = enqueue("https://example.test/stream.m3u8");
        command.mode = EnqueueMode::Hold;

        fixture
            .service
            .apply(&command)
            .await
            .expect("enqueue video");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].total, Some(8192));
        assert!(downloads[0].total_estimated);
    }

    #[tokio::test]
    async fn segment_override_applies_only_to_one_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture.service.set_segment_count(6);
        let mut first = enqueue("https://example.test/first.bin");
        first.mode = EnqueueMode::Hold;
        first.segment_count = Some(8);
        let mut second = enqueue("https://example.test/second.bin");
        second.mode = EnqueueMode::Hold;

        fixture.service.apply(&first).await.expect("first");
        fixture.service.apply(&second).await.expect("second");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].segments_max, 8);
        assert_eq!(downloads[1].segments_max, 6);
    }

    #[tokio::test]
    async fn hold_mode_adds_the_entry_in_added_without_starting() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut events = fixture.events.subscribe();
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].state, DownloadState::Added);
        assert_eq!(downloads[0].file_path(), part_destination());
        assert_eq!(fixture.storage.contents(&destination()), None);
        assert!(fixture.storage.contents(&part_destination()).is_none());
        let names = drain(&mut events);
        assert!(!names.contains(&"DownloadStarted".to_owned()));
    }

    #[tokio::test]
    async fn added_download_restores_without_flushing_or_starting() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        let mut events = fixture.events.subscribe();

        let report = fixture.service.restore().expect("restore");
        fixture.service.wait_for_idle().await;

        assert_eq!(report.restored, 1);
        let restored = fixture.service.download(id).expect("restored download");
        assert_eq!(restored.state, DownloadState::Added);
        assert!(!drain(&mut events).contains(&"DownloadStarted".to_owned()));
    }

    #[tokio::test]
    async fn failed_enqueue_save_leaves_no_download_to_conflict_with_retry() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.state.fail_save.store(true, Ordering::SeqCst);

        let failure = fixture.service.apply(&command).await;

        assert!(matches!(failure, Err(CommandError::Handler { .. })));
        assert!(fixture.service.downloads().is_empty());

        fixture.state.fail_save.store(false, Ordering::SeqCst);
        fixture.service.apply(&command).await.expect("retry");

        assert_eq!(fixture.service.downloads()[0].filename, "file.bin");
    }

    #[tokio::test]
    async fn resume_starts_an_added_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        fixture.service.apply(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Added)
        );

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn duplicate_queued_downloads_receive_distinct_destinations() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;

        fixture
            .service
            .apply(&command)
            .await
            .expect("first enqueue");
        fixture
            .service
            .apply(&command)
            .await
            .expect("second enqueue");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads.len(), 2);
        assert_eq!(downloads[0].filename, "file.bin");
        assert_eq!(downloads[0].destination, destination());
        assert_eq!(downloads[1].filename, "file-1.bin");
        assert_eq!(
            downloads[1].destination,
            PathBuf::from("downloads").join("file-1.bin")
        );
    }

    #[tokio::test]
    async fn explicit_filenames_must_be_single_components() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        command.directory = Some(PathBuf::from("chosen"));

        for name in [
            "/scratch/file.bin",
            r"C:\scratch\file.bin",
            "../file.bin",
            r"..\file.bin",
            "file.ext/sub.bin",
            r"file.ext\sub.bin",
            ".",
            "..",
        ] {
            command.filename = Some(name.to_owned());
            let error = fixture
                .service
                .apply(&command)
                .await
                .expect_err("invalid filename must be rejected");
            assert!(matches!(
                error,
                CommandError::Rejected { message_key, .. }
                    if message_key == "errors.download.invalid_filename"
            ));
        }
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn duplicate_explicit_filenames_avoid_queued_destinations() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        command.filename = Some("renamed.bin".to_owned());

        fixture
            .service
            .apply(&command)
            .await
            .expect("first enqueue");
        fixture
            .service
            .apply(&command)
            .await
            .expect("second enqueue");

        let downloads = fixture.service.downloads();
        assert_eq!(downloads[0].filename, "renamed.bin");
        assert_eq!(downloads[1].filename, "renamed-1.bin");
    }

    #[tokio::test]
    async fn explicit_directory_and_filename_override_the_resolved_target() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let expected = PathBuf::from("chosen").join("renamed.bin");
        let mut command = enqueue("https://example.test/file.bin");
        command.directory = Some(PathBuf::from("chosen"));
        command.filename = Some("renamed.bin".to_owned());

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        assert_eq!(fixture.service.downloads()[0].destination, expected);
        assert_eq!(fixture.storage.contents(&expected), Some(b"hello".to_vec()));
    }

    #[tokio::test]
    async fn explicit_filename_also_avoids_an_existing_part_file() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .probe
            .existing
            .lock()
            .expect("lock")
            .insert(PathBuf::from("chosen").join("renamed.bin.part"));
        let mut command = enqueue("https://example.test/file.bin");
        command.directory = Some(PathBuf::from("chosen"));
        command.filename = Some("renamed.bin".to_owned());

        fixture.service.apply(&command).await.expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.filename, "renamed-1.bin");
        assert_eq!(view.destination, PathBuf::from("chosen/renamed-1.bin"));
        assert_eq!(
            fixture
                .storage
                .contents(&PathBuf::from("chosen/renamed-1.bin")),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn preview_rejects_malformed_links() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);

        let result = fixture
            .service
            .preview("not a url", Path::new("downloads"))
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
    }

    #[tokio::test]
    async fn enqueue_rejects_unsupported_scheme_and_malformed_urls() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);

        let scheme = fixture
            .service
            .apply(&enqueue("ftp://example.test/file.bin"))
            .await;
        let malformed = fixture.service.apply(&enqueue("not a url")).await;

        assert!(matches!(scheme, Err(CommandError::Rejected { .. })));
        assert!(matches!(malformed, Err(CommandError::Rejected { .. })));
        assert!(fixture.service.downloads().is_empty());
    }

    #[tokio::test]
    async fn pause_keeps_partial_data_and_state_for_resume() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Paused);
        assert!(view.last_error.is_none());
        assert_eq!(view.downloaded, 5);
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert!(fixture.storage.contents(&destination()).is_none());
    }

    #[tokio::test]
    async fn pausing_rejects_resume_cancel_and_remove() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        let resume = fixture.service.apply(&ResumeDownload { id }).await;
        let cancel = fixture.service.apply(&CancelDownload { id }).await;
        let remove = fixture.service.apply(&RemoveDownload { id }).await;

        assert!(matches!(resume, Err(CommandError::Rejected { .. })));
        assert!(matches!(cancel, Err(CommandError::Rejected { .. })));
        assert!(matches!(remove, Err(CommandError::Rejected { .. })));
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Pausing)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );
    }

    #[tokio::test]
    async fn queued_pause_goes_directly_to_paused() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        fixture
            .service
            .apply(&enqueue("https://example.test/second.bin"))
            .await
            .expect("second");
        let id = fixture.service.downloads()[1].id;

        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");

        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );

        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Paused)
        );
    }

    #[tokio::test]
    async fn resume_moves_paused_to_queued_and_completes() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec(), b"world".to_vec()])
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .apply(&PauseDownload { id })
            .await
            .expect("pause");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"helloworld".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
    }

    #[tokio::test]
    async fn cancel_is_terminal_and_keeps_partial_data() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&CancelDownload { id })
            .await
            .expect("cancel");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Cancelled);
        assert!(fixture.storage.contents(&part_destination()).is_some());
        assert!(fixture.storage.contents(&destination()).is_none());
    }

    #[tokio::test]
    async fn retry_after_failure_queues_again_and_clears_the_error() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture.http.fail_with(404);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;
        let failed = fixture.service.download(id).expect("download");
        assert_eq!(failed.state, DownloadState::Failed);
        assert!(failed.last_error.is_some());

        fixture.http.succeed();
        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert!(view.last_error.is_none());
    }

    #[tokio::test]
    async fn remove_deletes_partial_data_and_segment_state() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        let mut events = fixture.events.subscribe();
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownload { id })
            .await
            .expect("remove");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert!(fixture.service.download(id).is_none());
        assert!(fixture.storage.contents(&destination()).is_none());
        assert!(fixture.storage.contents(&part_destination()).is_none());
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
        assert!(drain(&mut events).contains(&"DownloadRemoved".to_owned()));
    }

    #[tokio::test]
    async fn failed_removal_save_leaves_the_transfer_running() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        fixture.state.fail_save.store(true, Ordering::SeqCst);

        let result = fixture.service.apply(&RemoveDownload { id }).await;
        assert!(result.is_err());
        fixture.state.fail_save.store(false, Ordering::SeqCst);
        gate.add_permits(1);
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.service.wait_for_idle(),
        )
        .await
        .expect("transfer still finishes after failed removal");
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Completed)
        );
    }

    #[tokio::test]
    async fn removing_a_running_segmented_download_leaves_no_checkpoint() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let fixture = fixture_with_segment_count(
            MemoryHttp::new(vec![vec![1; 2 * MIN_SEGMENT_SIZE as usize]])
                .ranges(true)
                .gated(signal, Arc::new(Semaphore::new(0))),
            1,
            2,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first segment chunk");
        let download = &fixture.service.downloads()[0];
        assert_eq!(download.state, DownloadState::Running);
        let id = download.id;
        fixture
            .segments
            .save(id, &split(download.total, 2))
            .expect("seed existing checkpoint");

        let remove = RemoveDownloads {
            ids: vec![id],
            files: RemoveFiles::KeepDestination,
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fixture.service.apply(&remove),
        )
        .await
        .expect("removal must stop the blocked transfer")
        .expect("remove selected");

        assert_eq!(
            fixture.segments.load(id).expect("load checkpoint"),
            SegmentLoad::Missing
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
        assert!(fixture.service.download(id).is_none());
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture
                .segments
                .load(id)
                .expect("load checkpoint after idle"),
            SegmentLoad::Missing
        );
    }

    #[tokio::test]
    async fn remove_selected_keeping_destination_removes_completed_download_only() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownloads {
                ids: vec![id],
                files: RemoveFiles::KeepDestination,
            })
            .await
            .expect("remove selected");

        assert!(fixture.service.download(id).is_none());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn remove_selected_deleting_files_removes_destination_and_partial_data() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .storage
            .write_at(&destination(), 0, b"existing")
            .expect("seed destination");
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&RemoveDownloads {
                ids: vec![id],
                files: RemoveFiles::DeleteDestination,
            })
            .await
            .expect("remove selected");
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;

        assert!(fixture.service.download(id).is_none());
        assert!(fixture.storage.contents(&destination()).is_none());
        assert!(fixture.storage.contents(&part_destination()).is_none());
        assert!(fixture.segments.deletes.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn remove_selected_deletes_every_listed_download() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 2);
        fixture
            .service
            .apply(&EnqueueDownload {
                filename: Some("first.bin".to_owned()),
                ..enqueue("https://example.test/file.bin")
            })
            .await
            .expect("first");
        fixture
            .service
            .apply(&EnqueueDownload {
                filename: Some("second.bin".to_owned()),
                ..enqueue("https://example.test/other.bin")
            })
            .await
            .expect("second");
        fixture.service.wait_for_idle().await;
        let ids: Vec<DownloadId> = fixture
            .service
            .downloads()
            .iter()
            .map(|download| download.id)
            .collect();

        fixture
            .service
            .apply(&RemoveDownloads {
                ids,
                files: RemoveFiles::DeleteDestination,
            })
            .await
            .expect("remove selected");

        assert!(fixture.service.downloads().is_empty());
        assert!(fixture
            .storage
            .contents(&PathBuf::from("downloads").join("first.bin"))
            .is_none());
        assert!(fixture
            .storage
            .contents(&PathBuf::from("downloads").join("second.bin"))
            .is_none());
    }

    #[tokio::test]
    async fn invalid_commands_return_typed_errors_without_state_change() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        let missing = fixture
            .service
            .apply(&PauseDownload {
                id: DownloadId::from_uuid(uuid::Uuid::from_u128(99)),
            })
            .await;
        let illegal = fixture.service.apply(&PauseDownload { id }).await;

        assert!(matches!(missing, Err(CommandError::Rejected { .. })));
        assert!(matches!(illegal, Err(CommandError::Rejected { .. })));
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Completed)
        );
    }

    #[tokio::test]
    async fn per_download_bandwidth_limit_is_stored() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        fixture
            .service
            .apply(&SetDownloadBandwidthLimit {
                id,
                limit: Some(100),
            })
            .await
            .expect("limit");

        assert_eq!(
            fixture
                .service
                .download(id)
                .map(|view| view.bandwidth_limit),
            Some(Some(100))
        );
    }

    #[tokio::test]
    async fn zero_per_download_bandwidth_limit_is_rejected() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;
        let id = fixture.service.downloads()[0].id;

        let result = fixture
            .service
            .apply(&SetDownloadBandwidthLimit { id, limit: Some(0) })
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
    }
}

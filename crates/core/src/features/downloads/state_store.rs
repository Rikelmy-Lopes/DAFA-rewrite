//! `downloads.json` persistence and restore mapping.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use url::Url;

use crate::features::downloads::error::DownloadError;
use crate::features::downloads::model::download::{Download, RetryAction};
use crate::features::downloads::model::progress::Progress;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::state::DownloadState;
use crate::features::downloads::ports::{DownloadStatePersistence, RestoredDownloads};
use crate::features::video_downloads::VideoSource;
use crate::ids::DownloadId;
use crate::ports::fs::FileSystem;

#[derive(Debug, Serialize, Deserialize)]
struct StateFile {
    downloads: Vec<DownloadRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct DownloadRecord {
    id: DownloadId,
    source_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    video: Option<VideoSource>,
    destination: String,
    filename: String,
    bandwidth_limit: Option<u64>,
    state: DownloadState,
    downloaded: u64,
    total: Option<u64>,
    total_estimated: bool,
    completed_parts: u32,
    total_parts: u32,
    elapsed_seconds: i64,
    segment_count: u32,
    supports_ranges: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    representation: Option<crate::ports::net::Representation>,
    last_error: Option<String>,
    retry_action: RetryAction,
    created_at: i64,
    updated_at: i64,
}

impl DownloadRecord {
    fn from_download(download: &Download) -> Self {
        Self {
            id: download.id,
            source_url: download.source_url.to_string(),
            video: download.video.clone(),
            destination: download.destination.to_string_lossy().into_owned(),
            filename: download.filename.clone(),
            bandwidth_limit: download.bandwidth_limit,
            state: download.state,
            downloaded: download.progress.downloaded(),
            total: download.progress.total(),
            total_estimated: download.progress.total_estimated(),
            completed_parts: download.progress.completed_parts(),
            total_parts: download.progress.total_parts(),
            elapsed_seconds: download.progress.elapsed().whole_seconds().max(0),
            segment_count: download.segment_count,
            supports_ranges: download.supports_ranges,
            representation: download.representation.clone(),
            last_error: download.last_error.clone(),
            retry_action: download.retry_action,
            created_at: download.created_at.unix_timestamp(),
            updated_at: download.updated_at.unix_timestamp(),
        }
    }

    fn into_download(self) -> Option<Download> {
        let state = self.state.restored()?;
        let source_url = Url::parse(&self.source_url).ok()?;
        let created_at = OffsetDateTime::from_unix_timestamp(self.created_at).ok()?;
        let updated_at = OffsetDateTime::from_unix_timestamp(self.updated_at).ok()?;
        let mut download = Download::new(
            self.id,
            source_url,
            PathBuf::from(self.destination),
            self.filename,
            self.segment_count,
            created_at,
        );
        download.bandwidth_limit = self.bandwidth_limit;
        download.video = self.video;
        download.supports_ranges = self.supports_ranges;
        download.representation = self.representation;
        download.state = state;
        download.progress = if self.total_estimated {
            Progress::estimated(self.total)
        } else {
            Progress::new(self.total)
        };
        let elapsed = time::Duration::seconds(self.elapsed_seconds.max(0));
        let _ = download
            .progress
            .record(self.downloaded, self.total, elapsed, 0);
        download
            .progress
            .set_parts(self.completed_parts, self.total_parts);
        download.retry_action = self.retry_action;
        download.last_error = self.last_error;
        download.updated_at = updated_at;
        Some(download)
    }
}

/// JSON adapter for `downloads.json`.
#[derive(Debug, Clone)]
pub struct DownloadStateStore<F: FileSystem> {
    file_system: Arc<F>,
    path: PathBuf,
}

impl<F: FileSystem> DownloadStateStore<F> {
    /// Creates a store for one state file path.
    #[must_use]
    pub fn new(file_system: Arc<F>, path: PathBuf) -> Self {
        Self { file_system, path }
    }

    /// Loads and restores the queue.
    ///
    /// A missing or unreadable file yields an empty queue with a warning, never
    /// a partial queue.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::Storage`] only when the file exists but cannot
    /// be read.
    pub fn load(&self) -> Result<RestoredDownloads, DownloadError> {
        let text = self
            .file_system
            .read_to_string(&self.path)
            .map_err(|error| DownloadError::Storage(error.to_string()))?;
        let Some(text) = text else {
            tracing::debug!(
                path = %self.path.display(),
                "download state file is missing; starting an empty queue"
            );
            return Ok(RestoredDownloads {
                queue: Queue::new(),
                warning: Some("downloads.warning.missing_state"),
            });
        };
        let file = match serde_json::from_str::<StateFile>(&text) {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %crate::logging::format_error_chain(&error),
                    "download state file is corrupt; starting an empty queue"
                );
                return Ok(RestoredDownloads {
                    queue: Queue::new(),
                    warning: Some("downloads.warning.corrupt_state"),
                });
            }
        };
        let mut queue = Queue::new();
        for record in file.downloads {
            let id = record.id;
            if let Some(download) = record.into_download() {
                queue.add(download);
            } else {
                tracing::warn!(
                    id = %id,
                    path = %self.path.display(),
                    "download record is invalid and was skipped"
                );
            }
        }
        Ok(RestoredDownloads {
            queue,
            warning: None,
        })
    }

    /// Saves the queue atomically.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::Storage`] when serialization or the write fails.
    pub fn save(&self, queue: &Queue) -> Result<(), DownloadError> {
        let file = StateFile {
            downloads: queue
                .ordered()
                .iter()
                .map(DownloadRecord::from_download)
                .collect(),
        };
        let encoded = serde_json::to_vec_pretty(&file).map_err(|error| {
            DownloadError::Storage(format!("serialize {}: {error}", self.path.display()))
        })?;
        self.file_system
            .write_atomic(&self.path, &encoded)
            .map_err(|error| DownloadError::Storage(error.to_string()))
    }
}

impl<F: FileSystem + 'static> DownloadStatePersistence for DownloadStateStore<F> {
    fn load(&self) -> Result<RestoredDownloads, DownloadError> {
        Self::load(self)
    }

    fn save(&self, queue: &Queue) -> Result<(), DownloadError> {
        Self::save(self, queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::video_downloads::{VideoFormat, VideoOutputKind};
    use crate::ports::fs::StdFileSystem;

    fn download(seed: u128, state: DownloadState, created: i64) -> Download {
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(seed)),
            Url::parse("https://example.test/file.bin").expect("url"),
            PathBuf::from("file.bin"),
            "file.bin".to_owned(),
            4,
            OffsetDateTime::from_unix_timestamp(created).expect("time"),
        );
        download.state = state;
        download.bandwidth_limit = Some(100);
        download.supports_ranges = true;
        download.last_error = Some("earlier failure".to_owned());
        download
            .progress
            .record(10, Some(100), time::Duration::seconds(2), 5)
            .expect("progress");
        download
    }

    fn store() -> (tempfile::TempDir, DownloadStateStore<StdFileSystem>) {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("downloads.json");
        (
            directory,
            DownloadStateStore::new(Arc::new(StdFileSystem), path),
        )
    }

    #[test]
    fn round_trip_preserves_every_documented_field() {
        let (_directory, store) = store();
        let mut queue = Queue::new();
        let mut item = download(1, DownloadState::Completed, 10);
        item.representation =
            crate::ports::net::Representation::new(item.source_url.clone(), "\"v1\"");
        queue.add(item);

        store.save(&queue).expect("save");
        let restored = store.load().expect("load");

        let item = &restored.queue.ordered()[0];
        assert_eq!(item.id, queue.ordered()[0].id);
        assert_eq!(item.source_url.as_str(), "https://example.test/file.bin");
        assert_eq!(item.filename, "file.bin");
        assert_eq!(item.bandwidth_limit, Some(100));
        assert_eq!(item.state, DownloadState::Completed);
        assert_eq!(item.progress.downloaded(), 10);
        assert_eq!(item.progress.total(), Some(100));
        assert_eq!(item.progress.elapsed(), time::Duration::seconds(2));
        assert!(item.supports_ranges);
        assert_eq!(item.representation, queue.ordered()[0].representation);
        assert_eq!(item.last_error.as_deref(), Some("earlier failure"));
        assert!(restored.warning.is_none());
    }

    #[test]
    fn round_trip_preserves_an_estimated_total() {
        let (_directory, store) = store();
        let mut queue = Queue::new();
        let mut item = download(1, DownloadState::Paused, 10);
        item.progress = Progress::estimated(Some(200));
        item.progress
            .record_estimated(10, Some(200), time::Duration::seconds(2), 5)
            .expect("progress");
        item.progress.set_parts(3, 8);
        queue.add(item);

        store.save(&queue).expect("save");
        let restored = store.load().expect("load");

        let item = &restored.queue.ordered()[0];
        assert_eq!(item.progress.total(), Some(200));
        assert!(item.progress.total_estimated());
        assert_eq!(item.progress.completed_parts(), 3);
        assert_eq!(item.progress.total_parts(), 8);
    }

    #[test]
    fn round_trip_preserves_each_video_output_kind_and_its_source() {
        let (_directory, store) = store();
        let mut queue = Queue::new();
        let origin = crate::ports::net::HttpOrigin::parse("https://player.example");
        let sources = [
            VideoSource {
                resolution: Some(720),
                origin: origin.clone(),
                hls_variant: Some(Url::parse("https://cdn.example/video.m3u8").unwrap()),
                ..VideoSource::new(VideoFormat::Hls)
            },
            VideoSource {
                origin: origin.clone(),
                output_kind: VideoOutputKind::Audio,
                ..VideoSource::new(VideoFormat::Hls)
            },
            VideoSource::subtitle(origin),
        ];
        for (seed, source) in (1..).zip(&sources) {
            let mut item = download(seed, DownloadState::Paused, 10);
            item.video = Some(source.clone());
            queue.add(item);
        }

        store.save(&queue).expect("save");
        let restored = store.load().expect("load");

        let actual: Vec<_> = restored
            .queue
            .ordered()
            .iter()
            .map(|item| item.video.as_ref().unwrap())
            .collect();
        assert_eq!(actual, sources.iter().collect::<Vec<_>>());
    }

    #[test]
    fn typed_retry_action_survives_a_display_key_change() {
        let mut item = download(1, DownloadState::Failed, 10);
        item.retry_action = RetryAction::ChooseResolution;
        item.last_error = Some("replacement.display.key".to_owned());

        let record = serde_json::to_value(DownloadRecord::from_download(&item)).unwrap();
        let restored: DownloadRecord = serde_json::from_value(record).unwrap();

        assert_eq!(
            restored.into_download().unwrap().retry_action,
            RetryAction::ChooseResolution
        );
    }

    #[test]
    fn video_record_can_omit_origin_and_variant() {
        let source: VideoSource =
            serde_json::from_str(r#"{"format":"hls","resolution":720,"audio_only":false}"#)
                .unwrap();

        assert_eq!(source.origin, None);
        assert_eq!(source.hls_variant, None);
        assert_eq!(source.output_kind, VideoOutputKind::Video);
    }

    #[test]
    fn video_record_keeps_the_legacy_output_fields() {
        for (audio_only, subtitle_only, kind) in [
            (false, false, VideoOutputKind::Video),
            (true, false, VideoOutputKind::Audio),
            (false, true, VideoOutputKind::Subtitle),
        ] {
            let legacy = serde_json::json!({
                "format": "hls",
                "resolution": null,
                "audio_only": audio_only,
                "subtitle_only": subtitle_only,
            });
            let source: VideoSource = serde_json::from_value(legacy.clone()).unwrap();

            assert_eq!(source.output_kind, kind);
            assert_eq!(serde_json::to_value(source).unwrap(), legacy);
        }
    }

    #[test]
    fn legacy_video_record_with_both_flags_keeps_subtitle_precedence() {
        let source: VideoSource =
            serde_json::from_str(r#"{"format":"hls","audio_only":true,"subtitle_only":true}"#)
                .unwrap();

        assert_eq!(source.output_kind, VideoOutputKind::Subtitle);
    }

    #[test]
    fn restore_mapping_matches_the_persistence_table() {
        let (_directory, store) = store();
        let mut queue = Queue::new();
        for (seed, state) in [
            (1, DownloadState::Added),
            (2, DownloadState::Queued),
            (3, DownloadState::Running),
            (4, DownloadState::Pausing),
            (5, DownloadState::Paused),
            (6, DownloadState::Completed),
            (7, DownloadState::Failed),
            (8, DownloadState::Cancelled),
        ] {
            queue.add(download(seed, state, seed as i64));
        }

        store.save(&queue).expect("save");
        let restored = store.load().expect("load");

        let states: Vec<DownloadState> = restored
            .queue
            .ordered()
            .iter()
            .map(|item| item.state)
            .collect();
        assert_eq!(states.len(), 8);
        assert_eq!(
            states,
            vec![
                DownloadState::Added,
                DownloadState::Paused,
                DownloadState::Paused,
                DownloadState::Paused,
                DownloadState::Paused,
                DownloadState::Completed,
                DownloadState::Failed,
                DownloadState::Cancelled,
            ]
        );
    }

    #[test]
    fn missing_required_record_field_reports_corrupt_state() {
        let (directory, store) = store();
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Paused, 10));
        store.save(&queue).expect("save");
        let path = directory.path().join("downloads.json");
        let text = std::fs::read_to_string(&path).expect("read");
        let file: serde_json::Value = serde_json::from_str(&text).expect("json");

        for field in [
            "total_estimated",
            "completed_parts",
            "total_parts",
            "elapsed_seconds",
            "supports_ranges",
            "retry_action",
        ] {
            let mut incomplete = file.clone();
            let record = incomplete["downloads"][0].as_object_mut().expect("record");
            assert!(record.remove(field).is_some(), "{field}");
            std::fs::write(&path, serde_json::to_vec(&incomplete).expect("encode")).expect("write");

            let restored = store.load().expect("load");

            assert!(restored.queue.is_empty(), "{field}");
            assert_eq!(
                restored.warning,
                Some("downloads.warning.corrupt_state"),
                "{field}"
            );
        }
    }

    #[test]
    fn missing_file_yields_an_empty_queue_and_a_warning() {
        let (_directory, store) = store();

        let restored = store.load().expect("load");

        assert!(restored.queue.is_empty());
        assert_eq!(restored.warning, Some("downloads.warning.missing_state"));
    }

    #[test]
    fn corrupt_file_yields_an_empty_queue_and_a_warning() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("downloads.json");
        std::fs::write(&path, "{not json").expect("write");
        let store = DownloadStateStore::new(Arc::new(StdFileSystem), path);

        let restored = store.load().expect("load");

        assert!(restored.queue.is_empty());
        assert_eq!(restored.warning, Some("downloads.warning.corrupt_state"));
    }

    #[test]
    fn atomic_save_leaves_no_temporary_file() {
        let (directory, store) = store();
        store.save(&Queue::new()).expect("save");

        assert!(directory.path().join("downloads.json").exists());
        assert!(!directory.path().join("downloads.json.tmp").exists());
    }

    #[test]
    fn added_state_is_written_to_json() {
        let (directory, store) = store();
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Added, 1));

        store.save(&queue).expect("save");

        let text = std::fs::read_to_string(directory.path().join("downloads.json")).expect("read");
        let file: StateFile = serde_json::from_str(&text).expect("decode");
        assert_eq!(file.downloads.len(), 1);
        assert_eq!(file.downloads[0].state, DownloadState::Added);
    }
}

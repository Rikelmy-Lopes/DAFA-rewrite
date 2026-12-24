//! Persists and recovers the resume state of one download.

use std::path::Path;
use std::sync::Arc;

use crate::features::downloads::model::segment::Segment;
use crate::features::downloads::ports::SegmentPersistence;
use crate::features::downloads::segment_store::{resume_plan, ResumePlan, SegmentLoad};
use crate::features::downloads::transfer::{ResumeSource, ResumeState, SegmentCheckpoint};
use crate::ids::DownloadId;
use crate::logging::format_error_chain;
use crate::ports::fs::{StorageError, StoragePort};

/// Persists and recovers the resume state of a download.
pub(super) struct StoreCheckpoint {
    pub(super) segments: Arc<dyn SegmentPersistence>,
    pub(super) storage: Arc<dyn StoragePort>,
}

impl SegmentCheckpoint for StoreCheckpoint {
    fn checkpoint(&self, id: DownloadId, segments: &[Segment]) {
        if let Err(error) = self.segments.save(id, segments) {
            tracing::warn!(
                id = %id,
                error = %format_error_chain(&error),
                "segment checkpoint failed"
            );
        }
    }
}

impl ResumeSource for StoreCheckpoint {
    fn resume(&self, id: DownloadId, destination: &Path) -> Option<ResumeState> {
        let ReadCheckpoint {
            file_len,
            plan,
            has_saved_segments,
        } = read_checkpoint(
            self.segments.as_ref(),
            self.storage.as_ref(),
            id,
            destination,
        );
        if plan.restart_all && has_saved_segments {
            return Some(self.restart(destination, id));
        }
        let segments = plan.segments;
        let resume_from = if segments.is_empty() {
            file_len
        } else {
            segments.iter().map(|segment| segment.offset).sum()
        };
        Some(ResumeState {
            resume_from,
            segments,
        })
    }
}

/// On-disk data used to choose a resume offset.
pub(super) struct ReadCheckpoint {
    pub(super) file_len: u64,
    pub(super) plan: ResumePlan,
    pub(super) has_saved_segments: bool,
}

/// Reads and validates a checkpoint without modifying the partial file.
pub(super) fn read_checkpoint(
    persistence: &dyn SegmentPersistence,
    storage: &dyn StoragePort,
    id: DownloadId,
    destination: &Path,
) -> ReadCheckpoint {
    let saved = load_saved_segments(persistence, id).unwrap_or_default();
    let file_len = match storage.len(destination) {
        Ok(length) => length,
        Err(StorageError::NotFound(_)) => 0,
        Err(error) => {
            tracing::warn!(
                id = %id,
                path = %destination.display(),
                error = %format_error_chain(&error),
                "resume length could not be read; using zero"
            );
            0
        }
    };
    ReadCheckpoint {
        file_len,
        plan: resume_plan(&saved, file_len),
        has_saved_segments: !saved.is_empty(),
    }
}

/// Loads saved segments, preserving the distinction between empty and unavailable.
pub(super) fn load_saved_segments(
    persistence: &dyn SegmentPersistence,
    id: DownloadId,
) -> Option<Vec<Segment>> {
    match persistence.load(id) {
        Ok(SegmentLoad::Loaded(segments)) => Some(segments),
        Ok(SegmentLoad::Missing) => None,
        Ok(SegmentLoad::Corrupt) => {
            tracing::warn!(id = %id, "segment checkpoint is corrupt");
            None
        }
        Err(error) => {
            tracing::warn!(
                id = %id,
                error = %format_error_chain(&error),
                "segment checkpoint could not be read"
            );
            None
        }
    }
}

impl StoreCheckpoint {
    fn restart(&self, destination: &Path, id: DownloadId) -> ResumeState {
        if let Err(error) = self.storage.truncate(destination, 0) {
            tracing::warn!(
                id = %id,
                path = %destination.display(),
                error = %format_error_chain(&error),
                "incompatible partial data could not be truncated; restarting from zero"
            );
        }
        ResumeState {
            resume_from: 0,
            segments: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;

    use time::OffsetDateTime;
    use tokio::sync::{mpsc, Semaphore};
    use url::Url;

    use super::*;
    use crate::features::downloads::commands::{
        EnqueueDownload, EnqueueMode, ResumeDownload, RetryDownload,
    };
    use crate::features::downloads::model::download::Download;
    use crate::features::downloads::model::progress::Progress;
    use crate::features::downloads::model::queue::Queue;
    use crate::features::downloads::model::segment::SegmentStatus;
    use crate::features::downloads::model::state::DownloadState;
    use crate::features::downloads::service::test_support::*;
    use crate::i18n::catalog::Catalog;
    use crate::ports::net::{ByteRange, HttpError};

    #[tokio::test]
    async fn interrupted_body_resumes_without_restarting_the_download() {
        let http = MemoryHttp::new(vec![b"hel".to_vec(), b"lo".to_vec()]).ranges(true);
        http.interrupt_once();
        let fixture = fixture(http, 1);

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.downloads()[0].clone();
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(3, 5)))
        );
    }

    #[tokio::test]
    async fn retry_resumes_from_the_saved_partial_file() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hel".to_vec(), b"lo".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );

        fixture
            .service
            .apply(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        first_chunk.recv().await.expect("first chunk");
        let id = fixture.service.downloads()[0].id;
        assert_eq!(
            fixture.storage.contents(&part_destination()),
            Some(b"hel".to_vec())
        );

        *fixture.storage.fail_writes.lock().expect("lock") = true;
        gate.add_permits(1);
        fixture.service.wait_for_idle().await;
        assert_eq!(
            fixture.service.download(id).map(|view| view.state),
            Some(DownloadState::Failed)
        );
        assert!(fixture.storage.contents(&part_destination()).is_some());

        *fixture.storage.fail_writes.lock().expect("lock") = false;
        fixture.http.succeed();
        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.file_path(), destination());
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
        assert!(fixture.storage.contents(&part_destination()).is_none());
    }

    #[tokio::test]
    async fn retry_resets_progress_to_the_saved_segment_checkpoint() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()]).gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/first.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let mut hold = EnqueueDownload::new("https://example.test/second.bin");
        hold.mode = EnqueueMode::Hold;
        fixture.service.apply(&hold).await.expect("second");
        let id = fixture
            .service
            .downloads()
            .into_iter()
            .find(|view| view.filename == "second.bin")
            .expect("second view")
            .id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Failed;
            download.last_error = Some("errors.download.transfer".to_owned());
            download
                .progress
                .record(5, Some(5), time::Duration::ZERO, 0)
                .expect("progress");
        }
        fixture
            .segments
            .save(
                id,
                &[Segment {
                    index: 0,
                    range: ByteRange::new(0, 5),
                    offset: 2,
                    status: SegmentStatus::Running,
                }],
            )
            .expect("save segments");

        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Queued);
        assert_eq!(view.downloaded, 2);
        gate.add_permits(4);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn retry_uses_the_partial_length_without_segment_state() {
        let (signal, mut first_chunk) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let fixture = fixture(
            MemoryHttp::new(vec![b"hello".to_vec()])
                .ranges(true)
                .gated(signal, Arc::clone(&gate)),
            1,
        );
        fixture
            .service
            .apply(&enqueue("https://example.test/first.bin"))
            .await
            .expect("first");
        first_chunk.recv().await.expect("first chunk");
        let mut hold = EnqueueDownload::new("https://example.test/second.bin");
        hold.mode = EnqueueMode::Hold;
        fixture.service.apply(&hold).await.expect("second");
        let id = fixture
            .service
            .downloads()
            .into_iter()
            .find(|view| view.filename == "second.bin")
            .expect("second view")
            .id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            let download = queue.get_mut(id).expect("download");
            download.state = DownloadState::Failed;
            download.supports_ranges = true;
            download.last_error = Some("errors.download.transfer".to_owned());
            download
                .progress
                .record(5, Some(5), time::Duration::ZERO, 0)
                .expect("progress");
        }
        fixture
            .storage
            .write_at(
                &PathBuf::from("downloads").join("second.bin.part"),
                0,
                b"he",
            )
            .expect("partial");

        fixture
            .service
            .apply(&RetryDownload { id })
            .await
            .expect("retry");

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Queued);
        assert_eq!(view.downloaded, 2);
        gate.add_permits(4);
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn restored_single_stream_with_ranges_resumes_without_a_validator() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(9));
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        download.supports_ranges = true;
        *fixture.http.etag.lock().expect("lock") = None;
        download
            .progress
            .record(0, Some(5), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), b"hel".to_vec());

        fixture.service.restore().expect("restore");
        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(3, 5)))
        );
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    #[tokio::test]
    async fn restored_progress_ahead_of_partial_file_resumes_from_disk_length() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(10));
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            1,
            OffsetDateTime::from_unix_timestamp(900).expect("time"),
        );
        download.state = DownloadState::Running;
        download.representation =
            crate::ports::net::Representation::new(download.source_url.clone(), "\"original\"");
        download
            .progress
            .record(4, Some(5), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), b"h".to_vec());

        fixture.service.restore().expect("restore");
        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            fixture.http.requests.lock().expect("lock").last().cloned(),
            Some(Some(ByteRange::new(1, 5)))
        );
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(b"hello".to_vec())
        );
    }

    const RESTART_DATA: &[u8] = b"0123456789abcdef";

    fn restored_segmented_fixture(supports_ranges: bool) -> Fixture {
        let data = RESTART_DATA.to_vec();
        let fixture =
            fixture_with_segment_count(MemoryHttp::new(vec![data.clone()]).ranges(true), 1, 4);
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(7));
        let now = OffsetDateTime::from_unix_timestamp(900).expect("time");
        let mut download = Download::new(
            id,
            Url::parse("https://example.test/file.bin").expect("url"),
            destination(),
            "file.bin".to_owned(),
            4,
            now,
        );
        download.state = DownloadState::Running;
        download.supports_ranges = supports_ranges;
        download.representation =
            crate::ports::net::Representation::new(download.source_url.clone(), "\"original\"");
        let mut segments = Vec::new();
        let mut part = vec![0_u8; data.len()];
        for (index, offset) in [2_u64, 4, 0, 3].into_iter().enumerate() {
            let start = u64::try_from(index).expect("fits") * 4;
            let range = ByteRange::new(start, start + 4);
            let status = if offset == range.len() {
                SegmentStatus::Complete
            } else if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            };
            let start = usize::try_from(start).expect("fits");
            let offset = usize::try_from(offset).expect("fits");
            part[start..start + offset].copy_from_slice(&data[start..start + offset]);
            segments.push(Segment {
                index: u32::try_from(index).expect("fits"),
                range,
                offset: u64::try_from(offset).expect("fits"),
                status,
            });
        }
        let saved: u64 = segments.iter().map(|segment| segment.offset).sum();
        download.progress = Progress::new(Some(16));
        download
            .progress
            .record(saved, Some(16), time::Duration::ZERO, 0)
            .expect("progress");
        let mut queue = Queue::new();
        queue.add(download);
        *fixture.state.queue.lock().expect("lock") = Some(queue);
        fixture
            .segments
            .stored
            .lock()
            .expect("lock")
            .insert(id, segments);
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), part);

        let report = fixture.service.restore().expect("restore");

        assert_eq!(report.restored, 1);
        assert_eq!(fixture.service.downloads()[0].state, DownloadState::Paused);
        fixture
    }

    #[tokio::test]
    async fn resuming_a_segmented_download_preserves_the_checkpoint_when_served_html() {
        let fixture = restored_segmented_fixture(true);
        let id = fixture.service.downloads()[0].id;
        let part = fixture.storage.contents(&part_destination());
        let saved = fixture.segments.load(id).expect("load segments");
        *fixture.http.get_error.lock().expect("lock") = Some(HttpError::UnexpectedHtml);

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = fixture.service.download(id).expect("download");
        assert_eq!(view.state, DownloadState::Failed);
        let key = view.last_error.as_deref().expect("failure reason");
        assert_eq!(key, "errors.download.unexpected_html");
        Catalog::english()
            .expect("catalog")
            .translate(key)
            .expect("translated failure reason");
        assert_eq!(view.downloaded, 9);
        assert_eq!(fixture.storage.contents(&part_destination()), part);
        assert_eq!(fixture.segments.load(id).expect("load segments"), saved);
        assert!(fixture.storage.contents(&destination()).is_none());
    }

    #[tokio::test]
    async fn same_size_replacement_discards_all_saved_segments() {
        let fixture = restored_segmented_fixture(true);
        let id = fixture.service.downloads()[0].id;
        *fixture.http.etag.lock().expect("lock") = Some("\"replacement\"");
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), vec![b'X'; RESTART_DATA.len()]);

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let requests = fixture.http.requests.lock().expect("lock");
        assert!(requests[0].is_some());
        assert_eq!(requests.last(), Some(&None));
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(RESTART_DATA.to_vec())
        );
        let saved = fixture.state.queue.lock().expect("lock");
        let replacement = saved.as_ref().expect("queue").get(id).expect("download");
        assert_eq!(
            replacement
                .representation
                .as_ref()
                .map(crate::ports::net::Representation::etag),
            Some("\"replacement\"")
        );
    }

    #[tokio::test]
    async fn checkpoint_without_ranges_or_validator_restarts_with_a_full_request() {
        let fixture = restored_segmented_fixture(false);
        let id = fixture.service.downloads()[0].id;
        fixture
            .service
            .shared
            .queue
            .lock()
            .expect("lock")
            .get_mut(id)
            .expect("download")
            .representation = None;
        *fixture.http.etag.lock().expect("lock") = None;
        fixture
            .storage
            .files
            .lock()
            .expect("lock")
            .insert(part_destination(), vec![b'X'; RESTART_DATA.len()]);

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        assert_eq!(*fixture.http.requests.lock().expect("lock"), vec![None]);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(RESTART_DATA.to_vec())
        );
    }

    async fn assert_restarted_segmented_download_resumes(
        supports_ranges: bool,
        has_validator: bool,
    ) {
        let fixture = restored_segmented_fixture(supports_ranges);
        let id = fixture.service.downloads()[0].id;
        if !has_validator {
            fixture
                .service
                .shared
                .queue
                .lock()
                .expect("lock")
                .get_mut(id)
                .expect("download")
                .representation = None;
            *fixture.http.etag.lock().expect("lock") = None;
        }

        fixture
            .service
            .apply(&ResumeDownload { id })
            .await
            .expect("resume");
        fixture.service.wait_for_idle().await;

        let view = &fixture.service.downloads()[0];
        assert_eq!(view.state, DownloadState::Completed);
        assert_eq!(view.downloaded, 16);
        assert_eq!(
            fixture.storage.contents(&destination()),
            Some(RESTART_DATA.to_vec())
        );
        assert!(fixture.segments.saves.load(Ordering::SeqCst) > 0);
        let mut ranges: Vec<ByteRange> = fixture
            .http
            .requests
            .lock()
            .expect("lock")
            .iter()
            .map(|range| range.expect("range"))
            .collect();
        ranges.sort_by_key(|range| range.start);
        assert_eq!(
            ranges,
            vec![
                ByteRange::new(2, 4),
                ByteRange::new(8, 12),
                ByteRange::new(15, 16)
            ]
        );
    }

    #[tokio::test]
    async fn restart_resumes_segmented_download_with_range_support() {
        assert_restarted_segmented_download_resumes(true, true).await;
    }

    #[tokio::test]
    async fn restart_resumes_validated_segments_without_advertised_range_support() {
        assert_restarted_segmented_download_resumes(false, true).await;
    }

    #[tokio::test]
    async fn restart_resumes_segments_without_a_validator_when_ranges_are_supported() {
        assert_restarted_segmented_download_resumes(true, false).await;
    }

    #[tokio::test]
    async fn prepare_resumes_segmented_progress_from_saved_segment_offsets() {
        let fixture = restored_segmented_fixture(true);
        let id = fixture.service.downloads()[0].id;
        {
            let mut queue = fixture.service.shared.queue.lock().expect("lock");
            queue.get_mut(id).expect("download").state = DownloadState::Running;
        }

        let prepared = fixture.service.shared.prepare(id).expect("prepare");

        let request = prepared.file_request().expect("direct-file request");
        assert_eq!(request.resume_from, 9);
        assert_eq!(
            fixture.service.download(id).expect("download").downloaded,
            9
        );
    }
}

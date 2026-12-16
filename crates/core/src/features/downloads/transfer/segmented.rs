//! Concurrent segmented transfer with offset writes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use url::Url;

use crate::features::downloads::model::segment::{Segment, SegmentStatus};
use crate::features::downloads::transfer::{cancellable, Pacing, SegmentCheckpoint, TransferError};
use crate::ids::DownloadId;
use crate::ports::fs::StoragePort;
use crate::ports::net::{ByteRange, HttpError, HttpPort};

/// Shared endpoint of every segment request.
struct Endpoint<'a> {
    id: DownloadId,
    http: &'a dyn HttpPort,
    storage: &'a dyn StoragePort,
    url: &'a Url,
    destination: &'a Path,
}

#[derive(Debug)]
struct CheckpointState {
    segments: Vec<Segment>,
    dirty: bool,
}

/// Shared checkpoint state of one segmented transfer.
struct Checkpoint {
    id: DownloadId,
    sink: Option<Arc<dyn SegmentCheckpoint>>,
    state: Mutex<CheckpointState>,
}

impl Checkpoint {
    fn record(&self, segment: &Segment) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(slot) = state
                .segments
                .iter_mut()
                .find(|current| current.index == segment.index)
            {
                *slot = *segment;
                state.dirty = true;
            }
        }
    }

    fn flush(&self) {
        let Some(sink) = &self.sink else {
            return;
        };
        let snapshot = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if !state.dirty {
                return;
            }
            state.dirty = false;
            state.segments.clone()
        };
        sink.checkpoint(self.id, &snapshot);
    }
}

/// One segmented transfer: source, destination and planned segments.
#[derive(Debug, Clone)]
pub struct SegmentRequest {
    /// Download identifier.
    pub id: DownloadId,
    /// Source URL.
    pub url: Url,
    /// Destination file.
    pub destination: PathBuf,
    /// Planned segments.
    pub segments: Vec<Segment>,
}

/// Runtime options for one segmented transfer.
pub struct SegmentOptions {
    /// Optional sink for persisted segment snapshots.
    pub checkpoint: Option<Arc<dyn SegmentCheckpoint>>,
    /// Optional bandwidth pacer applied before each write.
    pub pacing: Option<Arc<dyn Pacing>>,
    /// Interval between periodic dirty checkpoint flushes.
    pub checkpoint_interval: Duration,
}

/// Downloads every segment concurrently and writes each chunk at its offset.
///
/// # Errors
///
/// Returns the first segment failure. Cancellation is returned as
/// [`TransferError::Cancelled`]. The destination and written offsets stay on
/// disk for resume.
pub async fn run(
    http: Arc<dyn HttpPort>,
    storage: Arc<dyn StoragePort>,
    request: SegmentRequest,
    cancel: Arc<AtomicBool>,
    progress: UnboundedSender<u64>,
    options: SegmentOptions,
) -> Result<Vec<Segment>, TransferError> {
    let SegmentRequest {
        id,
        url,
        destination,
        segments,
    } = request;
    let SegmentOptions {
        checkpoint,
        pacing,
        checkpoint_interval,
    } = options;
    let checkpoint = Arc::new(Checkpoint {
        id,
        sink: checkpoint,
        state: Mutex::new(CheckpointState {
            segments: segments.clone(),
            dirty: false,
        }),
    });
    let mut set: JoinSet<Result<Segment, TransferError>> = JoinSet::new();
    for segment in segments {
        let http = Arc::clone(&http);
        let storage = Arc::clone(&storage);
        let url = url.clone();
        let destination = destination.clone();
        let cancel = Arc::clone(&cancel);
        let progress = progress.clone();
        let checkpoint = Arc::clone(&checkpoint);
        let pacing = pacing.clone();
        set.spawn(async move {
            let endpoint = Endpoint {
                id,
                http: http.as_ref(),
                storage: storage.as_ref(),
                url: &url,
                destination: &destination,
            };
            download_segment(
                &endpoint,
                segment,
                cancel.as_ref(),
                &progress,
                &checkpoint,
                pacing.as_deref(),
            )
            .await
        });
    }
    drop(progress);
    let period = checkpoint_interval.max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await;
    let mut finished = Vec::new();
    let mut failure = None;
    loop {
        tokio::select! {
            _ = ticker.tick() => checkpoint.flush(),
            result = set.join_next() => {
                match result {
                    None => break,
                    Some(Ok(Ok(segment))) => finished.push(segment),
                    Some(Ok(Err(error))) => {
                        failure = Some(error);
                        break;
                    }
                    Some(Err(error)) => {
                        failure = Some(TransferError::Http(HttpError::Transport(error.to_string())));
                        break;
                    }
                }
            }
        }
    }
    if let Some(error) = failure {
        set.abort_all();
        while set.join_next().await.is_some() {}
        checkpoint.flush();
        return Err(error);
    }
    finished.sort_by_key(|segment| segment.index);
    let synced = storage.sync(&destination);
    checkpoint.flush();
    synced?;
    Ok(finished)
}

async fn download_segment(
    endpoint: &Endpoint<'_>,
    mut segment: Segment,
    cancel: &AtomicBool,
    progress: &UnboundedSender<u64>,
    checkpoint: &Checkpoint,
    pacing: Option<&dyn Pacing>,
) -> Result<Segment, TransferError> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        if segment.remaining() == 0 {
            segment.status = SegmentStatus::Complete;
            checkpoint.record(&segment);
            endpoint.storage.sync(endpoint.destination)?;
            return Ok(segment);
        }
        let range = ByteRange::new(segment.file_offset(), segment.range.end);
        let mut response =
            cancellable(endpoint.http.get(endpoint.url, Some(range)), cancel).await??;
        match response.status {
            206 => {}
            416 => {
                if segment.offset == segment.range.len() {
                    segment.status = SegmentStatus::Complete;
                    checkpoint.record(&segment);
                    return Ok(segment);
                }
                if segment.offset == 0 {
                    return Err(TransferError::Http(HttpError::Status(416)));
                }
                segment.offset = 0;
                segment.status = SegmentStatus::Pending;
                checkpoint.record(&segment);
                continue;
            }
            status => return Err(TransferError::Http(HttpError::Status(status))),
        }
        let before = segment.offset;
        while let Some(chunk) = cancellable(response.body.next_chunk(), cancel).await?? {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            if chunk.is_empty() {
                continue;
            }
            let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            if let Some(pacing) = pacing {
                cancellable(pacing.pace(endpoint.id, length), cancel).await?;
            }
            endpoint
                .storage
                .write_at(endpoint.destination, segment.file_offset(), &chunk)?;
            if !segment.advance(length) {
                return Err(TransferError::Http(HttpError::Body(
                    "segment write exceeded its range".to_owned(),
                )));
            }
            checkpoint.record(&segment);
            let _ = progress.send(length);
        }
        if segment.offset == before {
            return Err(TransferError::Http(HttpError::Body(
                "server returned an empty segment body".to_owned(),
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingSink {
        snapshots: Mutex<Vec<Vec<Segment>>>,
    }

    impl SegmentCheckpoint for RecordingSink {
        fn checkpoint(&self, _id: DownloadId, segments: &[Segment]) {
            self.snapshots.lock().expect("lock").push(segments.to_vec());
        }
    }

    #[test]
    fn records_coalesce_until_one_flush() {
        let first = Segment::new(0, ByteRange::new(0, 10));
        let second = Segment::new(1, ByteRange::new(10, 20));
        let sink = Arc::new(RecordingSink::default());
        let checkpoint = Checkpoint {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            sink: Some(Arc::clone(&sink) as Arc<dyn SegmentCheckpoint>),
            state: Mutex::new(CheckpointState {
                segments: vec![first, second],
                dirty: false,
            }),
        };
        let mut updated = first;
        updated.offset = 4;
        updated.status = SegmentStatus::Running;

        checkpoint.record(&updated);

        assert!(sink.snapshots.lock().expect("lock").is_empty());

        checkpoint.flush();

        let snapshots = sink.snapshots.lock().expect("lock");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0], vec![updated, second]);
        drop(snapshots);

        checkpoint.flush();

        assert_eq!(sink.snapshots.lock().expect("lock").len(), 1);
    }
}

//! Concurrent segmented transfer with offset writes.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use url::Url;

use crate::features::downloads::model::segment::{Segment, SegmentStatus};
use crate::features::downloads::transfer::{Pacing, SegmentCheckpoint, TransferError};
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

/// Shared checkpoint state of one segmented transfer.
struct Checkpoint {
    id: DownloadId,
    sink: Option<Arc<dyn SegmentCheckpoint>>,
    state: Mutex<Vec<Segment>>,
}

impl Checkpoint {
    fn publish(&self, segment: &Segment) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(slot) = state
                .iter_mut()
                .find(|current| current.index == segment.index)
            {
                *slot = *segment;
            }
            if let Some(sink) = &self.sink {
                let snapshot = state.clone();
                drop(state);
                sink.checkpoint(self.id, &snapshot);
            }
        }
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
    checkpoint: Option<Arc<dyn SegmentCheckpoint>>,
    pacing: Option<Arc<dyn Pacing>>,
) -> Result<Vec<Segment>, TransferError> {
    let SegmentRequest {
        id,
        url,
        destination,
        segments,
    } = request;
    let checkpoint = Arc::new(Checkpoint {
        id,
        sink: checkpoint,
        state: Mutex::new(segments.clone()),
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
    let mut finished = Vec::new();
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(segment)) => finished.push(segment),
            Ok(Err(error)) => {
                set.abort_all();
                return Err(error);
            }
            Err(error) => {
                set.abort_all();
                return Err(TransferError::Http(HttpError::Transport(error.to_string())));
            }
        }
    }
    finished.sort_by_key(|segment| segment.index);
    storage.sync(&destination)?;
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
            checkpoint.publish(&segment);
            endpoint.storage.sync(endpoint.destination)?;
            return Ok(segment);
        }
        let range = ByteRange::new(segment.file_offset(), segment.range.end);
        let mut response = endpoint.http.get(endpoint.url, Some(range)).await?;
        match response.status {
            206 => {}
            416 => {
                if segment.offset == segment.range.len() {
                    segment.status = SegmentStatus::Complete;
                    checkpoint.publish(&segment);
                    return Ok(segment);
                }
                if segment.offset == 0 {
                    return Err(TransferError::Http(HttpError::Status(416)));
                }
                segment.offset = 0;
                segment.status = SegmentStatus::Pending;
                checkpoint.publish(&segment);
                continue;
            }
            status => return Err(TransferError::Http(HttpError::Status(status))),
        }
        let before = segment.offset;
        while let Some(chunk) = response.body.next_chunk().await? {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            if chunk.is_empty() {
                continue;
            }
            let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            if let Some(pacing) = pacing {
                pacing.pace(endpoint.id, length).await;
            }
            endpoint
                .storage
                .write_at(endpoint.destination, segment.file_offset(), &chunk)?;
            if !segment.advance(length) {
                return Err(TransferError::Http(HttpError::Body(
                    "segment write exceeded its range".to_owned(),
                )));
            }
            checkpoint.publish(&segment);
            let _ = progress.send(length);
        }
        if segment.offset == before {
            return Err(TransferError::Http(HttpError::Body(
                "server returned an empty segment body".to_owned(),
            )));
        }
    }
}

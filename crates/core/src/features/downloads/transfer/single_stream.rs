//! Sequential transfer for responses without usable ranges.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::features::downloads::transfer::{
    cancellable, granted_length, Pacing, ProgressListener, TransferError, TransferRequest,
};
use crate::ports::fs::{StorageError, StoragePort};
use crate::ports::net::{ByteRange, HttpError, HttpPort};

/// Downloads a response body sequentially.
///
/// The destination is not preallocated. A resumed download appends at
/// `resume_from` when the server returns the requested range. A strong ETag,
/// when known, also binds the response to the previous representation.
///
/// # Errors
///
/// Returns [`TransferError`] for transport, storage or cancellation failures.
pub async fn run(
    http: &dyn HttpPort,
    storage: &dyn StoragePort,
    request: &TransferRequest,
    cancel: &AtomicBool,
    pacing: Option<&dyn Pacing>,
    listener: Option<&dyn ProgressListener>,
    on_chunk: &mut (dyn FnMut(u64) + Send),
) -> Result<u64, TransferError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    let url = &request.url;
    let destination = &request.destination;
    let total = request.total;
    let resume_from = request.plan.start_offset;
    let range = (resume_from > 0)
        .then(|| total.map(|total| ByteRange::new(resume_from, total)))
        .flatten();
    let (mut response, representation) = match &request.representation {
        Some(expected) => (
            cancellable(http.get_matching(url, range, expected), cancel).await??,
            None,
        ),
        None if range.is_some() => (cancellable(http.get(url, range), cancel).await??, None),
        None => cancellable(http.get_full(url), cancel).await??,
    };
    let mut offset = resume_from;
    let expected_end;
    match response.status {
        200 => {
            expected_end = if request.representation.is_some() {
                total.or(response.total_size)
            } else {
                response.total_size.or(total)
            };
            clear_destination(storage, destination)?;
            if let Some(listener) = listener.filter(|_| request.representation.is_none()) {
                listener.on_full_response(request.id, representation, response.total_size)?;
            }
            offset = 0;
        }
        206 if range.is_some() => {
            if response.total_size.is_some() && response.total_size != total {
                return Err(HttpError::Status(412).into());
            }
            expected_end = total;
        }
        status => return Err(HttpError::Status(status).into()),
    }
    let mut writer = None;
    while let Some(chunk) = cancellable(response.body.next_chunk(), cancel).await?? {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        if chunk.is_empty() {
            continue;
        }
        let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        if expected_end.is_some_and(|end| length > end.saturating_sub(offset)) {
            return Err(
                HttpError::Body("response body exceeded the expected size".to_owned()).into(),
            );
        }
        let mut remaining = chunk.as_ref();
        while let Some(length) = NonZeroUsize::new(remaining.len()) {
            let granted = granted_length(pacing, request.id, length, cancel).await?;
            let (part, rest) = remaining.split_at(granted);
            if offset == 0 {
                storage.append(destination, part)?;
            } else {
                if writer.is_none() {
                    writer = Some(storage.writer(destination)?);
                }
                if let Some(writer) = writer.as_mut() {
                    writer.write_at(offset, part)?;
                }
            }
            let length = u64::try_from(granted).unwrap_or(u64::MAX);
            offset = offset.saturating_add(length);
            on_chunk(length);
            remaining = rest;
        }
    }
    if let Some(end) = expected_end.filter(|end| *end != offset) {
        return Err(HttpError::Interrupted(format!(
            "response ended at byte {offset}; expected {end} bytes"
        ))
        .into());
    }
    storage.sync(destination)?;
    Ok(offset)
}

/// Empties an existing destination; a missing file is already empty.
///
/// The adapter opens without creating, and the first append creates the file.
fn clear_destination(storage: &dyn StoragePort, destination: &Path) -> Result<(), TransferError> {
    match storage.truncate(destination, 0) {
        Ok(()) => Ok(storage.sync(destination)?),
        Err(StorageError::NotFound(_)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use super::*;
    use crate::features::downloads::test_storage::{self, StorageHooks, StorageOperation};
    use crate::ports::fs::StorageError;
    use crate::ports::net::{HttpFuture, HttpResponse, ResponseBody};
    use bytes::Bytes;
    use url::Url;

    fn request(total: Option<u64>, resume_from: u64) -> TransferRequest {
        TransferRequest {
            id: crate::ids::DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            url: Url::parse("https://example.test/file.bin").expect("url"),
            destination: PathBuf::from("file.bin"),
            total,
            plan: crate::features::downloads::model::segment::TransferPlan {
                start_offset: resume_from,
                ..Default::default()
            },
            segment_count: 4,
            supports_ranges: false,
            representation: crate::ports::net::Representation::new(
                Url::parse("https://example.test/file.bin").expect("url"),
                "\"test\"",
            ),
            elapsed_base: time::Duration::ZERO,
            concurrency: Arc::new(crate::features::downloads::transfer::SharedConcurrency::new(4)),
        }
    }

    type MemoryStorage = test_storage::MemoryStorage<SingleStreamStorageHooks>;

    #[derive(Debug, Default)]
    struct SingleStreamStorageHooks {
        appends: std::sync::Mutex<usize>,
        fail_writes: AtomicBool,
    }

    impl StorageHooks for SingleStreamStorageHooks {
        fn before(&self, operation: StorageOperation) -> Result<(), StorageError> {
            match operation {
                StorageOperation::WriteAt if self.fail_writes.load(Ordering::SeqCst) => {
                    return Err(StorageError::Io("write failed".to_owned()));
                }
                StorageOperation::Append => *self.appends.lock().expect("lock") += 1,
                _ => {}
            }
            Ok(())
        }
    }

    struct Body(Vec<u8>);

    impl ResponseBody for Body {
        fn next_chunk(
            &mut self,
        ) -> HttpFuture<'_, Result<Option<Bytes>, crate::ports::net::HttpError>> {
            Box::pin(async move {
                if self.0.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(Bytes::from(std::mem::take(&mut self.0))))
                }
            })
        }
    }

    struct FakeHttp {
        status: u16,
        total_size: Option<u64>,
        body: Vec<u8>,
        requested_range: std::sync::Mutex<Option<ByteRange>>,
    }

    struct SlicedPacing {
        calls: std::sync::atomic::AtomicUsize,
        gate: tokio::sync::Semaphore,
    }

    impl Pacing for SlicedPacing {
        fn pace<'a>(
            &'a self,
            _id: crate::ids::DownloadId,
            _bytes: u64,
        ) -> crate::dispatch::BoxFuture<'a, ()> {
            Box::pin(async {})
        }

        fn grant<'a>(
            &'a self,
            _id: crate::ids::DownloadId,
            requested: NonZeroUsize,
        ) -> crate::dispatch::BoxFuture<'a, NonZeroUsize> {
            Box::pin(async move {
                if self.calls.fetch_add(1, Ordering::SeqCst) > 0 {
                    self.gate.acquire().await.expect("gate open").forget();
                }
                NonZeroUsize::new(requested.get().min(4)).expect("nonzero")
            })
        }
    }

    impl HttpPort for FakeHttp {
        fn get_matching<'a>(
            &'a self,
            url: &'a Url,
            range: Option<ByteRange>,
            _expected: &'a crate::ports::net::Representation,
        ) -> HttpFuture<'a, Result<HttpResponse, crate::ports::net::HttpError>> {
            self.get(url, range)
        }
        fn head(
            &self,
            _url: &Url,
        ) -> HttpFuture<'_, Result<crate::ports::net::HeadResponse, crate::ports::net::HttpError>>
        {
            Box::pin(async { Err(crate::ports::net::HttpError::Transport("unused".to_owned())) })
        }

        fn get(
            &self,
            _url: &Url,
            range: Option<ByteRange>,
        ) -> HttpFuture<'_, Result<HttpResponse, crate::ports::net::HttpError>> {
            *self.requested_range.lock().expect("lock") = range;
            let status = self.status;
            let total_size = self.total_size;
            let body = self.body.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    total_size,
                    body: Box::new(Body(body)),
                })
            })
        }
    }

    #[tokio::test]
    async fn clean_early_eof_does_not_complete_a_known_length_download() {
        let http = FakeHttp {
            status: 200,
            total_size: None,
            body: b"abc".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let mut request = request(Some(5), 0);
        request.representation = None;

        let result = run(
            &http,
            &MemoryStorage::default(),
            &request,
            &AtomicBool::new(false),
            None,
            None,
            &mut |_| {},
        )
        .await;

        assert!(matches!(
            result,
            Err(TransferError::Http(
                crate::ports::net::HttpError::Interrupted(_)
            ))
        ));
    }

    struct PacedStream {
        storage: MemoryStorage,
        http: FakeHttp,
        pacing: SlicedPacing,
        request: TransferRequest,
        bytes: AtomicU64,
    }

    impl PacedStream {
        fn new() -> Self {
            Self {
                storage: MemoryStorage::default(),
                http: FakeHttp {
                    status: 200,
                    total_size: Some(8),
                    body: b"abcdefgh".to_vec(),
                    requested_range: std::sync::Mutex::new(None),
                },
                pacing: SlicedPacing {
                    calls: std::sync::atomic::AtomicUsize::new(0),
                    gate: tokio::sync::Semaphore::new(0),
                },
                request: request(Some(8), 0),
                bytes: AtomicU64::new(0),
            }
        }

        async fn run_to_pacing_gate(
            &self,
        ) -> impl Future<Output = Result<u64, TransferError>> + '_ {
            let mut transfer = Box::pin(async {
                run(
                    &self.http,
                    &self.storage,
                    &self.request,
                    &AtomicBool::new(false),
                    Some(&self.pacing),
                    None,
                    &mut |length| {
                        self.bytes.fetch_add(length, Ordering::SeqCst);
                    },
                )
                .await
            });
            tokio::select! {
                biased;
                result = &mut transfer => panic!("transfer finished prematurely: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
            transfer
        }
    }

    #[tokio::test]
    async fn progress_is_recorded_before_the_whole_http_chunk_is_authorized() {
        let stream = PacedStream::new();
        let transfer = stream.run_to_pacing_gate().await;

        assert_eq!(stream.bytes.load(Ordering::SeqCst), 4);
        assert_eq!(
            stream.storage.contents(&stream.request.destination),
            Some(b"abcd".to_vec())
        );
        stream.pacing.gate.add_permits(1);
        assert_eq!(transfer.await.expect("transfer"), 8);
        assert_eq!(stream.bytes.load(Ordering::SeqCst), 8);
        assert_eq!(
            stream.storage.contents(&stream.request.destination),
            Some(b"abcdefgh".to_vec())
        );
    }

    #[tokio::test]
    async fn failed_write_does_not_advance_progress() {
        let stream = PacedStream::new();
        let transfer = stream.run_to_pacing_gate().await;

        stream
            .storage
            .hooks
            .fail_writes
            .store(true, Ordering::SeqCst);
        stream.pacing.gate.add_permits(1);

        assert!(matches!(transfer.await, Err(TransferError::Storage(_))));
        assert_eq!(stream.bytes.load(Ordering::SeqCst), 4);
        assert_eq!(
            stream.storage.contents(&stream.request.destination),
            Some(b"abcd".to_vec())
        );
    }

    #[tokio::test]
    async fn full_single_stream_download_writes_all_bytes() {
        let storage = Arc::new(MemoryStorage::default());
        let http = FakeHttp {
            status: 200,
            total_size: Some(5),
            body: b"hello".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let cancel = AtomicBool::new(false);
        let mut chunks = Vec::new();

        let written = run(
            &http,
            storage.as_ref(),
            &request(Some(5), 0),
            &cancel,
            None,
            None,
            &mut |len| chunks.push(len),
        )
        .await
        .expect("transfer");

        assert_eq!(written, 5);
        assert_eq!(
            storage.contents(Path::new("file.bin")),
            Some(b"hello".to_vec())
        );
        assert_eq!(chunks, vec![5]);
    }

    #[tokio::test]
    async fn ignored_range_restarts_from_zero() {
        let storage = Arc::new(MemoryStorage::default());
        storage.seed(PathBuf::from("file.bin"), b"old".to_vec());
        let http = FakeHttp {
            status: 200,
            total_size: Some(3),
            body: b"new".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let cancel = AtomicBool::new(false);

        run(
            &http,
            storage.as_ref(),
            &request(Some(3), 2),
            &cancel,
            None,
            None,
            &mut |_| {},
        )
        .await
        .expect("transfer");

        assert_eq!(
            storage.contents(Path::new("file.bin")),
            Some(b"new".to_vec())
        );
    }

    #[tokio::test]
    async fn response_from_zero_clears_existing_partial_file() {
        let storage = Arc::new(MemoryStorage::default());
        storage.seed(PathBuf::from("file.bin"), b"old".to_vec());
        let http = FakeHttp {
            status: 200,
            total_size: Some(3),
            body: b"new".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let cancel = AtomicBool::new(false);

        run(
            &http,
            storage.as_ref(),
            &request(Some(3), 0),
            &cancel,
            None,
            None,
            &mut |_| {},
        )
        .await
        .expect("transfer");

        assert_eq!(
            storage.contents(Path::new("file.bin")),
            Some(b"new".to_vec())
        );
    }

    #[tokio::test]
    async fn cancelled_transfer_reports_cancelled() {
        let storage = Arc::new(MemoryStorage::default());
        let http = FakeHttp {
            status: 200,
            total_size: Some(5),
            body: b"hello".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let cancel = AtomicBool::new(true);

        let result = run(
            &http,
            storage.as_ref(),
            &request(Some(5), 0),
            &cancel,
            None,
            None,
            &mut |_| {},
        )
        .await;

        assert!(matches!(result, Err(TransferError::Cancelled)));
    }

    #[tokio::test]
    async fn first_download_creates_a_missing_destination() {
        let directory = tempfile::tempdir().expect("temp dir");
        let destination = directory.path().join("file.bin.part");
        let storage = crate::ports::fs::StdStorage;
        let http = FakeHttp {
            status: 200,
            total_size: Some(5),
            body: b"hello".to_vec(),
            requested_range: std::sync::Mutex::new(None),
        };
        let cancel = AtomicBool::new(false);
        let mut request = request(Some(5), 0);
        request.destination = destination.clone();

        let written = run(&http, &storage, &request, &cancel, None, None, &mut |_| {})
            .await
            .expect("transfer");

        assert_eq!(written, 5);
        assert_eq!(std::fs::read(&destination).expect("read"), b"hello");
    }
}

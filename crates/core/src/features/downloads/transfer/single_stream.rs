//! Sequential transfer for responses without usable ranges.

use std::sync::atomic::{AtomicBool, Ordering};

use crate::features::downloads::transfer::{Pacing, TransferError, TransferRequest};
use crate::ports::fs::StoragePort;
use crate::ports::net::{ByteRange, HttpPort};

/// Downloads a response body sequentially.
///
/// The destination is not preallocated. A resumed download appends at
/// `resume_from` when the server honors the range, and restarts from zero when
/// it ignores the range. Each chunk is paced before it is written.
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
    on_chunk: &mut (dyn FnMut(u64) + Send),
) -> Result<u64, TransferError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    let url = &request.url;
    let destination = &request.destination;
    let total = request.total;
    let resume_from = request.resume_from;
    let range = (resume_from > 0)
        .then(|| total.map(|total| ByteRange::new(resume_from, total)))
        .flatten();
    let mut response = http.get(url, range).await?;
    let mut offset = resume_from;
    match response.status {
        200 => {
            if resume_from > 0 {
                storage.truncate(destination, 0)?;
                offset = 0;
            }
        }
        206 => {}
        416 => {
            if total == Some(resume_from) {
                return Ok(resume_from);
            }
            return Err(TransferError::Http(crate::ports::net::HttpError::Status(
                416,
            )));
        }
        status => {
            return Err(TransferError::Http(crate::ports::net::HttpError::Status(
                status,
            )))
        }
    }
    while let Some(chunk) = response.body.next_chunk().await? {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        if chunk.is_empty() {
            continue;
        }
        let length = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        if let Some(pacing) = pacing {
            pacing.pace(request.id, length).await;
        }
        if offset == 0 {
            storage.append(destination, &chunk)?;
        } else {
            storage.write_at(destination, offset, &chunk)?;
        }
        offset = offset.saturating_add(length);
        on_chunk(length);
    }
    storage.sync(destination)?;
    Ok(offset)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use super::*;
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
            resume_from,
            segment_count: 4,
            supports_ranges: false,
            saved_segments: Vec::new(),
        }
    }

    #[derive(Debug, Default)]
    struct MemoryStorage {
        data: std::sync::Mutex<Vec<u8>>,
        appends: std::sync::Mutex<usize>,
    }

    impl StoragePort for MemoryStorage {
        fn preallocate(&self, _path: &Path, size: u64) -> Result<(), StorageError> {
            self.data
                .lock()
                .expect("lock")
                .resize(usize::try_from(size).unwrap_or(usize::MAX), 0);
            Ok(())
        }

        fn write_at(&self, _path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
            let mut buffer = self.data.lock().expect("lock");
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            buffer[start..start + data.len()].copy_from_slice(data);
            Ok(())
        }

        fn append(&self, _path: &Path, data: &[u8]) -> Result<(), StorageError> {
            *self.appends.lock().expect("lock") += 1;
            self.data.lock().expect("lock").extend_from_slice(data);
            Ok(())
        }

        fn sync(&self, _path: &Path) -> Result<(), StorageError> {
            Ok(())
        }

        fn truncate(&self, _path: &Path, size: u64) -> Result<(), StorageError> {
            self.data
                .lock()
                .expect("lock")
                .truncate(usize::try_from(size).unwrap_or(0));
            Ok(())
        }

        fn delete(&self, _path: &Path) -> Result<(), StorageError> {
            self.data.lock().expect("lock").clear();
            Ok(())
        }

        fn len(&self, _path: &Path) -> Result<u64, StorageError> {
            Ok(u64::try_from(self.data.lock().expect("lock").len()).unwrap_or(u64::MAX))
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
        body: Vec<u8>,
        requested_range: std::sync::Mutex<Option<ByteRange>>,
    }

    impl HttpPort for FakeHttp {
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
            let body = self.body.clone();
            Box::pin(async move {
                Ok(HttpResponse {
                    status,
                    total_size: Some(u64::try_from(body.len()).unwrap_or(0)),
                    body: Box::new(Body(body)),
                })
            })
        }
    }

    #[tokio::test]
    async fn full_single_stream_download_writes_all_bytes() {
        let storage = Arc::new(MemoryStorage::default());
        let http = FakeHttp {
            status: 200,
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
            &mut |len| chunks.push(len),
        )
        .await
        .expect("transfer");

        assert_eq!(written, 5);
        assert_eq!(*storage.data.lock().expect("lock"), b"hello");
        assert_eq!(chunks, vec![5]);
    }

    #[tokio::test]
    async fn ignored_range_restarts_from_zero() {
        let storage = Arc::new(MemoryStorage::default());
        storage.data.lock().expect("lock").extend_from_slice(b"old");
        let http = FakeHttp {
            status: 200,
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
            &mut |_| {},
        )
        .await
        .expect("transfer");

        assert_eq!(*storage.data.lock().expect("lock"), b"new");
    }

    #[tokio::test]
    async fn cancelled_transfer_reports_cancelled() {
        let storage = Arc::new(MemoryStorage::default());
        let http = FakeHttp {
            status: 200,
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
            &mut |_| {},
        )
        .await;

        assert!(matches!(result, Err(TransferError::Cancelled)));
    }
}

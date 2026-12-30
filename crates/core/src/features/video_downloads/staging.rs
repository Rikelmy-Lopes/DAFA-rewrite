//! Filesystem layout and atomic segment checkpoints.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Plan, ResourceWriter, VideoError, VideoFuture, VideoStaging, MAX_RESOURCE_BYTES};
use crate::ids::DownloadId;

/// Stores video checkpoints in per-download directories under the supplied root.
#[derive(Debug)]
pub struct FsVideoStaging {
    root: PathBuf,
}

impl FsVideoStaging {
    /// Uses the video staging root supplied by the composition root.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn dir(&self, id: DownloadId) -> PathBuf {
        self.root.join(id.to_string())
    }

    fn path(&self, id: DownloadId, index: usize) -> PathBuf {
        self.dir(id).join(format!("{index}.media"))
    }
}

impl VideoStaging for FsVideoStaging {
    fn prepare<'a>(&'a self, id: DownloadId, plan: &'a Plan) -> VideoFuture<'a, ()> {
        Box::pin(async move {
            let dir = self.dir(id);
            let checkpoint = dir.join("plan.json");
            match fs::read(&checkpoint).await {
                Ok(data) if serde_json::from_slice::<Plan>(&data).ok().as_ref() == Some(plan) => {
                    return Ok(());
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            self.remove(id).await?;
            fs::create_dir_all(&dir).await?;
            let data = serde_json::to_vec(plan).map_err(|_| VideoError::Invalid)?;
            let mut writer = FileWriter::open(checkpoint).await?;
            writer.write(&data).await?;
            Box::new(writer).commit().await
        })
    }

    fn completed(
        &self,
        id: DownloadId,
        index: usize,
        expected: Option<u64>,
    ) -> VideoFuture<'_, Option<u64>> {
        Box::pin(async move {
            let path = self.path(id, index);
            let meta = match fs::metadata(&path).await {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            let length = meta.len();
            if length > 0
                && length <= MAX_RESOURCE_BYTES
                && expected.is_none_or(|expected| expected == length)
            {
                return Ok(Some(length));
            }
            fs::remove_file(&path).await?;
            Ok(None)
        })
    }

    fn open(&self, id: DownloadId, index: usize) -> VideoFuture<'_, Box<dyn ResourceWriter>> {
        Box::pin(async move {
            let writer: Box<dyn ResourceWriter> =
                Box::new(FileWriter::open(self.path(id, index)).await?);
            Ok(writer)
        })
    }

    fn read(&self, id: DownloadId, index: usize, limit: u64) -> VideoFuture<'_, Vec<u8>> {
        Box::pin(async move {
            let mut bytes = Vec::new();
            let file = File::open(self.path(id, index)).await?;
            if file.metadata().await?.len() > limit {
                return Err(VideoError::Unsupported);
            }
            file.take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .await?;
            if bytes.len() as u64 > limit {
                return Err(VideoError::Unsupported);
            }
            Ok(bytes)
        })
    }

    fn remove(&self, id: DownloadId) -> VideoFuture<'_, ()> {
        Box::pin(async move {
            match fs::remove_dir_all(self.dir(id)).await {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
            }
        })
    }
}

struct FileWriter {
    file: File,
    temporary: PathBuf,
    complete: PathBuf,
}

impl FileWriter {
    async fn open(complete: PathBuf) -> Result<Self, VideoError> {
        let temporary = complete.with_extension("tmp");
        let file = File::create(&temporary).await?;
        Ok(Self {
            file,
            temporary,
            complete,
        })
    }
}

impl ResourceWriter for FileWriter {
    fn write<'a>(&'a mut self, bytes: &'a [u8]) -> VideoFuture<'a, ()> {
        Box::pin(async move {
            self.file.write_all(bytes).await?;
            Ok(())
        })
    }

    fn commit(self: Box<Self>) -> VideoFuture<'static, ()> {
        Box::pin(async move { publish(self.file, &self.temporary, &self.complete).await })
    }
}

pub(super) async fn publish(
    mut file: File,
    temporary: &Path,
    complete: &Path,
) -> Result<(), VideoError> {
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    fs::rename(temporary, complete).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::video_downloads::{MediaSegment, Resource, Track};

    #[tokio::test]
    async fn checkpoints_survive_only_for_the_same_plan() {
        let dir = tempfile::tempdir().unwrap();
        let staging = FsVideoStaging::new(dir.path().to_path_buf());
        let id = DownloadId::from_uuid(uuid::Uuid::nil());
        let resource = Resource {
            url: url::Url::parse("https://example.test/media").unwrap(),
            range: None,
        };
        let mut plan = Plan {
            resolution: Some(720),
            video: Track {
                init: Some(resource.clone()),
                segments: vec![MediaSegment {
                    key: None,
                    resource: resource.clone(),
                    duration: 1.0,
                }],
            },
            audio: None,
        };
        staging.prepare(id, &plan).await.unwrap();
        let mut complete = staging.open(id, 0).await.unwrap();
        complete.write(b"complete").await.unwrap();
        complete.commit().await.unwrap();
        let mut incomplete = staging.open(id, 1).await.unwrap();
        incomplete.write(b"incomplete").await.unwrap();
        drop(incomplete);
        staging.prepare(id, &plan).await.unwrap();
        assert_eq!(staging.completed(id, 0, None).await.unwrap(), Some(8));
        assert_eq!(staging.completed(id, 1, None).await.unwrap(), None);
        assert_eq!(staging.read(id, 0, 8).await.unwrap(), b"complete");
        assert!(matches!(
            staging.read(id, 0, 7).await,
            Err(VideoError::Unsupported)
        ));
        plan.resolution = Some(1080);
        staging.prepare(id, &plan).await.unwrap();
        assert_eq!(staging.completed(id, 0, None).await.unwrap(), None);
    }
}

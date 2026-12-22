//! Filesystem layout and atomic segment checkpoints.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;

use super::{Plan, Resource, VideoError};
use crate::ids::DownloadId;

// The muxer reads one whole resource at a time.
pub(super) const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct Staging {
    pub(super) dir: PathBuf,
}

impl Staging {
    pub(super) fn new(root: &Path, id: DownloadId) -> Self {
        Self {
            dir: root.join(id.to_string()),
        }
    }

    pub(super) async fn prepare(&self, plan: &Plan) -> Result<(), VideoError> {
        let checkpoint = self.dir.join("plan.json");
        match fs::read(&checkpoint).await {
            Ok(data) if serde_json::from_slice::<Plan>(&data).ok().as_ref() == Some(plan) => {
                return Ok(())
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        self.remove().await?;
        fs::create_dir_all(&self.dir).await?;
        let data = serde_json::to_vec(plan).map_err(|_| VideoError::Invalid)?;
        let temp = checkpoint.with_extension("tmp");
        let mut file = File::create(&temp).await?;
        file.write_all(&data).await?;
        publish(file, &temp, &checkpoint).await
    }

    pub(super) async fn remove(&self) -> Result<(), VideoError> {
        match fs::remove_dir_all(&self.dir).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{index}.media"))
    }

    pub(super) async fn completed(
        &self,
        index: usize,
        resource: &Resource,
    ) -> Result<Option<u64>, VideoError> {
        let path = self.path(index);
        let meta = match fs::metadata(&path).await {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let length = meta.len();
        if length > 0
            && length <= MAX_RESOURCE_BYTES
            && resource.range.map_or(true, |range| range.len() == length)
        {
            return Ok(Some(length));
        }
        fs::remove_file(&path).await?;
        Ok(None)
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
    use crate::features::video_downloads::{MediaSegment, Track};

    #[tokio::test]
    async fn checkpoints_survive_only_for_the_same_plan() {
        let dir = tempfile::tempdir().unwrap();
        let staging = Staging {
            dir: dir.path().join("staging"),
        };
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
        staging.prepare(&plan).await.unwrap();
        fs::write(staging.path(0), b"complete").await.unwrap();
        fs::write(staging.path(1).with_extension("tmp"), b"incomplete")
            .await
            .unwrap();
        staging.prepare(&plan).await.unwrap();
        assert_eq!(staging.completed(0, &resource).await.unwrap(), Some(8));
        assert_eq!(staging.completed(1, &resource).await.unwrap(), None);
        plan.resolution = Some(1080);
        staging.prepare(&plan).await.unwrap();
        assert_eq!(staging.completed(0, &resource).await.unwrap(), None);
    }
}

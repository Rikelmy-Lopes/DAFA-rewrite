//! Per-download segment state files and resume compatibility.

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::features::downloads::error::DownloadError;
use crate::features::downloads::model::segment::{Segment, SegmentStatus};
use crate::features::downloads::ports::SegmentPersistence;
use crate::ids::DownloadId;
use crate::ports::fs::FileSystem;
use crate::ports::net::ByteRange;

/// Schema version of a segment state file.
pub const SEGMENT_STATE_VERSION: u32 = 1;

/// Outcome of reading a segment state file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentLoad {
    /// No state exists.
    Missing,
    /// State was read and is structurally valid.
    Loaded(Vec<Segment>),
    /// State was unreadable or incompatible; the download restarts.
    Corrupt,
}

/// Result of checking saved segments against the destination file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePlan {
    /// Segments to resume with adjusted offsets and statuses.
    pub segments: Vec<Segment>,
    /// Whether the whole download restarts from zero.
    pub restart_all: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct SegmentFile {
    version: u32,
    segments: Vec<SegmentRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SegmentRecord {
    index: u32,
    start: u64,
    end: u64,
    offset: u64,
    status: SegmentStatus,
}

impl From<&Segment> for SegmentRecord {
    fn from(segment: &Segment) -> Self {
        Self {
            index: segment.index,
            start: segment.range.start,
            end: segment.range.end,
            offset: segment.offset,
            status: segment.status,
        }
    }
}

impl SegmentRecord {
    fn into_segment(self) -> Option<Segment> {
        if self.start >= self.end && !(self.start == 0 && self.end == 0) {
            return None;
        }
        let length = self.end.saturating_sub(self.start);
        if self.offset > length {
            return None;
        }
        Some(Segment {
            index: self.index,
            range: ByteRange::new(self.start, self.end),
            offset: self.offset,
            status: self.status,
        })
    }
}

/// JSON adapter for per-download segment state.
#[derive(Debug, Clone)]
pub struct SegmentStateStore<F: FileSystem> {
    file_system: Arc<F>,
    directory: PathBuf,
}

impl<F: FileSystem> SegmentStateStore<F> {
    /// Creates a store for one segment directory.
    #[must_use]
    pub fn new(file_system: Arc<F>, directory: PathBuf) -> Self {
        Self {
            file_system,
            directory,
        }
    }

    /// Returns the state file path for a download.
    #[must_use]
    pub fn path_for(&self, id: DownloadId) -> PathBuf {
        self.directory.join(format!("{id}.json"))
    }

    /// Loads segment state for a download.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::Storage`] when the file exists but cannot be
    /// read.
    pub fn load(&self, id: DownloadId) -> Result<SegmentLoad, DownloadError> {
        let path = self.path_for(id);
        let text = self
            .file_system
            .read_to_string(&path)
            .map_err(|error| DownloadError::Storage(error.to_string()))?;
        let Some(text) = text else {
            return Ok(SegmentLoad::Missing);
        };
        let file = match serde_json::from_str::<SegmentFile>(&text) {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(
                    id = %id,
                    path = %path.display(),
                    error = %crate::logging::format_error_chain(&error),
                    "segment state is corrupt; restarting the download"
                );
                return Ok(SegmentLoad::Corrupt);
            }
        };
        if file.version != SEGMENT_STATE_VERSION {
            tracing::warn!(
                id = %id,
                path = %path.display(),
                version = file.version,
                expected = SEGMENT_STATE_VERSION,
                "segment state version is unsupported; restarting the download"
            );
            return Ok(SegmentLoad::Corrupt);
        }
        let mut segments = Vec::new();
        for record in file.segments {
            let Some(segment) = record.into_segment() else {
                tracing::warn!(
                    id = %id,
                    path = %path.display(),
                    "segment record is invalid; restarting the download"
                );
                return Ok(SegmentLoad::Corrupt);
            };
            segments.push(segment);
        }
        segments.sort_by_key(|segment| segment.index);
        Ok(SegmentLoad::Loaded(segments))
    }

    /// Saves segment state atomically.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::Storage`] when serialization or the write fails.
    pub fn save(&self, id: DownloadId, segments: &[Segment]) -> Result<(), DownloadError> {
        let file = SegmentFile {
            version: SEGMENT_STATE_VERSION,
            segments: segments.iter().map(SegmentRecord::from).collect(),
        };
        let path = self.path_for(id);
        let encoded = serde_json::to_vec_pretty(&file).map_err(|error| {
            DownloadError::Storage(format!("serialize {}: {error}", path.display()))
        })?;
        self.file_system
            .write_atomic(&path, &encoded)
            .map_err(|error| DownloadError::Storage(error.to_string()))
    }

    /// Deletes segment state for a download.
    ///
    /// # Errors
    ///
    /// Returns [`DownloadError::Storage`] when the file cannot be removed.
    pub fn delete(&self, id: DownloadId) -> Result<(), DownloadError> {
        self.file_system
            .remove_file(&self.path_for(id))
            .map_err(|error| DownloadError::Storage(error.to_string()))
    }
}

impl<F: FileSystem + 'static> SegmentPersistence for SegmentStateStore<F> {
    fn load(&self, id: DownloadId) -> Result<SegmentLoad, DownloadError> {
        Self::load(self, id)
    }

    fn save(&self, id: DownloadId, segments: &[Segment]) -> Result<(), DownloadError> {
        Self::save(self, id, segments)
    }

    fn delete(&self, id: DownloadId) -> Result<(), DownloadError> {
        Self::delete(self, id)
    }
}

/// Checks saved segments against the destination file length.
///
/// Ranges must cover `[0, file_len)` without gaps. An offset past its range
/// restarts only that segment. A range mismatch restarts the whole download.
#[must_use]
pub fn resume_plan(saved: &[Segment], file_len: u64) -> ResumePlan {
    if !ranges_are_contiguous(saved, file_len) {
        return ResumePlan {
            segments: Vec::new(),
            restart_all: true,
        };
    }
    let segments = saved
        .iter()
        .map(|segment| {
            let length = segment.range.len();
            let offset = if segment.offset > length {
                0
            } else {
                segment.offset
            };
            let status = if offset == length {
                SegmentStatus::Complete
            } else if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            };
            Segment {
                offset,
                status,
                ..*segment
            }
        })
        .collect();
    ResumePlan {
        segments,
        restart_all: false,
    }
}

fn ranges_are_contiguous(segments: &[Segment], file_len: u64) -> bool {
    if segments.is_empty() {
        return file_len == 0;
    }
    let mut expected = 0;
    for segment in segments {
        if segment.range.start != expected {
            return false;
        }
        expected = segment.range.end;
    }
    expected == file_len
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::fs::StdFileSystem;

    fn segment(index: u32, start: u64, end: u64, offset: u64) -> Segment {
        Segment {
            index,
            range: ByteRange::new(start, end),
            offset,
            status: if offset == 0 {
                SegmentStatus::Pending
            } else {
                SegmentStatus::Running
            },
        }
    }

    fn store() -> (tempfile::TempDir, SegmentStateStore<StdFileSystem>) {
        let directory = tempfile::tempdir().expect("temp dir");
        let store =
            SegmentStateStore::new(Arc::new(StdFileSystem), directory.path().join("segments"));
        (directory, store)
    }

    #[test]
    fn segment_state_round_trips() {
        let (_directory, store) = store();
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let segments = vec![segment(0, 0, 10, 4), segment(1, 10, 20, 0)];

        store.save(id, &segments).expect("save");
        let loaded = store.load(id).expect("load");

        assert_eq!(loaded, SegmentLoad::Loaded(segments));
    }

    #[test]
    fn corrupt_segment_file_reports_corrupt() {
        let (directory, store) = store();
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        std::fs::create_dir_all(directory.path().join("segments")).expect("dir");
        std::fs::write(store.path_for(id), "{oops").expect("write");

        assert_eq!(store.load(id).expect("load"), SegmentLoad::Corrupt);
    }

    #[test]
    fn missing_segment_file_reports_missing() {
        let (_directory, store) = store();

        let loaded = store
            .load(DownloadId::from_uuid(uuid::Uuid::from_u128(9)))
            .expect("load");

        assert_eq!(loaded, SegmentLoad::Missing);
    }

    #[test]
    fn mismatched_range_restarts_the_whole_download() {
        let plan = resume_plan(&[segment(0, 0, 10, 5)], 11);

        assert!(plan.restart_all);
        assert!(plan.segments.is_empty());
    }

    #[test]
    fn offset_past_its_range_restarts_only_that_segment() {
        let saved = vec![segment(0, 0, 10, 4), segment(1, 10, 20, 20)];

        let plan = resume_plan(&saved, 20);

        assert!(!plan.restart_all);
        assert_eq!(plan.segments[0].offset, 4);
        assert_eq!(plan.segments[1].offset, 0);
        assert_eq!(plan.segments[1].status, SegmentStatus::Pending);
    }

    #[test]
    fn complete_offsets_are_marked_complete() {
        let saved = vec![segment(0, 0, 10, 10), segment(1, 10, 20, 3)];

        let plan = resume_plan(&saved, 20);

        assert_eq!(plan.segments[0].status, SegmentStatus::Complete);
        assert_eq!(plan.segments[1].status, SegmentStatus::Running);
    }

    #[test]
    fn delete_removes_segment_state() {
        let (_directory, store) = store();
        let id = DownloadId::from_uuid(uuid::Uuid::from_u128(3));
        store.save(id, &[segment(0, 0, 4, 0)]).expect("save");

        store.delete(id).expect("delete");

        assert_eq!(store.load(id).expect("load"), SegmentLoad::Missing);
    }
}

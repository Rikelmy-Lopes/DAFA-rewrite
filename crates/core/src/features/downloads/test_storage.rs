use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::ports::fs::{OffsetWriter, PortWriter, StorageError, StoragePort};

pub(super) enum StorageOperation {
    CheckPublication,
    Preallocate(u64),
    WriteAt,
    Append,
}

pub(super) trait StorageHooks {
    fn before(&self, operation: StorageOperation) -> Result<(), StorageError>;
}

#[derive(Debug, Default)]
pub(super) struct MemoryStorage<H> {
    files: Mutex<HashMap<PathBuf, Vec<u8>>>,
    pub(super) hooks: H,
}

impl<H> MemoryStorage<H> {
    pub(super) fn seed(&self, path: PathBuf, data: Vec<u8>) {
        self.files.lock().expect("lock").insert(path, data);
    }

    pub(super) fn contents(&self, path: &Path) -> Option<Vec<u8>> {
        self.files.lock().expect("lock").get(path).cloned()
    }
}

impl<H: StorageHooks + Send + Sync> StoragePort for MemoryStorage<H> {
    fn check_publication(&self, _output: &Path) -> Result<(), StorageError> {
        self.hooks.before(StorageOperation::CheckPublication)
    }

    fn preallocate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
        self.hooks.before(StorageOperation::Preallocate(size))?;
        self.truncate(path, size)
    }

    fn writer(&self, path: &Path) -> Result<Box<dyn OffsetWriter + '_>, StorageError> {
        Ok(Box::new(PortWriter::new(self, path)))
    }

    fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        self.hooks.before(StorageOperation::WriteAt)?;
        let mut files = self.files.lock().expect("lock");
        let buffer = files.entry(path.to_path_buf()).or_default();
        let start = usize::try_from(offset).expect("fits");
        let end = start + data.len();
        if buffer.len() < end {
            buffer.resize(end, 0);
        }
        buffer[start..end].copy_from_slice(data);
        Ok(())
    }

    fn append(&self, path: &Path, data: &[u8]) -> Result<(), StorageError> {
        self.hooks.before(StorageOperation::Append)?;
        self.files
            .lock()
            .expect("lock")
            .entry(path.to_path_buf())
            .or_default()
            .extend_from_slice(data);
        Ok(())
    }

    fn sync(&self, _path: &Path) -> Result<(), StorageError> {
        Ok(())
    }

    fn truncate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
        self.files
            .lock()
            .expect("lock")
            .entry(path.to_path_buf())
            .or_default()
            .resize(usize::try_from(size).expect("fits"), 0);
        Ok(())
    }

    fn rename_no_replace(&self, from: &Path, to: &Path) -> Result<(), StorageError> {
        let mut files = self.files.lock().expect("lock");
        if files.contains_key(to) {
            return Err(StorageError::AlreadyExists(format!(
                "rename {} to {} fails because the target exists",
                from.display(),
                to.display()
            )));
        }
        let contents = files.remove(from).ok_or_else(|| {
            StorageError::NotFound(format!(
                "rename source {} to target {}",
                from.display(),
                to.display()
            ))
        })?;
        files.insert(to.to_path_buf(), contents);
        Ok(())
    }

    fn delete(&self, path: &Path) -> Result<(), StorageError> {
        self.files.lock().expect("lock").remove(path);
        Ok(())
    }

    fn len(&self, path: &Path) -> Result<u64, StorageError> {
        self.files
            .lock()
            .expect("lock")
            .get(path)
            .map(|data| u64::try_from(data.len()).expect("fits"))
            .ok_or_else(|| StorageError::NotFound(path.display().to_string()))
    }
}

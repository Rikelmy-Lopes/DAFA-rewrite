//! Filesystem ports and the standard-library adapter.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Failure while reading or writing a file.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum FsError {
    /// The file does not exist.
    #[error("file not found: {0}")]
    NotFound(String),
    /// An operating system operation failed.
    #[error("filesystem error: {0}")]
    Io(String),
}

/// Atomic file operations used by configuration and state stores.
pub trait FileSystem: Send + Sync {
    /// Reads a file as text, or `None` when it does not exist.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] for any other read failure.
    fn read_to_string(&self, path: &Path) -> Result<Option<String>, FsError>;

    /// Writes a file atomically: temporary file, flush, rename.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] when any step fails.
    fn write_atomic(&self, path: &Path, contents: &[u8]) -> Result<(), FsError>;

    /// Removes a file. A missing file is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] for any other removal failure.
    fn remove_file(&self, path: &Path) -> Result<(), FsError>;

    /// Creates a directory and its parents.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] when the directory cannot be created.
    fn create_dir_all(&self, path: &Path) -> Result<(), FsError>;

    /// Returns whether a path exists.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] when existence cannot be determined.
    fn exists(&self, path: &Path) -> Result<bool, FsError>;

    /// Lists file names in a directory.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Io`] when the directory cannot be read.
    fn list_dir(&self, path: &Path) -> Result<Vec<String>, FsError>;
}

/// Filesystem adapter over [`std::fs`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StdFileSystem;

impl FileSystem for StdFileSystem {
    fn read_to_string(&self, path: &Path) -> Result<Option<String>, FsError> {
        match fs::read_to_string(path) {
            Ok(contents) => Ok(Some(contents)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io_error("read", path, &error)),
        }
    }

    fn write_atomic(&self, path: &Path, contents: &[u8]) -> Result<(), FsError> {
        let parent = path
            .parent()
            .ok_or_else(|| FsError::Io(format!("path has no parent: {}", path.display())))?;
        fs::create_dir_all(parent).map_err(|error| io_error("create_dir_all", parent, &error))?;
        let temporary = temporary_path(path);
        {
            let mut file = fs::File::create(&temporary)
                .map_err(|error| io_error("create", &temporary, &error))?;
            file.write_all(contents)
                .map_err(|error| io_error("write", &temporary, &error))?;
            file.sync_all()
                .map_err(|error| io_error("sync", &temporary, &error))?;
        }
        fs::rename(&temporary, path).map_err(|error| io_error("rename", &temporary, &error))
    }

    fn remove_file(&self, path: &Path) -> Result<(), FsError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error("remove_file", path, &error)),
        }
    }

    fn create_dir_all(&self, path: &Path) -> Result<(), FsError> {
        fs::create_dir_all(path).map_err(|error| io_error("create_dir_all", path, &error))
    }

    fn exists(&self, path: &Path) -> Result<bool, FsError> {
        match fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(io_error("metadata", path, &error)),
        }
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<String>, FsError> {
        let entries = fs::read_dir(path).map_err(|error| io_error("list_dir", path, &error))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| io_error("list_dir entry", path, &error))?;
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }
}

fn io_error(operation: &str, path: &Path, error: &std::io::Error) -> FsError {
    FsError::Io(format!("{operation} {}: {error}", path.display()))
}

fn storage_error(operation: &str, path: &Path, error: &std::io::Error) -> StorageError {
    StorageError::Io(format!("{operation} {}: {error}", path.display()))
}

/// Returns the sibling temporary path used by atomic writes.
#[must_use]
pub fn temporary_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().map_or_else(
        || std::ffi::OsString::from("temporary"),
        std::ffi::OsStr::to_os_string,
    );
    name.push(".tmp");
    path.with_file_name(name)
}

/// Writes the whole buffer at a byte offset on the current platform.
fn write_all_at(file: &fs::File, data: &[u8], offset: u64) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt as _;
        file.write_all_at(data, offset)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt as _;
        let mut written = 0;
        while written < data.len() {
            let count = file.seek_write(&data[written..], offset + written as u64)?;
            if count == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            written += count;
        }
        Ok(())
    }
}

/// Failure from the byte storage port.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StorageError {
    /// The file does not exist.
    #[error("file not found: {0}")]
    NotFound(String),
    /// An operating system operation failed.
    #[error("storage error: {0}")]
    Io(String),
    /// A rename was rejected because the target already exists.
    #[error("rename target already exists: {0}")]
    AlreadyExists(String),
}

/// Offset writes against one file that stays open.
pub trait OffsetWriter: Send {
    /// Writes `data` at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the write fails.
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), StorageError>;
}

/// Byte-level storage used by transfers.
pub trait StoragePort: Send + Sync {
    /// Creates a file and sets its length to `size` before transfer.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be created.
    fn preallocate(&self, path: &Path, size: u64) -> Result<(), StorageError>;

    /// Opens a writer that keeps the file handle open across writes.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be opened.
    fn writer(&self, path: &Path) -> Result<Box<dyn OffsetWriter + '_>, StorageError>;

    /// Writes `data` at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the write fails.
    fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError>;

    /// Appends `data` to the end of a file.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the write fails.
    fn append(&self, path: &Path, data: &[u8]) -> Result<(), StorageError>;

    /// Flushes a file to stable storage.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the flush fails.
    fn sync(&self, path: &Path) -> Result<(), StorageError>;

    /// Sets the file length.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be resized.
    fn truncate(&self, path: &Path, size: u64) -> Result<(), StorageError>;

    /// Renames a file without replacing an existing target.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::AlreadyExists`] when the target exists, and
    /// [`StorageError::Io`] or [`StorageError::NotFound`] when the rename fails.
    fn rename_no_replace(&self, from: &Path, to: &Path) -> Result<(), StorageError>;

    /// Checks whether the output directory supports publishing without replacement.
    ///
    /// # Errors
    ///
    /// Returns a storage error if publication cannot be performed in the directory.
    fn check_publication(&self, _output: &Path) -> Result<(), StorageError> {
        Ok(())
    }

    /// Deletes a file. A missing file is not an error.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] when the file cannot be removed.
    fn delete(&self, path: &Path) -> Result<(), StorageError>;

    /// Returns the file length.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::NotFound`] when the file is absent.
    fn len(&self, path: &Path) -> Result<u64, StorageError>;
}

/// Byte storage adapter over [`std::fs`].
#[derive(Debug, Clone, Copy, Default)]
pub struct StdStorage;

#[cfg(windows)]
#[allow(unsafe_code)]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide_path = |path: &Path| {
        let path = std::path::absolute(path)?;
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        wide.push(0);
        Ok(wide)
    };
    let from = wide_path(from)?;
    let to = wide_path(to)?;
    // Both buffers are live and NUL-terminated. Zero flags forbid replacement and copying.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    use rustix::io::Errno;

    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => rename_by_link(from, to),
        result => result.map_err(Into::into),
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
use rename_by_link as rename_no_replace;

#[cfg(not(windows))]
fn rename_by_link(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::hard_link(from, to)?;
    if let Err(error) = fs::remove_file(from) {
        let _ = fs::remove_file(to);
        return Err(error);
    }
    Ok(())
}

/// Writer that keeps one [`fs::File`] open for every chunk.
struct StdWriter {
    file: fs::File,
    path: PathBuf,
}

impl OffsetWriter for StdWriter {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        write_all_at(&self.file, data, offset)
            .map_err(|error| storage_error("write_at", &self.path, &error))
    }
}

/// Fallback writer for adapters that keep no open file handle.
pub struct PortWriter<'a> {
    storage: &'a dyn StoragePort,
    path: PathBuf,
}

impl<'a> PortWriter<'a> {
    /// Builds a writer that forwards each write to `storage`.
    #[must_use]
    pub fn new(storage: &'a dyn StoragePort, path: &Path) -> Self {
        Self {
            storage,
            path: path.to_path_buf(),
        }
    }
}

impl OffsetWriter for PortWriter<'_> {
    fn write_at(&mut self, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        self.storage.write_at(&self.path, offset, data)
    }
}

impl StoragePort for StdStorage {
    fn preallocate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|error| storage_error("open", path, &error))?;
        file.set_len(size)
            .map_err(|error| storage_error("set_len", path, &error))
    }

    fn writer(&self, path: &Path) -> Result<Box<dyn OffsetWriter + '_>, StorageError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| storage_error("open", path, &error))?;
        Ok(Box::new(StdWriter {
            file,
            path: path.to_path_buf(),
        }))
    }

    fn write_at(&self, path: &Path, offset: u64, data: &[u8]) -> Result<(), StorageError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| storage_error("open", path, &error))?;
        write_all_at(&file, data, offset).map_err(|error| storage_error("write_at", path, &error))
    }

    fn append(&self, path: &Path, data: &[u8]) -> Result<(), StorageError> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| storage_error("open", path, &error))?;
        file.write_all(data)
            .map_err(|error| storage_error("append", path, &error))
    }

    fn sync(&self, path: &Path) -> Result<(), StorageError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| storage_error("open", path, &error))?;
        file.sync_all()
            .map_err(|error| storage_error("sync", path, &error))
    }

    fn truncate(&self, path: &Path, size: u64) -> Result<(), StorageError> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    StorageError::NotFound(path.display().to_string())
                } else {
                    storage_error("open", path, &error)
                }
            })?;
        file.set_len(size)
            .map_err(|error| storage_error("truncate", path, &error))
    }

    fn rename_no_replace(&self, from: &Path, to: &Path) -> Result<(), StorageError> {
        if from == to {
            return Ok(());
        }
        rename_no_replace(from, to).map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => StorageError::AlreadyExists(format!(
                "rename {} to {} fails because the target exists",
                from.display(),
                to.display()
            )),
            std::io::ErrorKind::NotFound => StorageError::NotFound(format!(
                "rename source {} to target {}",
                from.display(),
                to.display()
            )),
            _ => storage_error("rename_no_replace", to, &error),
        })
    }

    fn check_publication(&self, output: &Path) -> Result<(), StorageError> {
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let map_error = |error| storage_error("check_publication", parent, &error);
        fs::create_dir_all(parent).map_err(map_error)?;
        let probe = tempfile::tempdir_in(parent).map_err(map_error)?;
        let source = probe.path().join("source");
        let target = probe.path().join("target");
        fs::File::create(&source).map_err(map_error)?;
        rename_no_replace(&source, &target).map_err(map_error)?;
        probe.close().map_err(map_error)
    }

    fn delete(&self, path: &Path) -> Result<(), StorageError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error("delete", path, &error)),
        }
    }

    fn len(&self, path: &Path) -> Result<u64, StorageError> {
        fs::metadata(path)
            .map(|metadata| metadata.len())
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    StorageError::NotFound(path.display().to_string())
                } else {
                    storage_error("metadata", path, &error)
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_file_system_round_trips_through_an_atomic_write() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("nested").join("state.json");
        let file_system = StdFileSystem;

        file_system
            .write_atomic(&path, b"{\"value\":1}")
            .expect("write succeeds");

        assert_eq!(
            file_system.read_to_string(&path).expect("read succeeds"),
            Some("{\"value\":1}".to_owned())
        );
        assert!(!temporary_path(&path).exists());
    }

    #[test]
    fn missing_file_reads_as_none() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("absent.json");

        let result = StdFileSystem.read_to_string(&path).expect("read succeeds");

        assert_eq!(result, None);
    }

    #[test]
    fn listing_failure_names_the_operation_and_path() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("missing");
        let message = StdFileSystem
            .list_dir(&path)
            .expect_err("listing a missing directory fails")
            .to_string();

        assert!(message.contains("list_dir"));
        assert!(message.contains(&path.display().to_string()));
    }

    #[test]
    fn std_writer_writes_offsets_through_one_handle() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("download.bin");
        let storage = StdStorage;
        storage.preallocate(&path, 6).expect("preallocate");
        let mut writer = storage.writer(&path).expect("writer");

        writer.write_at(3, b"def").expect("second range");
        writer.write_at(0, b"abc").expect("first range");
        drop(writer);

        assert_eq!(std::fs::read(&path).expect("read"), b"abcdef");
    }

    #[test]
    fn std_storage_truncate_reports_a_missing_file() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("absent.bin.part");

        let result = StdStorage.truncate(&path, 0);

        assert!(matches!(result, Err(StorageError::NotFound(_))));
    }

    #[test]
    fn std_storage_never_replaces_the_rename_target() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source = directory.path().join("download.bin.part");
        let target = directory.path().join("download.bin");
        std::fs::write(&source, b"part").expect("write source");
        std::fs::write(&target, b"final").expect("write target");

        let result = StdStorage.rename_no_replace(&source, &target);

        assert!(matches!(result, Err(StorageError::AlreadyExists(_))));
        assert_eq!(std::fs::read(&source).expect("read source"), b"part");
        assert_eq!(std::fs::read(&target).expect("read target"), b"final");
    }

    #[test]
    fn std_storage_rename_no_replace_moves_the_source() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source = directory.path().join("download.bin.part");
        let target = directory.path().join("download.bin");
        std::fs::write(&source, b"part").expect("write source");

        StdStorage
            .rename_no_replace(&source, &target)
            .expect("rename succeeds");

        assert!(!source.exists());
        assert_eq!(std::fs::read(&target).expect("read target"), b"part");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn native_rename_moves_a_directory_that_cannot_be_hard_linked() {
        let directory = tempfile::tempdir().expect("temp dir");
        let source = directory.path().join("source");
        let target = directory.path().join("target");
        fs::create_dir(&source).expect("create source");
        assert!(fs::hard_link(&source, &target).is_err());

        StdStorage
            .rename_no_replace(&source, &target)
            .expect("native rename succeeds");

        assert!(!source.exists());
        assert!(target.is_dir());
    }

    #[test]
    fn publication_check_leaves_no_probe_files() {
        let directory = tempfile::tempdir().expect("temp dir");
        let output = directory.path().join("download.bin.part");

        StdStorage
            .check_publication(&output)
            .expect("probe succeeds");

        assert_eq!(fs::read_dir(directory.path()).expect("read dir").count(), 0);
    }

    #[test]
    fn storage_failure_names_the_operation_and_path() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("absent.bin");
        let message = StdStorage
            .write_at(&path, 0, b"data")
            .expect_err("writing a missing file fails")
            .to_string();

        assert!(message.contains("open"));
        assert!(message.contains(&path.display().to_string()));
    }

    #[test]
    fn std_storage_writes_at_offsets_and_reports_length() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("download.bin");
        let storage = StdStorage;

        storage.preallocate(&path, 8).expect("preallocate");
        storage.write_at(&path, 2, b"ab").expect("write");

        assert_eq!(storage.len(&path).expect("len"), 8);
        assert_eq!(
            std::fs::read(&path).expect("read"),
            vec![0, 0, b'a', b'b', 0, 0, 0, 0]
        );
    }
}

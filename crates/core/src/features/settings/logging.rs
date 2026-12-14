//! Logger construction, runtime level changes and file retention.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use thiserror::Error;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::features::settings::model::LogLevel;
use crate::features::settings::ports::LogLevelSink;
use crate::ports::fs::FileSystem;

/// Maximum number of daily log files kept by default.
pub const DEFAULT_LOG_RETENTION: usize = 14;

/// Failure while starting or pruning logging.
#[derive(Debug, Error)]
pub enum LoggingError {
    /// The log directory or files could not be used.
    #[error("log storage failed: {0}")]
    Storage(String),
    /// The log filter could not be constructed.
    #[error("log filter failed: {0}")]
    Filter(String),
    /// A global subscriber was already installed.
    #[error("logger already initialized: {0}")]
    AlreadyInitialized(String),
}

/// Running logger handle. Keep it alive for the whole process.
pub struct LoggingController {
    level: RwLock<LogLevel>,
    reload: Option<reload::Handle<EnvFilter, tracing_subscriber::Registry>>,
    _guard: WorkerGuard,
}

impl std::fmt::Debug for LoggingController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoggingController")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

impl LogLevelSink for LoggingController {
    fn set_level(&self, level: LogLevel) -> Result<(), String> {
        if let Ok(mut current) = self.level.write() {
            *current = level;
        }
        let Some(handle) = &self.reload else {
            return Ok(());
        };
        handle
            .modify(|filter| {
                *filter = EnvFilter::new(level.as_str());
            })
            .map_err(|error| error.to_string())
    }
}

/// Starts the global logger with daily rotation and bounded retention.
///
/// # Errors
///
/// Returns [`LoggingError`] when the log directory cannot be created, the
/// filter is invalid or a global subscriber already exists.
pub fn start(logs_dir: &Path, level: LogLevel) -> Result<LoggingController, LoggingError> {
    std::fs::create_dir_all(logs_dir).map_err(|error| LoggingError::Storage(error.to_string()))?;
    let appender = tracing_appender::rolling::daily(logs_dir, "dafa.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let (filter, handle) = reload::Layer::new(EnvFilter::new(level.as_str()));
    let subscriber = tracing_subscriber::registry().with(filter).with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(writer),
    );
    subscriber
        .try_init()
        .map_err(|error| LoggingError::AlreadyInitialized(error.to_string()))?;
    Ok(LoggingController {
        level: RwLock::new(level),
        reload: Some(handle),
        _guard: guard,
    })
}

/// Builds a standalone controller for a logger that is not installed.
#[must_use]
pub fn detached(level: LogLevel) -> LoggingController {
    LoggingController {
        level: RwLock::new(level),
        reload: None,
        _guard: tracing_appender::non_blocking(std::io::sink()).1,
    }
}

/// Returns the tracing filter for a log level.
#[must_use]
pub fn filter_for(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Warn => LevelFilter::WARN,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Trace => LevelFilter::TRACE,
    }
}

/// Deletes the oldest log files beyond the retention limit.
///
/// Log files are named by the daily appender and sort by date, so the oldest
/// names sort first.
///
/// # Errors
///
/// Returns [`LoggingError::Storage`] when the directory cannot be listed or a
/// file cannot be removed.
pub fn prune_logs<F: FileSystem>(
    file_system: &F,
    logs_dir: &Path,
    retention: usize,
) -> Result<usize, LoggingError> {
    let names = file_system
        .list_dir(logs_dir)
        .map_err(|error| LoggingError::Storage(error.to_string()))?;
    let mut logs: Vec<String> = names
        .into_iter()
        .filter(|name| name.starts_with("dafa.log"))
        .collect();
    logs.sort();
    let excess = logs.len().saturating_sub(retention);
    for name in logs.iter().take(excess) {
        file_system
            .remove_file(&logs_dir.join(name))
            .map_err(|error| LoggingError::Storage(error.to_string()))?;
    }
    Ok(excess)
}

/// Retention task state shared with the application runtime.
#[derive(Debug, Clone)]
pub struct RetentionTask {
    directory: std::path::PathBuf,
    retention: usize,
    deleted: Arc<Mutex<usize>>,
}

impl RetentionTask {
    /// Creates a retention task for a log directory.
    #[must_use]
    pub fn new(directory: std::path::PathBuf, retention: usize) -> Self {
        Self {
            directory,
            retention,
            deleted: Arc::new(Mutex::new(0)),
        }
    }

    /// Returns the number of files deleted by the last run.
    #[must_use]
    pub fn deleted(&self) -> usize {
        self.deleted.lock().map_or(0, |value| *value)
    }

    /// Prunes the log directory through the given filesystem.
    ///
    /// # Errors
    ///
    /// Returns [`LoggingError::Storage`] when pruning fails.
    pub fn run<F: FileSystem>(&self, file_system: &F) -> Result<(), LoggingError> {
        let deleted = prune_logs(file_system, &self.directory, self.retention)?;
        if let Ok(mut value) = self.deleted.lock() {
            *value = deleted;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::ports::fs::FsError;

    #[derive(Debug, Default)]
    struct ListFileSystem {
        names: Vec<String>,
        removed: Mutex<Vec<PathBuf>>,
    }

    impl FileSystem for ListFileSystem {
        fn read_to_string(&self, _path: &Path) -> Result<Option<String>, FsError> {
            Ok(None)
        }

        fn write_atomic(&self, _path: &Path, _contents: &[u8]) -> Result<(), FsError> {
            Ok(())
        }

        fn remove_file(&self, path: &Path) -> Result<(), FsError> {
            self.removed.lock().expect("lock").push(path.to_path_buf());
            Ok(())
        }

        fn create_dir_all(&self, _path: &Path) -> Result<(), FsError> {
            Ok(())
        }

        fn exists(&self, _path: &Path) -> Result<bool, FsError> {
            Ok(false)
        }

        fn list_dir(&self, _path: &Path) -> Result<Vec<String>, FsError> {
            Ok(self.names.clone())
        }
    }

    #[test]
    fn retention_deletes_the_oldest_files_only() {
        let file_system = ListFileSystem {
            names: vec![
                "dafa.log.2026-12-12".to_owned(),
                "dafa.log.2026-12-14".to_owned(),
                "unrelated.txt".to_owned(),
                "dafa.log.2026-12-13".to_owned(),
            ],
            removed: Mutex::new(Vec::new()),
        };

        let deleted = prune_logs(&file_system, Path::new("logs"), 2).expect("prune succeeds");

        assert_eq!(deleted, 1);
        assert_eq!(
            *file_system.removed.lock().expect("lock"),
            vec![PathBuf::from("logs").join("dafa.log.2026-12-12")]
        );
    }

    #[test]
    fn retention_task_reports_deleted_count() {
        let file_system = ListFileSystem {
            names: vec![
                "dafa.log.1".to_owned(),
                "dafa.log.2".to_owned(),
                "dafa.log.3".to_owned(),
            ],
            removed: Mutex::new(Vec::new()),
        };
        let task = RetentionTask::new(PathBuf::from("logs"), 1);

        task.run(&file_system).expect("prune succeeds");

        assert_eq!(task.deleted(), 2);
    }

    #[test]
    fn level_change_is_applied_to_the_running_controller() {
        let controller = detached(LogLevel::Info);

        controller
            .set_level(LogLevel::Trace)
            .expect("level changes");

        assert_eq!(*controller.level.read().expect("lock"), LogLevel::Trace);
    }

    #[test]
    fn filter_mapping_matches_each_level() {
        assert_eq!(filter_for(LogLevel::Error), LevelFilter::ERROR);
        assert_eq!(filter_for(LogLevel::Warn), LevelFilter::WARN);
        assert_eq!(filter_for(LogLevel::Info), LevelFilter::INFO);
        assert_eq!(filter_for(LogLevel::Debug), LevelFilter::DEBUG);
        assert_eq!(filter_for(LogLevel::Trace), LevelFilter::TRACE);
    }
}

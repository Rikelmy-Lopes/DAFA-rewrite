//! Logger construction, runtime level changes and file retention.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use thiserror::Error;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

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

/// Destination selected for the logger by the build mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogDestination {
    /// Write to the terminal only.
    Terminal,
    /// Write to daily files under the logs directory.
    File,
}

/// Returns the log destination for a build mode.
///
/// Debug builds keep logs on the terminal and never create log files. Release
/// builds write to the persistent log directory.
#[must_use]
pub const fn destination_for_build(debug_build: bool) -> LogDestination {
    if debug_build {
        LogDestination::Terminal
    } else {
        LogDestination::File
    }
}

#[derive(Debug, Clone, Copy)]
struct LogFilter {
    level: LogLevel,
    show_library_logs: bool,
}

impl<S: tracing::Subscriber> Layer<S> for LogFilter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>, _context: Context<'_, S>) -> bool {
        let root = metadata.target().split("::").next().unwrap_or_default();
        *metadata.level() <= filter_for(self.level)
            && (self.show_library_logs || matches!(root, "dafa" | "dafa_core"))
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(filter_for(self.level))
    }
}

/// Running logger handle. Keep it alive for the whole process.
pub struct LoggingController {
    filter: RwLock<LogFilter>,
    reload: Option<reload::Handle<LogFilter, tracing_subscriber::Registry>>,
    _guard: Option<WorkerGuard>,
}

impl std::fmt::Debug for LoggingController {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LoggingController")
            .field("filter", &self.filter)
            .finish_non_exhaustive()
    }
}

impl LogLevelSink for LoggingController {
    fn set_filter(&self, level: LogLevel, show_library_logs: bool) -> Result<(), String> {
        let mut current = self.filter.write().map_err(|error| error.to_string())?;
        let filter = LogFilter {
            level,
            show_library_logs,
        };
        if let Some(handle) = &self.reload {
            handle
                .modify(|current| {
                    *current = filter;
                })
                .map_err(|error| error.to_string())?;
        }
        *current = filter;
        Ok(())
    }
}

/// Starts the global logger for the current build mode.
///
/// Debug builds write structured logs to the terminal only and never touch the
/// logs directory. Release builds write daily files under `logs_dir`; when the
/// directory or file writer cannot be prepared, the logger falls back to the
/// terminal so the application keeps running.
///
/// # Errors
///
/// Returns [`LoggingError`] when the global subscriber cannot be installed.
pub fn start(
    logs_dir: &Path,
    level: LogLevel,
    show_library_logs: bool,
) -> Result<LoggingController, LoggingError> {
    let filter = LogFilter {
        level,
        show_library_logs,
    };
    match destination_for_build(cfg!(debug_assertions)) {
        LogDestination::Terminal => install(io::stderr, true, filter, None),
        LogDestination::File => match file_writer(logs_dir) {
            Some((writer, guard)) => install(writer, false, filter, Some(guard)),
            None => install(io::stderr, true, filter, None),
        },
    }
}

fn file_writer(logs_dir: &Path) -> Option<(NonBlocking, WorkerGuard)> {
    if let Err(error) = std::fs::create_dir_all(logs_dir) {
        eprintln!(
            "DAFA logging: cannot create log directory {}: {error}",
            logs_dir.display()
        );
        return None;
    }
    let appender = tracing_appender::rolling::daily(logs_dir, "dafa.log");
    Some(tracing_appender::non_blocking(appender))
}

fn install<W>(
    writer: W,
    ansi: bool,
    filter: LogFilter,
    guard: Option<WorkerGuard>,
) -> Result<LoggingController, LoggingError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let (layer, handle) = reload::Layer::new(filter);
    let subscriber = tracing_subscriber::registry().with(layer).with(
        tracing_subscriber::fmt::layer()
            .with_ansi(ansi)
            .with_target(true)
            .with_level(true)
            .with_file(true)
            .with_line_number(true)
            .with_writer(writer),
    );
    subscriber
        .try_init()
        .map_err(|error| LoggingError::AlreadyInitialized(error.to_string()))?;
    Ok(LoggingController {
        filter: RwLock::new(filter),
        reload: Some(handle),
        _guard: guard,
    })
}

/// Builds a standalone controller for a logger that is not installed.
#[must_use]
pub fn detached(level: LogLevel) -> LoggingController {
    LoggingController {
        filter: RwLock::new(LogFilter {
            level,
            show_library_logs: false,
        }),
        reload: None,
        _guard: None,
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
            .set_filter(LogLevel::Trace, true)
            .expect("level changes");

        let filter = controller.filter.read().expect("lock");
        assert_eq!(filter.level, LogLevel::Trace);
        assert!(filter.show_library_logs);
    }

    #[test]
    fn debug_builds_log_to_the_terminal_only() {
        assert_eq!(destination_for_build(true), LogDestination::Terminal);
    }

    #[test]
    fn release_builds_log_to_persistent_files() {
        assert_eq!(destination_for_build(false), LogDestination::File);
    }

    #[test]
    fn enabled_dependencies_respect_the_configured_level() {
        let output = captured_output(LogLevel::Info, true, || {
            tracing::debug!(target: "naga", "hidden debug");
            tracing::info!(target: "naga", "visible info");
        });
        assert!(!output.contains("hidden debug"));
        assert!(output.contains("visible info"));
    }

    #[test]
    fn application_targets_respect_the_configured_level() {
        let output = captured_output(LogLevel::Warn, false, || {
            tracing::info!(target: "dafa", "hidden info");
            tracing::warn!(target: "dafa_core", "visible warning");
        });
        assert!(!output.contains("hidden info"));
        assert!(output.contains("visible warning"));
    }

    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn captured_output(level: LogLevel, show_library_logs: bool, emit: impl FnOnce()) -> String {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = {
            let sink = Arc::clone(&sink);
            move || CaptureWriter(Arc::clone(&sink))
        };
        let subscriber = tracing_subscriber::registry()
            .with(LogFilter {
                level,
                show_library_logs,
            })
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .without_time()
                    .with_writer(writer),
            );
        tracing::subscriber::with_default(subscriber, emit);
        let bytes = sink.lock().expect("lock").clone();
        String::from_utf8(bytes).expect("utf8")
    }

    #[test]
    fn dependency_debug_records_are_suppressed_and_app_records_are_kept() {
        let output = captured_output(LogLevel::Trace, false, || {
            tracing::debug!(target: "naga::front::wgsl::lower", "naga internal detail");
            tracing::debug!(target: "naga::proc::overloads", "naga overloads detail");
            tracing::debug!(target: "naga::valid::expression", "naga validation detail");
            tracing::debug!(target: "wgpu_hal::vulkan::instance", "wgpu internal detail");
            tracing::debug!(target: "eframe::native::run", "eframe internal detail");
            tracing::debug!(
                target: "egui_system_font_provider",
                "font enumeration detail"
            );
            tracing::debug!(target: "dafa_core::features::downloads", "app detail");
            tracing::debug!(target: "dafa::ui", "ui detail");
            tracing::error!(target: "dafa_extra::dependency", "lookalike error");
            tracing::error!(target: "unknown_dependency", "unknown error");
        });

        assert!(!output.contains("naga internal detail"), "output: {output}");
        assert!(
            !output.contains("naga overloads detail"),
            "output: {output}"
        );
        assert!(
            !output.contains("naga validation detail"),
            "output: {output}"
        );
        assert!(!output.contains("wgpu internal detail"), "output: {output}");
        assert!(
            !output.contains("eframe internal detail"),
            "output: {output}"
        );
        assert!(
            !output.contains("font enumeration detail"),
            "output: {output}"
        );
        assert!(output.contains("app detail"), "output: {output}");
        assert!(output.contains("ui detail"), "output: {output}");
        assert!(!output.contains("lookalike error"), "output: {output}");
        assert!(!output.contains("unknown error"), "output: {output}");
    }

    #[test]
    fn dependency_warnings_require_the_library_setting() {
        for show_library_logs in [false, true] {
            let output = captured_output(LogLevel::Trace, show_library_logs, || {
                tracing::warn!(target: "wgpu_hal::vulkan::instance", "a real driver problem");
                tracing::error!(target: "naga::front", "a real shader problem");
            });

            assert_eq!(
                output.contains("a real driver problem"),
                show_library_logs,
                "output: {output}"
            );
            assert_eq!(
                output.contains("a real shader problem"),
                show_library_logs,
                "output: {output}"
            );
        }
    }

    #[test]
    fn reload_changes_dependency_visibility_and_level_without_reinitializing() {
        fn emit(marker: &str) {
            tracing::info!(target: "unknown_dependency", marker, "library event");
        }

        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = {
            let sink = Arc::clone(&sink);
            move || CaptureWriter(Arc::clone(&sink))
        };
        let filter = LogFilter {
            level: LogLevel::Info,
            show_library_logs: false,
        };
        let (layer, handle) = reload::Layer::new(filter);
        let subscriber = tracing_subscriber::registry().with(layer).with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(writer),
        );
        let controller = LoggingController {
            filter: RwLock::new(filter),
            reload: Some(handle),
            _guard: None,
        };
        tracing::subscriber::with_default(subscriber, || {
            emit("before");
            controller.set_filter(LogLevel::Info, true).expect("enable");
            emit("enabled");
            controller.set_filter(LogLevel::Error, true).expect("level");
            emit("too_verbose");
            controller
                .set_filter(LogLevel::Info, false)
                .expect("disable");
            emit("after");
        });
        let output = String::from_utf8(sink.lock().expect("lock").clone()).expect("utf8");
        assert!(output.contains("enabled"), "{output}");
        assert!(!output.contains("before"), "{output}");
        assert!(!output.contains("too_verbose"), "{output}");
        assert!(!output.contains("after"), "{output}");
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

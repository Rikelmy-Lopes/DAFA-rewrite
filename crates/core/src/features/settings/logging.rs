//! Logger construction, runtime level changes and file retention.

use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use thiserror::Error;
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

use crate::features::settings::model::LogLevel;
use crate::features::settings::ports::LogLevelSink;
use crate::ports::fs::FileSystem;

/// Maximum number of daily log files kept by default.
pub const DEFAULT_LOG_RETENTION: usize = 14;

/// Third-party modules whose verbose output is not actionable for the application.
///
/// These crates render the interface, the GPU pipeline and the embedded browser.
/// Their `debug` and `trace` records describe internal engine steps, not DAFA
/// behaviour, so they are held at warning level or stricter.
pub const QUIET_DEPENDENCY_MODULES: &[&str] = &[
    "naga",
    "wgpu",
    "wgpu_core",
    "wgpu_hal",
    "eframe",
    "egui",
    "egui_winit",
    "egui_wgpu",
    "egui_glow",
    "egui_system_font_provider",
    "winit",
    "wry",
    "tao",
    "polling",
    "accesskit",
];

/// Highest verbosity allowed for a third-party module.
const DEPENDENCY_MAX_LEVEL: LogLevel = LogLevel::Warn;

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

/// Returns the level applied to [`QUIET_DEPENDENCY_MODULES`].
///
/// A third-party module is never more verbose than its cap, and a stricter
/// configured level stays strict. Application modules keep the configured
/// level.
#[must_use]
pub const fn dependency_level(level: LogLevel) -> LogLevel {
    match level {
        LogLevel::Error => LogLevel::Error,
        LogLevel::Warn | LogLevel::Info | LogLevel::Debug | LogLevel::Trace => DEPENDENCY_MAX_LEVEL,
    }
}

/// Builds the filter directives for a configured level.
///
/// The first directive sets the level for every module; the remaining
/// directives lower only the noisy dependency modules, so their warnings and
/// errors still reach the log.
#[must_use]
pub fn filter_directives(level: LogLevel) -> String {
    let dependency = dependency_level(level).as_str();
    let mut directives = String::from(level.as_str());
    for module in QUIET_DEPENDENCY_MODULES {
        directives.push(',');
        directives.push_str(module);
        directives.push('=');
        directives.push_str(dependency);
    }
    directives
}

/// Builds the filter shared by terminal and file logging.
fn build_filter(level: LogLevel) -> Result<EnvFilter, LoggingError> {
    EnvFilter::try_new(filter_directives(level))
        .map_err(|error| LoggingError::Filter(error.to_string()))
}

/// Running logger handle. Keep it alive for the whole process.
pub struct LoggingController {
    level: RwLock<LogLevel>,
    reload: Option<reload::Handle<EnvFilter, tracing_subscriber::Registry>>,
    _guard: Option<WorkerGuard>,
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
        if let Some(handle) = &self.reload {
            let filter = build_filter(level).map_err(|error| error.to_string())?;
            handle
                .modify(|current| {
                    *current = filter;
                })
                .map_err(|error| error.to_string())?;
        }
        match self.level.write() {
            Ok(mut current) => *current = level,
            Err(_) => tracing::warn!("log level lock is poisoned"),
        }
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
pub fn start(logs_dir: &Path, level: LogLevel) -> Result<LoggingController, LoggingError> {
    match destination_for_build(cfg!(debug_assertions)) {
        LogDestination::Terminal => install(io::stderr, true, level, None),
        LogDestination::File => match file_writer(logs_dir) {
            Some((writer, guard)) => install(writer, false, level, Some(guard)),
            None => install(io::stderr, true, level, None),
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
    level: LogLevel,
    guard: Option<WorkerGuard>,
) -> Result<LoggingController, LoggingError>
where
    W: for<'writer> MakeWriter<'writer> + Send + Sync + 'static,
{
    let (filter, handle) = reload::Layer::new(build_filter(level)?);
    let subscriber = tracing_subscriber::registry().with(filter).with(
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
            .set_level(LogLevel::Trace)
            .expect("level changes");

        assert_eq!(*controller.level.read().expect("lock"), LogLevel::Trace);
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
    fn verbose_dependency_modules_are_capped_at_warning_level() {
        assert_eq!(dependency_level(LogLevel::Trace), LogLevel::Warn);
        assert_eq!(dependency_level(LogLevel::Debug), LogLevel::Warn);
        assert_eq!(dependency_level(LogLevel::Info), LogLevel::Warn);
    }

    #[test]
    fn a_stricter_configured_level_stays_strict_for_dependencies() {
        assert_eq!(dependency_level(LogLevel::Error), LogLevel::Error);
        assert_eq!(dependency_level(LogLevel::Warn), LogLevel::Warn);
    }

    #[test]
    fn application_modules_keep_the_configured_level() {
        let directives = filter_directives(LogLevel::Trace);

        assert!(directives.starts_with("trace,"), "directives: {directives}");
        assert!(!directives.contains("dafa"), "directives: {directives}");
    }

    #[test]
    fn naga_and_render_modules_are_filtered_by_prefix() {
        let directives = filter_directives(LogLevel::Debug);

        assert!(directives.contains("naga=warn"), "directives: {directives}");
        assert!(
            directives.contains("wgpu_core=warn"),
            "directives: {directives}"
        );
    }

    #[test]
    fn every_level_builds_a_valid_filter() {
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ] {
            build_filter(level).expect("directives are valid");
        }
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

    fn captured_output(level: LogLevel, emit: impl FnOnce()) -> String {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = {
            let sink = Arc::clone(&sink);
            move || CaptureWriter(Arc::clone(&sink))
        };
        let subscriber = tracing_subscriber::registry()
            .with(build_filter(level).expect("filter"))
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
        let output = captured_output(LogLevel::Trace, || {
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
    }

    #[test]
    fn dependency_warnings_survive_the_filter() {
        let output = captured_output(LogLevel::Trace, || {
            tracing::warn!(target: "wgpu_hal::vulkan::instance", "a real driver problem");
            tracing::error!(target: "naga::front", "a real shader problem");
        });

        assert!(output.contains("a real driver problem"), "output: {output}");
        assert!(output.contains("a real shader problem"), "output: {output}");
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

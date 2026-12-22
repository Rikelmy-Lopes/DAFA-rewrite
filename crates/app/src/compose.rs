//! Composition root: builds adapters, services, the runtime and the view model.

use std::path::Path;
use std::sync::Arc;

use dafa_core::clock::SystemClock;
use dafa_core::dispatch::event_bus::DEFAULT_EVENT_CAPACITY;
use dafa_core::dispatch::{Dispatcher, EventBus};
use dafa_core::features::browser::history::{BrowserHistory, JsonHistoryStore};
use dafa_core::features::browser::ports::DownloadSink;
use dafa_core::features::browser::service::{
    register_handlers as register_browser_handlers, BrowserService,
};
use dafa_core::features::downloads::bandwidth::BandwidthGovernor;
use dafa_core::features::downloads::http_adapter::ReqwestHttp;
use dafa_core::features::downloads::ports::FileProbe;
use dafa_core::features::downloads::segment_store::SegmentStateStore;
use dafa_core::features::downloads::service::{
    register_handlers as register_download_handlers, DownloadsPorts, DownloadsService,
};
use dafa_core::features::downloads::state_store::DownloadStateStore;
use dafa_core::features::settings::config_store::JsonConfigStore;
use dafa_core::features::settings::logging::{start, LoggingController, LoggingError};
use dafa_core::features::settings::model::ConfigError;
use dafa_core::features::settings::ports::{
    ConcurrencyLimitSink, ConfigStore, SegmentCountSink, SpeedLimitSink,
};
use dafa_core::features::settings::service::{
    register_handlers as register_settings_handlers, SettingsService,
};
use dafa_core::i18n::{Catalog, I18nError};
use dafa_core::ids::UuidIdSource;
use dafa_core::logging::format_error_chain;
use dafa_core::paths::{AppPaths, PathError};
use dafa_core::ports::fs::{StdFileSystem, StdStorage, StorageError};
use dafa_core::ports::net::HttpError;
use thiserror::Error;
use tokio::runtime::{Builder, Runtime};

use crate::viewmodel::{Startup, ViewModelDeps};

/// Failure while assembling the application.
#[derive(Debug, Error)]
pub enum ComposeError {
    /// Application paths could not be resolved.
    #[error(transparent)]
    Path(#[from] PathError),
    /// The embedded catalog is malformed.
    #[error(transparent)]
    Catalog(#[from] I18nError),
    /// The configuration could not be read.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Logging could not be started.
    #[error(transparent)]
    Logging(#[from] LoggingError),
    /// The HTTP client could not be built.
    #[error(transparent)]
    Http(#[from] HttpError),
    /// Download state could not be restored.
    #[error(transparent)]
    Downloads(#[from] dafa_core::features::downloads::error::DownloadError),
    /// The async runtime could not be started.
    #[error("async runtime failed: {0}")]
    Runtime(#[from] std::io::Error),
}

/// Everything the application shell needs after composition.
pub struct Bootstrap {
    /// Catalog shared by every widget.
    pub catalog: Arc<Catalog>,
    /// Dependencies for the view model.
    pub view_model: ViewModelDeps,
    /// Async runtime that owns every background task.
    pub runtime: Runtime,
    /// Logger handle; kept alive for the process lifetime.
    pub logging: Arc<LoggingController>,
}

/// Filesystem existence probe backed by [`std::fs`].
#[derive(Debug, Clone, Copy, Default)]
struct StdProbe;

/// Returns the optional limit for a configured bytes-per-second value.
fn speed_limit(bytes_per_second: u64) -> Option<u64> {
    (bytes_per_second > 0).then_some(bytes_per_second)
}

/// Bridges the settings speed limit to the downloads bandwidth governor.
#[derive(Debug, Clone)]
struct SpeedLimitAdapter {
    bandwidth: Arc<BandwidthGovernor>,
}

impl SpeedLimitSink for SpeedLimitAdapter {
    fn set_limit(&self, bytes_per_second: u64) {
        self.bandwidth
            .set_global_limit(speed_limit(bytes_per_second));
    }
}

/// Bridges the settings concurrency limit to the downloads scheduler.
#[derive(Debug, Clone)]
struct ConcurrencyLimitAdapter {
    downloads: Arc<DownloadsService>,
}

impl ConcurrencyLimitSink for ConcurrencyLimitAdapter {
    fn set_limit(&self, max_concurrent: u32) {
        self.downloads.set_max_concurrent(max_concurrent);
    }
}

/// Bridges the settings segment count to the downloads service.
#[derive(Debug, Clone)]
struct SegmentCountAdapter {
    downloads: Arc<DownloadsService>,
}

impl SegmentCountSink for SegmentCountAdapter {
    fn set_limit(&self, segment_count: u32) {
        self.downloads.set_segment_count(segment_count);
    }
}

impl FileProbe for StdProbe {
    fn exists(&self, path: &Path) -> Result<bool, StorageError> {
        match std::fs::metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(StorageError::Io(format!(
                "metadata {}: {}",
                path.display(),
                format_error_chain(&error)
            ))),
        }
    }
}

/// Builds every adapter, service and runtime handle.
///
/// # Errors
///
/// Returns a typed [`ComposeError`] when a required file, catalog entry or
/// adapter cannot be prepared.
pub fn bootstrap() -> Result<Bootstrap, ComposeError> {
    let paths = AppPaths::system()?;
    tracing::debug!(root = %paths.app_data_root().display(), "resolved application paths");
    let catalog = Arc::new(Catalog::english()?);
    let events = Arc::new(EventBus::new(DEFAULT_EVENT_CAPACITY));
    let dispatcher = Dispatcher::new(Arc::clone(&events));

    let file_system = Arc::new(StdFileSystem);
    let config_store = Arc::new(JsonConfigStore::new(
        Arc::clone(&file_system),
        paths.config_file(),
    ));
    let initial_config = config_store.load()?.config;
    let logging = Arc::new(start(
        &paths.logs_dir(),
        initial_config.log_level,
        initial_config.show_library_logs,
    )?);
    tracing::info!(
        level = initial_config.log_level.as_str(),
        logs = %paths.logs_dir().display(),
        "logging initialized"
    );
    let runtime = Builder::new_multi_thread().enable_all().build()?;

    let bandwidth = Arc::new(BandwidthGovernor::new(speed_limit(
        initial_config.max_download_speed,
    )));
    let state_store =
        DownloadStateStore::new(Arc::clone(&file_system), paths.download_state_file());
    let segment_store = SegmentStateStore::new(Arc::clone(&file_system), paths.segments_dir());
    let downloads = Arc::new(DownloadsService::new(DownloadsPorts {
        state: Arc::new(state_store),
        segments: Arc::new(segment_store),
        video_segments_dir: paths.video_segments_dir(),
        http: Arc::new(ReqwestHttp::new()?),
        storage: Arc::new(StdStorage),
        probe: Arc::new(StdProbe),
        ids: Arc::new(UuidIdSource),
        clock: Arc::new(SystemClock),
        events: Arc::clone(&events),
        directory: paths.downloads_dir().to_path_buf(),
        segment_count: initial_config.segment_count,
        max_concurrent: initial_config.max_concurrent_downloads,
        bandwidth: Arc::clone(&bandwidth),
    }));
    let settings = Arc::new(SettingsService::new(
        Arc::clone(&config_store) as Arc<dyn ConfigStore>,
        Arc::clone(&logging) as Arc<dyn dafa_core::features::settings::ports::LogLevelSink>,
        Arc::new(SpeedLimitAdapter {
            bandwidth: Arc::clone(&bandwidth),
        }),
        Arc::new(ConcurrencyLimitAdapter {
            downloads: Arc::clone(&downloads),
        }),
        Arc::new(SegmentCountAdapter {
            downloads: Arc::clone(&downloads),
        }),
        Arc::clone(&events),
    ));
    let subscription = events.subscribe();
    let settings_load = runtime.block_on(settings.load())?;
    let snapshot = settings_load.snapshot.clone();
    bandwidth.set_global_limit(speed_limit(snapshot.max_download_speed));
    let mut startup_keys = settings_load.warnings;
    register_settings_handlers(&dispatcher, Arc::clone(&settings));

    let report = downloads.restore()?;
    if let Some(warning) = report.warning {
        startup_keys.push(warning);
    }
    register_download_handlers(&dispatcher, (*downloads).clone());

    let history_store = Arc::new(JsonHistoryStore::new(
        Arc::clone(&file_system),
        paths.history_file(),
    ));
    let history = Arc::new(BrowserHistory::new(history_store, Arc::new(SystemClock)));
    if let Err(error) = history.restore() {
        tracing::warn!(
            error = %format_error_chain(&error),
            "browser history could not be restored"
        );
    }

    let sink: Arc<dyn DownloadSink> = Arc::clone(&downloads) as Arc<dyn DownloadSink>;
    let browser = Arc::new(BrowserService::new(
        sink,
        Arc::clone(&events),
        None,
        Arc::new(SystemClock),
    ));
    register_browser_handlers(&dispatcher, browser);

    let view_model = ViewModelDeps {
        dispatcher,
        runtime: runtime.handle().clone(),
        catalog: Arc::clone(&catalog),
        events: subscription,
        snapshot,
        downloads: Arc::clone(&downloads),
        downloads_dir: paths.downloads_dir().to_path_buf(),
        history: Arc::clone(&history),
        webview_data_dir: paths.webview_data_dir(),
        startup: Startup {
            warnings: startup_keys,
        },
    };

    Ok(Bootstrap {
        catalog,
        view_model,
        runtime,
        logging,
    })
}

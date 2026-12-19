//! Settings feature: configuration, validation and logging.
//!
//! The feature exposes commands, queries, events and a constructor that takes
//! its ports. The composition root wires the concrete adapters.

pub mod commands;
pub mod config_store;
pub mod events;
pub mod logging;
pub mod model;
pub mod ports;
pub mod service;

pub use commands::{
    SetLocale, SetLogLevel, SetMaxConcurrentDownloads, SetMaxDownloadSpeed, SetSegmentCount,
    SetShowLibraryLogs, SetTheme, SetWebviewEnabled,
};
pub use config_store::JsonConfigStore;
pub use events::{ConfigWarning, SettingsChanged};
pub use logging::{LogDestination, LoggingController, LoggingError, RetentionTask};
pub use model::{Config, ConfigError, LogLevel, SettingsSnapshot, Theme, CONFIG_VERSION};
pub use ports::{
    ConcurrencyLimitSink, ConfigLoad, ConfigStore, ConfigWarningKind, LogLevelSink,
    SegmentCountSink, SpeedLimitSink,
};
pub use service::{command_ids, register_handlers, SettingsLoad, SettingsService};

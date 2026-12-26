//! Settings use cases: load, validate, persist and publish.

use std::sync::Arc;

use crate::dispatch::{
    BoxFuture, Command, CommandError, CommandHandler, CommandId, Dispatcher, Event, EventBus,
};
use crate::features::settings::commands::{
    SetFileFinder, SetLocale, SetLogLevel, SetMaxConcurrentDownloads, SetMaxDownloadSpeed,
    SetSegmentCount, SetShowLibraryLogs, SetTheme, SetWebviewEnabled,
};
use crate::features::settings::events::{ConfigWarning, SettingsChanged};
use crate::features::settings::model::{
    valid_max_concurrent_downloads, valid_segment_count, Config, ConfigError, SettingsSnapshot,
};
use crate::features::settings::ports::{
    ConcurrencyLimitSink, ConfigLoad, ConfigStore, LogLevelSink, SegmentCountSink, SpeedLimitSink,
};
use crate::logging::format_error_chain;

/// Fields changed by a settings command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ConfigChanges {
    log_level: bool,
    speed_limit: bool,
    concurrency_limit: bool,
    segment_count: bool,
}

/// Result of loading settings for the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsLoad {
    /// Current configuration snapshot.
    pub snapshot: SettingsSnapshot,
    /// Catalog keys for recoverable problems.
    pub warnings: Vec<&'static str>,
}

/// Applies settings commands through the configuration store.
pub struct SettingsService {
    store: Arc<dyn ConfigStore>,
    sink: Arc<dyn LogLevelSink>,
    speed: Arc<dyn SpeedLimitSink>,
    concurrency: Arc<dyn ConcurrencyLimitSink>,
    segments: Arc<dyn SegmentCountSink>,
    events: Arc<EventBus>,
}

impl std::fmt::Debug for SettingsService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SettingsService")
            .finish_non_exhaustive()
    }
}

impl SettingsService {
    /// Creates a service from its ports.
    #[must_use]
    pub fn new(
        store: Arc<dyn ConfigStore>,
        sink: Arc<dyn LogLevelSink>,
        speed: Arc<dyn SpeedLimitSink>,
        concurrency: Arc<dyn ConcurrencyLimitSink>,
        segments: Arc<dyn SegmentCountSink>,
        events: Arc<EventBus>,
    ) -> Self {
        Self {
            store,
            sink,
            speed,
            concurrency,
            segments,
            events,
        }
    }

    /// Loads the current configuration and publishes load warnings.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the store cannot be read.
    pub async fn load(&self) -> Result<SettingsLoad, ConfigError> {
        let load = load_config(Arc::clone(&self.store)).await?;
        let warnings = load
            .warnings
            .iter()
            .map(|warning| warning.message_key())
            .collect();
        for warning in &load.warnings {
            self.events.publish(Arc::new(ConfigWarning {
                key: warning.message_key().to_owned(),
            }));
        }
        Ok(SettingsLoad {
            snapshot: load.config.snapshot(),
            warnings,
        })
    }

    /// Applies a settings command and returns events for the dispatcher.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CommandError`] without changing persisted state when
    /// the command is unknown or its value is invalid.
    pub async fn apply(&self, command: &dyn Command) -> Result<Vec<Arc<dyn Event>>, CommandError> {
        let load = load_config(Arc::clone(&self.store))
            .await
            .map_err(|error| config_read_error(&error))?;
        let mut events: Vec<Arc<dyn Event>> = load
            .warnings
            .iter()
            .map(|warning| {
                Arc::new(ConfigWarning {
                    key: warning.message_key().to_owned(),
                }) as Arc<dyn Event>
            })
            .collect();
        let mut config = load.config;
        let changes = apply_to_config(&mut config, command)?;
        save_config(Arc::clone(&self.store), config.clone())
            .await
            .map_err(config_write_error)?;
        if changes.speed_limit {
            self.speed.set_limit(config.max_download_speed);
            tracing::info!(
                limit = config.max_download_speed,
                "global download speed limit changed at runtime"
            );
        }
        if changes.concurrency_limit {
            self.concurrency.set_limit(config.max_concurrent_downloads);
            tracing::info!(
                limit = config.max_concurrent_downloads,
                "maximum concurrent downloads changed at runtime"
            );
        }
        if changes.segment_count {
            self.segments.set_limit(config.segment_count);
            tracing::info!(
                segment_count = config.segment_count,
                "segment count changed at runtime for new downloads"
            );
        }
        if changes.log_level {
            self.sink
                .set_filter(config.log_level, config.show_library_logs)
                .map_err(|detail| {
                    tracing::error!(
                        level = config.log_level.as_str(),
                        show_library_logs = config.show_library_logs,
                        error = %detail,
                        "logging settings could not be applied"
                    );
                    CommandError::handler("errors.logging.init", detail)
                })?;
            tracing::info!(
                level = config.log_level.as_str(),
                show_library_logs = config.show_library_logs,
                "logging settings changed at runtime"
            );
        }
        events.push(Arc::new(SettingsChanged {
            snapshot: config.snapshot(),
        }));
        tracing::info!(command = %command.id(), "settings updated");
        Ok(events)
    }
}

async fn load_config(store: Arc<dyn ConfigStore>) -> Result<ConfigLoad, ConfigError> {
    tokio::task::spawn_blocking(move || store.load())
        .await
        .map_err(|error| ConfigError::Read(format_error_chain(&error)))?
}

async fn save_config(store: Arc<dyn ConfigStore>, config: Config) -> Result<(), ConfigError> {
    tokio::task::spawn_blocking(move || store.save(&config))
        .await
        .map_err(|error| ConfigError::Write(format_error_chain(&error)))?
}

fn apply_to_config(
    config: &mut Config,
    command: &dyn Command,
) -> Result<ConfigChanges, CommandError> {
    let any = command.as_any();
    if let Some(command) = any.downcast_ref::<SetLocale>() {
        if command.locale.trim().is_empty() {
            return Err(rejected("locale", "errors.config.invalid_value"));
        }
        command.locale.clone_into(&mut config.locale);
        Ok(ConfigChanges::default())
    } else if let Some(command) = any.downcast_ref::<SetTheme>() {
        config.theme = command.theme;
        Ok(ConfigChanges::default())
    } else if let Some(command) = any.downcast_ref::<SetMaxConcurrentDownloads>() {
        if !valid_max_concurrent_downloads(command.value) {
            return Err(rejected(
                "max_concurrent_downloads",
                "errors.config.invalid_value",
            ));
        }
        config.max_concurrent_downloads = command.value;
        Ok(ConfigChanges {
            concurrency_limit: true,
            ..ConfigChanges::default()
        })
    } else if let Some(command) = any.downcast_ref::<SetMaxDownloadSpeed>() {
        config.max_download_speed = command.value;
        Ok(ConfigChanges {
            speed_limit: true,
            ..ConfigChanges::default()
        })
    } else if let Some(command) = any.downcast_ref::<SetSegmentCount>() {
        if !valid_segment_count(command.value) {
            return Err(rejected("segment_count", "errors.config.invalid_value"));
        }
        config.segment_count = command.value;
        Ok(ConfigChanges {
            segment_count: true,
            ..ConfigChanges::default()
        })
    } else if let Some(command) = any.downcast_ref::<SetWebviewEnabled>() {
        config.webview_enabled = command.value;
        Ok(ConfigChanges::default())
    } else if let Some(command) = any.downcast_ref::<SetFileFinder>() {
        config.file_finder = command.value;
        Ok(ConfigChanges::default())
    } else if let Some(command) = any.downcast_ref::<SetLogLevel>() {
        config.log_level = command.level;
        Ok(ConfigChanges {
            log_level: true,
            ..ConfigChanges::default()
        })
    } else if let Some(command) = any.downcast_ref::<SetShowLibraryLogs>() {
        config.show_library_logs = command.value;
        Ok(ConfigChanges {
            log_level: true,
            ..ConfigChanges::default()
        })
    } else {
        Err(CommandError::Unknown(command.id()))
    }
}

fn rejected(field: &str, message_key: &str) -> CommandError {
    CommandError::rejected(message_key, field)
}

fn config_read_error(error: &ConfigError) -> CommandError {
    CommandError::handler("errors.config.read", error.to_string())
}

fn config_write_error(error: ConfigError) -> CommandError {
    match error {
        ConfigError::InvalidValue { field, message_key } => {
            CommandError::rejected(message_key, field)
        }
        other => CommandError::handler("errors.config.write", other.to_string()),
    }
}

/// Registers every settings command with the dispatcher.
pub fn register_handlers(dispatcher: &Dispatcher, service: Arc<SettingsService>) {
    let handler: Arc<dyn CommandHandler> = Arc::new(SettingsHandlers { service });
    for id in command_ids() {
        dispatcher.register(id, Arc::clone(&handler));
    }
}

struct SettingsHandlers {
    service: Arc<SettingsService>,
}

impl CommandHandler for SettingsHandlers {
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
    ) -> BoxFuture<'a, Result<Vec<Arc<dyn Event>>, CommandError>> {
        Box::pin(async move { self.service.apply(command).await })
    }
}

/// Returns every settings command identifier.
#[must_use]
pub fn command_ids() -> [CommandId; 9] {
    [
        SetLocale::ID,
        SetTheme::ID,
        SetMaxConcurrentDownloads::ID,
        SetMaxDownloadSpeed::ID,
        SetSegmentCount::ID,
        SetWebviewEnabled::ID,
        SetFileFinder::ID,
        SetLogLevel::ID,
        SetShowLibraryLogs::ID,
    ]
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::num::NonZeroU32;
    use std::sync::Mutex;

    use super::*;
    use crate::features::settings::model::{FileFinderSettings, LogLevel, Theme};
    use crate::features::settings::ports::ConfigWarningKind;
    #[derive(Debug, Default)]
    struct MemoryStore {
        config: Mutex<Option<Config>>,
        saves: Mutex<usize>,
        warning: Mutex<Option<ConfigWarningKind>>,
    }

    impl ConfigStore for MemoryStore {
        fn load(&self) -> Result<ConfigLoad, ConfigError> {
            let config = self
                .config
                .lock()
                .expect("lock")
                .clone()
                .unwrap_or_default();
            let warnings = self
                .warning
                .lock()
                .expect("lock")
                .clone()
                .map(|warning| vec![warning])
                .unwrap_or_default();
            Ok(ConfigLoad { config, warnings })
        }

        fn save(&self, config: &Config) -> Result<(), ConfigError> {
            *self.config.lock().expect("lock") = Some(config.clone());
            *self.saves.lock().expect("lock") += 1;
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSink {
        levels: Mutex<Vec<(LogLevel, bool)>>,
    }

    impl LogLevelSink for RecordingSink {
        fn set_filter(&self, level: LogLevel, show_library_logs: bool) -> Result<(), String> {
            self.levels
                .lock()
                .expect("lock")
                .push((level, show_library_logs));
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSpeed {
        limits: Mutex<Vec<u64>>,
    }

    impl SpeedLimitSink for RecordingSpeed {
        fn set_limit(&self, bytes_per_second: u64) {
            self.limits.lock().expect("lock").push(bytes_per_second);
        }
    }

    #[derive(Debug, Default)]
    struct RecordingConcurrency {
        limits: Mutex<Vec<u32>>,
    }

    impl ConcurrencyLimitSink for RecordingConcurrency {
        fn set_limit(&self, max_concurrent: u32) {
            self.limits.lock().expect("lock").push(max_concurrent);
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSegments {
        limits: Mutex<Vec<u32>>,
    }

    impl SegmentCountSink for RecordingSegments {
        fn set_limit(&self, segment_count: u32) {
            self.limits.lock().expect("lock").push(segment_count);
        }
    }

    type Fixture = (
        Arc<SettingsService>,
        Arc<MemoryStore>,
        Arc<RecordingSink>,
        Arc<RecordingSpeed>,
        Arc<RecordingConcurrency>,
        Arc<RecordingSegments>,
    );

    fn service() -> Fixture {
        let store = Arc::new(MemoryStore::default());
        let sink = Arc::new(RecordingSink::default());
        let speed = Arc::new(RecordingSpeed::default());
        let concurrency = Arc::new(RecordingConcurrency::default());
        let segments = Arc::new(RecordingSegments::default());
        let service = Arc::new(SettingsService::new(
            Arc::clone(&store) as Arc<dyn ConfigStore>,
            Arc::clone(&sink) as Arc<dyn LogLevelSink>,
            Arc::clone(&speed) as Arc<dyn SpeedLimitSink>,
            Arc::clone(&concurrency) as Arc<dyn ConcurrencyLimitSink>,
            Arc::clone(&segments) as Arc<dyn SegmentCountSink>,
            Arc::new(EventBus::new(16)),
        ));
        (service, store, sink, speed, concurrency, segments)
    }

    #[tokio::test]
    async fn valid_theme_change_is_persisted_and_emitted() {
        let (service, store, _sink, _speed, _concurrency, _segments) = service();

        let events = service
            .apply(&SetTheme { theme: Theme::Dark })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store.config.lock().expect("lock").as_ref().map(|c| c.theme),
            Some(Theme::Dark)
        );
        assert_eq!(*store.saves.lock().expect("lock"), 1);
        assert!(events.iter().any(|event| event.name() == "SettingsChanged"));
    }

    #[tokio::test]
    async fn file_finder_command_persists_preferences_and_emits_the_snapshot() {
        let (service, store, _, _, _, _) = service();
        let preferences = FileFinderSettings {
            images: false,
            files: false,
            videos: false,
            depth: NonZeroU32::new(3).expect("positive depth"),
        };

        let events = service
            .apply(&SetFileFinder { value: preferences })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store
                .config
                .lock()
                .expect("lock")
                .as_ref()
                .map(|c| c.file_finder),
            Some(preferences)
        );
        assert_eq!(
            events.iter().find_map(|event| {
                event
                    .as_any()
                    .downcast_ref::<SettingsChanged>()
                    .map(|changed| changed.snapshot.file_finder)
            }),
            Some(preferences)
        );
    }

    #[tokio::test]
    async fn invalid_segment_count_is_rejected_without_saving() {
        let (service, store, _sink, _speed, _concurrency, segments) = service();

        let result = service.apply(&SetSegmentCount { value: 0 }).await;
        assert!(segments.limits.lock().expect("lock").is_empty());

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert_eq!(*store.saves.lock().expect("lock"), 0);
    }

    #[tokio::test]
    async fn invalid_concurrent_downloads_is_rejected() {
        let (service, store, _sink, _speed, _concurrency, _segments) = service();

        let result = service.apply(&SetMaxConcurrentDownloads { value: 0 }).await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert_eq!(*store.saves.lock().expect("lock"), 0);
    }

    #[tokio::test]
    async fn empty_locale_is_rejected() {
        let (service, _store, _sink, _speed, _concurrency, _segments) = service();

        let result = service
            .apply(&SetLocale {
                locale: " ".to_owned(),
            })
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
    }

    #[tokio::test]
    async fn log_level_change_applies_to_the_sink() {
        let (service, _store, sink, _speed, _concurrency, _segments) = service();

        service
            .apply(&SetLogLevel {
                level: LogLevel::Debug,
            })
            .await
            .expect("apply succeeds");

        assert_eq!(
            *sink.levels.lock().expect("lock"),
            vec![(LogLevel::Debug, false)]
        );
    }

    #[tokio::test]
    async fn library_visibility_is_saved_and_applied_with_current_level() {
        let (service, store, sink, _speed, _concurrency, _segments) = service();
        service
            .apply(&SetShowLibraryLogs { value: true })
            .await
            .expect("apply");
        service
            .apply(&SetLogLevel {
                level: LogLevel::Debug,
            })
            .await
            .expect("level");
        assert!(
            store
                .config
                .lock()
                .expect("lock")
                .as_ref()
                .expect("saved")
                .show_library_logs
        );
        assert_eq!(
            *sink.levels.lock().expect("lock"),
            vec![(LogLevel::Info, true), (LogLevel::Debug, true)]
        );
    }

    #[tokio::test]
    async fn unknown_command_returns_unknown_error() {
        let (service, _store, _sink, _speed, _concurrency, _segments) = service();

        let result = service.apply(&Unknown).await;

        assert!(matches!(result, Err(CommandError::Unknown(_))));
    }

    #[tokio::test]
    async fn speed_limit_change_is_persisted_and_applied_immediately() {
        let (service, store, _sink, speed, _concurrency, _segments) = service();

        service
            .apply(&SetMaxDownloadSpeed { value: 1_048_576 })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store
                .config
                .lock()
                .expect("lock")
                .as_ref()
                .map(|config| config.max_download_speed),
            Some(1_048_576)
        );
        assert_eq!(*speed.limits.lock().expect("lock"), vec![1_048_576]);
    }

    #[tokio::test]
    async fn unlimited_speed_limit_is_applied_as_zero() {
        let (service, _store, _sink, speed, _concurrency, _segments) = service();

        service
            .apply(&SetMaxDownloadSpeed { value: 0 })
            .await
            .expect("apply succeeds");

        assert_eq!(*speed.limits.lock().expect("lock"), vec![0]);
    }

    #[tokio::test]
    async fn concurrent_limit_change_is_persisted_and_applied_immediately() {
        let (service, store, _sink, _speed, concurrency, _segments) = service();

        service
            .apply(&SetMaxConcurrentDownloads { value: 3 })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store
                .config
                .lock()
                .expect("lock")
                .as_ref()
                .map(|config| config.max_concurrent_downloads),
            Some(3)
        );
        assert_eq!(*concurrency.limits.lock().expect("lock"), vec![3]);
    }

    #[tokio::test]
    async fn segment_count_change_is_persisted_and_applied_immediately() {
        let (service, store, _sink, _speed, _concurrency, segments) = service();

        service
            .apply(&SetSegmentCount { value: 6 })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store
                .config
                .lock()
                .expect("lock")
                .as_ref()
                .map(|config| config.segment_count),
            Some(6)
        );
        assert_eq!(*segments.limits.lock().expect("lock"), vec![6]);
    }

    #[tokio::test]
    async fn load_publishes_config_warnings() {
        let warnings = EventBus::new(8);
        let mut subscription = warnings.subscribe();
        let store = Arc::new(MemoryStore::default());
        *store.warning.lock().expect("lock") = Some(ConfigWarningKind::Malformed);
        let service = SettingsService::new(
            Arc::clone(&store) as Arc<dyn ConfigStore>,
            Arc::new(RecordingSink::default()),
            Arc::new(RecordingSpeed::default()),
            Arc::new(RecordingConcurrency::default()),
            Arc::new(RecordingSegments::default()),
            Arc::new(warnings),
        );

        let load = service.load().await.expect("load succeeds");

        assert_eq!(load.warnings, vec!["config.warning.malformed"]);
        let event = subscription.recv().await.expect("warning event");
        assert_eq!(event.name(), "ConfigWarning");
    }

    #[derive(Debug)]
    struct Unknown;

    impl Command for Unknown {
        fn id(&self) -> CommandId {
            CommandId::new("settings.unknown")
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }
}

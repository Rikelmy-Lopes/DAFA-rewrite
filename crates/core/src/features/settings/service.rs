//! Settings use cases: load, validate, persist and publish.

use std::sync::Arc;

use crate::dispatch::{CommandError, CommandResult, Dispatcher, Event, EventBus, TypedCommand};
use crate::features::settings::commands::{
    SaveSettings, SetFileFinder, SetLocale, SetLogLevel, SetMaxConcurrentDownloads,
    SetMaxDownloadSpeed, SetSegmentCount, SetShowLibraryLogs, SetTheme, SetWebviewEnabled,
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

impl SettingsLoad {
    /// Builds the startup snapshot and warning keys from a configuration load.
    #[must_use]
    pub fn from_config_load(load: &ConfigLoad) -> Self {
        Self {
            snapshot: load.config.snapshot(),
            warnings: load
                .warnings
                .iter()
                .map(|warning| warning.message_key())
                .collect(),
        }
    }
}

/// Applies settings commands through the configuration store.
pub struct SettingsService {
    store: Arc<dyn ConfigStore>,
    sink: Arc<dyn LogLevelSink>,
    speed: Arc<dyn SpeedLimitSink>,
    concurrency: Arc<dyn ConcurrencyLimitSink>,
    segments: Arc<dyn SegmentCountSink>,
    events: Arc<EventBus>,
    mutation: tokio::sync::Mutex<()>,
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
            mutation: tokio::sync::Mutex::new(()),
        }
    }

    /// Publishes warnings found while loading configuration.
    pub fn publish_load_warnings(&self, load: &ConfigLoad) {
        for warning in &load.warnings {
            self.events.publish(Arc::new(ConfigWarning {
                key: warning.message_key().to_owned(),
            }));
        }
    }

    async fn apply<C: TypedCommand>(
        &self,
        command: &C,
        update: fn(&mut Config, &C) -> Result<ConfigChanges, CommandError>,
    ) -> CommandResult {
        // The store updates fields with a read-modify-save cycle, so concurrent
        // settings commands must not overlap.
        let _mutation = self.mutation.lock().await;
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
        let changes = update(&mut config, command)?;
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
        tracing::info!(command = %C::ID, "settings updated");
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

fn apply_save_settings(
    config: &mut Config,
    command: &SaveSettings,
) -> Result<ConfigChanges, CommandError> {
    if !valid_max_concurrent_downloads(command.max_concurrent_downloads) {
        return Err(rejected(
            "max_concurrent_downloads",
            "errors.config.invalid_value",
        ));
    }
    if !valid_segment_count(command.segment_count) {
        return Err(rejected("segment_count", "errors.config.invalid_value"));
    }
    let changes = ConfigChanges {
        log_level: config.log_level != command.log_level
            || config.show_library_logs != command.show_library_logs,
        speed_limit: config.max_download_speed != command.max_download_speed,
        concurrency_limit: config.max_concurrent_downloads != command.max_concurrent_downloads,
        segment_count: config.segment_count != command.segment_count,
    };
    config.theme = command.theme;
    config.webview_enabled = command.webview_enabled;
    config.max_concurrent_downloads = command.max_concurrent_downloads;
    config.max_download_speed = command.max_download_speed;
    config.segment_count = command.segment_count;
    config.log_level = command.log_level;
    config.show_library_logs = command.show_library_logs;
    Ok(changes)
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
    register(dispatcher, &service, |config, command: &SetLocale| {
        if command.locale.trim().is_empty() {
            return Err(rejected("locale", "errors.config.invalid_value"));
        }
        command.locale.clone_into(&mut config.locale);
        Ok(ConfigChanges::default())
    });
    register(dispatcher, &service, |config, command: &SetTheme| {
        config.theme = command.theme;
        Ok(ConfigChanges::default())
    });
    register(
        dispatcher,
        &service,
        |config, command: &SetMaxConcurrentDownloads| {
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
        },
    );
    register(
        dispatcher,
        &service,
        |config, command: &SetMaxDownloadSpeed| {
            config.max_download_speed = command.value;
            Ok(ConfigChanges {
                speed_limit: true,
                ..ConfigChanges::default()
            })
        },
    );
    register(dispatcher, &service, |config, command: &SetSegmentCount| {
        if !valid_segment_count(command.value) {
            return Err(rejected("segment_count", "errors.config.invalid_value"));
        }
        config.segment_count = command.value;
        Ok(ConfigChanges {
            segment_count: true,
            ..ConfigChanges::default()
        })
    });
    register(
        dispatcher,
        &service,
        |config, command: &SetWebviewEnabled| {
            config.webview_enabled = command.value;
            Ok(ConfigChanges::default())
        },
    );
    register(dispatcher, &service, |config, command: &SetFileFinder| {
        config.file_finder = command.value;
        Ok(ConfigChanges::default())
    });
    register(dispatcher, &service, |config, command: &SetLogLevel| {
        config.log_level = command.level;
        Ok(ConfigChanges {
            log_level: true,
            ..ConfigChanges::default()
        })
    });
    register(
        dispatcher,
        &service,
        |config, command: &SetShowLibraryLogs| {
            config.show_library_logs = command.value;
            Ok(ConfigChanges {
                log_level: true,
                ..ConfigChanges::default()
            })
        },
    );
    register(dispatcher, &service, apply_save_settings);
}

fn register<C: TypedCommand>(
    dispatcher: &Dispatcher,
    service: &Arc<SettingsService>,
    update: fn(&mut Config, &C) -> Result<ConfigChanges, CommandError>,
) {
    dispatcher.register_typed(Arc::clone(service), move |service, command| {
        Box::pin(service.apply(command, update))
    });
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::num::NonZeroU32;
    use std::sync::Mutex;

    use super::*;
    use crate::dispatch::{Command, CommandId};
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
        Dispatcher,
        Arc<MemoryStore>,
        Arc<RecordingSink>,
        Arc<RecordingSpeed>,
        Arc<RecordingConcurrency>,
        Arc<RecordingSegments>,
    );

    fn fixture() -> Fixture {
        let store = Arc::new(MemoryStore::default());
        let sink = Arc::new(RecordingSink::default());
        let speed = Arc::new(RecordingSpeed::default());
        let concurrency = Arc::new(RecordingConcurrency::default());
        let segments = Arc::new(RecordingSegments::default());
        let events = Arc::new(EventBus::new(16));
        let dispatcher = Dispatcher::new(Arc::clone(&events));
        let service = Arc::new(SettingsService::new(
            Arc::clone(&store) as Arc<dyn ConfigStore>,
            Arc::clone(&sink) as Arc<dyn LogLevelSink>,
            Arc::clone(&speed) as Arc<dyn SpeedLimitSink>,
            Arc::clone(&concurrency) as Arc<dyn ConcurrencyLimitSink>,
            Arc::clone(&segments) as Arc<dyn SegmentCountSink>,
            events,
        ));
        register_handlers(&dispatcher, service);
        (dispatcher, store, sink, speed, concurrency, segments)
    }

    #[tokio::test]
    async fn valid_theme_change_is_persisted_and_emitted() {
        let (dispatcher, store, _sink, _speed, _concurrency, _segments) = fixture();
        let mut events = dispatcher.events().subscribe();

        dispatcher
            .dispatch(&SetTheme { theme: Theme::Dark })
            .await
            .expect("apply succeeds");

        assert_eq!(
            store.config.lock().expect("lock").as_ref().map(|c| c.theme),
            Some(Theme::Dark)
        );
        assert_eq!(*store.saves.lock().expect("lock"), 1);
        assert_eq!(events.try_recv().expect("event").name(), "SettingsChanged");
    }

    #[tokio::test]
    async fn file_finder_command_persists_preferences_and_emits_the_snapshot() {
        let (dispatcher, store, _, _, _, _) = fixture();
        let mut events = dispatcher.events().subscribe();
        let preferences = FileFinderSettings {
            images: false,
            files: false,
            videos: false,
            depth: NonZeroU32::new(3).expect("positive depth"),
        };

        dispatcher
            .dispatch(&SetFileFinder { value: preferences })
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
            events.try_recv().and_then(|event| {
                event
                    .as_any()
                    .downcast_ref::<SettingsChanged>()
                    .map(|changed| changed.snapshot.file_finder)
            }),
            Some(preferences)
        );
    }

    #[tokio::test]
    async fn webview_command_persists_the_enabled_setting() {
        let (dispatcher, store, _, _, _, _) = fixture();

        dispatcher
            .dispatch(&SetWebviewEnabled { value: false })
            .await
            .expect("dispatch succeeds");

        assert!(!store.load().expect("load").config.webview_enabled);
    }

    #[tokio::test]
    async fn invalid_segment_count_is_rejected_without_saving() {
        let (dispatcher, store, _sink, _speed, _concurrency, segments) = fixture();

        let result = dispatcher.dispatch(&SetSegmentCount { value: 0 }).await;
        assert!(segments.limits.lock().expect("lock").is_empty());

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert_eq!(*store.saves.lock().expect("lock"), 0);
    }

    #[tokio::test]
    async fn invalid_concurrent_downloads_is_rejected() {
        let (dispatcher, store, _sink, _speed, _concurrency, _segments) = fixture();

        let result = dispatcher
            .dispatch(&SetMaxConcurrentDownloads { value: 0 })
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert_eq!(*store.saves.lock().expect("lock"), 0);
    }

    #[tokio::test]
    async fn empty_locale_is_rejected() {
        let (dispatcher, _store, _sink, _speed, _concurrency, _segments) = fixture();

        let result = dispatcher
            .dispatch(&SetLocale {
                locale: " ".to_owned(),
            })
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
    }

    #[tokio::test]
    async fn log_level_change_applies_to_the_sink() {
        let (dispatcher, _store, sink, _speed, _concurrency, _segments) = fixture();

        dispatcher
            .dispatch(&SetLogLevel {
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
        let (dispatcher, store, sink, _speed, _concurrency, _segments) = fixture();
        dispatcher
            .dispatch(&SetShowLibraryLogs { value: true })
            .await
            .expect("apply");
        dispatcher
            .dispatch(&SetLogLevel {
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
        let (dispatcher, _store, _sink, _speed, _concurrency, _segments) = fixture();

        let result = dispatcher.dispatch(&Unknown).await;

        assert!(matches!(result, Err(CommandError::Unknown(_))));
    }

    #[tokio::test]
    async fn speed_limit_change_is_persisted_and_applied_immediately() {
        let (dispatcher, store, _sink, speed, _concurrency, _segments) = fixture();

        dispatcher
            .dispatch(&SetMaxDownloadSpeed { value: 1_048_576 })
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
        let (dispatcher, _store, _sink, speed, _concurrency, _segments) = fixture();

        dispatcher
            .dispatch(&SetMaxDownloadSpeed { value: 0 })
            .await
            .expect("apply succeeds");

        assert_eq!(*speed.limits.lock().expect("lock"), vec![0]);
    }

    #[tokio::test]
    async fn concurrent_limit_change_is_persisted_and_applied_immediately() {
        let (dispatcher, store, _sink, _speed, concurrency, _segments) = fixture();

        dispatcher
            .dispatch(&SetMaxConcurrentDownloads { value: 3 })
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
        let (dispatcher, store, _sink, _speed, _concurrency, segments) = fixture();

        dispatcher
            .dispatch(&SetSegmentCount { value: 6 })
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
    async fn save_settings_applies_all_edits_with_one_save_and_one_snapshot() {
        let (dispatcher, store, sink, speed, concurrency, segments) = fixture();
        let mut events = dispatcher.events().subscribe();
        let command = SaveSettings {
            theme: Theme::Dark,
            webview_enabled: false,
            max_concurrent_downloads: 5,
            max_download_speed: 2048,
            segment_count: 8,
            log_level: LogLevel::Debug,
            show_library_logs: true,
        };

        dispatcher.dispatch(&command).await.expect("save succeeds");

        assert_eq!(*store.saves.lock().expect("lock"), 1);
        let saved = store.config.lock().expect("lock").clone().expect("saved");
        assert_eq!(saved.theme, Theme::Dark);
        assert!(!saved.webview_enabled);
        assert_eq!(saved.file_finder, FileFinderSettings::default());
        assert_eq!(
            *sink.levels.lock().expect("lock"),
            vec![(LogLevel::Debug, true)]
        );
        assert_eq!(*speed.limits.lock().expect("lock"), vec![2048]);
        assert_eq!(*concurrency.limits.lock().expect("lock"), vec![5]);
        assert_eq!(*segments.limits.lock().expect("lock"), vec![8]);
        let snapshots: Vec<_> = std::iter::from_fn(|| events.try_recv())
            .filter_map(|event| {
                event
                    .as_any()
                    .downcast_ref::<SettingsChanged>()
                    .map(|changed| changed.snapshot.clone())
            })
            .collect();
        assert_eq!(snapshots, vec![saved.snapshot()]);
    }

    #[tokio::test]
    async fn save_settings_updates_only_affected_sinks() {
        let (dispatcher, _store, sink, speed, concurrency, segments) = fixture();
        let command = SaveSettings {
            theme: Theme::Dark,
            ..SaveSettings {
                theme: Theme::System,
                webview_enabled: true,
                max_concurrent_downloads: Config::default().max_concurrent_downloads,
                max_download_speed: Config::default().max_download_speed,
                segment_count: Config::default().segment_count,
                log_level: LogLevel::Info,
                show_library_logs: false,
            }
        };

        dispatcher.dispatch(&command).await.expect("save succeeds");

        assert!(sink.levels.lock().expect("lock").is_empty());
        assert!(speed.limits.lock().expect("lock").is_empty());
        assert!(concurrency.limits.lock().expect("lock").is_empty());
        assert!(segments.limits.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn invalid_save_settings_is_rejected_without_saving() {
        let (dispatcher, store, sink, speed, concurrency, segments) = fixture();
        let command = SaveSettings {
            theme: Theme::Dark,
            webview_enabled: false,
            max_concurrent_downloads: 0,
            max_download_speed: 2048,
            segment_count: 8,
            log_level: LogLevel::Debug,
            show_library_logs: true,
        };

        let result = dispatcher.dispatch(&command).await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert_eq!(*store.saves.lock().expect("lock"), 0);
        assert!(sink.levels.lock().expect("lock").is_empty());
        assert!(speed.limits.lock().expect("lock").is_empty());
        assert!(concurrency.limits.lock().expect("lock").is_empty());
        assert!(segments.limits.lock().expect("lock").is_empty());
    }

    #[test]
    fn config_load_becomes_startup_snapshot_and_warning_keys() {
        let config = Config {
            max_concurrent_downloads: 5,
            max_download_speed: 2048,
            segment_count: 8,
            log_level: LogLevel::Debug,
            show_library_logs: true,
            ..Config::default()
        };
        let load = ConfigLoad {
            config: config.clone(),
            warnings: vec![
                ConfigWarningKind::Malformed,
                ConfigWarningKind::InvalidField("segment_count".to_owned()),
            ],
        };

        let startup = SettingsLoad::from_config_load(&load);

        assert_eq!(startup.snapshot, config.snapshot());
        assert_eq!(
            startup.warnings,
            vec!["config.warning.malformed", "config.warning.invalid_field"]
        );
    }

    #[tokio::test]
    async fn load_publishes_config_warnings() {
        let warnings = EventBus::new(8);
        let mut subscription = warnings.subscribe();
        let store = Arc::new(MemoryStore::default());
        *store.warning.lock().expect("lock") = Some(ConfigWarningKind::Malformed);
        let load = store.load().expect("load");
        let service = SettingsService::new(
            Arc::clone(&store) as Arc<dyn ConfigStore>,
            Arc::new(RecordingSink::default()),
            Arc::new(RecordingSpeed::default()),
            Arc::new(RecordingConcurrency::default()),
            Arc::new(RecordingSegments::default()),
            Arc::new(warnings),
        );

        service.publish_load_warnings(&load);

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

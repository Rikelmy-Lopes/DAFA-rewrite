//! JSON configuration adapter with atomic saves and per-field fallback.

use std::path::PathBuf;
use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::features::settings::model::{
    valid_max_concurrent_downloads, valid_segment_count, Config, ConfigError, CONFIG_VERSION,
};
use crate::features::settings::ports::{ConfigLoad, ConfigStore, ConfigWarningKind};
use crate::ports::fs::FileSystem;

/// JSON configuration file stored through a [`FileSystem`].
#[derive(Debug, Clone)]
pub struct JsonConfigStore<F: FileSystem> {
    file_system: Arc<F>,
    path: PathBuf,
}

impl<F: FileSystem> JsonConfigStore<F> {
    /// Creates a store for one configuration path.
    #[must_use]
    pub fn new(file_system: Arc<F>, path: PathBuf) -> Self {
        Self { file_system, path }
    }

    fn save_defaults(&self, config: &Config) -> Result<(), ConfigError> {
        let encoded = serde_json::to_vec_pretty(config).map_err(|error| {
            ConfigError::Write(format!("serialize {}: {error}", self.path.display()))
        })?;
        self.file_system
            .write_atomic(&self.path, &encoded)
            .map_err(|error| ConfigError::Write(error.to_string()))
    }
}

impl<F: FileSystem> ConfigStore for JsonConfigStore<F> {
    fn load(&self) -> Result<ConfigLoad, ConfigError> {
        let Some(text) = self
            .file_system
            .read_to_string(&self.path)
            .map_err(|error| ConfigError::Read(error.to_string()))?
        else {
            let config = Config::default();
            self.save_defaults(&config)?;
            return Ok(ConfigLoad {
                config,
                warnings: Vec::new(),
            });
        };
        let load = parse_config(&text);
        for warning in &load.warnings {
            tracing::warn!(
                path = %self.path.display(),
                key = %warning.message_key(),
                "configuration problem; the affected values use defaults"
            );
        }
        Ok(load)
    }

    fn save(&self, config: &Config) -> Result<(), ConfigError> {
        config.validate()?;
        self.save_defaults(config)
    }
}

/// Parses configuration JSON with per-field defaults.
#[must_use]
pub fn parse_config(text: &str) -> ConfigLoad {
    let mut map = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return malformed_config(),
        Err(error) => {
            tracing::warn!(
                error = %crate::logging::format_error_chain(&error),
                "configuration file is not valid JSON"
            );
            return malformed_config();
        }
    };
    let version = map
        .get("version")
        .and_then(Value::as_u64)
        .map_or(CONFIG_VERSION, |value| {
            u32::try_from(value).unwrap_or(u32::MAX)
        });
    if version != CONFIG_VERSION {
        return ConfigLoad {
            config: Config::default(),
            warnings: vec![ConfigWarningKind::UnsupportedVersion],
        };
    }
    let defaults = Config::default();
    let mut warnings = Vec::new();
    let config = Config {
        version: CONFIG_VERSION,
        locale: take(&mut map, "locale", &defaults.locale, &mut warnings),
        theme: take(&mut map, "theme", &defaults.theme, &mut warnings),
        max_concurrent_downloads: take(
            &mut map,
            "max_concurrent_downloads",
            &defaults.max_concurrent_downloads,
            &mut warnings,
        ),
        max_download_speed: take(
            &mut map,
            "max_download_speed",
            &defaults.max_download_speed,
            &mut warnings,
        ),
        segment_count: take(
            &mut map,
            "segment_count",
            &defaults.segment_count,
            &mut warnings,
        ),
        webview_enabled: take(
            &mut map,
            "webview_enabled",
            &defaults.webview_enabled,
            &mut warnings,
        ),
        file_finder: take(
            &mut map,
            "file_finder",
            &defaults.file_finder,
            &mut warnings,
        ),
        log_level: take(&mut map, "log_level", &defaults.log_level, &mut warnings),
        show_library_logs: take(
            &mut map,
            "show_library_logs",
            &defaults.show_library_logs,
            &mut warnings,
        ),
    };
    let config = apply_field_constraints(config, &defaults, &mut warnings);
    ConfigLoad { config, warnings }
}

fn malformed_config() -> ConfigLoad {
    ConfigLoad {
        config: Config::default(),
        warnings: vec![ConfigWarningKind::Malformed],
    }
}

fn take<T: DeserializeOwned + Clone>(
    map: &mut Map<String, Value>,
    field: &str,
    default: &T,
    warnings: &mut Vec<ConfigWarningKind>,
) -> T {
    let Some(value) = map.remove(field) else {
        return default.clone();
    };
    if let Ok(parsed) = serde_json::from_value(value) {
        parsed
    } else {
        warnings.push(ConfigWarningKind::InvalidField(field.to_owned()));
        default.clone()
    }
}

fn apply_field_constraints(
    mut config: Config,
    defaults: &Config,
    warnings: &mut Vec<ConfigWarningKind>,
) -> Config {
    if config.locale.is_empty() {
        config.locale.clone_from(&defaults.locale);
        warnings.push(ConfigWarningKind::InvalidField("locale".to_owned()));
    }
    if !valid_max_concurrent_downloads(config.max_concurrent_downloads) {
        config.max_concurrent_downloads = defaults.max_concurrent_downloads;
        warnings.push(ConfigWarningKind::InvalidField(
            "max_concurrent_downloads".to_owned(),
        ));
    }
    if !valid_segment_count(config.segment_count) {
        config.segment_count = defaults.segment_count;
        warnings.push(ConfigWarningKind::InvalidField("segment_count".to_owned()));
    }
    config
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;
    use crate::features::settings::model::{FileFinderSettings, LogLevel, Theme};
    use crate::ports::fs::FsError;
    use std::num::NonZeroU32;

    #[test]
    fn counts_above_32_fall_back_to_defaults_with_warnings() {
        let loaded =
            parse_config(r#"{"version":1,"max_concurrent_downloads":33,"segment_count":33}"#);
        let defaults = Config::default();

        assert_eq!(
            loaded.config.max_concurrent_downloads,
            defaults.max_concurrent_downloads
        );
        assert_eq!(loaded.config.segment_count, defaults.segment_count);
        assert!(loaded.warnings.contains(&ConfigWarningKind::InvalidField(
            "max_concurrent_downloads".to_owned()
        )));
        assert!(loaded
            .warnings
            .contains(&ConfigWarningKind::InvalidField("segment_count".to_owned())));
    }

    #[test]
    fn counts_of_32_are_preserved() {
        let loaded =
            parse_config(r#"{"version":1,"max_concurrent_downloads":32,"segment_count":32}"#);

        assert_eq!(loaded.config.max_concurrent_downloads, 32);
        assert_eq!(loaded.config.segment_count, 32);
    }

    #[derive(Debug, Default)]
    struct RecordingFileSystem {
        files: Mutex<HashMap<PathBuf, String>>,
        writes: Mutex<Vec<PathBuf>>,
    }

    impl FileSystem for RecordingFileSystem {
        fn read_to_string(&self, path: &std::path::Path) -> Result<Option<String>, FsError> {
            Ok(self.files.lock().expect("lock").get(path).cloned())
        }

        fn write_atomic(&self, path: &std::path::Path, contents: &[u8]) -> Result<(), FsError> {
            self.files.lock().expect("lock").insert(
                path.to_path_buf(),
                String::from_utf8_lossy(contents).into_owned(),
            );
            self.writes.lock().expect("lock").push(path.to_path_buf());
            Ok(())
        }

        fn remove_file(&self, path: &std::path::Path) -> Result<(), FsError> {
            self.files.lock().expect("lock").remove(path);
            Ok(())
        }

        fn create_dir_all(&self, _path: &std::path::Path) -> Result<(), FsError> {
            Ok(())
        }

        fn exists(&self, path: &std::path::Path) -> Result<bool, FsError> {
            Ok(self.files.lock().expect("lock").contains_key(path))
        }

        fn list_dir(&self, _path: &std::path::Path) -> Result<Vec<String>, FsError> {
            Ok(Vec::new())
        }
    }

    fn store(file_system: Arc<RecordingFileSystem>) -> JsonConfigStore<RecordingFileSystem> {
        JsonConfigStore::new(file_system, PathBuf::from("config.json"))
    }

    #[test]
    fn missing_file_yields_defaults_and_creates_the_file() {
        let file_system = Arc::new(RecordingFileSystem::default());

        let load = store(Arc::clone(&file_system))
            .load()
            .expect("load succeeds");

        assert_eq!(load.config, Config::default());
        assert_eq!(load.warnings.len(), 0);
        assert_eq!(file_system.writes.lock().expect("lock").len(), 1);
    }

    #[test]
    fn malformed_json_yields_defaults_and_a_warning() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system
            .files
            .lock()
            .expect("lock")
            .insert(PathBuf::from("config.json"), "{oops".to_owned());

        let load = store(file_system).load().expect("load succeeds");

        assert_eq!(load.config, Config::default());
        assert_eq!(load.warnings, vec![ConfigWarningKind::Malformed]);
    }

    #[test]
    fn invalid_known_field_falls_back_only_for_that_field() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"segment_count":0,"theme":"dark","locale":"en"}"#.to_owned(),
        );

        let load = store(file_system).load().expect("load succeeds");

        assert_eq!(load.config.segment_count, 4);
        assert_eq!(load.config.theme, Theme::Dark);
        assert_eq!(
            load.warnings,
            vec![ConfigWarningKind::InvalidField("segment_count".to_owned())]
        );
    }

    #[test]
    fn unknown_fields_are_ignored() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"unknown_field":true,"log_level":"debug"}"#.to_owned(),
        );

        let load = store(file_system).load().expect("load succeeds");

        assert_eq!(load.config.log_level, LogLevel::Debug);
        assert_eq!(load.warnings.len(), 0);
    }

    #[test]
    fn library_visibility_round_trips_and_legacy_config_defaults_to_false() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"log_level":"debug"}"#.to_owned(),
        );
        let store = store(file_system);
        let legacy = store.load().expect("legacy config");
        assert!(!legacy.config.show_library_logs);
        assert!(legacy.warnings.is_empty());
        let config = Config {
            show_library_logs: true,
            ..legacy.config
        };
        store.save(&config).expect("save");
        assert_eq!(store.load().expect("reload").config, config);
    }

    #[test]
    fn file_finder_preferences_round_trip_and_default_for_legacy_config() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system
            .files
            .lock()
            .expect("lock")
            .insert(PathBuf::from("config.json"), r#"{"version":1}"#.to_owned());
        let store = store(file_system);
        let legacy = store.load().expect("legacy config");
        assert!(legacy.config.file_finder.images);
        assert!(legacy.config.file_finder.files);
        assert!(legacy.config.file_finder.videos);
        assert_eq!(legacy.config.file_finder.depth.get(), 2);
        assert!(legacy.warnings.is_empty());

        let preferences = FileFinderSettings {
            images: false,
            files: false,
            videos: false,
            depth: NonZeroU32::new(5).expect("positive depth"),
        };
        let config = Config {
            file_finder: preferences,
            ..legacy.config
        };
        store.save(&config).expect("save");

        assert_eq!(
            store.load().expect("reload").config.file_finder,
            preferences
        );
    }

    #[test]
    fn zero_file_finder_depth_falls_back_with_warning() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"file_finder":{"depth":0}}"#.to_owned(),
        );

        let load = store(file_system).load().expect("load");

        assert_eq!(load.config.file_finder, FileFinderSettings::default());
        assert_eq!(
            load.warnings,
            vec![ConfigWarningKind::InvalidField("file_finder".to_owned())]
        );
    }

    #[test]
    fn invalid_library_visibility_falls_back_with_warning() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"show_library_logs":"yes"}"#.to_owned(),
        );
        let load = store(file_system).load().expect("load");
        assert!(!load.config.show_library_logs);
        assert_eq!(
            load.warnings,
            vec![ConfigWarningKind::InvalidField(
                "show_library_logs".to_owned()
            )]
        );
    }

    #[test]
    fn unsupported_version_falls_back_to_defaults() {
        let file_system = Arc::new(RecordingFileSystem::default());
        file_system.files.lock().expect("lock").insert(
            PathBuf::from("config.json"),
            r#"{"version":99,"theme":"dark"}"#.to_owned(),
        );

        let load = store(file_system).load().expect("load succeeds");

        assert_eq!(load.config, Config::default());
        assert_eq!(load.warnings, vec![ConfigWarningKind::UnsupportedVersion]);
    }

    #[test]
    fn save_writes_through_the_atomic_primitive_once() {
        let file_system = Arc::new(RecordingFileSystem::default());
        let store = store(Arc::clone(&file_system));

        store.save(&Config::default()).expect("save succeeds");

        assert_eq!(file_system.writes.lock().expect("lock").len(), 1);
    }

    #[test]
    fn save_rejects_invalid_config_without_writing() {
        let file_system = Arc::new(RecordingFileSystem::default());
        let store = store(Arc::clone(&file_system));
        let config = Config {
            max_concurrent_downloads: 0,
            ..Config::default()
        };

        let result = store.save(&config);

        assert!(result.is_err());
        assert!(file_system.writes.lock().expect("lock").is_empty());
    }
}

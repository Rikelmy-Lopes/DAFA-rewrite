//! Filesystem locations for the application.
//!
//! All filesystem locations come from [`AppPaths`]. Tests build it from
//! injected environment values; only [`AppPaths::system`] reads the process
//! environment.

use std::env;
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Operating system family that selects the path layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// Windows layout based on `LOCALAPPDATA` and `USERPROFILE`.
    Windows,
    /// Linux layout based on `XDG_STATE_HOME` and the home directory.
    Linux,
}

/// Values read from the process environment to resolve paths.
#[derive(Debug, Clone)]
pub struct Environment {
    /// Target platform.
    pub platform: Platform,
    /// Value of `LOCALAPPDATA` on Windows.
    pub local_app_data: Option<String>,
    /// Value of `XDG_STATE_HOME` on Linux.
    pub xdg_state_home: Option<String>,
    /// Value of `USERPROFILE` or `HOME`.
    pub home: Option<String>,
}

impl Environment {
    /// Reads the process environment for the running platform.
    #[must_use]
    pub fn from_process() -> Self {
        let platform = if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Linux
        };
        let local_app_data = env::var("LOCALAPPDATA").ok();
        let xdg_state_home = env::var("XDG_STATE_HOME").ok();
        let home = env::var("USERPROFILE")
            .ok()
            .or_else(|| env::var("HOME").ok());
        Self {
            platform,
            local_app_data,
            xdg_state_home,
            home,
        }
    }
}

/// Resolved per-user locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    root: PathBuf,
    downloads: PathBuf,
}

/// Failure while resolving a path.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PathError {
    /// A required environment value is missing.
    #[error("missing environment value: {0}")]
    MissingEnvironment(&'static str),
}

impl AppPaths {
    /// Resolves paths from explicit environment values.
    ///
    /// # Errors
    ///
    /// Returns [`PathError::MissingEnvironment`] when a required value is
    /// absent.
    pub fn from_environment(environment: &Environment) -> Result<Self, PathError> {
        let (root, downloads) = match environment.platform {
            Platform::Windows => {
                let app_data = environment
                    .local_app_data
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or(PathError::MissingEnvironment("LOCALAPPDATA"))?;
                let home = environment
                    .home
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or(PathError::MissingEnvironment("USERPROFILE"))?;
                (
                    PathBuf::from(app_data).join("DAFA"),
                    PathBuf::from(home).join("Downloads"),
                )
            }
            Platform::Linux => {
                let home = environment
                    .home
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .ok_or(PathError::MissingEnvironment("HOME"))?;
                let state_root = environment
                    .xdg_state_home
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .map_or_else(
                        || PathBuf::from(home).join(".local").join("state"),
                        PathBuf::from,
                    );
                (
                    state_root.join("dafa"),
                    PathBuf::from(home).join("Downloads"),
                )
            }
        };
        Ok(Self { root, downloads })
    }

    /// Resolves paths from the process environment.
    ///
    /// # Errors
    ///
    /// Returns [`PathError::MissingEnvironment`] when a required value is
    /// absent.
    pub fn system() -> Result<Self, PathError> {
        Self::from_environment(&Environment::from_process())
    }

    /// Root directory that holds configuration, state, segments and logs.
    #[must_use]
    pub fn app_data_root(&self) -> &Path {
        &self.root
    }

    /// Configuration file `config.json`.
    #[must_use]
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    /// Directory that holds log files.
    #[must_use]
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Download state file `downloads.json`.
    #[must_use]
    pub fn download_state_file(&self) -> PathBuf {
        self.root.join("downloads.json")
    }

    /// Directory that holds per-download segment state files.
    #[must_use]
    pub fn segments_dir(&self) -> PathBuf {
        self.root.join("segments")
    }

    /// Directory that holds staged audio and video segments.
    #[must_use]
    pub fn video_segments_dir(&self) -> PathBuf {
        self.root.join("video-segments")
    }

    /// Visited-page history file `history.json`.
    #[must_use]
    pub fn history_file(&self) -> PathBuf {
        self.root.join("history.json")
    }

    /// Directory that holds the embedded browser profile.
    #[must_use]
    pub fn webview_data_dir(&self) -> PathBuf {
        self.root.join("webview")
    }

    /// Directory where completed and partial downloads are written.
    #[must_use]
    pub fn downloads_dir(&self) -> &Path {
        &self.downloads
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn windows_environment() -> Environment {
        Environment {
            platform: Platform::Windows,
            local_app_data: Some(r"C:\Users\test\AppData\Local".to_owned()),
            xdg_state_home: None,
            home: Some(r"C:\Users\test".to_owned()),
        }
    }

    fn linux_environment(xdg_state_home: Option<&str>) -> Environment {
        Environment {
            platform: Platform::Linux,
            local_app_data: None,
            xdg_state_home: xdg_state_home.map(str::to_owned),
            home: Some("/home/test".to_owned()),
        }
    }

    fn windows_path(base: &str, parts: &[&str]) -> PathBuf {
        parts
            .iter()
            .fold(PathBuf::from(base), |path, part| path.join(part))
    }

    #[test]
    fn windows_paths_resolve_under_local_app_data() {
        let paths = AppPaths::from_environment(&windows_environment())
            .expect("windows environment resolves");
        let app_data = r"C:\Users\test\AppData\Local";
        let home = r"C:\Users\test";

        assert_eq!(
            paths.config_file(),
            windows_path(app_data, &["DAFA", "config.json"])
        );
        assert_eq!(paths.logs_dir(), windows_path(app_data, &["DAFA", "logs"]));
        assert_eq!(
            paths.download_state_file(),
            windows_path(app_data, &["DAFA", "downloads.json"])
        );
        assert_eq!(
            paths.segments_dir(),
            windows_path(app_data, &["DAFA", "segments"])
        );
        assert_eq!(
            paths.history_file(),
            windows_path(app_data, &["DAFA", "history.json"])
        );
        assert_eq!(
            paths.webview_data_dir(),
            windows_path(app_data, &["DAFA", "webview"])
        );
        assert_eq!(paths.downloads_dir(), windows_path(home, &["Downloads"]));
    }

    #[test]
    fn linux_paths_use_xdg_state_home() {
        let paths = AppPaths::from_environment(&linux_environment(Some("/state")))
            .expect("linux environment resolves");

        assert_eq!(
            paths.config_file(),
            PathBuf::from("/state/dafa/config.json")
        );
        assert_eq!(paths.logs_dir(), PathBuf::from("/state/dafa/logs"));
        assert_eq!(
            paths.download_state_file(),
            PathBuf::from("/state/dafa/downloads.json")
        );
        assert_eq!(paths.segments_dir(), PathBuf::from("/state/dafa/segments"));
        assert_eq!(
            paths.history_file(),
            PathBuf::from("/state/dafa/history.json")
        );
        assert_eq!(
            paths.webview_data_dir(),
            PathBuf::from("/state/dafa/webview")
        );
        assert_eq!(paths.downloads_dir(), Path::new("/home/test/Downloads"));
    }

    #[test]
    fn linux_paths_fall_back_when_xdg_state_home_is_unset() {
        let paths = AppPaths::from_environment(&linux_environment(None))
            .expect("linux environment resolves");

        assert_eq!(
            paths.app_data_root(),
            Path::new("/home/test/.local/state/dafa")
        );
    }

    #[test]
    fn every_app_path_sits_under_the_app_data_root() {
        for environment in [windows_environment(), linux_environment(Some("/state"))] {
            let paths = AppPaths::from_environment(&environment).expect("environment resolves");
            let root = paths.app_data_root();

            assert!(paths.config_file().starts_with(root));
            assert!(paths.logs_dir().starts_with(root));
            assert!(paths.download_state_file().starts_with(root));
            assert!(paths.segments_dir().starts_with(root));
            assert!(paths.history_file().starts_with(root));
            assert!(paths.webview_data_dir().starts_with(root));
        }
    }

    #[test]
    fn missing_local_app_data_is_a_typed_error() {
        let mut environment = windows_environment();
        environment.local_app_data = None;

        let result = AppPaths::from_environment(&environment);

        assert!(matches!(
            result,
            Err(PathError::MissingEnvironment("LOCALAPPDATA"))
        ));
    }
}

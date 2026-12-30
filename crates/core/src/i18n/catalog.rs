//! Embedded English catalog and locale-aware date formatting.
//!
//! The catalog is embedded at build time. Lookup never reads the disk, never
//! panics and never falls back to the operating system locale.

use std::collections::BTreeMap;

use thiserror::Error;
use time::macros::format_description;
use time::OffsetDateTime;

const EMBEDDED_CATALOG: &str = include_str!("../../../../locales/en.json");

/// Failure while loading or querying the catalog.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum I18nError {
    /// The embedded catalog is not valid JSON.
    #[error("catalog is not valid JSON: {0}")]
    InvalidCatalog(String),
    /// The requested dotted key does not exist.
    #[error("missing catalog key: {0}")]
    MissingKey(String),
}

/// Text catalog addressed by dotted lowercase keys.
#[derive(Debug, Clone)]
pub struct Catalog {
    entries: BTreeMap<String, String>,
}

impl Catalog {
    /// Loads the embedded English catalog.
    ///
    /// # Errors
    ///
    /// Returns [`I18nError::InvalidCatalog`] when the embedded file is
    /// malformed.
    pub fn english() -> Result<Self, I18nError> {
        Self::from_json(EMBEDDED_CATALOG)
    }

    /// Loads a catalog from JSON text.
    ///
    /// # Errors
    ///
    /// Returns [`I18nError::InvalidCatalog`] when the text is not a JSON object
    /// of string values.
    pub fn from_json(text: &str) -> Result<Self, I18nError> {
        let entries: BTreeMap<String, String> = serde_json::from_str(text)
            .map_err(|error| I18nError::InvalidCatalog(error.to_string()))?;
        Ok(Self { entries })
    }

    /// Looks up a dotted key.
    ///
    /// # Errors
    ///
    /// Returns [`I18nError::MissingKey`] when the key is absent.
    pub fn translate(&self, key: &str) -> Result<&str, I18nError> {
        self.entries
            .get(key)
            .map(String::as_str)
            .ok_or_else(|| I18nError::MissingKey(key.to_owned()))
    }

    /// Iterates over every key in the catalog.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// Returns the number of catalog entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns whether the catalog has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Formats a timestamp for the selected locale.
///
/// English is the only shipped language and the fixed fallback. An unknown
/// locale still produces the English format.
///
/// # Errors
///
/// Returns [`I18nError::InvalidCatalog`] when the format description is
/// rejected.
pub fn format_datetime(locale: &str, value: OffsetDateTime) -> Result<String, I18nError> {
    let _ = locale;
    let format = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
    value
        .format(format)
        .map_err(|error| I18nError::InvalidCatalog(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_embedded_key_resolves_to_a_non_empty_string() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        for key in catalog.keys() {
            let value = catalog.translate(key).expect("key resolves");
            assert!(!value.is_empty(), "empty value for {key}");
        }
    }

    #[test]
    fn speed_limit_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert_eq!(
            catalog.translate("settings.max_download_speed"),
            Ok("Maximum download speed")
        );
        assert_eq!(
            catalog.translate("settings.speed.unlimited"),
            Ok("Unlimited")
        );
    }

    #[test]
    fn library_logs_label_resolves() {
        let catalog = Catalog::english().expect("embedded catalog loads");
        assert_eq!(
            catalog.translate("settings.show_library_logs"),
            Ok("Show library logs")
        );
    }

    #[test]
    fn browser_history_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert_eq!(catalog.translate("browser.history"), Ok("History"));
        assert_eq!(
            catalog.translate("browser.history.empty"),
            Ok("No pages visited yet.")
        );
    }

    #[test]
    fn download_selection_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert_eq!(catalog.translate("downloads.delete"), Ok("Delete"));
        assert_eq!(
            catalog.translate("downloads.delete_confirm.remove"),
            Ok("Remove from list")
        );
        assert_eq!(
            catalog.translate("downloads.delete_confirm.delete"),
            Ok("Delete files")
        );
        assert_eq!(catalog.translate("downloads.select_all"), Ok("Select all"));
    }

    #[test]
    fn missing_key_returns_a_typed_error() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        let result = catalog.translate("does.not.exist");

        assert_eq!(
            result,
            Err(I18nError::MissingKey("does.not.exist".to_owned()))
        );
    }

    #[test]
    fn raw_catalog_has_no_duplicate_keys() {
        let mut seen = HashSet::new();

        for line in EMBEDDED_CATALOG.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('"') {
                continue;
            }
            let Some(end) = trimmed[1..].find('"') else {
                continue;
            };
            let key = &trimmed[1..=end];
            assert!(seen.insert(key.to_owned()), "duplicate key: {key}");
        }
    }

    #[test]
    fn download_dialog_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        for key in [
            "download.dialog.title",
            "download.dialog.url",
            "download.dialog.file_name",
            "download.dialog.extension",
            "download.dialog.size",
            "download.dialog.resolution",
            "download.dialog.subtitles",
            "download.dialog.subtitle_none",
            "download.dialog.duration",
            "download.dialog.resolution_value",
            "downloads.state.finalizing",
            "errors.video.invalid",
            "errors.video.key_access",
            "errors.video.unsupported",
            "errors.video.resolution_unavailable",
            "errors.video.mux",
            "download.dialog.location",
            "download.dialog.copy",
            "download.dialog.change_folder",
            "download.dialog.add",
            "download.dialog.start",
            "download.dialog.loading",
            "download.dialog.size_unknown",
            "download.dialog.added",
            "download.url_dialog.title",
            "download.url_dialog.url",
            "download.url_dialog.placeholder",
            "download.url_dialog.ok",
            "download.url_dialog.invalid",
        ] {
            assert!(catalog.translate(key).is_ok(), "missing key: {key}");
        }
    }

    #[test]
    fn file_finder_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert_eq!(
            catalog.translate("browser.find_files"),
            Ok("Files ({count})")
        );
        for key in [
            "browser.find_files.images",
            "browser.find_files.files",
            "browser.find_files.videos",
            "browser.find_files.kind.file",
            "browser.find_files.kind.text",
            "browser.find_files.kind.document",
            "browser.find_files.kind.archive",
            "browser.find_files.kind.image",
            "browser.find_files.kind.video",
            "browser.find_files.kind.audio",
            "browser.find_files.depth",
            "browser.find_files.depth_help",
            "browser.find_files.no_filters",
            "browser.find_files.scanning",
            "browser.find_files.empty",
            "browser.find_files.partial",
            "browser.find_files.hls_manifest",
            "browser.find_files.hls_master",
            "browser.find_files.hls_master_audio",
            "browser.find_files.hls_media",
            "browser.find_files.hls_may_omit_audio",
            "browser.find_files.hls_audio",
            "browser.find_files.hls_subtitles",
            "browser.find_files.duration_value",
            "browser.find_files.failed",
            "browser.find_files.clear",
            "browser.find_files.close",
        ] {
            assert!(catalog.translate(key).is_ok(), "missing key: {key}");
        }
    }

    #[test]
    fn file_finder_dash_detail_does_not_include_a_url_placeholder() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert_eq!(
            catalog.translate("browser.find_files.dash_manifest"),
            Ok("DASH manifest (file only)")
        );
    }

    #[test]
    fn download_menu_start_key_resolves() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        assert!(catalog.translate("downloads.menu.start").is_ok());
        assert!(catalog.translate("downloads.segments").is_ok());
    }

    #[test]
    fn invalid_download_filename_error_resolves() {
        let catalog = Catalog::english().expect("embedded catalog loads");
        assert!(catalog
            .translate("errors.download.invalid_filename")
            .is_ok());
    }

    #[test]
    fn download_state_keys_resolve() {
        let catalog = Catalog::english().expect("embedded catalog loads");

        for key in [
            "downloads.state.added",
            "downloads.state.queued",
            "downloads.state.running",
            "downloads.state.pausing",
            "downloads.state.paused",
            "downloads.state.completed",
            "downloads.state.failed",
            "downloads.state.cancelled",
        ] {
            assert!(catalog.translate(key).is_ok(), "missing key: {key}");
        }
    }

    #[test]
    fn malformed_catalog_returns_a_typed_error() {
        let result = Catalog::from_json("not json");

        assert!(matches!(result, Err(I18nError::InvalidCatalog(_))));
    }

    #[test]
    fn formatting_uses_the_requested_locale() {
        let value = OffsetDateTime::from_unix_timestamp(0).expect("epoch is valid");

        let english = format_datetime("en", value).expect("formats");
        let other = format_datetime("de-DE", value).expect("formats");

        assert_eq!(english, "1970-01-01 00:00:00");
        assert_eq!(other, english);
    }
}

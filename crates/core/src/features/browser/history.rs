//! Visited-page history: recording, ordering and JSON persistence.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use url::Url;

use crate::clock::Clock;
use crate::ports::fs::FileSystem;

/// Maximum number of visited pages kept on disk.
pub const MAX_HISTORY_ENTRIES: usize = 500;

/// Schema version of the history file.
pub const HISTORY_VERSION: u32 = 1;

/// One page visited in the embedded browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Visited URL.
    pub url: String,
    /// Page title, when the webview reported one.
    pub title: Option<String>,
    /// Time the page finished loading.
    pub visited_at: OffsetDateTime,
}

/// Failure while reading or writing the history file.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum HistoryError {
    /// The history file could not be read or parsed.
    #[error("history read failed: {0}")]
    Read(String),
    /// The history file could not be written.
    #[error("history write failed: {0}")]
    Write(String),
}

/// Persists the visited pages across restarts.
pub trait HistoryStore: Send + Sync {
    /// Returns the stored entries, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Read`] when the file exists but cannot be read.
    fn load(&self) -> Result<Vec<HistoryEntry>, HistoryError>;

    /// Replaces the stored entries.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Write`] when the file cannot be written.
    fn save(&self, entries: &[HistoryEntry]) -> Result<(), HistoryError>;
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryFile {
    version: u32,
    entries: Vec<HistoryRecord>,
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryRecord {
    url: String,
    title: Option<String>,
    visited_at: i64,
}

impl HistoryRecord {
    fn from_entry(entry: &HistoryEntry) -> Self {
        Self {
            url: entry.url.clone(),
            title: entry.title.clone(),
            visited_at: entry.visited_at.unix_timestamp(),
        }
    }

    fn into_entry(self) -> HistoryEntry {
        HistoryEntry {
            url: self.url,
            title: self.title,
            visited_at: OffsetDateTime::from_unix_timestamp(self.visited_at)
                .unwrap_or(OffsetDateTime::UNIX_EPOCH),
        }
    }
}

/// JSON history file stored through a [`FileSystem`].
#[derive(Debug, Clone)]
pub struct JsonHistoryStore<F: FileSystem> {
    file_system: Arc<F>,
    path: PathBuf,
}

impl<F: FileSystem> JsonHistoryStore<F> {
    /// Creates a store for one history path.
    #[must_use]
    pub fn new(file_system: Arc<F>, path: PathBuf) -> Self {
        Self { file_system, path }
    }
}

impl<F: FileSystem> HistoryStore for JsonHistoryStore<F> {
    fn load(&self) -> Result<Vec<HistoryEntry>, HistoryError> {
        let Some(text) = self
            .file_system
            .read_to_string(&self.path)
            .map_err(|error| HistoryError::Read(error.to_string()))?
        else {
            return Ok(Vec::new());
        };
        let file = serde_json::from_str::<HistoryFile>(&text)
            .map_err(|error| HistoryError::Read(error.to_string()))?;
        if file.version != HISTORY_VERSION {
            return Err(HistoryError::Read(format!(
                "unsupported history version: {}",
                file.version
            )));
        }
        Ok(file
            .entries
            .into_iter()
            .map(HistoryRecord::into_entry)
            .collect())
    }

    fn save(&self, entries: &[HistoryEntry]) -> Result<(), HistoryError> {
        let file = HistoryFile {
            version: HISTORY_VERSION,
            entries: entries.iter().map(HistoryRecord::from_entry).collect(),
        };
        let encoded = serde_json::to_vec_pretty(&file)
            .map_err(|error| HistoryError::Write(error.to_string()))?;
        self.file_system
            .write_atomic(&self.path, &encoded)
            .map_err(|error| HistoryError::Write(error.to_string()))
    }
}

/// Records visited pages, keeps them newest first and persists them.
pub struct BrowserHistory {
    store: Arc<dyn HistoryStore>,
    clock: Arc<dyn Clock>,
    entries: Mutex<Vec<HistoryEntry>>,
    limit: usize,
}

impl std::fmt::Debug for BrowserHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserHistory")
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

impl BrowserHistory {
    /// Creates a history that keeps [`MAX_HISTORY_ENTRIES`] pages.
    #[must_use]
    pub fn new(store: Arc<dyn HistoryStore>, clock: Arc<dyn Clock>) -> Self {
        Self::with_limit(store, clock, MAX_HISTORY_ENTRIES)
    }

    fn with_limit(store: Arc<dyn HistoryStore>, clock: Arc<dyn Clock>, limit: usize) -> Self {
        Self {
            store,
            clock,
            entries: Mutex::new(Vec::new()),
            limit,
        }
    }

    /// Loads the stored entries into memory.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Read`] when the stored file cannot be read.
    pub fn restore(&self) -> Result<(), HistoryError> {
        let mut loaded = self.store.load()?;
        loaded.truncate(self.limit);
        *self.lock() = loaded;
        Ok(())
    }

    /// Records a visit. Returns true when the stored list changed.
    ///
    /// Non-web URLs and consecutive visits to the same URL are ignored.
    /// Revisiting an older URL moves its entry to the front.
    pub fn record(&self, url: &str, title: Option<String>) -> bool {
        let trimmed = url.trim();
        if !is_browsable(trimmed) {
            return false;
        }
        let mut entries = self.lock();
        if let Some(head) = entries.first_mut() {
            if head.url == trimmed {
                if title.is_some() && head.title != title {
                    head.title = title;
                    return true;
                }
                return false;
            }
        }
        entries.retain(|entry| entry.url != trimmed);
        entries.insert(
            0,
            HistoryEntry {
                url: trimmed.to_owned(),
                title,
                visited_at: self.clock.now(),
            },
        );
        entries.truncate(self.limit);
        true
    }

    /// Updates the title of the newest entry for `url`. Returns true when it changed.
    pub fn update_title(&self, url: &str, title: &str) -> bool {
        let mut entries = self.lock();
        let Some(entry) = entries.iter_mut().find(|entry| entry.url == url) else {
            return false;
        };
        if entry.title.as_deref() == Some(title) {
            return false;
        }
        entry.title = Some(title.to_owned());
        true
    }

    /// Returns the recorded entries, newest first.
    #[must_use]
    pub fn entries(&self) -> Vec<HistoryEntry> {
        self.lock().clone()
    }

    /// Writes the recorded entries to the store.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::Write`] when the file cannot be written.
    pub fn persist(&self) -> Result<(), HistoryError> {
        self.store.save(&self.lock())
    }

    fn lock(&self) -> MutexGuard<'_, Vec<HistoryEntry>> {
        match self.entries.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn is_browsable(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::ports::fs::StdFileSystem;

    #[derive(Debug)]
    struct FixedClock(OffsetDateTime);

    impl Clock for FixedClock {
        fn now(&self) -> OffsetDateTime {
            self.0
        }
    }

    #[derive(Debug, Default)]
    struct MemoryStore {
        entries: Mutex<Vec<HistoryEntry>>,
        saves: AtomicUsize,
    }

    impl HistoryStore for MemoryStore {
        fn load(&self) -> Result<Vec<HistoryEntry>, HistoryError> {
            Ok(self.entries.lock().expect("lock").clone())
        }

        fn save(&self, entries: &[HistoryEntry]) -> Result<(), HistoryError> {
            *self.entries.lock().expect("lock") = entries.to_vec();
            self.saves.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    fn time(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds).expect("time")
    }

    fn history(limit: usize) -> (BrowserHistory, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::default());
        let history = BrowserHistory::with_limit(
            Arc::clone(&store) as Arc<dyn HistoryStore>,
            Arc::new(FixedClock(time(1_000))),
            limit,
        );
        (history, store)
    }

    #[test]
    fn recorded_entries_are_newest_first_and_stamped_by_the_clock() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);

        history.record("https://example.test/one", Some("One".to_owned()));
        history.record("https://example.test/two", None);

        let entries = history.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "https://example.test/two");
        assert_eq!(entries[1].url, "https://example.test/one");
        assert_eq!(entries[0].visited_at, time(1_000));
    }

    #[test]
    fn consecutive_visits_to_the_same_url_are_ignored() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);

        assert!(history.record("https://example.test/one", None));
        assert!(!history.record("https://example.test/one", None));

        assert_eq!(history.entries().len(), 1);
    }

    #[test]
    fn revisiting_an_older_url_moves_it_to_the_front() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);
        history.record("https://example.test/one", None);
        history.record("https://example.test/two", None);

        history.record("https://example.test/one", None);

        let entries = history.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "https://example.test/one");
    }

    #[test]
    fn non_web_urls_are_not_recorded() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);

        assert!(!history.record("about:blank", None));
        assert!(!history.record("file:///tmp/page.html", None));
        assert!(!history.record("not a url", None));

        assert!(history.entries().is_empty());
    }

    #[test]
    fn the_list_is_capped_at_the_limit() {
        let (history, _store) = history(2);

        history.record("https://example.test/one", None);
        history.record("https://example.test/two", None);
        history.record("https://example.test/three", None);

        let entries = history.entries();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "https://example.test/three");
        assert_eq!(entries[1].url, "https://example.test/two");
    }

    #[test]
    fn update_title_changes_the_matching_entry_only_once() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);
        history.record("https://example.test/one", None);
        history.record("https://example.test/two", None);

        assert!(history.update_title("https://example.test/one", "One"));
        assert!(!history.update_title("https://example.test/one", "One"));
        assert!(!history.update_title("https://example.test/missing", "Missing"));

        let entries = history.entries();
        assert_eq!(entries[1].title.as_deref(), Some("One"));
        assert_eq!(entries[0].title, None);
    }

    #[test]
    fn update_title_targets_the_page_url_not_the_newest_entry() {
        let (history, _store) = history(MAX_HISTORY_ENTRIES);
        history.record("https://example.test/old", None);
        history.record("https://example.test/new", None);

        assert!(history.update_title("https://example.test/old", "Old title"));

        let entries = history.entries();
        assert_eq!(entries[0].title, None);
        assert_eq!(entries[1].title.as_deref(), Some("Old title"));
    }

    #[test]
    fn restore_loads_the_store_newest_first() {
        let (history, store) = history(MAX_HISTORY_ENTRIES);
        *store.entries.lock().expect("lock") = vec![
            HistoryEntry {
                url: "https://example.test/new".to_owned(),
                title: None,
                visited_at: time(2_000),
            },
            HistoryEntry {
                url: "https://example.test/old".to_owned(),
                title: None,
                visited_at: time(1_000),
            },
        ];

        history.restore().expect("restore");

        assert_eq!(history.entries()[0].url, "https://example.test/new");
    }

    #[test]
    fn persist_writes_every_entry_through_the_store() {
        let (history, store) = history(MAX_HISTORY_ENTRIES);
        history.record("https://example.test/one", Some("One".to_owned()));

        history.persist().expect("persist");

        assert_eq!(store.saves.load(Ordering::SeqCst), 1);
        assert_eq!(store.entries.lock().expect("lock").len(), 1);
    }

    #[test]
    fn json_store_round_trips_entries() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("history.json");
        let store = JsonHistoryStore::new(Arc::new(StdFileSystem), path);
        let entries = vec![HistoryEntry {
            url: "https://example.test/one".to_owned(),
            title: Some("One".to_owned()),
            visited_at: time(1_000),
        }];

        store.save(&entries).expect("save");
        let loaded = store.load().expect("load");

        assert_eq!(loaded, entries);
    }

    #[test]
    fn missing_history_file_loads_as_empty() {
        let directory = tempfile::tempdir().expect("temp dir");
        let store = JsonHistoryStore::new(
            Arc::new(StdFileSystem),
            directory.path().join("history.json"),
        );

        assert_eq!(store.load().expect("load"), Vec::new());
    }

    #[test]
    fn malformed_history_file_is_a_typed_read_error() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("history.json");
        StdFileSystem
            .write_atomic(&path, b"not json")
            .expect("write");
        let store = JsonHistoryStore::new(Arc::new(StdFileSystem), path);

        let result = store.load();

        assert!(matches!(result, Err(HistoryError::Read(_))));
    }
}

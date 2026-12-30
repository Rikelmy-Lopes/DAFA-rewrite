//! Queue ordering and membership.

use crate::features::downloads::model::download::Download;
use crate::features::downloads::model::state::DownloadState;
use crate::ids::DownloadId;

/// Downloads ordered oldest first.
#[derive(Debug, Clone, Default)]
pub struct Queue {
    downloads: Vec<Download>,
}

impl Queue {
    /// Creates an empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a download and keeps the queue ordered oldest first.
    pub fn add(&mut self, download: Download) {
        self.downloads.push(download);
        self.downloads
            .sort_by_key(|item| (item.created_at, item.id));
    }

    /// Removes a download and returns it.
    pub fn remove(&mut self, id: DownloadId) -> Option<Download> {
        let position = self.downloads.iter().position(|item| item.id == id)?;
        Some(self.downloads.remove(position))
    }

    /// Returns a download by identifier.
    #[must_use]
    pub fn get(&self, id: DownloadId) -> Option<&Download> {
        self.downloads.iter().find(|item| item.id == id)
    }

    /// Returns a mutable download by identifier.
    pub fn get_mut(&mut self, id: DownloadId) -> Option<&mut Download> {
        self.downloads.iter_mut().find(|item| item.id == id)
    }

    /// Returns every download in queue order.
    #[must_use]
    pub fn ordered(&self) -> &[Download] {
        &self.downloads
    }

    /// Returns the number of downloads.
    #[must_use]
    pub fn len(&self) -> usize {
        self.downloads.len()
    }

    /// Returns whether the queue is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.downloads.is_empty()
    }

    /// Returns the number of downloads in a given state.
    #[must_use]
    pub fn count_in_state(&self, state: DownloadState) -> usize {
        self.downloads
            .iter()
            .filter(|item| item.state == state)
            .count()
    }

    /// Returns the slots occupied by running or pausing entries in this queue.
    #[must_use]
    pub fn occupied_slots(&self) -> usize {
        self.downloads
            .iter()
            .filter(|item| matches!(item.state, DownloadState::Running | DownloadState::Pausing))
            .count()
    }

    /// Returns the oldest queued download.
    #[must_use]
    pub fn oldest_queued(&self) -> Option<&Download> {
        self.downloads
            .iter()
            .find(|item| item.state == DownloadState::Queued)
    }

    /// Returns every download identifier in queue order.
    #[must_use]
    pub fn ids(&self) -> Vec<DownloadId> {
        self.downloads.iter().map(|item| item.id).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use time::OffsetDateTime;
    use url::Url;

    use super::*;
    use crate::features::downloads::model::state::DownloadState;

    fn download(seed: u128, created_seconds: i64) -> Download {
        let now = OffsetDateTime::from_unix_timestamp(created_seconds).expect("time");
        Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(seed)),
            Url::parse("https://example.test/file.bin").expect("url"),
            PathBuf::from("file.bin"),
            "file.bin".to_owned(),
            4,
            now,
        )
    }

    #[test]
    fn order_is_oldest_first_regardless_of_insertion() {
        let mut queue = Queue::new();
        queue.add(download(3, 30));
        queue.add(download(1, 10));
        queue.add(download(2, 20));

        let created: Vec<i64> = queue
            .ordered()
            .iter()
            .map(|item| item.created_at.unix_timestamp())
            .collect();

        assert_eq!(created, vec![10, 20, 30]);
    }

    #[test]
    fn oldest_queued_skips_other_states() {
        let mut queue = Queue::new();
        let mut paused = download(1, 10);
        paused.state = DownloadState::Paused;
        let mut queued = download(2, 20);
        queued.state = DownloadState::Queued;
        let queued_id = queued.id;
        queue.add(paused);
        queue.add(queued);

        let oldest = queue.oldest_queued().expect("queued download");

        assert_eq!(oldest.id, queued_id);
    }

    #[test]
    fn remove_returns_the_download_and_updates_counts() {
        let mut queue = Queue::new();
        let item = download(1, 10);
        let id = item.id;
        queue.add(item);

        let removed = queue.remove(id);

        assert!(removed.is_some());
        assert!(queue.is_empty());
        assert!(queue.remove(id).is_none());
    }

    #[test]
    fn counts_follow_states() {
        let mut queue = Queue::new();
        let mut running = download(1, 10);
        running.state = DownloadState::Running;
        queue.add(running);
        queue.add(download(2, 20));

        assert_eq!(queue.count_in_state(DownloadState::Running), 1);
        assert_eq!(queue.count_in_state(DownloadState::Added), 1);
    }

    #[test]
    fn occupied_slots_counts_running_and_pausing_only() {
        let mut queue = Queue::new();
        for (seed, state) in [
            (1, DownloadState::Running),
            (2, DownloadState::Pausing),
            (3, DownloadState::Queued),
            (4, DownloadState::Paused),
            (5, DownloadState::Completed),
        ] {
            let mut item = download(seed, seed as i64);
            item.state = state;
            queue.add(item);
        }

        assert_eq!(queue.occupied_slots(), 2);
    }
}

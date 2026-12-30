//! In-memory queue scheduler.
//!
//! The scheduler owns queue order and the running-download limit. It is never
//! persisted and never starts downloads on its own.

use crate::features::downloads::model::download::Download;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::state::DownloadState;
use crate::ids::DownloadId;

/// Scheduler that admits queued downloads when a slot is free.
#[derive(Debug, Clone, Copy)]
pub struct Scheduler {
    max_concurrent: u32,
    slots_held_outside_queue: usize,
}

impl Scheduler {
    /// Creates a scheduler with a positive running limit.
    #[must_use]
    pub fn new(max_concurrent: u32) -> Self {
        Self::with_held_slots(max_concurrent, 0)
    }

    /// Accounts for workers that still hold a slot outside queue occupancy.
    pub(crate) fn with_held_slots(max_concurrent: u32, slots_held_outside_queue: usize) -> Self {
        Self {
            max_concurrent: max_concurrent.max(1),
            slots_held_outside_queue,
        }
    }

    /// Returns the configured running limit.
    #[must_use]
    pub const fn max_concurrent(&self) -> u32 {
        self.max_concurrent
    }

    /// Returns the next download to start, if a slot is free.
    ///
    /// Only `Queued` downloads are admitted. `Paused` downloads start only
    /// after a resume moves them to `Queued`.
    #[must_use]
    pub fn next_to_start<'a>(&self, queue: &'a Queue) -> Option<&'a Download> {
        let occupied_slots = queue
            .occupied_slots()
            .saturating_add(self.slots_held_outside_queue);
        if occupied_slots >= self.max_concurrent as usize {
            return None;
        }
        queue.oldest_queued()
    }

    /// Returns the identifier of the next download to start.
    #[must_use]
    pub fn admission(&self, queue: &Queue) -> Option<DownloadId> {
        self.next_to_start(queue).map(|download| download.id)
    }

    /// Applies one admission step to a queue: the admitted download becomes
    /// `Running`.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when the queue item cannot run.
    pub fn admit_next(
        &self,
        queue: &mut Queue,
        now: time::OffsetDateTime,
    ) -> Result<Option<DownloadId>, crate::features::downloads::model::state::TransitionError> {
        let Some(id) = self.admission(queue) else {
            return Ok(None);
        };
        let Some(download) = queue.get_mut(id) else {
            return Ok(None);
        };
        download.transition_to(DownloadState::Running, now)?;
        Ok(Some(id))
    }

    /// Returns whether a restored queue starts anything. It does not: restored
    /// downloads are paused or terminal.
    #[must_use]
    pub fn starts_on_restore(&self, queue: &Queue) -> bool {
        self.admission(queue).is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use time::OffsetDateTime;
    use url::Url;

    use super::*;
    use crate::ids::DownloadId;

    fn download(seed: u128, state: DownloadState, created: i64) -> Download {
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(seed)),
            Url::parse("https://example.test/file.bin").expect("url"),
            PathBuf::from("file.bin"),
            "file.bin".to_owned(),
            4,
            OffsetDateTime::from_unix_timestamp(created).expect("time"),
        );
        download.state = state;
        download
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1000).expect("time")
    }

    #[test]
    fn never_more_than_the_limit_is_running() {
        let scheduler = Scheduler::new(2);
        let mut queue = Queue::new();
        for seed in 1..=5 {
            queue.add(download(seed, DownloadState::Queued, seed as i64));
        }

        let mut admitted = 0;
        while scheduler
            .admit_next(&mut queue, now())
            .expect("admit")
            .is_some()
        {
            admitted += 1;
        }

        assert_eq!(admitted, 2);
        assert_eq!(queue.count_in_state(DownloadState::Running), 2);
    }

    #[test]
    fn oldest_queued_starts_when_a_slot_opens() {
        let scheduler = Scheduler::new(1);
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Queued, 10));
        queue.add(download(2, DownloadState::Queued, 20));
        let first = scheduler.admission(&queue);
        assert!(first.is_some());
        let first_id = first.expect("first");
        let item = queue.get_mut(first_id).expect("item");
        item.transition_to(DownloadState::Running, now())
            .expect("start");
        item.transition_to(DownloadState::Completed, now())
            .expect("complete");

        let next = scheduler.admission(&queue);
        let second_id = queue
            .ordered()
            .iter()
            .find(|item| item.state == DownloadState::Queued)
            .map(|item| item.id);

        assert_eq!(next, second_id);
    }

    #[test]
    fn paused_and_queued_downloads_consume_no_slot() {
        let scheduler = Scheduler::new(1);
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Paused, 10));
        queue.add(download(2, DownloadState::Queued, 20));

        assert_eq!(scheduler.admission(&queue), Some(queue.ordered()[1].id));
    }

    #[test]
    fn pausing_downloads_consume_slots() {
        let scheduler = Scheduler::new(1);
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Pausing, 10));
        queue.add(download(2, DownloadState::Queued, 20));

        assert_eq!(scheduler.admission(&queue), None);
    }

    #[test]
    fn cancelled_video_holds_its_slot_until_the_worker_stops() {
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Cancelled, 10));
        queue.add(download(2, DownloadState::Queued, 20));

        assert_eq!(Scheduler::with_held_slots(1, 1).admission(&queue), None);
        assert_eq!(
            Scheduler::new(1).admission(&queue),
            Some(queue.ordered()[1].id)
        );
    }

    #[test]
    fn removing_video_holds_a_slot_alongside_pausing_downloads() {
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Pausing, 10));
        queue.add(download(2, DownloadState::Queued, 20));

        assert_eq!(Scheduler::with_held_slots(2, 1).admission(&queue), None);
        assert_eq!(
            Scheduler::with_held_slots(3, 1).admission(&queue),
            Some(queue.ordered()[1].id)
        );
    }

    #[test]
    fn segments_do_not_consume_slots() {
        let scheduler = Scheduler::new(1);
        let mut queue = Queue::new();
        let mut running = download(1, DownloadState::Running, 10);
        running.segment_count = 8;
        queue.add(running);

        assert_eq!(scheduler.next_to_start(&queue), None);
    }

    #[test]
    fn restored_queue_does_not_start_anything() {
        let scheduler = Scheduler::new(4);
        let mut queue = Queue::new();
        queue.add(download(1, DownloadState::Paused, 10));
        queue.add(download(2, DownloadState::Completed, 20));

        assert!(!scheduler.starts_on_restore(&queue));
    }
}

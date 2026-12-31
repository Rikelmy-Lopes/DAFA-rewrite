//! Tracks transfer identity, activity and scheduler slots in memory.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::features::downloads::error::DownloadError;
use crate::features::downloads::model::queue::Queue;
use crate::features::downloads::model::state::DownloadState;
use crate::features::downloads::transfer::SharedConcurrency;
use crate::ids::DownloadId;

/// Identity of one transfer execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct RunId(pub(super) u64);

/// Worker controls returned when a run is registered.
pub(super) struct RegisteredRun {
    pub(super) id: RunId,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) completion: oneshot::Sender<()>,
}

struct AttachedRun {
    id: RunId,
    cancel: Arc<AtomicBool>,
    finished: oneshot::Receiver<()>,
    activity: Arc<SharedConcurrency>,
    finalizing: bool,
}

#[derive(Default)]
struct RunState {
    attached: HashMap<DownloadId, AttachedRun>,
    // Detached videos still occupy a scheduler slot until their worker stops.
    detached_videos: HashSet<RunId>,
    next_run: u64,
}

/// Coordinates worker registration, detachment and completion.
#[derive(Default)]
pub(super) struct RunBookkeeping {
    state: Mutex<RunState>,
    shutting_down: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl RunBookkeeping {
    // The caller holds the queue lock for registration and detachment.
    pub(super) fn register(
        &self,
        download: DownloadId,
        activity: Arc<SharedConcurrency>,
        pausing: bool,
    ) -> Option<RegisteredRun> {
        let mut state = self.state.lock().ok()?;
        state.next_run += 1;
        let id = RunId(state.next_run);
        let (completion, finished) = oneshot::channel();
        // Shutdown either sees this registration or makes it start cancelled.
        let cancel = Arc::new(AtomicBool::new(pausing || self.is_shutting_down()));
        state.attached.insert(
            download,
            AttachedRun {
                id,
                cancel: Arc::clone(&cancel),
                finished,
                activity,
                finalizing: false,
            },
        );
        Some(RegisteredRun {
            id,
            cancel,
            completion,
        })
    }

    pub(super) fn current(&self, download: DownloadId) -> Option<RunId> {
        let state = self.state.lock().ok()?;
        state.attached.get(&download).map(|run| run.id)
    }

    pub(super) fn activity(&self, download: DownloadId) -> Option<(u32, u32, bool)> {
        let state = self.state.lock().ok()?;
        let run = state.attached.get(&download)?;
        Some((
            run.activity.running(),
            run.activity.configured(),
            run.finalizing,
        ))
    }

    pub(super) fn update_video_activity(
        &self,
        download: DownloadId,
        id: RunId,
        active: u32,
        finalizing: bool,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        let Some(run) = state.attached.get_mut(&download).filter(|run| run.id == id) else {
            return false;
        };
        run.activity.set_running(active);
        run.finalizing |= finalizing;
        true
    }

    pub(super) fn request_cancel(&self, download: DownloadId) {
        if let Ok(state) = self.state.lock() {
            if let Some(run) = state.attached.get(&download) {
                run.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Detaches a run only after its queue removal has been saved.
    pub(super) fn detach(
        &self,
        download: DownloadId,
        video: bool,
        commit_removal: impl FnOnce() -> Result<(), DownloadError>,
    ) -> Result<Option<oneshot::Receiver<()>>, DownloadError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| DownloadError::Storage("run state lock poisoned".to_owned()))?;
        commit_removal()?;
        Ok(state.attached.remove(&download).map(|run| {
            if video {
                state.detached_videos.insert(run.id);
            }
            run.cancel.store(true, Ordering::Relaxed);
            run.finished
        }))
    }

    /// Clears the current run under the queue lock after applying its result.
    pub(super) fn finish_attached(&self, download: DownloadId, id: RunId) {
        if let Ok(mut state) = self.state.lock() {
            if state
                .attached
                .get(&download)
                .is_some_and(|run| run.id == id)
            {
                state.attached.remove(&download);
            }
        }
    }

    /// Signals that the worker stopped and reports whether a detached slot opened.
    pub(super) fn complete(&self, id: RunId, completion: oneshot::Sender<()>) -> bool {
        let released_slot = self
            .state
            .lock()
            .is_ok_and(|mut state| state.detached_videos.remove(&id));
        // Removal can now delete files without racing the worker.
        let _ = completion.send(());
        released_slot
    }

    // The caller holds the queue lock so a worker cannot move between these counts.
    pub(super) fn slots_held_outside_queue(&self, queue: &Queue) -> usize {
        self.state.lock().map_or(0, |state| {
            let cancelled_videos = queue
                .ordered()
                .iter()
                .filter(|download| {
                    download.video.is_some()
                        && download.state == DownloadState::Cancelled
                        && state.attached.contains_key(&download.id)
                })
                .count();
            cancelled_videos + state.detached_videos.len()
        })
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub(super) fn request_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        if let Ok(state) = self.state.lock() {
            for run in state.attached.values() {
                run.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn track_task(&self, download: DownloadId, handle: JoinHandle<()>) {
        match self.tasks.lock() {
            Ok(mut tasks) => tasks.push(handle),
            Err(_) => tracing::warn!(id = %download, "download task handle could not be recorded"),
        }
    }

    pub(super) fn take_tasks(&self) -> Vec<JoinHandle<()>> {
        self.tasks
            .lock()
            .map(|mut tasks| std::mem::take(&mut *tasks))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_belongs_to_the_current_run() {
        let runs = RunBookkeeping::default();
        let download = DownloadId::from_uuid(uuid::Uuid::from_u128(1));
        let previous = runs
            .register(download, Arc::new(SharedConcurrency::new(3)), false)
            .expect("register previous run");
        assert!(runs.update_video_activity(download, previous.id, 2, true));
        assert!(runs.update_video_activity(download, previous.id, 1, false));
        assert_eq!(runs.activity(download), Some((1, 3, true)));

        runs.finish_attached(download, previous.id);
        assert_eq!(runs.activity(download), None);
        let current = runs
            .register(download, Arc::new(SharedConcurrency::new(4)), false)
            .expect("register current run");
        assert!(!runs.update_video_activity(download, previous.id, 2, true));
        runs.finish_attached(download, previous.id);

        assert_eq!(runs.current(download), Some(current.id));
        assert_eq!(runs.activity(download), Some((0, 4, false)));
    }
}

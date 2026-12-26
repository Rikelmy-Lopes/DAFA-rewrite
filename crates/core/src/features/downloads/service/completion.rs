//! State transitions for a finished transfer.

use std::sync::Arc;

use time::OffsetDateTime;

use crate::dispatch::Event;
use crate::features::downloads::events::{DownloadCompleted, DownloadFailed, DownloadPaused};
use crate::features::downloads::model::download::{Download, RetryAction};
use crate::features::downloads::model::state::DownloadState;

pub(super) enum CompletionOutcome {
    Published,
    Cancelled,
    Failed(&'static str, RetryAction),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompletionCleanup {
    KeepPartial,
    DeleteSegments,
    DeleteSegmentsAndVideoStaging,
}

pub(super) struct Completion {
    pub(super) event: Arc<dyn Event>,
    pub(super) cleanup: CompletionCleanup,
}

pub(super) fn apply(
    download: &mut Download,
    outcome: CompletionOutcome,
    now: OffsetDateTime,
) -> Option<Completion> {
    use CompletionOutcome::{Cancelled, Failed, Published};
    use DownloadState::{Pausing, Running};

    let id = download.id;
    let event: Arc<dyn Event> = match (download.state, outcome) {
        (Running | Pausing, Published) => {
            download.transition_to(DownloadState::Completed, now).ok()?;
            let cleanup = if download.video.is_some() {
                CompletionCleanup::DeleteSegmentsAndVideoStaging
            } else {
                CompletionCleanup::DeleteSegments
            };
            return Some(Completion {
                event: Arc::new(DownloadCompleted { id }),
                cleanup,
            });
        }
        (Running | Pausing, Cancelled) | (Pausing, Failed(..)) => {
            // Running must pass through Pausing, even for a cancelled transfer.
            if download.state == Running {
                download.transition_to(Pausing, now).ok()?;
            }
            download.transition_to(DownloadState::Paused, now).ok()?;
            download.last_error = None;
            download.retry_action = RetryAction::Retry;
            Arc::new(DownloadPaused { id })
        }
        (Running, Failed(key, retry_action)) => {
            download.transition_to(DownloadState::Failed, now).ok()?;
            download.last_error = Some(key.to_owned());
            download.retry_action = retry_action;
            Arc::new(DownloadFailed {
                id,
                message_key: key.to_owned(),
            })
        }
        _ => return None,
    };
    Some(Completion {
        event,
        cleanup: CompletionCleanup::KeepPartial,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::downloads::service::test_support::enqueue_video;
    use crate::ids::DownloadId;

    const NOW: OffsetDateTime = OffsetDateTime::UNIX_EPOCH;
    const TRANSFER: &str = "errors.download.transfer";
    const STORAGE: &str = "errors.download.storage";

    fn download(state: DownloadState) -> Download {
        let mut download = Download::new(
            DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            "https://example.test/file.bin".parse().expect("source URL"),
            "file.bin".into(),
            "file.bin".to_owned(),
            1,
            NOW,
        );
        download.state = state;
        download.last_error = Some("previous error".to_owned());
        download
    }

    #[test]
    fn published_file_completes_even_while_pausing() {
        for state in [DownloadState::Running, DownloadState::Pausing] {
            let mut download = download(state);

            let completion =
                apply(&mut download, CompletionOutcome::Published, NOW).expect("completion");

            assert_eq!(download.state, DownloadState::Completed);
            assert_eq!(completion.cleanup, CompletionCleanup::DeleteSegments);
            assert_eq!(
                completion
                    .event
                    .as_any()
                    .downcast_ref::<DownloadCompleted>(),
                Some(&DownloadCompleted { id: download.id })
            );
        }
    }

    #[test]
    fn published_video_requests_staging_cleanup() {
        let mut download = download(DownloadState::Running);
        download.video = enqueue_video().video;

        let completion =
            apply(&mut download, CompletionOutcome::Published, NOW).expect("completion");

        assert_eq!(
            completion.cleanup,
            CompletionCleanup::DeleteSegmentsAndVideoStaging
        );
    }

    #[test]
    fn cancellation_and_errors_while_pausing_preserve_partial_data() {
        for (state, outcome) in [
            (DownloadState::Running, CompletionOutcome::Cancelled),
            (DownloadState::Pausing, CompletionOutcome::Cancelled),
            (
                DownloadState::Pausing,
                CompletionOutcome::Failed(TRANSFER, RetryAction::Retry),
            ),
            (
                DownloadState::Pausing,
                CompletionOutcome::Failed(STORAGE, RetryAction::Retry),
            ),
        ] {
            let mut download = download(state);

            let completion = apply(&mut download, outcome, NOW).expect("completion");

            assert_eq!(download.state, DownloadState::Paused);
            assert_eq!(download.last_error, None);
            assert_eq!(completion.cleanup, CompletionCleanup::KeepPartial);
            assert_eq!(
                completion.event.as_any().downcast_ref::<DownloadPaused>(),
                Some(&DownloadPaused { id: download.id })
            );
        }
    }

    #[test]
    fn errors_while_running_keep_partial_data_and_report_the_error_key() {
        for key in [TRANSFER, STORAGE] {
            let mut download = download(DownloadState::Running);

            let completion = apply(
                &mut download,
                CompletionOutcome::Failed(key, RetryAction::Retry),
                NOW,
            )
            .expect("completion");

            assert_eq!(download.state, DownloadState::Failed);
            assert_eq!(download.last_error.as_deref(), Some(key));
            assert_eq!(completion.cleanup, CompletionCleanup::KeepPartial);
            assert_eq!(
                completion.event.as_any().downcast_ref::<DownloadFailed>(),
                Some(&DownloadFailed {
                    id: download.id,
                    message_key: key.to_owned(),
                })
            );
        }
    }

    #[test]
    fn inactive_downloads_emit_no_completion() {
        for state in [
            DownloadState::Added,
            DownloadState::Queued,
            DownloadState::Paused,
            DownloadState::Completed,
            DownloadState::Failed,
            DownloadState::Cancelled,
        ] {
            let mut download = download(state);
            for outcome in [
                CompletionOutcome::Published,
                CompletionOutcome::Cancelled,
                CompletionOutcome::Failed(TRANSFER, RetryAction::Retry),
            ] {
                assert!(apply(&mut download, outcome, NOW).is_none());
                assert_eq!(download.state, state);
                assert_eq!(download.last_error.as_deref(), Some("previous error"));
            }
        }
    }
}

//! Command handler registration for the downloads feature.

use std::sync::Arc;

use crate::dispatch::Dispatcher;
use crate::features::downloads::commands::{
    CancelDownload, EnqueueDownload, PauseDownload, RemoveDownload, RemoveDownloads,
    ResumeDownload, RetryDownload, RetryVideoDownload, SetDownloadBandwidthLimit,
};
use crate::features::downloads::service::DownloadsService;

/// Registers every downloads command with the dispatcher.
pub fn register_handlers(dispatcher: &Dispatcher, service: DownloadsService) {
    let service = Arc::new(service);
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &EnqueueDownload, events| Box::pin(service.enqueue(command, events)),
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &PauseDownload, events| {
            Box::pin(async move { service.pause(command.id, events).map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &ResumeDownload, events| {
            Box::pin(async move { service.resume(command.id, events).map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &CancelDownload, events| {
            Box::pin(async move { service.cancel(command.id, events).map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RetryDownload, events| {
            Box::pin(async move { service.retry(command.id, events).map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RetryVideoDownload, events| {
            Box::pin(async move { service.retry_video(command, events).map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RemoveDownload, events| {
            Box::pin(async move { service.remove(command.id, events).await.map_err(Into::into) })
        },
    );
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RemoveDownloads, events| {
            Box::pin(async move {
                service
                    .remove_selected(command, events)
                    .await
                    .map_err(Into::into)
            })
        },
    );
    dispatcher.register_typed(
        service,
        |service, command: &SetDownloadBandwidthLimit, _events| {
            Box::pin(async move {
                service
                    .set_bandwidth_limit(command.id, command.limit)
                    .map_err(Into::into)
            })
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{CommandError, EventBus};
    use crate::features::downloads::commands::{EnqueueMode, RemoveFiles};
    use crate::features::downloads::model::state::DownloadState;
    use crate::features::downloads::service::test_support::*;
    use crate::ids::DownloadId;

    #[tokio::test]
    async fn enqueue_dispatch_publishes_queue_events_before_start() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service.clone());
        let mut events = fixture.events.subscribe();

        dispatcher
            .dispatch(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");

        assert!(drain(&mut events).starts_with(&[
            "DownloadQueued".to_owned(),
            "QueueChanged".to_owned(),
            "DownloadStarted".to_owned(),
            "QueueChanged".to_owned(),
        ]));
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn resume_dispatch_publishes_resume_events_before_start() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service.clone());
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        dispatcher.dispatch(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        let mut events = fixture.events.subscribe();

        dispatcher
            .dispatch(&ResumeDownload { id })
            .await
            .expect("resume");

        assert!(drain(&mut events).starts_with(&[
            "DownloadResumed".to_owned(),
            "QueueChanged".to_owned(),
            "DownloadStarted".to_owned(),
            "QueueChanged".to_owned(),
        ]));
        fixture.service.wait_for_idle().await;
    }

    #[tokio::test]
    async fn command_results_use_the_dispatcher_and_workers_use_the_service_bus() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let command_bus = Arc::new(EventBus::new(16));
        let dispatcher = Dispatcher::new(Arc::clone(&command_bus));
        register_handlers(&dispatcher, fixture.service.clone());
        let mut command_events = command_bus.subscribe();
        let mut worker_events = fixture.events.subscribe();

        dispatcher
            .dispatch(&enqueue("https://example.test/file.bin"))
            .await
            .expect("enqueue");
        fixture.service.wait_for_idle().await;

        assert_eq!(
            drain(&mut command_events),
            ["DownloadQueued", "QueueChanged"]
        );
        let worker_events = drain(&mut worker_events);
        assert_eq!(worker_events[0], "DownloadStarted");
        assert!(worker_events.iter().any(|name| name == "DownloadCompleted"));
        assert!(!worker_events.iter().any(|name| name == "DownloadQueued"));
    }

    #[tokio::test]
    async fn bulk_remove_publishes_committed_results_before_a_later_error() {
        let fixture = fixture(MemoryHttp::new(Vec::new()), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service.clone());
        let mut command = enqueue("https://example.test/file.bin");
        command.mode = EnqueueMode::Hold;
        dispatcher.dispatch(&command).await.expect("enqueue");
        let id = fixture.service.downloads()[0].id;
        let mut events = fixture.events.subscribe();

        let result = dispatcher
            .dispatch(&RemoveDownloads {
                ids: vec![id, id],
                files: RemoveFiles::KeepDestination,
            })
            .await;

        assert!(matches!(
            result,
            Err(CommandError::Rejected { message_key, .. })
                if message_key == "errors.download.not_found"
        ));
        assert_eq!(drain(&mut events), ["DownloadRemoved", "QueueChanged"]);
    }

    #[tokio::test]
    async fn dispatcher_routes_registered_commands_to_use_cases() {
        let fixture = fixture(MemoryHttp::new(vec![b"hello".to_vec()]), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service.clone());

        dispatcher
            .dispatch(&enqueue("https://example.test/file.bin"))
            .await
            .expect("dispatch");

        fixture.service.wait_for_idle().await;
        let downloads = fixture.service.downloads();
        assert_eq!(downloads.len(), 1);
        assert_eq!(downloads[0].state, DownloadState::Completed);
    }

    #[tokio::test]
    async fn dispatcher_routes_video_retry_to_the_download_lookup() {
        let fixture = fixture(MemoryHttp::new(Vec::new()), 1);
        let dispatcher = Dispatcher::new(Arc::clone(&fixture.events));
        register_handlers(&dispatcher, fixture.service);
        let command = RetryVideoDownload {
            id: DownloadId::from_uuid(uuid::Uuid::from_u128(1)),
            resolution: Some(720),
            estimated_bytes: None,
        };

        let result = dispatcher.dispatch(&command).await;

        assert!(matches!(
            result,
            Err(CommandError::Rejected { message_key, .. })
                if message_key == "errors.download.not_found"
        ));
    }
}

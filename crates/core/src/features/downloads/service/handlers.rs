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
        |service, command: &EnqueueDownload| {
            Box::pin(async move {
                service.enqueue(command).await?;
                Ok(Vec::new())
            })
        },
    );
    dispatcher.register_typed(Arc::clone(&service), |service, command: &PauseDownload| {
        Box::pin(async move {
            service.pause(command.id)?;
            Ok(Vec::new())
        })
    });
    dispatcher.register_typed(Arc::clone(&service), |service, command: &ResumeDownload| {
        Box::pin(async move {
            service.resume(command.id)?;
            Ok(Vec::new())
        })
    });
    dispatcher.register_typed(Arc::clone(&service), |service, command: &CancelDownload| {
        Box::pin(async move {
            service.cancel(command.id, true)?;
            Ok(Vec::new())
        })
    });
    dispatcher.register_typed(Arc::clone(&service), |service, command: &RetryDownload| {
        Box::pin(async move {
            service.retry(command.id)?;
            Ok(Vec::new())
        })
    });
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RetryVideoDownload| {
            Box::pin(async move {
                service.retry_video(command)?;
                Ok(Vec::new())
            })
        },
    );
    dispatcher.register_typed(Arc::clone(&service), |service, command: &RemoveDownload| {
        Box::pin(async move {
            service.remove(command.id).await?;
            Ok(Vec::new())
        })
    });
    dispatcher.register_typed(
        Arc::clone(&service),
        |service, command: &RemoveDownloads| {
            Box::pin(async move {
                service.remove_selected(command).await?;
                Ok(Vec::new())
            })
        },
    );
    dispatcher.register_typed(service, |service, command: &SetDownloadBandwidthLimit| {
        Box::pin(async move {
            service.set_bandwidth_limit(command.id, command.limit)?;
            Ok(Vec::new())
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::CommandError;
    use crate::features::downloads::model::state::DownloadState;
    use crate::features::downloads::service::test_support::*;
    use crate::ids::DownloadId;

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

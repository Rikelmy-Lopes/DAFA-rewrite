//! Command handler registration for the downloads feature.

use std::sync::Arc;

use crate::dispatch::{
    BoxFuture, Command, CommandError, CommandHandler, CommandId, Dispatcher, Event,
};
use crate::features::downloads::commands::{
    CancelDownload, EnqueueDownload, PauseDownload, RemoveDownload, RemoveDownloads,
    ResumeDownload, RetryDownload, SetDownloadBandwidthLimit,
};
use crate::features::downloads::service::DownloadsService;

/// Registers every downloads command with the dispatcher.
pub fn register_handlers(dispatcher: &Dispatcher, service: DownloadsService) {
    let handler: Arc<dyn CommandHandler> = Arc::new(DownloadsHandlers { service });
    for id in [
        EnqueueDownload::ID,
        PauseDownload::ID,
        ResumeDownload::ID,
        CancelDownload::ID,
        RetryDownload::ID,
        RemoveDownload::ID,
        RemoveDownloads::ID,
        SetDownloadBandwidthLimit::ID,
    ] {
        dispatcher.register(id, Arc::clone(&handler));
    }
}

struct DownloadsHandlers {
    service: DownloadsService,
}

impl CommandHandler for DownloadsHandlers {
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
    ) -> BoxFuture<'a, Result<Vec<Arc<dyn Event>>, CommandError>> {
        Box::pin(async move {
            self.service.apply(command).await?;
            Ok(Vec::new())
        })
    }
}

/// Returns every downloads command identifier.
#[must_use]
pub fn command_ids() -> [CommandId; 8] {
    crate::features::downloads::commands::command_ids()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::downloads::model::state::DownloadState;
    use crate::features::downloads::service::test_support::*;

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
}

//! Browser use cases: validate captured links and forward them to downloads.

use std::sync::Arc;

use url::Url;

use crate::clock::Clock;
use crate::dispatch::{
    BoxFuture, Command, CommandError, CommandHandler, Dispatcher, Event, EventBus,
};
use crate::features::browser::commands::CaptureLink;
use crate::features::browser::events::{LinkCaptured, LinkRejected};
use crate::features::browser::model::CapturedLink;
use crate::features::browser::ports::{BrowserBridge, DownloadSink};
use crate::features::downloads::commands::EnqueueDownload;
use crate::features::downloads::error::DownloadError;
use crate::features::downloads::service::DownloadsService;

impl DownloadSink for DownloadsService {
    fn enqueue<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), DownloadError>> {
        Box::pin(async move {
            self.apply(&EnqueueDownload {
                url: url.to_owned(),
            })
            .await
            .map_err(|error| DownloadError::InvalidValue(error.to_string()))
        })
    }
}

/// Validates captured links and enqueues them as downloads.
pub struct BrowserService {
    sink: Arc<dyn DownloadSink>,
    events: Arc<EventBus>,
    bridge: Option<Arc<dyn BrowserBridge>>,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for BrowserService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BrowserService")
            .finish_non_exhaustive()
    }
}

impl BrowserService {
    /// Creates the service from its ports.
    #[must_use]
    pub fn new(
        sink: Arc<dyn DownloadSink>,
        events: Arc<EventBus>,
        bridge: Option<Arc<dyn BrowserBridge>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            sink,
            events,
            bridge,
            clock,
        }
    }

    /// Validates the captured link and enqueues exactly one download.
    ///
    /// # Errors
    ///
    /// Returns a typed [`CommandError`] and enqueues nothing when the URL is
    /// malformed, its scheme is not `http` or `https`, or the downloads feature
    /// rejects it.
    pub async fn capture(&self, command: &CaptureLink) -> Result<(), CommandError> {
        let parsed = match Url::parse(command.url.trim()) {
            Ok(parsed) => parsed,
            Err(error) => {
                return Err(self.reject(
                    &command.url,
                    "errors.browser.invalid_url",
                    error.to_string(),
                ));
            }
        };
        if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
            return Err(self.reject(
                &command.url,
                "errors.browser.unsupported_scheme",
                parsed.scheme().to_owned(),
            ));
        }
        if let Err(error) = self.sink.enqueue(command.url.trim()).await {
            return Err(self.reject(&command.url, error.message_key(), error.to_string()));
        }
        self.events.publish(Arc::new(LinkCaptured {
            url: command.url.clone(),
            title: command.title.clone(),
            captured_at: self.clock.now(),
        }));
        Ok(())
    }

    /// Drains the webview bridge and captures every message.
    ///
    /// Returns the number of links that were accepted.
    pub async fn drain_bridge(&self) -> usize {
        let Some(bridge) = &self.bridge else {
            return 0;
        };
        let messages: Vec<CapturedLink> = bridge.drain();
        let mut accepted = 0;
        for message in messages {
            let command = CaptureLink {
                url: message.url,
                title: message.title,
            };
            if self.capture(&command).await.is_ok() {
                accepted += 1;
            }
        }
        accepted
    }

    fn reject(&self, url: &str, message_key: &str, detail: String) -> CommandError {
        self.events.publish(Arc::new(LinkRejected {
            url: url.to_owned(),
            message_key: message_key.to_owned(),
        }));
        CommandError::rejected(message_key, detail)
    }
}

/// Registers the browser commands with the dispatcher.
pub fn register_handlers(dispatcher: &Dispatcher, service: Arc<BrowserService>) {
    let handler: Arc<dyn CommandHandler> = Arc::new(BrowserHandlers { service });
    dispatcher.register(CaptureLink::ID, handler);
}

struct BrowserHandlers {
    service: Arc<BrowserService>,
}

impl CommandHandler for BrowserHandlers {
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
    ) -> BoxFuture<'a, Result<Vec<Arc<dyn Event>>, CommandError>> {
        Box::pin(async move {
            if let Some(capture) = command.as_any().downcast_ref::<CaptureLink>() {
                self.service.capture(capture).await?;
                return Ok(Vec::new());
            }
            Err(CommandError::Unknown(command.id()))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use time::OffsetDateTime;

    use super::*;
    use crate::dispatch::EventSubscription;

    #[derive(Debug)]
    struct FixedClock(OffsetDateTime);

    impl Clock for FixedClock {
        fn now(&self) -> OffsetDateTime {
            self.0
        }
    }

    #[derive(Debug, Default)]
    struct RecordingSink {
        urls: Mutex<Vec<String>>,
    }

    impl DownloadSink for RecordingSink {
        fn enqueue<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<(), DownloadError>> {
            self.urls.lock().expect("lock").push(url.to_owned());
            Box::pin(async { Ok(()) })
        }
    }

    #[derive(Debug, Default)]
    struct FakeBridge {
        messages: Mutex<Vec<CapturedLink>>,
        drains: AtomicUsize,
    }

    impl BrowserBridge for FakeBridge {
        fn drain(&self) -> Vec<CapturedLink> {
            self.drains.fetch_add(1, Ordering::SeqCst);
            std::mem::take(&mut *self.messages.lock().expect("lock"))
        }
    }

    fn service(
        bridge: Option<Arc<FakeBridge>>,
    ) -> (BrowserService, Arc<RecordingSink>, Arc<EventBus>) {
        let sink = Arc::new(RecordingSink::default());
        let events = Arc::new(EventBus::new(16));
        let bridge: Option<Arc<dyn BrowserBridge>> =
            bridge.map(|bridge| bridge as Arc<dyn BrowserBridge>);
        let service = BrowserService::new(
            Arc::clone(&sink) as Arc<dyn DownloadSink>,
            Arc::clone(&events),
            bridge,
            Arc::new(FixedClock(
                OffsetDateTime::from_unix_timestamp(1_000).expect("time"),
            )),
        );
        (service, sink, events)
    }

    fn capture(url: &str) -> CaptureLink {
        CaptureLink {
            url: url.to_owned(),
            title: Some("Example".to_owned()),
        }
    }

    fn drain(subscription: &mut EventSubscription) -> Vec<String> {
        let mut names = Vec::new();
        while let Some(event) = subscription.try_recv() {
            names.push(event.name().to_owned());
        }
        names
    }

    #[tokio::test]
    async fn valid_link_emits_captured_and_enqueues_once() {
        let (service, sink, events) = service(None);
        let mut subscription = events.subscribe();

        service
            .capture(&capture("https://example.test/file.bin"))
            .await
            .expect("capture");

        assert_eq!(
            *sink.urls.lock().expect("lock"),
            vec!["https://example.test/file.bin".to_owned()]
        );
        assert_eq!(drain(&mut subscription), vec!["LinkCaptured".to_owned()]);
    }

    #[tokio::test]
    async fn captured_event_carries_the_injected_time() {
        let (service, _sink, events) = service(None);
        let mut subscription = events.subscribe();

        service
            .capture(&capture("https://example.test/file.bin"))
            .await
            .expect("capture");

        let event = subscription.try_recv().expect("event");
        let captured = event
            .as_any()
            .downcast_ref::<LinkCaptured>()
            .expect("captured event");
        assert_eq!(
            captured.captured_at,
            OffsetDateTime::from_unix_timestamp(1_000).expect("time")
        );
    }

    #[tokio::test]
    async fn unsupported_scheme_is_rejected_without_enqueueing() {
        let (service, sink, events) = service(None);
        let mut subscription = events.subscribe();

        let result = service
            .capture(&capture("ftp://example.test/file.bin"))
            .await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert!(sink.urls.lock().expect("lock").is_empty());
        assert_eq!(drain(&mut subscription), vec!["LinkRejected".to_owned()]);
    }

    #[tokio::test]
    async fn malformed_url_is_rejected_without_enqueueing() {
        let (service, sink, _events) = service(None);

        let result = service.capture(&capture("not a url")).await;

        assert!(matches!(result, Err(CommandError::Rejected { .. })));
        assert!(sink.urls.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn bridge_messages_are_drained_and_captured() {
        let bridge = Arc::new(FakeBridge::default());
        bridge
            .messages
            .lock()
            .expect("lock")
            .push(CapturedLink::new("https://example.test/one.bin", None));
        bridge
            .messages
            .lock()
            .expect("lock")
            .push(CapturedLink::new("file:///two.bin", None));
        let (service, sink, _events) = service(Some(Arc::clone(&bridge)));

        let accepted = service.drain_bridge().await;

        assert_eq!(accepted, 1);
        assert_eq!(
            *sink.urls.lock().expect("lock"),
            vec!["https://example.test/one.bin".to_owned()]
        );
        assert_eq!(bridge.drains.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn core_manifest_has_no_webview_or_gui_dependency() {
        let manifest = include_str!("../../../Cargo.toml");

        assert!(!manifest.contains("wry"));
        assert!(!manifest.contains("egui"));
    }
}

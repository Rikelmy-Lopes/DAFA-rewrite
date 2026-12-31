//! Command dispatch and event publication.
//!
//! Commands are values with a stable identifier. The [`Dispatcher`] routes a
//! command to exactly one registered handler and publishes its results.
//! The UI never executes a command inline.

pub mod event_bus;

use std::any::Any;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use thiserror::Error;

pub use event_bus::{EventBus, EventSubscription, ProgressCoalescer, SubscriptionError};

/// Stable identifier of a command type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommandId(&'static str);

impl CommandId {
    /// Creates an identifier from a dotted lowercase name.
    #[must_use]
    pub const fn new(name: &'static str) -> Self {
        Self(name)
    }

    /// Returns the dotted name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        self.0
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0)
    }
}

/// A user intent that the dispatcher routes to its owning feature.
pub trait Command: Send + Sync + fmt::Debug {
    /// Returns the stable identifier of this command type.
    fn id(&self) -> CommandId;

    /// Returns the command as [`Any`] so a handler can recover its concrete type.
    fn as_any(&self) -> &dyn Any;
}

/// A concrete command with an identifier available at registration time.
pub trait TypedCommand: Any + Send + Sync + fmt::Debug {
    /// Stable identifier used for registration and dispatch.
    const ID: CommandId;
}

impl<C: TypedCommand> Command for C {
    fn id(&self) -> CommandId {
        C::ID
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A result or state change published to subscribers.
pub trait Event: Send + Sync + fmt::Debug {
    /// Returns a stable event name used in logs and tests.
    fn name(&self) -> &'static str;

    /// Returns the event as [`Any`] so subscribers can inspect its payload.
    fn as_any(&self) -> &dyn Any;
}

/// Boxed future returned by asynchronous handlers.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Publishes committed command results through the dispatcher's event bus.
#[derive(Clone, Copy)]
pub struct CommandEvents<'a> {
    bus: &'a EventBus,
}

impl CommandEvents<'_> {
    /// Publishes a result before dependent work can emit its own notifications.
    pub fn publish(&self, event: impl Event + 'static) {
        self.bus.publish(Arc::new(event));
    }
}

/// Handles one or more command types registered with a [`Dispatcher`].
pub trait CommandHandler: Send + Sync {
    /// Executes the command, publishing results as they commit.
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
        events: CommandEvents<'a>,
    ) -> BoxFuture<'a, Result<(), CommandError>>;
}

struct TypedHandler<C, S, F> {
    state: Arc<S>,
    handle: F,
    command: PhantomData<C>,
}

impl<C, S, F> CommandHandler for TypedHandler<C, S, F>
where
    C: TypedCommand,
    S: Send + Sync,
    F: for<'a> Fn(&'a S, &'a C, CommandEvents<'a>) -> BoxFuture<'a, Result<(), CommandError>>
        + Send
        + Sync,
{
    fn handle<'a>(
        &'a self,
        command: &'a dyn Command,
        events: CommandEvents<'a>,
    ) -> BoxFuture<'a, Result<(), CommandError>> {
        match command.as_any().downcast_ref::<C>() {
            Some(command) => (self.handle)(&self.state, command, events),
            None => Box::pin(async { Err(CommandError::Unknown(C::ID)) }),
        }
    }
}

/// Failure while dispatching or executing a command.
#[derive(Debug, Error)]
pub enum CommandError {
    /// No handler is registered for the command identifier.
    #[error("unknown command: {0}")]
    Unknown(CommandId),
    /// The command was rejected before any state change.
    #[error("command rejected ({message_key}): {detail}")]
    Rejected {
        /// Catalog key that describes the rejection.
        message_key: String,
        /// Developer-facing detail, never shown to the user.
        detail: String,
    },
    /// The handler failed after it was invoked.
    #[error("command handler failed ({message_key}): {detail}")]
    Handler {
        /// Catalog key that describes the failure.
        message_key: String,
        /// Developer-facing detail, never shown to the user.
        detail: String,
    },
}

impl CommandError {
    /// Returns the catalog key for this failure.
    #[must_use]
    pub fn message_key(&self) -> &str {
        match self {
            Self::Unknown(_) => "errors.dispatch.unknown_command",
            Self::Rejected { message_key, .. } | Self::Handler { message_key, .. } => message_key,
        }
    }

    /// Builds a rejection carrying a catalog key.
    #[must_use]
    pub fn rejected(message_key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Rejected {
            message_key: message_key.into(),
            detail: detail.into(),
        }
    }

    /// Builds a handler failure carrying a catalog key.
    #[must_use]
    pub fn handler(message_key: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::Handler {
            message_key: message_key.into(),
            detail: detail.into(),
        }
    }
}

/// Routes commands to registered handlers and publishes their results.
#[derive(Clone)]
pub struct Dispatcher {
    handlers: Arc<Mutex<HashMap<CommandId, Arc<dyn CommandHandler>>>>,
    events: Arc<EventBus>,
}

impl Dispatcher {
    /// Creates an empty dispatcher that publishes to the given bus.
    #[must_use]
    pub fn new(events: Arc<EventBus>) -> Self {
        Self {
            handlers: Arc::new(Mutex::new(HashMap::new())),
            events,
        }
    }

    /// Registers a handler for a command identifier.
    pub fn register(&self, id: CommandId, handler: Arc<dyn CommandHandler>) {
        let Ok(mut handlers) = self.handlers.lock() else {
            tracing::error!("dispatcher handler registry lock poisoned");
            return;
        };
        handlers.insert(id, handler);
    }

    /// Registers a concrete command handler using the command type's stable identifier.
    pub fn register_typed<C, S>(
        &self,
        state: Arc<S>,
        handle: impl for<'a> Fn(&'a S, &'a C, CommandEvents<'a>) -> BoxFuture<'a, Result<(), CommandError>>
            + Send
            + Sync
            + 'static,
    ) where
        C: TypedCommand,
        S: Send + Sync + 'static,
    {
        self.register(
            C::ID,
            Arc::new(TypedHandler {
                state,
                handle,
                command: PhantomData,
            }),
        );
    }

    /// Dispatches a command to its handler with a publisher for committed results.
    ///
    /// # Errors
    ///
    /// Returns [`CommandError::Unknown`] when no handler is registered, or the
    /// handler error unchanged. Results committed before a later failure are published.
    pub async fn dispatch(&self, command: &dyn Command) -> Result<(), CommandError> {
        let id = command.id();
        let handler = {
            let Ok(handlers) = self.handlers.lock() else {
                tracing::error!(command = %id, "dispatcher handler registry lock poisoned");
                return Err(CommandError::handler(
                    "errors.dispatch.handler",
                    "handler registry lock poisoned",
                ));
            };
            handlers.get(&id).cloned()
        };
        let Some(handler) = handler else {
            tracing::warn!(command = %id, "no handler is registered for the command");
            return Err(CommandError::Unknown(id));
        };
        handler
            .handle(command, CommandEvents { bus: &self.events })
            .await
    }

    /// Returns the shared event bus.
    #[must_use]
    pub fn events(&self) -> Arc<EventBus> {
        Arc::clone(&self.events)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn unknown_command_maps_to_its_catalog_key() {
        let error = CommandError::Unknown(CommandId::new("test.unknown"));

        assert_eq!(error.message_key(), "errors.dispatch.unknown_command");
    }

    #[test]
    fn command_failures_use_their_carried_catalog_keys() {
        let rejection = CommandError::rejected("errors.browser.invalid_url", "detail");
        let failure = CommandError::handler("errors.dispatch.handler", "detail");

        assert_eq!(rejection.message_key(), "errors.browser.invalid_url");
        assert_eq!(failure.message_key(), "errors.dispatch.handler");
    }

    #[derive(Debug)]
    struct Ping;

    impl TypedCommand for Ping {
        const ID: CommandId = CommandId::new("test.ping");
    }

    #[derive(Debug)]
    struct NotPing;

    impl Command for NotPing {
        fn id(&self) -> CommandId {
            Ping::ID
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[derive(Debug)]
    struct Pong;

    impl Event for Pong {
        fn name(&self) -> &'static str {
            "Pong"
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    struct PingHandler;

    impl CommandHandler for PingHandler {
        fn handle<'a>(
            &'a self,
            _command: &'a dyn Command,
            _events: CommandEvents<'a>,
        ) -> BoxFuture<'a, Result<(), CommandError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct CountingHandler {
        calls: Arc<AtomicUsize>,
        fail: bool,
    }

    impl CommandHandler for CountingHandler {
        fn handle<'a>(
            &'a self,
            _command: &'a dyn Command,
            events: CommandEvents<'a>,
        ) -> BoxFuture<'a, Result<(), CommandError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.fail {
                    return Err(CommandError::handler("errors.dispatch.handler", "boom"));
                }
                events.publish(Pong);
                Ok(())
            })
        }
    }

    #[test]
    fn command_id_is_stable_and_prints_dotted_name() {
        assert_eq!(Ping.id(), CommandId::new("test.ping"));
        assert_eq!(Ping.id().to_string(), "test.ping");
    }

    #[tokio::test]
    async fn registered_command_routes_to_handler_and_publishes_events() {
        let bus = Arc::new(EventBus::new(16));
        let mut subscription = bus.subscribe();
        let dispatcher = Dispatcher::new(Arc::clone(&bus));
        let calls = Arc::new(AtomicUsize::new(0));
        dispatcher.register_typed(
            Arc::new(CountingHandler {
                calls: Arc::clone(&calls),
                fail: false,
            }),
            |handler, command: &Ping, events| handler.handle(command, events),
        );

        dispatcher.dispatch(&Ping).await.expect("dispatch succeeds");

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let event = subscription.recv().await.expect("event arrives");
        assert_eq!(event.name(), "Pong");
    }

    #[tokio::test]
    async fn typed_handler_rejects_a_different_type_with_the_same_id() {
        let bus = Arc::new(EventBus::new(4));
        let mut subscription = bus.subscribe();
        let dispatcher = Dispatcher::new(bus);
        let calls = Arc::new(AtomicUsize::new(0));
        dispatcher.register_typed(
            Arc::new(CountingHandler {
                calls: Arc::clone(&calls),
                fail: false,
            }),
            |handler, command: &Ping, events| handler.handle(command, events),
        );

        let result = dispatcher.dispatch(&NotPing).await;

        assert!(matches!(result, Err(CommandError::Unknown(id)) if id == Ping::ID));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(subscription.try_recv().is_none());
    }

    #[tokio::test]
    async fn unknown_command_returns_unknown_error() {
        let dispatcher = Dispatcher::new(Arc::new(EventBus::new(4)));

        let result = dispatcher.dispatch(&Ping).await;

        assert!(matches!(result, Err(CommandError::Unknown(id)) if id == Ping.id()));
    }

    #[tokio::test]
    async fn handler_error_is_returned_and_no_event_is_published() {
        let bus = Arc::new(EventBus::new(4));
        let mut subscription = bus.subscribe();
        let dispatcher = Dispatcher::new(Arc::clone(&bus));
        let calls = Arc::new(AtomicUsize::new(0));
        dispatcher.register(Ping.id(), Arc::new(CountingHandler { calls, fail: true }));

        let result = dispatcher.dispatch(&Ping).await;

        assert!(matches!(result, Err(CommandError::Handler { .. })));
        assert!(subscription.try_recv().is_none());
    }

    #[test]
    fn command_error_display_keeps_the_developer_detail() {
        let error = CommandError::handler("errors.config.write", "disk full");

        assert_eq!(
            error.to_string(),
            "command handler failed (errors.config.write): disk full"
        );
    }

    #[test]
    fn registering_one_handler_replaces_previous_handler_for_same_id() {
        let dispatcher = Dispatcher::new(Arc::new(EventBus::new(4)));
        dispatcher.register(Ping.id(), Arc::new(PingHandler));
        dispatcher.register(Ping.id(), Arc::new(PingHandler));

        let count = dispatcher.handlers.lock().expect("lock").len();

        assert_eq!(count, 1);
    }
}

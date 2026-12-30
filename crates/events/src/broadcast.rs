//! `laravel::broadcast`, which the `laravel-rust` package documents.

mod anonymous;
mod fake;
#[doc(hidden)]
pub mod reverb;

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::fmt;
use std::panic::Location;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
#[cfg(feature = "inertia")]
use serde_json::Value;

use crate::Result;
use crate::config::broadcasting::ConnectionConfig;
use crate::context::{Context, Internals};
use crate::queue::{Attempt, Job, JobOptions, Placement, delivery};

pub use anonymous::{PendingChannel, PendingSend, presence, private, public};
#[doc(hidden)]
pub use fake::Fakes;
pub use fake::{BroadcastFake, Broadcasted, fake};
#[doc(inline)]
pub use laravel_http::broadcast::*;
/// Dispatch a broadcast event with options, such as leaving out the browser that sent the
/// request.
///
/// Await the returned [`PendingBroadcast`] to dispatch the event the way
/// [`event::dispatch`](crate::event::dispatch) does, including its listeners. Dropping the
/// `PendingBroadcast` without awaiting it dispatches nothing.
///
/// ```no_run
/// use laravel::{broadcast, event::Event};
///
/// #[derive(Event)]
/// #[event(broadcast(private = "orders.{order_id}"))]
/// struct OrderShipped {
///     pub order_id: u64,
/// }
///
/// # async fn example() -> laravel::Result<()> {
/// broadcast::event(OrderShipped { order_id: 42 }).to_others().await?;
/// # Ok(()) }
/// ```
///
/// # Panics
///
/// Awaiting the returned `PendingBroadcast` panics outside an application context.
#[track_caller]
pub fn event<E: Broadcast>(event: E) -> PendingBroadcast<E> {
    PendingBroadcast {
        event,
        exclude: Exclude::None,
        options: Options::default(),
        caller: Location::caller(),
    }
}

/// A broadcast event's pending dispatch, which [`event`] returns.
///
/// Set its options, then await it to dispatch the event. Awaiting fails when a socket ID to
/// leave out is malformed, and otherwise fails in the same cases as the event's dispatch.
#[must_use = "a broadcast event is dispatched only when awaited"]
pub struct PendingBroadcast<E> {
    event: E,
    exclude: Exclude,
    options: Options,
    caller: &'static Location<'static>,
}

impl<E> fmt::Debug for PendingBroadcast<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingBroadcast")
            .field("event", &std::any::type_name::<E>())
            .field("exclude", &self.exclude)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<E: Broadcast> PendingBroadcast<E> {
    /// Leave out the browser tab that sent the current request.
    ///
    /// The request's `X-Socket-ID` header names the tab. The user's other tabs still receive the
    /// broadcast. When the request has no such header, no socket is left out. A malformed header
    /// fails the dispatch with a `400` response.
    pub fn to_others(mut self) -> Self {
        self.exclude = Exclude::Others;
        self
    }

    /// Leave out one socket by its ID, such as `123.456`.
    ///
    /// Unlike [`to_others`](Self::to_others), this method also works outside a request. An ID that
    /// doesn't have the form `digits.digits` fails the dispatch.
    pub fn except_socket(mut self, socket: impl Into<String>) -> Self {
        self.exclude = Exclude::Socket(socket.into());
        self
    }

    /// Publish through this broadcast connection instead of the default one.
    ///
    /// To choose the queue connection for the delivery job, use
    /// [`on_connection`](Self::on_connection).
    pub fn via(mut self, connection: impl Into<String>) -> Self {
        self.options.connection = Some(connection.into());
        self
    }

    /// Push the delivery job to this queue connection.
    ///
    /// Defaults to `config.broadcasting.queue_connection`, or to the default queue connection when
    /// that isn't set.
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.options.placement.connection = Some(connection.into());
        self
    }

    /// Push the delivery job to this queue.
    ///
    /// Defaults to `config.broadcasting.queue`, or to the connection's default queue when that
    /// isn't set.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.options.placement.queue = Some(queue.into());
        self
    }
}

impl<E> PendingBroadcast<E> {
    /// The event and the options to dispatch it with, once the socket to leave out is known.
    pub(crate) fn into_dispatch(mut self) -> Result<(E, Options)> {
        let context = Context::expect_for("laravel::broadcast::event()", self.caller);
        self.options.socket = self.exclude.resolve(&context)?;

        Ok((self.event, self.options))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Options {
    connection: Option<String>,
    socket: Option<String>,
    placement: Placement,
}

/// The connection a broadcast leaves out.
#[derive(Debug)]
enum Exclude {
    None,
    /// The current request's `X-Socket-ID` connection.
    Others,
    Socket(String),
}

impl Exclude {
    /// The checked socket ID to leave out, reading the request's header for [`Exclude::Others`].
    fn resolve(self, context: &Context) -> Result<Option<String>> {
        let socket = match self {
            Self::None => None,
            Self::Others => context
                .request()
                .and_then(|request| request.broadcast_socket())
                .map(str::to_owned),
            Self::Socket(socket) => Some(socket),
        };
        if let Some(socket) = &socket {
            validate_socket(socket)?;
        }

        Ok(socket)
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Message {
    pub(crate) name: String,
    pub(crate) channels: Vec<String>,
    pub(crate) data: String,
    pub(crate) socket: Option<String>,
}

impl Message {
    /// A message with a checked event name and an object payload, before a socket is excluded.
    ///
    /// # Errors
    ///
    /// Fails when the event name is invalid or `payload` doesn't serialize to a JSON object.
    pub fn new(name: String, channels: Vec<String>, payload: impl Serialize) -> Result<Self> {
        if name.is_empty() || name.len() > 200 || name.starts_with("pusher:") || name.chars().any(char::is_control) {
            return Err(crate::error::fail(format!(
                "the broadcast event name `{}` must contain 1 to 200 bytes, no control characters, and can't start with `pusher:`",
                name.escape_debug()
            )));
        }
        let payload = serde_json::to_value(payload)?;
        if !payload.is_object() {
            return Err(crate::error::fail(format!(
                "a broadcast payload must be a JSON object, not `{payload}`"
            )));
        }

        Ok(Self {
            name,
            channels,
            data: serde_json::to_string(&payload)?,
            socket: None,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Delivery {
    connection: String,
    message: Message,
}

crate::queue::__queueable::serde_queueable!(Delivery);

impl Job for Delivery {
    const NAME: &'static str = "laravel.broadcast.deliver.v1";

    fn options() -> JobOptions {
        JobOptions::new()
            .tries(3)
            .backoff([Duration::from_secs(1), Duration::from_secs(5)])
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let config = crate::config();
        let connection = crate::broadcast::connection(&config.broadcasting, &self.connection)
            .map_err(|error| crate::error::fail(error))?;

        delivery::settle(attempt, publish(connection, &self.message).await)
    }
}

inventory::submit! { crate::queue::__Registration::new::<Delivery>() }

async fn publish(connection: &ConnectionConfig, message: &Message) -> Result<()> {
    match connection {
        ConnectionConfig::Reverb(settings) => reverb::publish(settings, message).await,
        ConnectionConfig::Log => {
            tracing::info!(
                event = %message.name,
                channels = %message.channels.join(", "),
                payload = %message.data,
                socket_id = message.socket.as_deref(),
                "Broadcasting event"
            );
            Ok(())
        }
        ConnectionConfig::Discard => Ok(()),
        _ => unreachable!("every broadcast connection the configuration defines is handled above"),
    }
}

/// Validate the broadcasting configuration.
///
/// # Errors
///
/// Returns an error when the default connection isn't defined or its settings are invalid.
pub fn validate(config: &crate::config::Config) -> std::result::Result<(), String> {
    crate::broadcast::connection(&config.broadcasting, &config.broadcasting.default)?;
    if let Some(connection) = &config.broadcasting.queue_connection
        && !config.queue.connections.contains_key(connection)
    {
        return Err(format!("broadcast queue connection `{connection}` isn't configured"));
    }

    Ok(())
}

#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    type_id: fn() -> TypeId,
    prepare: fn(&(dyn Any + Send + Sync)) -> Result<Option<Message>>,
    now: bool,
}

impl __Registration {
    pub const fn new<E: Broadcast>(now: bool) -> Self {
        Self {
            type_id: TypeId::of::<E>,
            prepare: prepare::<E>,
            now,
        }
    }
}

inventory::collect!(__Registration);

fn prepare<E: Broadcast>(event: &(dyn Any + Send + Sync)) -> Result<Option<Message>> {
    let event = event
        .downcast_ref::<E>()
        .expect("broadcast descriptor matches its event type");
    if !event.broadcast_when() {
        return Ok(None);
    }
    let channels = event.broadcast_on()?;
    if channels.is_empty() {
        return Ok(None);
    }
    let channels = channels.iter().map(crate::broadcast::wire_name).collect();

    let payload = event.broadcast_with()?;
    #[cfg(feature = "inertia")]
    let payload = match event.broadcast_props()? {
        Value::Object(props) if props.is_empty() => payload,
        props => ::inertia::broadcast_props(payload, props)?,
    };

    Message::new(event.broadcast_as().to_owned(), channels, payload).map(Some)
}

fn registration(id: TypeId) -> Option<&'static __Registration> {
    static REGISTRY: LazyLock<HashMap<TypeId, &'static __Registration>> = LazyLock::new(|| {
        inventory::iter::<__Registration>
            .into_iter()
            .map(|entry| ((entry.type_id)(), entry))
            .collect()
    });

    REGISTRY.get(&id).copied()
}

pub(crate) async fn dispatch(
    id: TypeId,
    name: &'static str,
    event: &(dyn Any + Send + Sync),
    options: Options,
) -> Result<()> {
    let Some(registration) = registration(id) else {
        return Ok(());
    };
    let Some(message) = (registration.prepare)(event)? else {
        return Ok(());
    };

    deliver(message, options, registration.now, Some((id, name))).await
}

// Erased so broadcasting's HTTP and Redis client types stay out of every dispatching future's type...
fn deliver(
    mut message: Message,
    options: Options,
    now: bool,
    event: Option<(TypeId, &'static str)>,
) -> BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        message.socket = options.socket;
        let context = Context::expect("broadcast dispatch");
        let config = &context.config().broadcasting;
        let name = options.connection.unwrap_or_else(|| config.default.clone());
        let connection = crate::broadcast::connection(config, &name).map_err(|error| crate::error::fail(error))?;
        let queue = if now {
            None
        } else {
            Some(options.placement.resolve(
                context.services(),
                config.queue_connection.as_deref(),
                config.queue.as_deref(),
            )?)
        };

        if let Some(recording) = context.part::<crate::broadcast::Fakes>().active() {
            let broadcast = Broadcasted {
                name: message.name,
                channels: message.channels,
                payload: serde_json::from_str(&message.data)?,
                socket: message.socket,
                connection: name,
                queued: queue.is_some(),
            };
            let record = move || async move {
                recording.record(event.map(|(event_type, _)| event_type), broadcast);
                Ok(())
            };
            if queue.is_some() {
                return crate::queue::after_commit(record).await;
            }
            return record().await;
        }

        let Some((queue_connection, queue)) = queue else {
            return publish(connection, &message).await;
        };

        // An anonymous broadcast has no event type, so its job shows the broadcast's name...
        let display_name = event.map_or_else(|| message.name.clone(), |(_, event_name)| event_name.to_owned());
        let job = Delivery {
            connection: name,
            message,
        };
        delivery::dispatch(job, Some(&display_name), queue_connection, queue, None, None).await
    })
}

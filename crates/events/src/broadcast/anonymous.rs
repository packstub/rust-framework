use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::panic::Location;

use futures_util::future::BoxFuture;
use serde::Serialize;

use super::{Channel, Exclude, Message, Options, deliver};
use crate::Result;
use crate::context::{Context, Internals};

/// Choose a public channel to send a message that isn't an event, such as an export's progress.
///
/// An invalid channel name fails the send when the send is awaited.
#[track_caller]
pub fn public(name: impl Into<String>) -> PendingChannel {
    PendingChannel::new(Channel::public(name))
}

/// Choose a private channel to send a message that isn't an event.
///
/// Name the channel without the `private-` prefix. An invalid channel name fails the send when
/// the send is awaited.
///
/// ```no_run
/// use laravel::broadcast;
/// use serde_json::json;
///
/// # async fn example() -> laravel::Result<()> {
/// broadcast::private("exports.42")
///     .send("export.progress", json!({"percent": 75}))
///     .to_others()
///     .await?;
/// # Ok(()) }
/// ```
#[track_caller]
pub fn private(name: impl Into<String>) -> PendingChannel {
    PendingChannel::new(Channel::private(name))
}

/// Choose a presence channel to send a message that isn't an event.
///
/// Name the channel without the `presence-` prefix. An invalid channel name fails the send when
/// the send is awaited.
#[track_caller]
pub fn presence(name: impl Into<String>) -> PendingChannel {
    PendingChannel::new(Channel::presence(name))
}

/// A channel to send a message on, which [`public`], [`private`], and [`presence`] return.
///
/// Call [`send`](Self::send) or [`send_now`](Self::send_now), then set options on the returned
/// [`PendingSend`] and await it.
#[derive(Debug)]
#[must_use = "a channel broadcast is sent only when send or send_now is awaited"]
pub struct PendingChannel {
    channel: Result<Channel>,
    caller: &'static Location<'static>,
}

impl PendingChannel {
    #[track_caller]
    fn new(channel: Result<Channel>) -> Self {
        Self {
            channel,
            caller: Location::caller(),
        }
    }

    /// Send a message through a queued delivery job, the same way broadcast events are sent.
    ///
    /// Subscribers listen for `name` and receive `payload`, which must serialize to a JSON object.
    /// The payload is serialized when the send is awaited.
    ///
    /// # Errors
    ///
    /// Awaiting the send fails when the channel name, the event name, or a socket to leave out is
    /// invalid, when the payload isn't a JSON object, when the broadcast connection isn't
    /// configured, or when the job can't be queued.
    ///
    /// # Panics
    ///
    /// Awaiting the send panics outside an application context.
    pub fn send<'a, P: Serialize + Send + 'a>(self, name: impl Into<String>, payload: P) -> PendingSend<'a, P> {
        PendingSend {
            channel: self.channel,
            caller: self.caller,
            name: name.into(),
            payload,
            now: false,
            exclude: Exclude::None,
            options: Options::default(),
            lifetime: PhantomData,
        }
    }

    /// Publish a message immediately, without a queued delivery job.
    ///
    /// This method works like [`send`](Self::send), except that it skips the queue. Inside a
    /// database transaction, it publishes the message without waiting for the commit.
    ///
    /// # Errors
    ///
    /// Awaiting the send fails in the same cases as [`send`](Self::send), and also when publishing
    /// fails, such as when Reverb is unreachable.
    ///
    /// # Panics
    ///
    /// Awaiting the send panics outside an application context.
    pub fn send_now<'a, P: Serialize + Send + 'a>(self, name: impl Into<String>, payload: P) -> PendingSend<'a, P> {
        PendingSend {
            now: true,
            ..self.send(name, payload)
        }
    }
}

/// A message on its way to a channel, which [`PendingChannel::send`] and
/// [`PendingChannel::send_now`] return.
///
/// Set its options, then await it to send the message. The message isn't an event, so no
/// listener runs. A [broadcast fake](super::fake) records the message, and
/// [`broadcast_named`](super::BroadcastFake::broadcast_named) finds it by name. Dropping the
/// `PendingSend` without awaiting it sends nothing.
#[must_use = "a broadcast is sent only when awaited"]
pub struct PendingSend<'a, P> {
    channel: Result<Channel>,
    caller: &'static Location<'static>,
    name: String,
    payload: P,
    now: bool,
    exclude: Exclude,
    options: Options,
    lifetime: PhantomData<&'a ()>,
}

impl<P> fmt::Debug for PendingSend<'_, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSend")
            .field("channel", &self.channel)
            .field("name", &self.name)
            .field("now", &self.now)
            .field("exclude", &self.exclude)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl<P> PendingSend<'_, P> {
    /// Leave out the browser tab that sent the current request.
    ///
    /// The request's `X-Socket-ID` header names the tab. When the request has no such header, no
    /// socket is left out. A malformed header fails the send. This method replaces an earlier
    /// [`except_socket`](Self::except_socket) call.
    pub fn to_others(mut self) -> Self {
        self.exclude = Exclude::Others;
        self
    }

    /// Leave out one socket by its ID, such as `123.456`.
    ///
    /// Unlike [`to_others`](Self::to_others), this method also works outside a request. An ID that
    /// doesn't have the form `digits.digits` fails the send. This method replaces an earlier
    /// `to_others` call.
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

    /// Push the delivery job to this queue connection. Has no effect on `send_now`.
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.options.placement.connection = Some(connection.into());
        self
    }

    /// Push the delivery job to this queue. Has no effect on `send_now`.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.options.placement.queue = Some(queue.into());
        self
    }
}

impl<'a, P: Serialize + Send + 'a> IntoFuture for PendingSend<'a, P> {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(mut self) -> Self::IntoFuture {
        Box::pin(async move {
            let context = Context::expect_for("laravel::broadcast::send()", self.caller);
            let channel = self.channel?;
            self.options.socket = self.exclude.resolve(&context)?;
            let message = Message::new(self.name, vec![crate::broadcast::wire_name(&channel)], self.payload)?;
            deliver(message, self.options, self.now, None).await
        })
    }
}

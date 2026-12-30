use std::future::IntoFuture;
use std::panic::Location;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};

use super::fake::{Delivery, Fakes, QueuedSms};
use super::{Message, PhoneNumber, SentSms, Sms};
use crate::Result;
use crate::config::sms::SenderConfig;
use crate::context::{Context, Internals};
use crate::queue::{Attempt, Job, JobOptions, Placement, delivery};
use crate::time::Moment;
use crate::time::MomentInternals as _;

/// The recipient and sender of a text message that is waiting for its message.
///
/// Start one with [`sms::to`](super::to).
#[must_use = "a text message is sent only by `send` or `queue`"]
#[derive(Debug)]
pub struct PendingSms {
    to: PhoneNumber,
    sender: Option<String>,
}

impl PendingSms {
    pub(super) const fn new(to: PhoneNumber) -> Self {
        Self { to, sender: None }
    }

    /// Send through the named sender instead of the default sender.
    ///
    /// If no sender has this name, the send fails.
    ///
    /// ```no_run
    /// use laravel::sms;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// sms::to("+15555550123").sender("alerts").send("The deploy finished.").await?;
    /// # Ok(()) }
    /// ```
    pub fn sender(mut self, name: impl Into<String>) -> Self {
        self.sender = Some(name.into());
        self
    }

    /// Send the message now and wait for the provider to accept it.
    ///
    /// ```no_run
    /// use laravel::sms;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let sent = sms::to("+15555550123").send("Your sign-in code is 913642").await?;
    /// let provider_id = sent.id();
    /// # Ok(()) }
    /// ```
    ///
    /// Awaiting the returned [`PendingSend`] checks the message, calls the sender, and returns
    /// the provider's [`SentSms`]. The send doesn't wait for a database transaction to commit. If
    /// you drop the `PendingSend` without awaiting it, nothing is sent.
    ///
    /// # Errors
    ///
    /// Awaiting fails when the number or the message is invalid, the sender isn't defined, or the
    /// provider fails or refuses the message.
    ///
    /// # Panics
    ///
    /// Awaiting panics outside an application context.
    #[track_caller]
    pub fn send(self, message: impl Into<Message>) -> PendingSend {
        PendingSend {
            sms: self,
            message: message.into(),
            caller: Location::caller(),
        }
    }

    /// Queue the message for a worker to send, with retries when the provider fails.
    ///
    /// ```no_run
    /// use laravel::sms;
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// sms::to("+15555550123")
    ///     .queue("Your order shipped.")
    ///     .delay(5.minutes())
    ///     .on_queue("sms")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Awaiting the returned [`PendingQueue`] checks the message and dispatches a delivery job
    /// that holds it, encrypted with the application key. A worker decrypts the message with the
    /// current key or a previous key. Like other jobs, the delivery job waits for the current
    /// database transaction to commit.
    ///
    /// The job makes up to three attempts. The second attempt runs ten seconds after the first,
    /// and the third runs a minute after the second. Every attempt sends the same idempotency
    /// key. If Telnyx rejects the message with a `4xx` status, the job fails without another
    /// attempt. The exceptions are `408`, `429`, and a `409` that says a request with the same
    /// idempotency key is still running.
    ///
    /// # Errors
    ///
    /// Awaiting fails when the number or the message is invalid, the sender or queue connection
    /// isn't defined, the application has no key, or the job can't be dispatched.
    ///
    /// # Panics
    ///
    /// Awaiting panics outside an application context.
    #[track_caller]
    pub fn queue(self, message: impl Into<Message>) -> PendingQueue {
        PendingQueue {
            sms: self,
            message: message.into(),
            placement: Placement::default(),
            caller: Location::caller(),
        }
    }
}

/// A text message that is sent when you await it.
///
/// [`PendingSms::send`] returns it and describes what awaiting it does.
#[must_use = "a text message is sent only when awaited"]
#[derive(Debug)]
pub struct PendingSend {
    sms: PendingSms,
    message: Message,
    caller: &'static Location<'static>,
}

impl IntoFuture for PendingSend {
    type Output = Result<SentSms>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let context = Context::expect_for("laravel::sms::send()", self.caller);

            self.sms.render(&context, self.message)?.send(&context).await
        })
    }
}

/// A text message that is queued when you await it.
///
/// [`PendingSms::queue`] returns it and describes the delivery job. Before you await it, you may
/// choose the queue connection, the queue, and a delay.
#[must_use = "a text message is queued only when awaited"]
#[derive(Debug)]
pub struct PendingQueue {
    sms: PendingSms,
    message: Message,
    placement: Placement,
    caller: &'static Location<'static>,
}

impl PendingQueue {
    /// Dispatch the delivery job to this queue connection instead of `SMS_QUEUE_CONNECTION`.
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.placement.connection = Some(connection.into());
        self
    }

    /// Dispatch the delivery job to this queue instead of `SMS_QUEUE`.
    pub fn on_queue(mut self, queue: impl Into<String>) -> Self {
        self.placement.queue = Some(queue.into());
        self
    }

    /// Delay the send by a span, such as `5.minutes()`, or until a timestamp.
    pub fn delay(mut self, delay: impl Into<Moment>) -> Self {
        self.placement.delay = Some(delay.into());
        self
    }
}

impl IntoFuture for PendingQueue {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let context = Context::expect_for("laravel::sms::queue()", self.caller);

            self.sms
                .render(&context, self.message)?
                .queue(&context, &self.placement, None)
                .await
        })
    }
}

impl PendingSms {
    /// Check the message for this recipient and sender.
    pub(crate) fn render(self, context: &Context, message: Message) -> Result<Rendered> {
        let config = &context.config().sms;
        let sender_name = self.sender.unwrap_or_else(|| config.default.clone());
        let sender_from = match sender(config, &sender_name)? {
            SenderConfig::Telnyx(telnyx) => telnyx.from.as_deref(),
            SenderConfig::Log => None,
            _ => unreachable!("every SMS sender the configuration defines is handled above"),
        };

        Ok(Rendered {
            sms: message.render(&self.to, sender_from.or(config.from.as_deref()))?,
            sender: sender_name,
        })
    }
}

/// A checked text message and the name of the sender that sends it.
#[derive(Debug)]
pub struct Rendered {
    sender: String,
    pub(crate) sms: Sms,
}

impl Rendered {
    /// Send the message through its sender now, or record it in the active fake.
    pub(crate) async fn send(self, context: &Context) -> Result<SentSms> {
        if let Some(recording) = context.part::<Fakes>().active() {
            recording.record(self.sender, Delivery::Sent(self.sms));
            return Ok(SentSms::default());
        }
        let sender = sender(&context.config().sms, &self.sender)?;

        super::deliver(&self.sender, sender, &self.sms).await
    }

    /// Dispatch a delivery job for the message, shown as `display_name` when it has one, such as
    /// the notification it sends, or record it in the active fake once the current transaction
    /// commits.
    pub(crate) async fn queue(
        self,
        context: &Context,
        placement: &Placement,
        display_name: Option<&'static str>,
    ) -> Result<()> {
        let (connection, queue) = queue_placement(context, placement)?;

        if let Some(recording) = context.part::<Fakes>().active() {
            let delay = placement.delay.map_or(Duration::ZERO, |delay| delay.remaining());
            let record = move || async move {
                let queued = QueuedSms::new(self.sms, connection, queue, delay);
                recording.record(self.sender, Delivery::Queued(queued));
                Ok(())
            };
            return crate::queue::after_commit(record).await;
        }

        let job = Deliver {
            sender: self.sender,
            sms: self.sms.encrypt()?,
        };
        delivery::dispatch(job, display_name, connection, queue, placement.delay, None).await
    }
}

/// The connection and queue, after `SMS_QUEUE_CONNECTION`, `SMS_QUEUE`, and the queue defaults
/// apply.
pub(crate) fn queue_placement(context: &Context, placement: &Placement) -> Result<(String, String)> {
    let config = &context.config().sms;

    placement.resolve(
        context.services(),
        config.queue_connection.as_deref(),
        config.queue.as_deref(),
    )
}

/// The queued job that sends an encrypted text message through a named sender.
#[derive(Debug, Serialize, Deserialize)]
pub struct Deliver {
    pub sender: String,
    pub sms: String,
}

crate::queue::__queueable::serde_queueable!(Deliver);

impl Job for Deliver {
    const NAME: &'static str = "laravel.sms.deliver.v1";

    fn options() -> JobOptions {
        delivery::options()
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let sms = Sms::decrypt(&self.sms)?;
        let config = crate::config();
        let sender = sender(&config.sms, &self.sender)?;

        delivery::settle(attempt, super::deliver(&self.sender, sender, &sms).await)
    }
}

inventory::submit! { crate::queue::__Registration::new::<Deliver>() }

/// Decrypt a queued text message sealed by [`Deliver`], using the current key or a previous key.
///
/// # Errors
///
/// Fails when the payload can't be decrypted or deserialized.
pub fn decrypt(payload: &str) -> Result<Sms> {
    Sms::decrypt(payload)
}

fn sender<'a>(config: &'a crate::config::sms::Sms, name: &str) -> Result<&'a SenderConfig> {
    config
        .senders
        .get(name)
        .ok_or_else(|| crate::error::fail(format!("SMS sender `{name}` isn't defined")))
}

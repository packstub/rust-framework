use std::any::{Any, type_name};
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::{Address, Email, MailManager, Mailable};
use crate::context::{Context, Internals};
use crate::queue::Retries;
use crate::testing::fake_stack::{FakeGuard, FakeStack};
use crate::time::ExactDuration;

/// Record email instead of sending it, for tests.
///
/// ```no_run
/// use laravel::mail::{self, Message};
///
/// # async fn example() -> laravel::Result<()> {
/// let mail = mail::fake();
///
/// mail::to("taylor@laravel.com").send(Message::new().subject("Welcome")).await?;
///
/// mail.assert_sent_where::<Message>(|sent| sent.has_to("taylor@laravel.com") && sent.subject() == "Welcome");
/// # Ok(()) }
/// ```
///
/// The fake records the rendered [`Email`] with the mailable that built it. Views render and
/// fields are checked as they are for real email, and a test can read the mailable's own fields.
/// A faked `send` or `queue` reads each storage and local attachment as a real send would, and
/// fails when a file is missing or the attachments total more than 25 MiB.
///
/// `send` and `send_background` count as sent, and `queue` counts as queued. The fake records a
/// queued email when the current database transaction commits, and a background email when it
/// would start sending. A faked `send` returns a [`SentMessage`](super::SentMessage) without a
/// provider ID.
///
/// Every request and scope in the application shares the fake, but other applications don't.
/// Dropping the returned [`MailFake`] restores the fake that was active before it.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake() -> MailFake {
    let manager = MailManager::of(&Context::expect("laravel::mail::fake()"));

    MailFake {
        recording: manager.fakes.push(),
    }
}

/// The email that [`fake()`] recorded, with assertions by mailable type.
#[must_use = "bind the mail fake to a name, as in `let mail = mail::fake();`, because dropping it restores sending, and `let _ = ..` drops it straight away"]
pub struct MailFake {
    recording: FakeGuard<Recording>,
}

impl MailFake {
    /// The emails that mailables of this type sent with `send` or `send_background`, in order.
    ///
    /// Each [`SentEmail`] holds its mailable.
    pub fn sent<M: Mailable>(&self) -> Vec<SentEmail<M>> {
        self.recording
            .records()
            .iter()
            .filter_map(|record| match record.delivery {
                Delivery::Sent => Some(SentEmail {
                    mailable: record.mailable.downcast()?,
                    email: record.email.clone(),
                }),
                Delivery::Queued { .. } => None,
            })
            .collect()
    }

    /// The emails that mailables of this type queued, in order.
    ///
    /// Each [`QueuedEmail`] holds its mailable and the queue it went to.
    pub fn queued<M: Mailable>(&self) -> Vec<QueuedEmail<M>> {
        self.recording
            .records()
            .iter()
            .filter_map(|record| match &record.delivery {
                Delivery::Queued {
                    connection,
                    queue,
                    delay,
                    retries,
                } => Some(QueuedEmail {
                    mailable: record.mailable.downcast()?,
                    email: record.email.clone(),
                    connection: connection.clone(),
                    queue: queue.clone(),
                    delay: *delay,
                    retries: retries.clone(),
                }),
                Delivery::Sent => None,
            })
            .collect()
    }

    /// Assert that a mailable of this type was sent at least once.
    ///
    /// # Panics
    ///
    /// Panics when none was sent, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent<M: Mailable>(&self) -> &Self {
        self.assert_sent_where::<M>(|_| true)
    }

    /// Assert that a sent mailable of this type lists the address in `To`, ignoring case and display name.
    ///
    /// ```no_run
    /// # use laravel::mail::{self, Message};
    /// # let mail = mail::fake();
    /// mail.assert_sent_to::<Message>("taylor@laravel.com");
    /// ```
    ///
    /// # Panics
    /// Panics when no sent email of this type lists the recipient in `To`.
    #[track_caller]
    pub fn assert_sent_to<M: Mailable>(&self, recipient: impl Into<Address>) -> &Self {
        self.assert_to::<M>("sent", &self.sent::<M>(), recipient)
    }

    /// Assert that a sent mailable of this type matches the predicate.
    ///
    /// The predicate reads the email, and reads the mailable through
    /// [`mailable`](SentEmail::mailable), as in
    /// `|sent| sent.mailable().order_id == 42 && sent.has_to("taylor@laravel.com")`.
    ///
    /// # Panics
    ///
    /// Panics when no sent email of this type matches, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent_where<M: Mailable>(&self, predicate: impl Fn(&SentEmail<M>) -> bool) -> &Self {
        assert!(
            self.sent::<M>().iter().any(predicate),
            "no matching `{}` was sent; recorded email: {:?}",
            type_name::<M>(),
            self.recorded(),
        );
        self
    }

    /// Assert that a mailable of this type was sent exactly this many times.
    ///
    /// # Panics
    ///
    /// Panics when the count differs, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent_times<M: Mailable>(&self, expected: usize) -> &Self {
        self.assert_times::<M>("sent", self.sent::<M>().len(), expected)
    }

    /// Assert that a mailable of this type was queued at least once.
    ///
    /// # Panics
    ///
    /// Panics when none was queued, listing what the fake recorded.
    #[track_caller]
    pub fn assert_queued<M: Mailable>(&self) -> &Self {
        self.assert_queued_where::<M>(|_| true)
    }

    /// Assert that a queued mailable of this type lists the address in `To`, ignoring case and display name.
    ///
    /// ```no_run
    /// # use laravel::mail::{self, Message};
    /// # let mail = mail::fake();
    /// mail.assert_queued_to::<Message>("taylor@laravel.com");
    /// ```
    ///
    /// # Panics
    /// Panics when no queued email of this type lists the recipient in `To`.
    #[track_caller]
    pub fn assert_queued_to<M: Mailable>(&self, recipient: impl Into<Address>) -> &Self {
        self.assert_to::<M>("queued", &self.queued::<M>(), recipient)
    }

    /// Assert that a queued mailable of this type matches the predicate.
    ///
    /// The predicate reads the email, its mailable, and the queue it went to, as in
    /// `|queued| queued.mailable().order_id == 42 && queued.queue() == "mail"`.
    ///
    /// # Panics
    ///
    /// Panics when no queued email of this type matches, listing what the fake recorded.
    #[track_caller]
    pub fn assert_queued_where<M: Mailable>(&self, predicate: impl Fn(&QueuedEmail<M>) -> bool) -> &Self {
        assert!(
            self.queued::<M>().iter().any(predicate),
            "no matching `{}` was queued; recorded email: {:?}",
            type_name::<M>(),
            self.recorded(),
        );
        self
    }

    /// Assert that a mailable of this type was queued exactly this many times.
    ///
    /// # Panics
    ///
    /// Panics when the count differs, listing what the fake recorded.
    #[track_caller]
    pub fn assert_queued_times<M: Mailable>(&self, expected: usize) -> &Self {
        self.assert_times::<M>("queued", self.queued::<M>().len(), expected)
    }

    /// Assert that no mailable of this type was sent or queued.
    ///
    /// # Panics
    ///
    /// Panics when a mailable of this type was sent or queued, listing what the fake recorded.
    #[track_caller]
    pub fn assert_not_sent<M: Mailable>(&self) -> &Self {
        self.assert_sent_times::<M>(0).assert_queued_times::<M>(0)
    }

    /// Assert that no email was sent or queued.
    ///
    /// # Panics
    ///
    /// Panics when any email was sent or queued, listing what the fake recorded.
    #[track_caller]
    pub fn assert_nothing_sent(&self) -> &Self {
        let recorded = self.recorded();
        assert!(recorded.is_empty(), "unexpected email was recorded: {recorded:?}");
        self
    }

    #[track_caller]
    fn assert_to<M: Mailable>(
        &self,
        delivery: &str,
        emails: &[impl Deref<Target = Email>],
        recipient: impl Into<Address>,
    ) -> &Self {
        let recipient = recipient.into();
        assert!(
            emails.iter().any(|email| email.has_to(recipient.email())),
            "no `{}` was {delivery} to {recipient}; recorded email: {:?}",
            type_name::<M>(),
            self.recorded(),
        );
        self
    }

    #[track_caller]
    fn assert_times<M: Mailable>(&self, delivery: &str, actual: usize, expected: usize) -> &Self {
        assert_eq!(
            actual,
            expected,
            "unexpected number of `{}` {delivery}; recorded email: {:?}",
            type_name::<M>(),
            self.recorded(),
        );
        self
    }

    fn recorded(&self) -> Vec<String> {
        self.recording
            .records()
            .iter()
            .map(|record| {
                let delivery = match record.delivery {
                    Delivery::Sent => "sent",
                    Delivery::Queued { .. } => "queued",
                };
                let to: Vec<String> = record.email.to().iter().map(ToString::to_string).collect();
                format!(
                    "{} {delivery} via `{}` to [{}]: {:?}",
                    record.mailable.name,
                    record.mailer,
                    to.join(", "),
                    record.email.subject(),
                )
            })
            .collect()
    }
}

impl fmt::Debug for MailFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailFake")
            .field("recorded", &self.recorded())
            .finish_non_exhaustive()
    }
}

/// A sent email that [`MailFake`] recorded, with the mailable that built it.
///
/// `SentEmail` dereferences to the [`Email`].
#[derive(Debug)]
pub struct SentEmail<M> {
    mailable: Arc<M>,
    email: Email,
}

impl<M> SentEmail<M> {
    /// The mailable that built the email, as it was when sent.
    #[must_use]
    pub fn mailable(&self) -> &M {
        &self.mailable
    }
}

impl<M> Clone for SentEmail<M> {
    fn clone(&self) -> Self {
        Self {
            mailable: Arc::clone(&self.mailable),
            email: self.email.clone(),
        }
    }
}

impl<M> Deref for SentEmail<M> {
    type Target = Email;

    fn deref(&self) -> &Email {
        &self.email
    }
}

/// A queued email that [`MailFake`] recorded, with the mailable that built it.
///
/// `QueuedEmail` also holds the queue connection, queue, delay, tries, and backoff that the
/// delivery job would have used, and dereferences to the [`Email`].
#[derive(Debug)]
pub struct QueuedEmail<M> {
    mailable: Arc<M>,
    email: Email,
    connection: String,
    queue: String,
    delay: Duration,
    retries: Retries,
}

impl<M> QueuedEmail<M> {
    /// The mailable that built the email, as it was when queued.
    #[must_use]
    pub fn mailable(&self) -> &M {
        &self.mailable
    }

    /// The queue connection, such as `redis`.
    ///
    /// This is the connection given to `on_connection`, or else `MAIL_QUEUE_CONNECTION`, or else
    /// the default connection.
    #[must_use]
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// The queue, such as `mail`.
    ///
    /// This is the queue given to `on_queue`, or else `MAIL_QUEUE`, or else the connection's
    /// default queue.
    #[must_use]
    pub fn queue(&self) -> &str {
        &self.queue
    }

    /// How long the delivery job waits before sending, measured from when it was queued.
    ///
    /// You may compare it with a span or a duration, as in `email.delay() == 5.minutes()`.
    #[must_use]
    pub fn delay(&self) -> ExactDuration {
        self.delay.into()
    }

    /// How many times the delivery job may try to send the email.
    ///
    /// This is the number given to `tries`, or else `MAIL_TRIES`.
    #[must_use]
    pub fn tries(&self) -> u32 {
        self.retries.tries
    }

    /// How long the delivery job waits before each retry, in order.
    ///
    /// These are the delays given to `backoff`, or else `MAIL_BACKOFF`.
    #[must_use]
    pub fn backoff(&self) -> &[ExactDuration] {
        &self.retries.backoff
    }
}

impl<M> Clone for QueuedEmail<M> {
    fn clone(&self) -> Self {
        Self {
            mailable: Arc::clone(&self.mailable),
            email: self.email.clone(),
            connection: self.connection.clone(),
            queue: self.queue.clone(),
            delay: self.delay,
            retries: self.retries.clone(),
        }
    }
}

impl<M> Deref for QueuedEmail<M> {
    type Target = Email;

    fn deref(&self) -> &Email {
        &self.email
    }
}

/// How the fake recorded an email: sent, or queued with its delivery job's placement and retries.
#[derive(Debug)]
pub(crate) enum Delivery {
    Sent,
    Queued {
        connection: String,
        queue: String,
        delay: Duration,
        retries: Retries,
    },
}

pub(crate) type Fakes = FakeStack<Recording>;

#[derive(Debug, Default)]
pub(crate) struct Recording(Mutex<Vec<Record>>);

#[derive(Debug)]
struct Record {
    mailable: Built,
    mailer: String,
    email: Email,
    delivery: Delivery,
}

/// The mailable that built an email, kept so the fake can hand it to assertions.
#[derive(Clone)]
pub(crate) struct Built {
    value: Arc<dyn Any + Send + Sync>,
    name: &'static str,
}

impl Built {
    pub(crate) fn new<M: Mailable>(mailable: M) -> Self {
        Self {
            value: Arc::new(mailable),
            name: type_name::<M>(),
        }
    }

    /// The mailable's type name.
    pub(crate) const fn name(&self) -> &'static str {
        self.name
    }

    fn downcast<M: Mailable>(&self) -> Option<Arc<M>> {
        Arc::clone(&self.value).downcast().ok()
    }

    /// The mailable, when it's an `M`.
    pub(crate) fn downcast_ref<M: Mailable>(&self) -> Option<&M> {
        self.value.downcast_ref()
    }
}

impl fmt::Debug for Built {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name)
    }
}

impl Recording {
    pub(super) fn record(&self, mailable: Built, mailer: String, email: Email, delivery: Delivery) {
        let record = Record {
            mailable,
            mailer,
            email,
            delivery,
        };
        self.records().push(record);
    }

    fn records(&self) -> MutexGuard<'_, Vec<Record>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

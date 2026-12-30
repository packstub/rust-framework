use std::any::{Any, type_name};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::sealed::{ChannelMessage, Delivery, Prepared, Route};
use super::{Channel, NotifiedBy};
use crate::context::{Context, Internals};
use crate::mail::{Built, Email, Mailable};
use crate::sms::Sms;
use crate::testing::fake_stack::{FakeGuard, FakeStack};

/// Record notifications instead of sending them, for tests.
///
/// ```no_run
/// use laravel::notification;
/// # use laravel::mail::{Address, Message};
/// # use laravel::notification::{Mail, Notification, ReceivesMail, ToMail};
/// # pub struct User { pub email: String }
/// # impl ReceivesMail for User {
/// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
/// # }
/// # struct Deployed;
/// # impl Notification<User> for Deployed { type Channels = Mail; }
/// # impl ToMail<User> for Deployed {
/// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> { Ok(Message::new().subject("Deployed")) }
/// # }
///
/// # async fn example(user: User) -> laravel::Result<()> {
/// let notifications = notification::fake();
///
/// notification::to(&user).send(Deployed).await?;
///
/// notifications.assert_sent_where::<Deployed>(|sent| {
///     sent.mail().is_some_and(|email| email.subject() == "Deployed") && sent.sms().is_none()
/// });
/// # Ok(()) }
/// ```
///
/// The fake records one [`SentNotification`] for each notifiable that receives at least one
/// channel. Each record holds the notification and the message each channel built. Laravel renders
/// and checks the messages as it does for real sends, so a template error or an invalid number
/// fails the test.
///
/// While the fake is active, notifications don't reach the mail or SMS fakes. The fake records a
/// queued notification when the current database transaction commits. Every request and scope in
/// the application shares the fake, but other applications don't. Dropping the returned
/// [`NotificationFake`] restores the fake that was active before it.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake() -> NotificationFake {
    let context = Context::expect("laravel::notification::fake()");
    let fakes = context.part::<Fakes>();

    NotificationFake {
        recording: fakes.push(),
    }
}

/// The notifications that [`fake()`] recorded, with assertions by notification type.
#[must_use = "bind the notification fake to a name, as in `let notifications = notification::fake();`, because dropping it restores sending, and `let _ = ..` drops it straight away"]
pub struct NotificationFake {
    recording: FakeGuard<Recording>,
}

impl NotificationFake {
    /// The notifications of this type, one for each notifiable, in order.
    ///
    /// The list includes both sent and queued notifications. [`SentNotification::queued`] tells
    /// them apart.
    pub fn sent<T: Send + Sync + 'static>(&self) -> Vec<SentNotification<T>> {
        self.recording
            .records()
            .iter()
            .filter_map(|record| {
                let notification = Arc::clone(&record.notification).downcast::<T>().ok()?;
                Some(SentNotification {
                    notification,
                    messages: record.messages.clone(),
                })
            })
            .collect()
    }

    /// Assert that a notification of this type was sent or queued at least once.
    ///
    /// # Panics
    ///
    /// Panics when no notification of this type was sent or queued, listing what the fake
    /// recorded.
    #[track_caller]
    pub fn assert_sent<T: Send + Sync + 'static>(&self) -> &Self {
        self.assert_sent_where::<T>(|_| true)
    }

    /// Assert that a notification of this type, for one notifiable, matches the predicate.
    ///
    /// # Panics
    ///
    /// Panics when none matches, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent_where<T: Send + Sync + 'static>(
        &self,
        predicate: impl Fn(&SentNotification<T>) -> bool,
    ) -> &Self {
        assert!(
            self.sent::<T>().iter().any(predicate),
            "no matching `{}` was sent; recorded notifications: {:?}",
            type_name::<T>(),
            self.recorded(),
        );
        self
    }

    /// Assert that a notification of this type was sent or queued to this notifiable.
    ///
    /// ```no_run
    /// # use laravel::mail::{Address, Message};
    /// # use laravel::notification::{self, Mail, Notification, ReceivesMail, ToMail};
    /// # pub struct User { pub email: String }
    /// # impl ReceivesMail for User {
    /// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
    /// # }
    /// # struct Deployed;
    /// # impl Notification<User> for Deployed { type Channels = Mail; }
    /// # impl ToMail<User> for Deployed {
    /// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> { Ok(Message::new()) }
    /// # }
    /// # async fn example(taylor: User) -> laravel::Result<()> {
    /// let notifications = notification::fake();
    ///
    /// notification::to(&taylor).send(Deployed).await?;
    ///
    /// notifications.assert_sent_to::<Deployed>(&taylor);
    /// # Ok(()) }
    /// ```
    ///
    /// The fake recognizes the notifiable by its mail address, phone number, Slack route, and
    /// package routes for each channel the notification lists. Two notifiables that return the
    /// same values count as one notifiable.
    ///
    /// # Panics
    ///
    /// Panics when no notification of this type reached the notifiable, listing what the fake
    /// recorded.
    #[track_caller]
    pub fn assert_sent_to<T: Send + Sync + 'static>(&self, notifiable: &impl NotifiedBy<T>) -> &Self {
        self.assert_sent_to_where::<T>(notifiable, |_| true)
    }

    /// Assert that a notification of this type, sent or queued to this notifiable, matches the
    /// predicate.
    ///
    /// For example, the predicate may be
    /// `|sent| sent.notification().invoice_id == 42 && sent.sms().is_none()`.
    ///
    /// # Panics
    ///
    /// Panics when none matches, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent_to_where<T: Send + Sync + 'static>(
        &self,
        notifiable: &impl NotifiedBy<T>,
        predicate: impl Fn(&SentNotification<T>) -> bool,
    ) -> &Self {
        let routes = notifiable.__routes();
        assert!(
            self.sent::<T>()
                .iter()
                .any(|sent| sent.messages.routes == routes && predicate(sent)),
            "no matching `{}` was sent to the notifiable; recorded notifications: {:?}",
            type_name::<T>(),
            self.recorded(),
        );
        self
    }

    /// Assert that no notification of this type was sent or queued to this notifiable.
    ///
    /// # Panics
    ///
    /// Panics when a notification of this type reached the notifiable, listing what the fake
    /// recorded.
    #[track_caller]
    pub fn assert_not_sent_to<T: Send + Sync + 'static>(&self, notifiable: &impl NotifiedBy<T>) -> &Self {
        let routes = notifiable.__routes();
        assert!(
            !self.sent::<T>().iter().any(|sent| sent.messages.routes == routes),
            "a `{}` was sent to the notifiable; recorded notifications: {:?}",
            type_name::<T>(),
            self.recorded(),
        );
        self
    }

    /// Assert that notifications of this type reached exactly this many notifiables.
    ///
    /// # Panics
    ///
    /// Panics when the count differs, listing what the fake recorded.
    #[track_caller]
    pub fn assert_sent_times<T: Send + Sync + 'static>(&self, expected: usize) -> &Self {
        assert_eq!(
            self.sent::<T>().len(),
            expected,
            "unexpected number of `{}` sent; recorded notifications: {:?}",
            type_name::<T>(),
            self.recorded(),
        );
        self
    }

    /// Assert that no notification of this type was sent or queued.
    ///
    /// # Panics
    ///
    /// Panics when a notification of this type was sent or queued, listing what the fake
    /// recorded.
    #[track_caller]
    pub fn assert_not_sent<T: Send + Sync + 'static>(&self) -> &Self {
        self.assert_sent_times::<T>(0)
    }

    /// Assert that no notification was sent or queued.
    ///
    /// # Panics
    ///
    /// Panics when any notification was sent or queued, listing what the fake recorded.
    #[track_caller]
    pub fn assert_nothing_sent(&self) -> &Self {
        let recorded = self.recorded();
        assert!(
            recorded.is_empty(),
            "unexpected notifications were recorded: {recorded:?}"
        );
        self
    }

    fn recorded(&self) -> Vec<String> {
        self.recording
            .records()
            .iter()
            .map(|record| {
                let messages = &record.messages;
                let delivery = if messages.queued { "queued" } else { "sent" };
                let mut channels = Vec::new();
                if let Some((email, _)) = &messages.mail {
                    let to: Vec<String> = email.to().iter().map(ToString::to_string).collect();
                    channels.push(format!("mail to [{}]: {:?}", to.join(", "), email.subject()));
                }
                if let Some(sms) = &messages.sms {
                    channels.push(format!("sms to {}: {:?}", sms.to(), sms.text()));
                }
                channels.extend(messages.channels.iter().map(|sent| sent.summary.clone()));
                format!("{} {delivery} by {}", record.name, channels.join(" and "))
            })
            .collect()
    }
}

impl fmt::Debug for NotificationFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NotificationFake")
            .field("recorded", &self.recorded())
            .finish_non_exhaustive()
    }
}

/// A notification that [`NotificationFake`] recorded for one notifiable.
///
/// It holds the notification and the message that each channel built.
#[derive(Debug)]
pub struct SentNotification<T> {
    notification: Arc<T>,
    messages: Messages,
}

/// The messages one notifiable received, with where each listed channel reaches it.
#[derive(Debug, Clone)]
struct Messages {
    mail: Option<(Email, Built)>,
    sms: Option<Sms>,
    channels: Vec<ChannelMessage>,
    queued: bool,
    routes: Vec<Route>,
}

impl<T> SentNotification<T> {
    /// The notification, as it was when sent.
    #[must_use]
    pub fn notification(&self) -> &T {
        &self.notification
    }

    /// The email, or `None` when the notifiable didn't receive the mail channel.
    #[must_use]
    pub fn mail(&self) -> Option<&Email> {
        self.messages.mail.as_ref().map(|(email, _)| email)
    }

    /// The mailable that built the email, as in `sent.mailable::<InvoicePaidEmail>()`.
    ///
    /// Returns `None` when the notifiable didn't receive the mail channel, or when the
    /// notification's `mail` method didn't return an `M`.
    #[must_use]
    pub fn mailable<M: Mailable>(&self) -> Option<&M> {
        self.messages
            .mail
            .as_ref()
            .and_then(|(_, mailable)| mailable.downcast_ref())
    }

    /// The text message, or `None` when the notifiable didn't receive the SMS channel.
    #[must_use]
    pub const fn sms(&self) -> Option<&Sms> {
        self.messages.sms.as_ref()
    }

    /// The message on a package channel, as in `sent.message::<Slack>()`.
    ///
    /// Returns `None` when the notifiable didn't receive the channel.
    #[must_use]
    pub fn message<C: Channel>(&self) -> Option<&C::Message> {
        self.messages
            .channels
            .iter()
            .find(|sent| sent.channel == C::NAME)
            .and_then(|sent| sent.message.downcast_ref())
    }

    /// Whether the notification was queued instead of sent right away.
    #[must_use]
    pub const fn queued(&self) -> bool {
        self.messages.queued
    }
}

impl<T> Clone for SentNotification<T> {
    fn clone(&self) -> Self {
        Self {
            notification: Arc::clone(&self.notification),
            messages: self.messages.clone(),
        }
    }
}

/// The application's active notification fakes, newest last.
pub type Fakes = FakeStack<Recording>;

#[derive(Debug, Default)]
pub struct Recording(Mutex<Vec<Record>>);

#[derive(Debug)]
struct Record {
    notification: Arc<dyn Any + Send + Sync>,
    name: &'static str,
    messages: Messages,
}

impl Recording {
    /// Record each notifiable's messages next to the notification, which they all share.
    pub(super) fn record<T: Send + Sync + 'static>(&self, notification: T, deliveries: Vec<Delivery>, queued: bool) {
        let notification: Arc<dyn Any + Send + Sync> = Arc::new(notification);
        let records: Vec<Record> = deliveries
            .into_iter()
            .map(|delivery| {
                let mut messages = Messages {
                    mail: None,
                    sms: None,
                    channels: Vec::new(),
                    queued,
                    routes: delivery.routes,
                };
                for message in delivery.messages {
                    match message {
                        Prepared::Mail(rendered) => messages.mail = Some((rendered.email, rendered.mailable)),
                        Prepared::Sms(sms) => messages.sms = Some(sms.sms),
                        Prepared::Channel(outgoing) => messages.channels.push(outgoing.into_recorded()),
                    }
                }
                Record {
                    notification: Arc::clone(&notification),
                    name: type_name::<T>(),
                    messages,
                }
            })
            .collect();

        self.records().extend(records);
    }

    fn records(&self) -> MutexGuard<'_, Vec<Record>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

//! `laravel::notification`, which the `laravel-rust` package documents.

mod fake;
mod slack;

use std::any::{TypeId, type_name};
use std::fmt;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::panic::Location;

use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Result;
use crate::context::{Context, Internals};
use crate::mail::{Address, Mailable};
use crate::queue::{Attempt, Job, JobOptions, Placement, delivery};
use crate::sms::PhoneNumber;
use crate::time::Moment;

#[doc(hidden)]
pub use self::fake::Fakes;
pub use self::fake::{NotificationFake, SentNotification, fake};

/// Something the application tells a notifiable about, such as a paid invoice.
///
/// `Channels` lists the channels each notifiable receives. It is either one channel, such as
/// [`Mail`], or a tuple, such as `(Mail, Sms)`. The notification implements a trait for each
/// listed channel: [`ToMail`] for `Mail`, [`ToSms`] for `Sms`, and [`ToChannel`] for a package
/// [`Channel`]. The notifiable implements the matching [`ReceivesMail`], [`ReceivesSms`], or
/// [`Receives`] trait. If either implementation is missing, the `impl` fails to compile.
///
/// ```
/// use laravel::mail::{Address, Message};
/// use laravel::notification::{Mail, Notification, ReceivesMail, ToMail};
///
/// # pub struct User { pub email: String }
/// # impl ReceivesMail for User {
/// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
/// # }
/// pub struct Deployed {
///     pub sha: String,
/// }
///
/// impl Notification<User> for Deployed {
///     type Channels = Mail;
/// }
///
/// impl ToMail<User> for Deployed {
///     fn mail(&self, _user: &User) -> laravel::Result<impl laravel::mail::Mailable> {
///         Ok(Message::new().subject("Deployed").text(format!("Deployed {}.", self.sha)))
///     }
/// }
/// ```
///
/// The notifiable type is a parameter, so one notification may have one implementation for users
/// and another for teams. A notification owns its data, so a [notification fake](fake()) can keep
/// the notification and a test can assert on its fields.
pub trait Notification<N>: Send + Sync + Sized + 'static {
    /// The channels each notifiable receives, unless [`channels`](Self::channels) picks others.
    type Channels: Channels<Self, N>;

    /// Pick the channels this notifiable receives.
    ///
    /// If you don't implement this method, every notifiable receives every channel in
    /// [`Channels`](Self::Channels).
    ///
    /// ```
    /// use laravel::mail::{Address, Message};
    /// use laravel::notification::{Mail, Notification, ReceivesMail, ReceivesSms, Selected, Sms, ToMail, ToSms};
    /// use laravel::sms::{self, PhoneNumber};
    ///
    /// pub struct User { pub email: String, pub phone: String, pub sms_alerts: bool }
    /// # impl ReceivesMail for User {
    /// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
    /// # }
    /// # impl ReceivesSms for User {
    /// #     fn sms_number(&self) -> Option<PhoneNumber> { Some(PhoneNumber::new(&self.phone)) }
    /// # }
    /// pub struct InvoicePaid { pub amount: u64 }
    ///
    /// impl Notification<User> for InvoicePaid {
    ///     type Channels = (Mail, Sms);
    ///
    ///     fn channels(&self, user: &User, channels: &mut Selected<Self, User>) {
    ///         channels.add(Mail);
    ///
    ///         if user.sms_alerts && self.amount >= 10_000 {
    ///             channels.add(Sms);
    ///         }
    ///     }
    /// }
    /// # impl ToMail<User> for InvoicePaid {
    /// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> { Ok(Message::new()) }
    /// # }
    /// # impl ToSms<User> for InvoicePaid {
    /// #     fn sms(&self, _: &User) -> laravel::Result<impl Into<sms::Message>> { Ok("Paid") }
    /// # }
    /// ```
    ///
    /// The method runs once for each notifiable, in the code that sends the notification, before
    /// any message is built. It can't wait or fail. Read preferences from the notifiable or the
    /// notification, and load them before you send.
    fn channels(&self, notifiable: &N, channels: &mut Selected<Self, N>) {
        let _ = notifiable;
        <Self::Channels as sealed::Channels<Self, N>>::add_all(channels);
    }
}

/// The email channel.
///
/// A notification that lists this channel implements [`ToMail`], and its notifiables implement
/// [`ReceivesMail`].
#[derive(Debug, Clone, Copy)]
pub struct Mail;

/// The text message channel.
///
/// A notification that lists this channel implements [`ToSms`], and its notifiables implement
/// [`ReceivesSms`].
#[derive(Debug, Clone, Copy)]
pub struct Sms;

/// The Slack channel.
///
/// A notification posts to Slack with a `slack` method in its
/// [`#[notification]`](macro@crate::notification) impl. The method returns a
/// [`slack::Message`](crate::slack::Message), and the notifiables implement [`ReceivesSlack`].
///
/// A queued Slack message is retried when Slack is rate limiting or unavailable. When Slack
/// refuses the message for any other reason, such as `channel_not_found`, the delivery fails at
/// once.
#[derive(Debug, Clone, Copy)]
pub struct Slack;

/// A notification's email for one notifiable.
pub trait ToMail<N> {
    /// Build the email this notifiable receives.
    ///
    /// The email may be any [`Mailable`], including a derived one. The send adds the notifiable's
    /// [mail address](ReceivesMail::mail_address) to the email's recipients.
    ///
    /// # Errors
    ///
    /// Return any error that keeps the email from being built, such as a route that can't be
    /// found. The send fails with it, before any message is sent.
    fn mail(&self, notifiable: &N) -> Result<impl Mailable>;
}

/// A notification's text message for one notifiable.
pub trait ToSms<N> {
    /// Build the text message this notifiable receives.
    ///
    /// The message goes to the notifiable's [number](ReceivesSms::sms_number). It may be an
    /// [`sms::Message`](crate::sms::Message), or the text as a `String` or `&str`.
    ///
    /// # Errors
    ///
    /// Return any error that keeps the message from being built. The send fails with it, before
    /// any message is sent.
    fn sms(&self, notifiable: &N) -> Result<impl Into<crate::sms::Message>>;
}

/// A notifiable that receives notification email, such as a user.
///
/// ```
/// use laravel::mail::Address;
/// use laravel::notification::ReceivesMail;
///
/// pub struct User {
///     pub name: String,
///     pub email: Option<String>,
/// }
///
/// impl ReceivesMail for User {
///     fn mail_address(&self) -> Option<Address> {
///         let email = self.email.as_ref()?;
///
///         Some(Address::new(email).with_name(&self.name))
///     }
/// }
/// ```
pub trait ReceivesMail {
    /// The address that receives notification email.
    ///
    /// Return `None` to skip email for this notifiable.
    fn mail_address(&self) -> Option<Address>;

    /// The language this notifiable reads email in, such as `es`.
    ///
    /// Unless you implement this method, it's the language that the notifiable's
    /// [address](Address::with_locale) prefers. `None` uses the language of the code that sends the
    /// notification.
    fn preferred_locale(&self) -> Option<String> {
        self.mail_address()?.locale().map(ToOwned::to_owned)
    }
}

/// A notifiable that receives notification text messages, such as a user.
///
/// ```
/// use laravel::notification::ReceivesSms;
/// use laravel::sms::PhoneNumber;
///
/// pub struct User {
///     pub phone: Option<String>,
/// }
///
/// impl ReceivesSms for User {
///     fn sms_number(&self) -> Option<PhoneNumber> {
///         self.phone.as_deref().map(PhoneNumber::new)
///     }
/// }
/// ```
pub trait ReceivesSms {
    /// The number that receives notification text messages.
    ///
    /// Return `None` to skip text messages for this notifiable.
    fn sms_number(&self) -> Option<PhoneNumber>;

    /// The language this notifiable reads text messages in, such as `es`.
    ///
    /// `None` uses the language of the code that sends the notification.
    fn preferred_locale(&self) -> Option<String> {
        None
    }
}

/// A notification channel that a package adds, such as Discord.
///
/// Implement it with [`#[notification::channel]`](macro@channel) on the channel's `impl`. The
/// attribute also registers the channel's queued delivery job.
///
/// The channel sends a [`Message`](Self::Message) to a [`Route`](Self::Route). The route says
/// where one notifiable receives the channel, such as a webhook URL. Notifications build the
/// message with [`ToChannel`], and notifiables return the route from [`Receives`].
pub trait Channel: Copy + Send + Sync + 'static {
    /// The name that the queue stores the channel's delivery jobs under.
    ///
    /// The name comes from `#[notification::channel(name = "..")]`, or else from the type's path.
    /// If you rename it, workers can no longer run deliveries that are already queued.
    const NAME: &'static str;

    /// Where one notifiable receives the channel.
    type Route: Serialize + DeserializeOwned + Send + Sync + 'static;

    /// What the channel sends to a route.
    type Message: Serialize + DeserializeOwned + Send + Sync + 'static;

    /// Send the message to the route.
    ///
    /// # Errors
    ///
    /// Return the error that kept the message from being sent. A queued delivery retries the
    /// message, unless the error carries a [`Refused`](crate::queue::Refused), or an HTTP client
    /// response with a 4xx status other than 408, 409, or 429.
    fn send(route: Self::Route, message: Self::Message) -> impl Future<Output = Result<()>> + Send;

    /// Check a message before anything is sent, such as against the provider's limits.
    ///
    /// A message that the provider would refuse then fails the send in the code that sends it.
    /// A `#[notification::channel]` impl adds this check with its own
    /// `fn check(message: &Message)`. Without that function, every message passes.
    ///
    /// # Errors
    ///
    /// Return what's wrong with the message. The send fails with it, before any message is sent.
    fn check(message: &Self::Message) -> Result<()> {
        let _ = message;
        Ok(())
    }
}

/// A notifiable that receives notification Slack messages, such as a team with a channel.
///
/// ```
/// use laravel::notification::ReceivesSlack;
/// use laravel::slack::Route;
///
/// pub struct Team {
///     pub slack_channel: Option<String>,
///     pub slack_token: Option<String>,
/// }
///
/// impl ReceivesSlack for Team {
///     fn slack_route(&self) -> Option<Route> {
///         let channel = self.slack_channel.as_ref()?;
///
///         Some(Route::channel(channel).token(self.slack_token.as_ref()?))
///     }
/// }
/// ```
pub trait ReceivesSlack {
    /// The [`Route`](crate::slack::Route) that notification Slack messages go to, either a channel
    /// or a webhook.
    ///
    /// Return `None` to skip Slack for this notifiable.
    fn slack_route(&self) -> Option<crate::slack::Route>;

    /// The language this notifiable reads Slack messages in, such as `es`.
    ///
    /// `None` uses the language of the code that sends the notification.
    fn preferred_locale(&self) -> Option<String> {
        None
    }
}

impl<N: ReceivesSlack> Receives<Slack> for N {
    fn route(&self) -> Option<crate::slack::Route> {
        self.slack_route()
    }

    fn preferred_locale(&self) -> Option<String> {
        ReceivesSlack::preferred_locale(self)
    }
}

/// A notifiable that receives a package [`Channel`], such as a user with a Discord webhook.
///
/// ```
/// # use laravel::notification::{self, Channel};
/// # #[derive(Clone, Copy)]
/// # pub struct Slack;
/// # #[notification::channel]
/// # impl Slack {
/// #     async fn send(_webhook: String, _text: String) -> laravel::Result<()> { Ok(()) }
/// # }
/// use laravel::notification::Receives;
///
/// pub struct User {
///     pub slack_webhook: Option<String>,
/// }
///
/// impl Receives<Slack> for User {
///     fn route(&self) -> Option<String> {
///         self.slack_webhook.clone()
///     }
/// }
/// ```
pub trait Receives<C: Channel> {
    /// Where this notifiable receives the channel.
    ///
    /// Return `None` to skip the channel for this notifiable.
    fn route(&self) -> Option<C::Route>;

    /// The language this notifiable reads messages on the channel in, such as `es`.
    ///
    /// `None` uses the language of the code that sends the notification.
    fn preferred_locale(&self) -> Option<String> {
        None
    }
}

/// A notification's message on a package [`Channel`] for one notifiable.
///
/// In a [`#[notification]`](macro@crate::notification) impl, write it as a method marked
/// `#[via(Channel)]`.
pub trait ToChannel<C: Channel, N> {
    /// Build the message this notifiable receives.
    ///
    /// The message goes to the notifiable's [route](Receives::route). It may be any value that
    /// converts into the channel's [`Message`](Channel::Message).
    ///
    /// # Errors
    ///
    /// Return any error that keeps the message from being built. The send fails with it, before
    /// any message is sent.
    fn message(&self, notifiable: &N) -> Result<impl Into<C::Message>>;
}

/// Implement a package notification [`Channel`] from the impl that holds its async `send`
/// function.
///
/// Write the attribute as `#[notification::channel]` or `#[notification::channel(name = "slack")]`.
/// `send` takes the route and the message, and its argument types become the channel's
/// [`Route`](Channel::Route) and [`Message`](Channel::Message).
///
/// The attribute registers the channel's delivery job, which makes up to three attempts. The
/// second attempt runs ten seconds after the first, and the third runs a minute after the second.
/// The job stores the route and the message encrypted with the application key, so both types
/// must implement `Serialize` and `Deserialize`. `send` runs in the application's context, both
/// in the code that sends the notification and on the queue worker. If two channels or jobs share
/// a name, the application fails to boot.
///
/// ```
/// use laravel::http::client;
/// use laravel::notification;
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Clone, Copy)]
/// pub struct Slack;
///
/// #[derive(Serialize, Deserialize)]
/// pub struct SlackMessage {
///     pub text: String,
/// }
///
/// impl From<String> for SlackMessage {
///     fn from(text: String) -> Self {
///         Self { text }
///     }
/// }
///
/// #[notification::channel(name = "slack")]
/// impl Slack {
///     async fn send(webhook: String, message: SlackMessage) -> laravel::Result<()> {
///         client::post(webhook).json(&message).ensure_successful().await?;
///
///         Ok(())
///     }
/// }
/// ```
pub use laravel_rust_queue_macros::notification_channel as channel;

/// The queued job that sends one message on a package channel.
#[doc(hidden)]
#[derive(Debug, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct __Deliver<C> {
    payload: String,
    #[serde(skip)]
    channel: PhantomData<fn() -> C>,
}

crate::queue::__queueable::serde_queueable!(__Deliver<C>, C: Channel);

impl<C: Channel> Job for __Deliver<C> {
    const NAME: &'static str = C::NAME;

    fn options() -> JobOptions {
        delivery::options()
    }

    async fn handle(self, attempt: &Attempt) -> Result<()> {
        let (route, message): (C::Route, C::Message) = crate::crypt::decrypt(&self.payload)?;

        delivery::settle(attempt, C::send(route, message).await)
    }
}

/// A channel that delivers notification `T` to notifiable `N`.
///
/// [`Mail`] implements it when `T` implements [`ToMail<N>`] and `N` implements [`ReceivesMail`].
/// [`Sms`] implements it when `T` implements [`ToSms<N>`] and `N` implements [`ReceivesSms`]. A
/// package [`Channel`] `C` implements it when `T` implements [`ToChannel<C, N>`] and `N`
/// implements [`Receives<C>`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't deliver `{T}` to `{N}`",
    note = "the notification needs a message for this channel, such as `ToMail<{N}>` or `#[via({Self})]`, and `{N}` needs somewhere to receive it, such as `ReceivesMail` or `Receives<{Self}>`"
)]
pub trait Delivers<T, N>: sealed::Channel<T, N> {}

impl<T: ToMail<N>, N: ReceivesMail> Delivers<T, N> for Mail {}

impl<T: ToSms<N>, N: ReceivesSms> Delivers<T, N> for Sms {}

impl<C: Channel, T: ToChannel<C, N>, N: Receives<C>> Delivers<T, N> for C {}

/// The channels that a notification lists in [`Notification::Channels`].
///
/// The list is either one channel or a tuple of up to four channels.
pub trait Channels<T, N>: sealed::Channels<T, N> {}

impl<T, N, C: sealed::Channels<T, N>> Channels<T, N> for C {}

/// The channels that one notifiable receives, as [`Notification::channels`] picks them.
pub struct Selected<T, N> {
    channels: Vec<SelectedChannel<T, N>>,
}

struct SelectedChannel<T, N> {
    id: TypeId,
    name: &'static str,
    preferred_locale: fn(&N) -> Option<String>,
    prepare: sealed::Prepare<T, N>,
}

impl<T, N> Selected<T, N> {
    /// Add a channel that the notifiable receives, as in `channels.add(Sms)`.
    ///
    /// Adding a channel twice still sends it once.
    pub fn add<C: Delivers<T, N> + Copy>(&mut self, channel: C) -> &mut Self {
        let _ = channel;
        self.push::<C>()
    }

    fn push<C: Delivers<T, N>>(&mut self) -> &mut Self {
        let id = TypeId::of::<C>();
        if !self.channels.iter().any(|added| added.id == id) {
            self.channels.push(SelectedChannel {
                id,
                name: C::NAME,
                preferred_locale: C::preferred_locale,
                prepare: C::prepare,
            });
        }
        self
    }
}

impl<T, N> fmt::Debug for Selected<T, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.channels.iter().map(|channel| channel.name).collect();
        f.debug_tuple("Selected").field(&names).finish()
    }
}

/// A notifiable that notification `T` can reach, for [`NotificationFake::assert_sent_to`].
///
/// Every `N` for which `T` implements `Notification<N>` implements this trait.
pub trait NotifiedBy<T> {
    #[doc(hidden)]
    fn __routes(&self) -> Vec<sealed::Route>;
}

impl<T: Notification<N>, N> NotifiedBy<T> for N {
    fn __routes(&self) -> Vec<sealed::Route> {
        <T::Channels as sealed::Channels<T, N>>::routes(self)
    }
}

pub use laravel_core::notification::Notifiables;

/// Start a notification to these notifiables.
///
/// Pass the notification to [`send`](PendingNotification::send) or
/// [`queue`](PendingNotification::queue).
///
/// ```no_run
/// use laravel::mail::{Address, Message};
/// use laravel::notification::{self, Mail, Notification, ReceivesMail, ToMail};
///
/// # pub struct User { pub email: String }
/// # impl ReceivesMail for User {
/// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
/// # }
/// # struct Deployed;
/// # impl Notification<User> for Deployed { type Channels = Mail; }
/// # impl ToMail<User> for Deployed {
/// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> { Ok(Message::new()) }
/// # }
/// # async fn example(team: Vec<User>) -> laravel::Result<()> {
/// notification::to(&team).send(Deployed).await?;
/// # Ok(()) }
/// ```
pub fn to<'a, N: Sync>(notifiables: impl Notifiables<'a, N>) -> PendingNotification<'a, N> {
    PendingNotification {
        notifiables: notifiables.into_notifiables(),
        locale: None,
    }
}

/// The notifiables of a notification that is waiting to be sent.
///
/// Start one with [`to`].
#[must_use = "a notification is sent only by `send` or `queue`"]
pub struct PendingNotification<'a, N> {
    notifiables: Vec<&'a N>,
    locale: Option<String>,
}

impl<'a, N: Sync> PendingNotification<'a, N> {
    /// Build every message in this language, whichever one the notifiables prefer.
    ///
    /// Without a call to `locale`, each message is in the language that its notifiable prefers on
    /// that channel, such as [`ReceivesMail::preferred_locale`], or else in the sender's language.
    ///
    /// The request or job that sends the notification keeps its own language. A package channel's
    /// [`send`](Channel::send) runs in this language too, also on a queue worker.
    ///
    /// ```no_run
    /// use laravel::lang;
    /// use laravel::mail::{Address, Message};
    /// use laravel::notification::{self, Mail, Notification, ReceivesMail, ToMail};
    ///
    /// # pub struct User { pub email: String, pub locale: String }
    /// # impl ReceivesMail for User {
    /// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
    /// # }
    /// # struct Deployed;
    /// # impl Notification<User> for Deployed { type Channels = Mail; }
    /// # impl ToMail<User> for Deployed {
    /// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> {
    /// #         Ok(Message::new().subject(lang::get!("Deployed")))
    /// #     }
    /// # }
    /// # async fn example(user: User) -> laravel::Result<()> {
    /// notification::to(&user).locale(&user.locale).queue(Deployed).await?;
    /// # Ok(()) }
    /// ```
    pub fn locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Send the notification now and wait for each provider to accept each message.
    ///
    /// Awaiting the returned [`PendingSend`] picks each notifiable's channels and builds every
    /// message before it sends any. If one message fails to build, nothing is sent. A text
    /// message to an invalid number counts as a message that fails to build.
    ///
    /// Email goes through the default mailer and text messages go through the default SMS
    /// sender, one message after another. If a provider rejects a message, the send stops and
    /// returns the provider's error, and the messages before it stay sent. The send doesn't wait
    /// for a database transaction to commit. If you drop the `PendingSend` without awaiting it,
    /// nothing is sent.
    ///
    /// # Errors
    ///
    /// Awaiting fails when a message can't be built or rendered, a channel's
    /// [`check`](Channel::check) rejects a message, or a provider fails or refuses a message.
    ///
    /// # Panics
    ///
    /// Awaiting panics outside an application context.
    #[track_caller]
    pub fn send<T: Notification<N>>(self, notification: T) -> PendingSend<'a, N, T> {
        PendingSend {
            notifiables: self.notifiables,
            locale: self.locale,
            notification,
            caller: Location::caller(),
        }
    }

    /// Queue the notification for a worker to send, with retries when a provider fails.
    ///
    /// ```no_run
    /// use laravel::mail::{Address, Message};
    /// use laravel::notification::{self, Mail, Notification, ReceivesMail, ToMail};
    /// use laravel::time::ToSpan;
    ///
    /// # pub struct User { pub email: String }
    /// # impl ReceivesMail for User {
    /// #     fn mail_address(&self) -> Option<Address> { Some(Address::new(&self.email)) }
    /// # }
    /// # struct Deployed;
    /// # impl Notification<User> for Deployed { type Channels = Mail; }
    /// # impl ToMail<User> for Deployed {
    /// #     fn mail(&self, _: &User) -> laravel::Result<impl laravel::mail::Mailable> { Ok(Message::new()) }
    /// # }
    /// # async fn example(team: Vec<User>) -> laravel::Result<()> {
    /// notification::to(&team)
    ///     .queue(Deployed)
    ///     .delay(5.minutes())
    ///     .on_queue("notifications")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// Awaiting the returned [`PendingQueue`] builds every message before it dispatches any. It
    /// then queues one delivery job for each notifiable and channel, as
    /// [`mail::PendingMail::queue`](crate::mail::PendingMail::queue) and
    /// [`sms::PendingSms::queue`](crate::sms::PendingSms::queue) do. Each job waits for the
    /// current database transaction to commit.
    ///
    /// # Errors
    ///
    /// Awaiting fails when a message can't be built or rendered, a channel's
    /// [`check`](Channel::check) rejects a message, a queue connection isn't defined, the
    /// application has no key, or a job can't be dispatched. Jobs dispatched before the failure
    /// stay queued.
    ///
    /// # Panics
    ///
    /// Awaiting panics outside an application context.
    #[track_caller]
    pub fn queue<T: Notification<N>>(self, notification: T) -> PendingQueue<'a, N, T> {
        PendingQueue {
            notifiables: self.notifiables,
            locale: self.locale,
            notification,
            placement: Placement::default(),
            caller: Location::caller(),
        }
    }
}

impl<N> fmt::Debug for PendingNotification<'_, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingNotification")
            .field("notifiables", &self.notifiables.len())
            .finish()
    }
}

/// A notification that is sent when you await it.
///
/// [`PendingNotification::send`] returns it and describes what awaiting it does.
#[must_use = "a notification is sent only when awaited"]
pub struct PendingSend<'a, N, T> {
    notifiables: Vec<&'a N>,
    locale: Option<String>,
    notification: T,
    caller: &'static Location<'static>,
}

impl<'a, N: Sync, T: Notification<N>> IntoFuture for PendingSend<'a, N, T> {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let context = Context::expect_for("laravel::notification::send()", self.caller);
            let deliveries = prepare(&context, self.locale.as_deref(), &self.notification, &self.notifiables)?;

            if let Some(recording) = context.part::<Fakes>().active() {
                recording.record(self.notification, with_routes::<N, T>(deliveries), false);
                return Ok(());
            }
            for (context, message) in deliveries.into_iter().flat_map(|(_, messages)| messages) {
                context.clone().scope(message.send(&context)).await?;
            }

            Ok(())
        })
    }
}

impl<N, T> fmt::Debug for PendingSend<'_, N, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSend")
            .field("notifiables", &self.notifiables.len())
            .field("notification", &type_name::<T>())
            .finish()
    }
}

/// A notification that is queued when you await it.
///
/// [`PendingNotification::queue`] returns it and describes the delivery jobs. Before you await
/// it, you may choose the queue connection, the queue, and a delay.
#[must_use = "a notification is queued only when awaited"]
pub struct PendingQueue<'a, N, T> {
    notifiables: Vec<&'a N>,
    locale: Option<String>,
    notification: T,
    placement: Placement,
    caller: &'static Location<'static>,
}

impl<N, T> PendingQueue<'_, N, T> {
    /// Dispatch the delivery jobs to this queue connection.
    ///
    /// Without this method, email uses `MAIL_QUEUE_CONNECTION`, text messages use
    /// `SMS_QUEUE_CONNECTION`, and Slack and package channels use the default connection.
    pub fn on_connection(mut self, connection: impl Into<String>) -> Self {
        self.placement.connection = Some(connection.into());
        self
    }

    /// Dispatch the delivery jobs to this queue.
    ///
    /// Without this method, email uses `MAIL_QUEUE`, text messages use `SMS_QUEUE`, and Slack and
    /// package channels use the connection's default queue.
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

impl<'a, N: Sync, T: Notification<N>> IntoFuture for PendingQueue<'a, N, T> {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let context = Context::expect_for("laravel::notification::queue()", self.caller);
            let deliveries = prepare(&context, self.locale.as_deref(), &self.notification, &self.notifiables)?;

            if let Some(recording) = context.part::<Fakes>().active() {
                for (_, message) in deliveries.iter().flat_map(|(_, messages)| messages) {
                    message.queue_placement(&context, &self.placement)?;
                }

                let deliveries = with_routes::<N, T>(deliveries);
                let notification = self.notification;
                let record = move || async move {
                    recording.record(notification, deliveries, true);
                    Ok(())
                };
                return crate::queue::after_commit(record).await;
            }
            for (context, message) in deliveries.into_iter().flat_map(|(_, messages)| messages) {
                let queue = message.queue(&context, &self.placement, type_name::<T>());
                context.clone().scope(queue).await?;
            }

            Ok(())
        })
    }
}

impl<N, T> fmt::Debug for PendingQueue<'_, N, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingQueue")
            .field("notifiables", &self.notifiables.len())
            .field("notification", &type_name::<T>())
            .field("placement", &self.placement)
            .finish()
    }
}

/// A message, with the context in its language that builds and delivers it.
type Localized = (Context, sealed::Prepared);

/// Pick each notifiable's channels and build their messages, leaving out notifiables that
/// receive none. The messages are in `locale`, or else the language the notifiable prefers.
fn prepare<'n, N, T: Notification<N>>(
    context: &Context,
    locale: Option<&str>,
    notification: &T,
    notifiables: &[&'n N],
) -> Result<Vec<(&'n N, Vec<Localized>)>> {
    let mut deliveries = Vec::new();
    for notifiable in notifiables {
        let mut selected = Selected { channels: Vec::new() };
        notification.channels(notifiable, &mut selected);

        let mut messages = Vec::new();
        for channel in selected.channels {
            let locale = locale
                .map(ToOwned::to_owned)
                .or_else(|| (channel.preferred_locale)(notifiable));
            let context = context.clone().with_locale(locale);
            let message = context
                .clone()
                .sync_scope(|| (channel.prepare)(notification, notifiable, &context))?;

            if let Some(message) = message {
                messages.push((context, message));
            }
        }

        if !messages.is_empty() {
            deliveries.push((*notifiable, messages));
        }
    }

    Ok(deliveries)
}

/// Each notifiable's messages, with where each listed channel reaches the notifiable, for the fake.
fn with_routes<N, T: Notification<N>>(deliveries: Vec<(&N, Vec<Localized>)>) -> Vec<sealed::Delivery> {
    deliveries
        .into_iter()
        .map(|(notifiable, messages)| sealed::Delivery {
            routes: <T::Channels as sealed::Channels<T, N>>::routes(notifiable),
            messages: messages.into_iter().map(|(_, message)| message).collect(),
        })
        .collect()
}

/// What a channel does: `Mail` and `Sms` implement it directly, and package channels through
/// [`Channel`](super::Channel).
mod sealed {
    use std::any::Any;
    use std::fmt;
    use std::marker::PhantomData;
    use std::sync::Arc;

    use futures_util::future::BoxFuture;

    use super::{Mail, Receives, ReceivesMail, ReceivesSms, Selected, Sms, ToChannel, ToMail, ToSms};
    use crate::Result;
    use crate::context::{Context, Internals};
    use crate::queue::Placement;
    use crate::time::Moment;

    /// A message one channel built for one notifiable.
    #[derive(Debug)]
    pub enum Prepared {
        Mail(Box<crate::mail::Rendered>),
        Sms(crate::sms::Rendered),
        Channel(Box<dyn Outgoing>),
    }

    impl Prepared {
        pub(crate) async fn send(self, context: &Context) -> Result<()> {
            match self {
                Self::Mail(email) => email.send(context).await.map(drop),
                Self::Sms(sms) => sms.send(context).await.map(drop),
                Self::Channel(message) => message.send().await,
            }
        }

        /// Queue the message's delivery, shown as the notification `display_name`.
        pub(crate) async fn queue(
            self,
            context: &Context,
            placement: &Placement,
            display_name: &'static str,
        ) -> Result<()> {
            match self {
                Self::Mail(email) => {
                    let retries = crate::mail::queue_retries(context, None, None);
                    email.queue(context, placement, retries, Some(display_name)).await
                }
                Self::Sms(sms) => sms.queue(context, placement, Some(display_name)).await,
                Self::Channel(message) => {
                    let (connection, queue) = placement.resolve(context.services(), None, None)?;
                    message.queue(display_name, connection, queue, placement.delay).await
                }
            }
        }

        /// The connection and queue the message's channel queues it on.
        pub(crate) fn queue_placement(&self, context: &Context, placement: &Placement) -> Result<(String, String)> {
            match self {
                Self::Mail(_) => crate::mail::queue_placement(context, placement),
                Self::Sms(_) => crate::sms::queue_placement(context, placement),
                Self::Channel(_) => placement.resolve(context.services(), None, None),
            }
        }
    }

    /// A package channel's message with its route, which hides the channel's types.
    pub trait Outgoing: fmt::Debug + Send {
        fn send(self: Box<Self>) -> BoxFuture<'static, Result<()>>;

        fn queue(
            self: Box<Self>,
            display_name: &'static str,
            connection: String,
            queue: String,
            delay: Option<Moment>,
        ) -> BoxFuture<'static, Result<()>>;

        /// The message, for the fake, with a summary that lists it in assertion failures.
        fn into_recorded(self: Box<Self>) -> ChannelMessage;
    }

    struct Message<C: super::Channel> {
        route: C::Route,
        message: C::Message,
    }

    impl<C: super::Channel> fmt::Debug for Message<C> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_tuple("Message").field(&C::NAME).finish_non_exhaustive()
        }
    }

    impl<C: super::Channel> Outgoing for Message<C> {
        fn send(self: Box<Self>) -> BoxFuture<'static, Result<()>> {
            Box::pin(C::send(self.route, self.message))
        }

        fn queue(
            self: Box<Self>,
            display_name: &'static str,
            connection: String,
            queue: String,
            delay: Option<Moment>,
        ) -> BoxFuture<'static, Result<()>> {
            Box::pin(async move {
                let job = super::__Deliver::<C> {
                    payload: crate::crypt::encrypt((&self.route, &self.message))?,
                    channel: PhantomData,
                };
                super::delivery::dispatch(job, Some(display_name), connection, queue, delay, None).await
            })
        }

        fn into_recorded(self: Box<Self>) -> ChannelMessage {
            let summary = format!(
                "{} to {}: {}",
                C::NAME,
                serde_json::to_string(&self.route).unwrap_or_default(),
                serde_json::to_string(&self.message).unwrap_or_default(),
            );

            ChannelMessage {
                channel: C::NAME,
                message: Arc::new(self.message),
                summary,
            }
        }
    }

    #[derive(Clone)]
    pub struct ChannelMessage {
        pub channel: &'static str,
        pub message: Arc<dyn Any + Send + Sync>,
        pub summary: String,
    }

    impl fmt::Debug for ChannelMessage {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.summary)
        }
    }

    pub type Prepare<T, N> = fn(&T, &N, &Context) -> Result<Option<Prepared>>;

    /// Where one channel reaches a notifiable, which the fake uses to tell notifiables apart.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Route {
        Mail(Option<crate::mail::Address>),
        Sms(Option<crate::sms::PhoneNumber>),
        Channel(&'static str, serde_json::Value),
    }

    /// The messages built for one notifiable, with where each listed channel reaches it.
    #[derive(Debug)]
    pub struct Delivery {
        pub routes: Vec<Route>,
        pub messages: Vec<Prepared>,
    }

    pub trait Channel<T, N>: 'static {
        const NAME: &'static str;

        fn route(notifiable: &N) -> Route;

        fn preferred_locale(notifiable: &N) -> Option<String>;

        /// Build the notifiable's message, or `None` when the notifiable can't receive the channel.
        fn prepare(notification: &T, notifiable: &N, context: &Context) -> Result<Option<Prepared>>;
    }

    impl<T: ToMail<N>, N: ReceivesMail> Channel<T, N> for Mail {
        const NAME: &'static str = "mail";

        fn route(notifiable: &N) -> Route {
            Route::Mail(notifiable.mail_address())
        }

        fn preferred_locale(notifiable: &N) -> Option<String> {
            ReceivesMail::preferred_locale(notifiable)
        }

        fn prepare(notification: &T, notifiable: &N, context: &Context) -> Result<Option<Prepared>> {
            let Some(address) = notifiable.mail_address() else {
                return Ok(None);
            };
            let mailable = notification.mail(notifiable)?;

            crate::mail::to(address)
                .render(context, mailable)
                .map(|email| Some(Prepared::Mail(Box::new(email))))
        }
    }

    impl<T: ToSms<N>, N: ReceivesSms> Channel<T, N> for Sms {
        const NAME: &'static str = "sms";

        fn route(notifiable: &N) -> Route {
            Route::Sms(notifiable.sms_number())
        }

        fn preferred_locale(notifiable: &N) -> Option<String> {
            ReceivesSms::preferred_locale(notifiable)
        }

        fn prepare(notification: &T, notifiable: &N, context: &Context) -> Result<Option<Prepared>> {
            let Some(number) = notifiable.sms_number() else {
                return Ok(None);
            };
            let message = notification.sms(notifiable)?;

            crate::sms::to(number)
                .render(context, message.into())
                .map(|sms| Some(Prepared::Sms(sms)))
        }
    }

    impl<C: super::Channel, T: ToChannel<C, N>, N: Receives<C>> Channel<T, N> for C {
        const NAME: &'static str = C::NAME;

        fn route(notifiable: &N) -> Route {
            let route = serde_json::to_value(<N as Receives<C>>::route(notifiable)).unwrap_or_default();

            Route::Channel(C::NAME, route)
        }

        fn preferred_locale(notifiable: &N) -> Option<String> {
            <N as Receives<C>>::preferred_locale(notifiable)
        }

        fn prepare(notification: &T, notifiable: &N, _: &Context) -> Result<Option<Prepared>> {
            let Some(route) = <N as Receives<C>>::route(notifiable) else {
                return Ok(None);
            };
            let message = <T as ToChannel<C, N>>::message(notification, notifiable)?.into();
            <C as super::Channel>::check(&message)?;

            Ok(Some(Prepared::Channel(Box::new(Message::<C> { route, message }))))
        }
    }

    pub trait Channels<T, N> {
        fn add_all(selected: &mut Selected<T, N>);

        fn routes(notifiable: &N) -> Vec<Route>;
    }

    impl<T, N> Channels<T, N> for Mail
    where
        Self: super::Delivers<T, N>,
    {
        fn add_all(selected: &mut Selected<T, N>) {
            selected.push::<Self>();
        }

        fn routes(notifiable: &N) -> Vec<Route> {
            vec![<Self as Channel<T, N>>::route(notifiable)]
        }
    }

    impl<T, N> Channels<T, N> for Sms
    where
        Self: super::Delivers<T, N>,
    {
        fn add_all(selected: &mut Selected<T, N>) {
            selected.push::<Self>();
        }

        fn routes(notifiable: &N) -> Vec<Route> {
            vec![<Self as Channel<T, N>>::route(notifiable)]
        }
    }

    impl<C: super::Channel, T, N> Channels<T, N> for C
    where
        Self: super::Delivers<T, N>,
    {
        fn add_all(selected: &mut Selected<T, N>) {
            selected.push::<Self>();
        }

        fn routes(notifiable: &N) -> Vec<Route> {
            vec![<Self as Channel<T, N>>::route(notifiable)]
        }
    }

    macro_rules! tuples {
        ($($channel:ident),+) => {
            impl<T, N, $($channel: super::Delivers<T, N>),+> Channels<T, N> for ($($channel,)+) {
                fn add_all(selected: &mut Selected<T, N>) {
                    $(selected.push::<$channel>();)+
                }

                fn routes(notifiable: &N) -> Vec<Route> {
                    vec![$(<$channel as Channel<T, N>>::route(notifiable)),+]
                }
            }
        };
    }

    tuples!(A);
    tuples!(A, B);
    tuples!(A, B, C);
    tuples!(A, B, C, D);
}

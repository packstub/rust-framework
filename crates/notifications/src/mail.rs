//! `laravel::mail`, which the `laravel-rust` package documents.

pub(crate) use laravel_core::mail::address;
#[doc(hidden)]
pub mod attachment;
mod drivers;
mod email;
mod fake;
mod message;
#[doc(hidden)]
pub mod pending;
mod recipients;
pub mod resend;
#[cfg(feature = "ses")]
mod ses;
mod subject;
mod text;
mod transport;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use crate::Result;
use crate::config::mail::{Mail as MailConfig, MailerConfig};
use crate::container::{Container, Inject};
use crate::context::{Context, Internals};

pub use self::address::{Address, Recipients};
pub use self::attachment::Attachment;
#[doc(hidden)]
pub use self::drivers::Factories;
pub use self::drivers::{Drivers, DriversInternals, MailerDefinition};
pub use self::email::{Email, SentMessage, TransportOption};
pub use self::fake::{MailFake, QueuedEmail, SentEmail, fake};
pub use self::message::{Body, Mailable, Message};

pub(crate) use self::fake::Built;
pub use self::pending::{PendingMail, PendingQueue, PendingSend};
pub(crate) use self::pending::{Rendered, queue_placement, queue_retries};
#[doc(hidden)]
pub use self::subject::__subject;
pub use self::transport::Transport;
/// Derive [`Mailable`] for a struct whose fields are its view's data.
///
/// ```no_run
/// use laravel::mail::{self, Attachment, Mailable};
///
/// #[derive(Mailable)]
/// #[mail(subject = "Order #{order_id} has shipped")]
/// pub struct OrderShipped {
///     pub order_id: u64,
///     pub tracking_url: String,
///     #[mail(attach)]
///     pub invoice: Attachment,
/// }
///
/// # async fn example(invoice: Attachment) -> laravel::Result<()> {
/// let tracking_url = "https://acme.test/track/42".to_owned();
///
/// mail::to("taylor@laravel.com")
///     .queue(OrderShipped { order_id: 42, tracking_url, invoice })
///     .await?;
/// # Ok(()) }
/// ```
///
/// The message's view is `mail.order-shipped`, named after the struct in kebab case. The view
/// receives each field under its name, as `{{ order_id }}` and `{{ tracking_url }}`, so every field
/// type must implement `Serialize`. The derive passes the view to [`Message::view`], which renders
/// the HTML body and generates the text body.
///
/// These options go on the struct, in `#[mail(..)]`:
///
/// | Option | Sets | Default |
/// | --- | --- | --- |
/// | `view = "mail.shipped"` | The view | `mail.` and the struct's name in kebab case |
/// | `text = "mail.shipped-text"` | A view for the text body. Without `view`, the message has no HTML body | Text generated from the view |
/// | `subject = "Order #{order_id}"` | The subject. Each `{field}` placeholder shows that field with `Display`, and accepts format specs such as `{total:.2}`. It names a field of the struct itself, not a path such as `{order.id}`. A translation's key is the subject as written, with its placeholders | The struct's name as words, such as `Order Shipped` |
/// | `subject = Self::subject` | The subject, from a function that takes `&self` and returns a `String` or `&str`. It runs in the email's language, so it may translate the subject itself | |
///
/// These options go on a field:
///
/// | Option | Adds the field as | The view receives it |
/// | --- | --- | --- |
/// | `#[mail(to)]`, `cc`, `bcc`, `reply_to` | Recipients, such as a `User` with `From<&User> for Address` | Yes |
/// | `#[mail(attach)]` | An [`Attachment`] | No |
///
/// When a send names recipients, as `mail::to(&user)` does, the email goes to them and to the
/// recipients from the fields. Compute values such as URLs in a constructor. The constructor runs
/// in the sender's context, as `build` does. To set tags, headers, or other message fields,
/// implement [`Mailable`] yourself.
pub use laravel_rust_queue_macros::Mailable;

use self::transport::{ErasedTransport, FailoverTransport, LazyTransport, LogTransport, Mailer};

/// Start an email to these recipients.
///
/// You may add more recipients with [`cc`](PendingMail::cc) and [`bcc`](PendingMail::bcc). Then
/// pass a [`Mailable`] to [`send`](PendingMail::send), [`queue`](PendingMail::queue), or
/// [`send_background`](PendingMail::send_background).
///
/// ```no_run
/// use laravel::mail::{self, Message};
///
/// # async fn example() -> laravel::Result<()> {
/// mail::to(("taylor@laravel.com", "Taylor Otwell"))
///     .bcc("audit@example.com")
///     .send(Message::new().subject("Welcome").text("Thanks for signing up."))
///     .await?;
/// # Ok(()) }
/// ```
pub fn to(recipients: impl Recipients) -> PendingMail {
    PendingMail::new().to(recipients)
}

/// Start an email that the named mailer sends instead of the default mailer.
///
/// If no mailer has this name, the send fails.
///
/// ```no_run
/// use laravel::mail::{self, Message};
///
/// # async fn example() -> laravel::Result<()> {
/// mail::mailer("ses").to("taylor@laravel.com").send(Message::new().text("Hi")).await?;
/// # Ok(()) }
/// ```
pub fn mailer(name: impl Into<String>) -> PendingMail {
    PendingMail::new().mailer(name)
}

/// Start an email in this language, for a mailable that sets its own recipients.
///
/// It works as [`PendingMail::locale`] does.
///
/// ```no_run
/// use laravel::mail::{self, Message};
/// use laravel::view::{data, view};
///
/// # async fn example() -> laravel::Result<()> {
/// let message = Message::new().to("taylor@laravel.com").view(view("mail.welcome", data! {}));
///
/// mail::locale("es").queue(message).await?;
/// # Ok(()) }
/// ```
pub fn locale(locale: impl Into<String>) -> PendingMail {
    PendingMail::new().locale(locale)
}

/// Send a mailable that sets its own recipients now, and wait for the provider.
///
/// Awaiting it works as [`PendingMail::send`] does.
#[track_caller]
pub fn send<M: Mailable>(mailable: M) -> PendingSend<M> {
    PendingMail::new().send(mailable)
}

/// Queue a mailable that sets its own recipients for a worker to send.
///
/// Awaiting it works as [`PendingMail::queue`] does.
#[track_caller]
pub fn queue<M: Mailable>(mailable: M) -> PendingQueue<M> {
    PendingMail::new().queue(mailable)
}

/// Send a mailable that sets its own recipients in the background, without waiting for the
/// provider.
///
/// The send works as [`PendingMail::send_background`] does.
///
/// # Errors
///
/// Fails for the same reasons as [`PendingMail::send_background`], such as a mailable that can't
/// render or an email with no recipients.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn send_background<M: Mailable>(mailable: M) -> Result<()> {
    PendingMail::new().send_background(mailable)
}

/// Render a mailable into the [`Email`] a transport would receive, without sending it. Use it to
/// preview an email or test a mailable on its own.
///
/// ```no_run
/// use laravel::mail::{self, Message};
///
/// # fn example() -> laravel::Result<()> {
/// let email = mail::render(Message::new().subject("Hi").html("<p>Hello</p>"))?;
///
/// assert_eq!(email.subject(), "Hi");
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Fails when the mailable can't be built, a view can't render, or a field is invalid. An email
/// without recipients still renders.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
#[expect(
    clippy::needless_pass_by_value,
    reason = "takes the mailable as `send` and `queue` do, so a preview reads like a send"
)]
pub fn render<M: Mailable>(mailable: M) -> Result<Email> {
    let context = Context::expect("laravel::mail::render()");

    pending::render(&context, &mailable, message::Envelope::default())
}

/// Reject text that would break a header onto another line.
fn check_line(value: &str, what: &str) -> Result<()> {
    if value.chars().any(|c| c.is_control() && c != '\t') {
        return Err(crate::error::fail(format!(
            "{what} `{}` can't contain line breaks or control characters",
            value.escape_debug()
        )));
    }

    Ok(())
}

/// Accept only the characters that both Resend and SES allow in tag names and values.
fn check_token(value: &str, what: &str) -> Result<()> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if !valid {
        return Err(crate::error::fail(format!(
            "{what} `{}` must be 1 to 256 ASCII letters, digits, `_`, or `-`",
            value.escape_debug()
        )));
    }

    Ok(())
}

/// The application's mailers by name, built at startup.
///
/// A custom driver's factory runs on the first send through its mailer.
pub struct MailManager {
    default: String,
    mailers: BTreeMap<String, Mailer>,
    fakes: Arc<fake::Fakes>,
}

impl MailManager {
    pub fn new(config: &MailConfig, drivers: &Factories, services: &Container) -> Self {
        let mut mailers = BTreeMap::new();
        for name in config.mailers.keys() {
            build(name, config, drivers, services, &mut mailers);
        }

        Self {
            default: config.default.clone(),
            mailers,
            fakes: Arc::default(),
        }
    }

    fn of(context: &Context) -> Inject<Self> {
        Inject::from(
            context
                .services()
                .built()
                .expect("the application registers its mail manager as an instance"),
        )
    }

    fn mailer(&self, name: &str) -> Result<&Mailer> {
        self.mailers
            .get(name)
            .ok_or_else(|| crate::error::fail(format!("mailer `{name}` isn't defined")))
    }
}

/// Build the named mailer and, first, the mailers it fails over to. Startup has checked that
/// every driver is registered and every failover mailer is defined, without cycles.
fn build(
    name: &str,
    config: &MailConfig,
    drivers: &Factories,
    services: &Container,
    mailers: &mut BTreeMap<String, Mailer>,
) -> Mailer {
    if let Some(mailer) = mailers.get(name) {
        return mailer.clone();
    }
    let settings = &config.mailers[name];
    let driver = settings.driver().to_ascii_lowercase();
    let transport: Arc<dyn ErasedTransport> = if let Some(factory) = drivers.0.get(&driver) {
        Arc::new(LazyTransport::new(
            format!("mailer `{name}`"),
            MailerDefinition::new(name, settings.clone()),
            Arc::clone(factory),
            services.clone(),
        ))
    } else {
        match settings {
            MailerConfig::Resend(settings) => Arc::new(resend::ResendTransport::new(settings.clone())),
            #[cfg(feature = "ses")]
            MailerConfig::Ses(settings) => Arc::new(ses::SesTransport::new(settings.clone())),
            #[cfg(not(feature = "ses"))]
            MailerConfig::Ses(_) => Arc::new(transport::SesUnavailable(name.to_owned())),
            MailerConfig::Log => Arc::new(LogTransport),
            MailerConfig::Failover(failover) => {
                let members = failover
                    .mailers
                    .iter()
                    .map(|member| build(member, config, drivers, services, mailers))
                    .collect();
                Arc::new(FailoverTransport::new(name, members))
            }
            MailerConfig::Custom(_) => unreachable!("startup rejects mailers whose driver isn't registered"),
            _ => unreachable!("every mailer the configuration defines is handled above"),
        }
    };
    let mailer = Mailer {
        name: name.into(),
        driver: driver.into(),
        transport,
    };
    mailers.insert(name.to_owned(), mailer.clone());

    mailer
}

impl fmt::Debug for MailManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MailManager")
            .field("default", &self.default)
            .field("mailers", &self.mailers.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

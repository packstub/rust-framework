use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use tracing::Instrument;

use super::drivers::MailerDefinition;
use super::{Email, SentMessage};
use crate::Result;
use crate::container::LazyDriver;
use crate::foundation::telemetry::MAIL_TARGET;

/// Sends rendered email through a provider.
///
/// Every mailer sends its email through a `Transport`.
///
/// Laravel has Resend, SES, log, and failover transports. A package adds another by
/// implementing this trait and registering a named factory with
/// [`Drivers::extend`](super::Drivers::extend):
///
/// ```
/// use laravel::mail::{Email, SentMessage, Transport};
///
/// struct PostmarkTransport { token: String }
///
/// impl Transport for PostmarkTransport {
///     async fn send(&self, email: &Email) -> laravel::Result<SentMessage> {
///         // POST https://api.postmarkapp.com/email...
///         # let _ = (&self.token, email);
///         Ok(SentMessage::new("b7bc2f4a-e38e-4336-af7d-e6c392c2f817"))
///     }
/// }
/// ```
///
/// The email arrives rendered and checked, and Laravel has already read its storage and local
/// attachments. Laravel wraps each call in a `mail.send` span, so a transport needs no tracing of
/// its own. If an error carries a [`Refused`](crate::queue::Refused), or an HTTP client response
/// with a 4xx status other than 408, 409, or 429, a queued email fails without another attempt.
pub trait Transport: Send + Sync + 'static {
    /// Send the email and report the provider's message ID, if the provider returns one.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't be reached or doesn't accept the email.
    fn send(&self, email: &Email) -> impl Future<Output = Result<SentMessage>> + Send;
}

pub(super) trait ErasedTransport: Send + Sync + 'static {
    fn send<'a>(&'a self, email: &'a Email) -> BoxFuture<'a, Result<SentMessage>>;
}

impl<T: Transport> ErasedTransport for T {
    fn send<'a>(&'a self, email: &'a Email) -> BoxFuture<'a, Result<SentMessage>> {
        Box::pin(Transport::send(self, email))
    }
}

/// A mailer by name, with the transport that sends its email.
#[derive(Clone)]
pub(crate) struct Mailer {
    pub(super) name: Arc<str>,
    pub(super) driver: Arc<str>,
    pub(super) transport: Arc<dyn ErasedTransport>,
}

impl std::fmt::Debug for Mailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mailer")
            .field("name", &self.name)
            .field("driver", &self.driver)
            .finish_non_exhaustive()
    }
}

impl Mailer {
    /// Read the email's storage and local attachments, then send it.
    pub(super) async fn deliver(&self, mut email: Email) -> Result<SentMessage> {
        let span = self.span(&email);
        let sent = async {
            let mut remaining = super::attachment::LIMIT;
            for attachment in &mut email.attachments {
                attachment.load(&mut remaining).await?;
            }

            self.transport.send(&email).await
        }
        .instrument(span.clone())
        .await;
        finish(&span, &sent);
        if let Ok(sent) = &sent {
            span.in_scope(|| {
                tracing::debug!(
                    target: MAIL_TARGET,
                    mailer = %self.name,
                    id = email.id(),
                    provider_id = sent.id(),
                    "Mail sent",
                );
            });
        }

        sent
    }

    /// Send an email whose attachments are already read, as a failover mailer does.
    pub(super) async fn send(&self, email: &Email) -> Result<SentMessage> {
        let span = self.span(email);
        let sent = self.transport.send(email).instrument(span.clone()).await;
        finish(&span, &sent);

        sent
    }

    fn span(&self, email: &Email) -> tracing::Span {
        tracing::debug_span!(
            target: MAIL_TARGET,
            "mail",
            otel.name = "mail.send",
            sentry.name = "mail.send",
            sentry.op = "mail.send",
            otel.kind = "client",
            otel.status_code = tracing::field::Empty,
            mail.mailer = %self.name,
            mail.transport = %self.driver,
            mail.message.id = %email.id(),
            mail.recipients = email.recipient_count(),
            mail.provider.message_id = tracing::field::Empty,
        )
    }
}

fn finish(span: &tracing::Span, sent: &Result<SentMessage>) {
    match sent {
        Ok(sent) => {
            if let Some(id) = sent.id() {
                span.record("mail.provider.message_id", id);
            }
        }
        Err(error) => crate::foundation::telemetry::fail(span, error),
    }
}

/// Writes each email to the log instead of sending it.
pub(super) struct LogTransport;

impl Transport for LogTransport {
    async fn send(&self, email: &Email) -> Result<SentMessage> {
        let recipients =
            |addresses: &[super::Address]| addresses.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        tracing::info!(
            target: MAIL_TARGET,
            id = email.id(),
            from = %email.from(),
            to = recipients(email.to()),
            cc = recipients(email.cc()),
            bcc = recipients(email.bcc()),
            subject = email.subject(),
            attachments = email.attachments().len(),
            text = email.text(),
            "Mail logged",
        );
        if let Some(html) = email.html() {
            tracing::debug!(
                target: MAIL_TARGET,
                id = email.id(),
                html,
                "Mail logged HTML",
            );
        }

        Ok(SentMessage::default())
    }
}

/// Refuses each email, for an SES mailer in a build without the `ses` feature, so a failover
/// mailer moves on to its next mailer.
#[cfg(not(feature = "ses"))]
pub(super) struct SesUnavailable(pub(super) String);

#[cfg(not(feature = "ses"))]
impl Transport for SesUnavailable {
    async fn send(&self, _: &Email) -> Result<SentMessage> {
        Err(crate::Error::new(
            500,
            crate::queue::Refused::new(format!("mailer `{}` needs the `ses` feature", self.0)),
        ))
    }
}

/// Tries each mailer in order and returns the first success, or the last error.
pub(super) struct FailoverTransport {
    name: String,
    mailers: Vec<Mailer>,
}

impl FailoverTransport {
    pub(super) fn new(name: &str, mailers: Vec<Mailer>) -> Self {
        Self {
            name: name.to_owned(),
            mailers,
        }
    }
}

impl Transport for FailoverTransport {
    async fn send(&self, email: &Email) -> Result<SentMessage> {
        let mut failure = None;
        for mailer in &self.mailers {
            match mailer.send(email).await {
                Ok(sent) => return Ok(sent),
                Err(error) => {
                    crate::foundation::telemetry::logging(&error, || {
                        tracing::warn!(
                            target: MAIL_TARGET,
                            failover = %self.name,
                            mailer = %mailer.name,
                            error = %error,
                            "Mailer failed, trying the next one",
                        )
                    });
                    failure = Some(error);
                }
            }
        }

        Err(failure.expect("a failover mailer has at least one mailer"))
    }
}

/// A custom transport, created by its driver's factory on the mailer's first send. A failed
/// factory runs again on the next send.
pub(super) type LazyTransport = LazyDriver<MailerDefinition, Arc<dyn ErasedTransport>>;

impl ErasedTransport for LazyTransport {
    fn send<'a>(&'a self, email: &'a Email) -> BoxFuture<'a, Result<SentMessage>> {
        Box::pin(async move { self.get().await?.send(email).await })
    }
}

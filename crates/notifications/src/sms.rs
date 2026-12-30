//! `laravel::sms`, which the `laravel-rust` package documents.

mod fake;
mod message;
#[doc(hidden)]
pub mod pending;
mod telnyx;

use tracing::Instrument;

use crate::Result;
use crate::config::Config;
use crate::config::sms::SenderConfig;
use crate::foundation::telemetry::SMS_TARGET;

#[doc(hidden)]
pub use self::fake::Fakes;
pub use self::fake::{QueuedSms, SmsFake, fake};
pub use self::message::{Message, PhoneNumber, SentSms, Sms};
pub use self::pending::{PendingQueue, PendingSend, PendingSms};
pub(crate) use self::pending::{Rendered, queue_placement};

/// Start a text message to this number.
///
/// Pass the message to [`send`](PendingSms::send) or [`queue`](PendingSms::queue).
///
/// ```no_run
/// use laravel::sms;
///
/// # async fn example() -> laravel::Result<()> {
/// sms::to("+15555550123").send("Your table is ready.").await?;
/// # Ok(()) }
/// ```
pub fn to(number: impl Into<PhoneNumber>) -> PendingSms {
    PendingSms::new(number.into())
}

/// Check that the default sender is defined and the SMS queue connection exists, at startup.
///
/// # Errors
///
/// Returns an error when the default sender isn't defined or its queue connection isn't defined.
pub fn validate(config: &Config) -> Result<(), String> {
    let sms = &config.sms;
    if !sms.senders.contains_key(&sms.default) {
        return Err(format!("default SMS sender `{}` isn't defined", sms.default));
    }
    if let Some(connection) = &sms.queue_connection
        && !config.queue.connections.contains_key(connection)
    {
        return Err(format!("SMS queue connection `{connection}` isn't configured"));
    }

    Ok(())
}

/// Send the message through the named sender in an `sms.send` span.
async fn deliver(name: &str, sender: &SenderConfig, sms: &Sms) -> Result<SentSms> {
    let driver = match sender {
        SenderConfig::Telnyx(_) => "telnyx",
        SenderConfig::Log => "log",
        _ => unreachable!("every SMS sender the configuration defines is handled above"),
    };
    let span = tracing::debug_span!(
        target: SMS_TARGET,
        "sms",
        otel.name = "sms.send",
        sentry.name = "sms.send",
        sentry.op = "sms.send",
        otel.kind = "client",
        otel.status_code = tracing::field::Empty,
        sms.sender = name,
        sms.driver = driver,
        sms.message.id = %sms.id(),
        sms.provider.message_id = tracing::field::Empty,
    );
    let sent = match sender {
        SenderConfig::Telnyx(settings) => telnyx::send(settings, sms).instrument(span.clone()).await,
        SenderConfig::Log => Ok(span.in_scope(|| log(sms))),
        _ => unreachable!("every SMS sender the configuration defines is handled above"),
    };

    match &sent {
        Ok(sent) => {
            if let Some(id) = sent.id() {
                span.record("sms.provider.message_id", id);
            }
            span.in_scope(|| {
                tracing::debug!(
                    target: SMS_TARGET,
                    sender = name,
                    id = sms.id(),
                    provider_id = sent.id(),
                    "SMS sent",
                );
            });
        }
        Err(error) => crate::foundation::telemetry::fail(&span, error),
    }

    sent
}

/// Write the message to the log instead of sending it, with its text only at `debug`.
fn log(sms: &Sms) -> SentSms {
    tracing::info!(target: SMS_TARGET, id = sms.id(), from = sms.from(), to = %sms.to(), "SMS logged");
    tracing::debug!(target: SMS_TARGET, id = sms.id(), text = sms.text(), "SMS logged text");

    SentSms::default()
}

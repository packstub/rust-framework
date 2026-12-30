//! The `sms` configuration section, which holds the named SMS senders, the default `from` number,
//! and the queue that delivers queued messages.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use super::Env;
use crate::time::ExactDuration;

/// The default `from` number and the named SMS senders.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `SMS_SENDER` | `log` |
/// | `from` | `SMS_FROM` | None |
/// | `queue_connection` | `SMS_QUEUE_CONNECTION` | The default queue connection |
/// | `queue` | `SMS_QUEUE` | The queue connection's default queue |
/// | `senders` | | `telnyx` and `log` |
///
/// The `telnyx` sender reads `TELNYX_KEY`, or `TELNYX_API_KEY` when `TELNYX_KEY` isn't set, and
/// `TELNYX_MESSAGING_PROFILE_ID`. Reading the configuration doesn't contact Telnyx.
///
/// ```
/// use laravel::config::sms::{Sms, Telnyx};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn sms(env: &Env) -> Sms {
///     let mut sms = Sms::from_env(env);
///
///     sms.add_sender(
///         "alerts",
///         Telnyx::new("KEY_ALERTS").messaging_profile_id("40017f8e-49bd-4f6a-a7a2-9c1b5d7a2f61"),
///     );
///
///     sms
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Sms {
    /// The name of the sender that [`laravel::sms`](crate::sms) uses when a send doesn't name one.
    pub default: String,
    /// The number or sender ID that messages come from, unless the sender or the message sets its
    /// own `from` value.
    pub from: Option<String>,
    /// The queue connection for queued messages, or `None` for the default queue connection.
    pub queue_connection: Option<String>,
    /// The queue for queued messages, or `None` for the queue connection's default queue.
    pub queue: Option<String>,
    /// The senders, keyed by name.
    pub senders: BTreeMap<String, SenderConfig>,
}

impl Default for Sms {
    fn default() -> Self {
        let mut sms = Self {
            default: "log".into(),
            from: None,
            queue_connection: None,
            queue: None,
            senders: BTreeMap::new(),
        };
        sms.add_sender("telnyx", Telnyx::new(""))
            .add_sender("log", SenderConfig::Log);

        sms
    }
}

impl Sms {
    /// Reads the section from the environment, starting from its defaults.
    pub fn from_env(env: &Env) -> Self {
        let sms = Self::default();
        let mut sms = Self {
            default: env.get("SMS_SENDER").unwrap_or(sms.default),
            from: env.get("SMS_FROM"),
            queue_connection: env.get("SMS_QUEUE_CONNECTION"),
            queue: env.get("SMS_QUEUE"),
            ..sms
        };
        sms.add_sender("telnyx", Telnyx::from_env(env));

        sms
    }

    /// Adds a named sender, replacing any sender with the same name.
    ///
    /// ```
    /// use laravel::config::sms::{Sms, Telnyx};
    ///
    /// let mut sms = Sms::default();
    /// sms.add_sender("marketing", Telnyx::new("KEY_MARKETING"));
    /// ```
    pub fn add_sender(&mut self, name: impl Into<String>, sender: impl Into<SenderConfig>) -> &mut Self {
        self.senders.insert(name.into(), sender.into());

        self
    }
}

/// How a named sender sends messages.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SenderConfig {
    /// Sends messages through Telnyx's messaging API.
    Telnyx(Telnyx),
    /// Writes messages to the application's log, and sends nothing. The sender logs each
    /// message's `from` value, recipient, and ID at the `info` level, and its text at the `debug`
    /// level.
    Log,
}

/// A sender that sends messages through Telnyx's `POST /v2/messages` endpoint.
///
/// Telnyx needs a `from` number, a messaging profile, or both. With only a messaging profile,
/// Telnyx sends from the profile's number pool. When both are set, each request sends both. The
/// `from` number is the message's own `from` value. If the message has none, the sender uses its
/// [`from`](Self::from) field, and then `SMS_FROM`.
///
/// Each request sends the API key as a bearer token, and the message's ID as its
/// `Idempotency-Key`. For up to 24 hours, when a retry repeats a request that Telnyx already
/// accepted, Telnyx returns its first response instead of sending the message again.
///
/// ```
/// use laravel::config::sms::Telnyx;
///
/// let telnyx = Telnyx::new("KEY0123")
///     .messaging_profile_id("40017f8e-49bd-4f6a-a7a2-9c1b5d7a2f61")
///     .from("+15555550150");
/// ```
#[derive(Clone)]
pub struct Telnyx {
    /// The API key. The `Debug` output never includes it.
    pub key: String,
    /// The messaging profile that sends each message, or `None` to send with only a `from`
    /// number.
    pub messaging_profile_id: Option<String>,
    /// The number or sender ID that this sender's messages come from, in place of `SMS_FROM`.
    pub from: Option<String>,
    /// The API's origin. The default is `https://api.telnyx.com`. Change it for a test server or
    /// a proxy.
    pub endpoint: String,
    /// How long one request may take. The default is ten seconds.
    pub timeout: ExactDuration,
}

impl Telnyx {
    /// Returns a sender that uses the given API key, no messaging profile, the endpoint
    /// `https://api.telnyx.com`, and a ten-second timeout.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            messaging_profile_id: None,
            from: None,
            endpoint: "https://api.telnyx.com".into(),
            timeout: ExactDuration::new(Duration::from_secs(10)),
        }
    }

    /// Returns a sender that reads its key from `TELNYX_KEY`, or from `TELNYX_API_KEY` when
    /// `TELNYX_KEY` isn't set. It also reads `TELNYX_MESSAGING_PROFILE_ID` when that variable is
    /// set.
    pub fn from_env(env: &Env) -> Self {
        Self {
            messaging_profile_id: env.get("TELNYX_MESSAGING_PROFILE_ID"),
            ..Self::new(
                env.get::<String>("TELNYX_KEY")
                    .or_else(|| env.get("TELNYX_API_KEY"))
                    .unwrap_or_default(),
            )
        }
    }

    /// Sends each message with the given messaging profile.
    #[must_use]
    pub fn messaging_profile_id(mut self, id: impl Into<String>) -> Self {
        self.messaging_profile_id = Some(id.into());
        self
    }

    /// Sends each message from the given number, short code, or sender ID, in place of
    /// `SMS_FROM`. A message's own `from` value still takes precedence.
    #[must_use]
    pub fn from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Sends requests to another origin, such as a proxy.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }
}

impl fmt::Debug for Telnyx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Telnyx")
            .field("key", &"[redacted]")
            .field("messaging_profile_id", &self.messaging_profile_id)
            .field("from", &self.from)
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl From<Telnyx> for SenderConfig {
    fn from(sender: Telnyx) -> Self {
        Self::Telnyx(sender)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_selects_the_sender_number_and_credentials() {
        let env = Env::from_iter([
            ("SMS_SENDER", "telnyx"),
            ("SMS_FROM", "+15555550100"),
            ("SMS_QUEUE", "sms"),
            ("TELNYX_KEY", "KEY0123"),
            ("TELNYX_MESSAGING_PROFILE_ID", "profile-1"),
        ]);
        let sms = Sms::from_env(&env);

        assert_eq!(sms.default, "telnyx");
        assert_eq!(sms.from.as_deref(), Some("+15555550100"));
        assert_eq!(sms.queue.as_deref(), Some("sms"));
        let Some(SenderConfig::Telnyx(telnyx)) = sms.senders.get("telnyx") else {
            panic!("the telnyx sender is defined");
        };
        assert_eq!(
            (telnyx.key.as_str(), telnyx.messaging_profile_id.as_deref()),
            ("KEY0123", Some("profile-1"))
        );
        assert!(!format!("{telnyx:?}").contains("KEY0123"));
    }

    #[test]
    fn telnyx_falls_back_to_telnyx_api_key() {
        let key = |vars: &[(&str, &str)]| Telnyx::from_env(&Env::from_iter(vars.iter().copied())).key;

        assert_eq!(key(&[("TELNYX_API_KEY", "KEY_SDK")]), "KEY_SDK");
        assert_eq!(
            key(&[("TELNYX_KEY", "KEY_LARAVEL"), ("TELNYX_API_KEY", "KEY_SDK")]),
            "KEY_LARAVEL"
        );
    }
}

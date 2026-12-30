//! The `mail` configuration section, which holds the named mailers, the default sender, and the
//! queue that delivers queued email.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::Duration;

use super::app::App;
use super::queue::AwsCredentials;
use super::{__Seconds, DriverSettings, Env};
use crate::mail::address::Address;
use crate::time::ExactDuration;

/// The default sender and the named mailers, each using a transport.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `MAIL_MAILER` | `log` |
/// | `from` | `MAIL_FROM_ADDRESS`, `MAIL_FROM_NAME` | `hello@example.com`, with the application's name |
/// | `queue_connection` | `MAIL_QUEUE_CONNECTION` | The default queue connection |
/// | `queue` | `MAIL_QUEUE` | The connection's default queue |
/// | `tries` | `MAIL_TRIES` | `3` |
/// | `backoff` | `MAIL_BACKOFF`, in seconds, separated by commas | `10,60` |
/// | `logo` | `MAIL_LOGO_URL` | None, so the header shows the application's name |
/// | `mailers` | | `resend`, `ses`, `log`, and a `failover` mailer that tries `resend`, then `ses` |
///
/// The `resend` mailer reads `RESEND_API_KEY`. The `ses` mailer reads the AWS variables that
/// [`Ses::from_env`] lists. Reading the configuration doesn't contact any provider. The default
/// mailer, and every mailer that a failover mailer names, must exist when the application starts.
/// A missing Resend key fails when you send an email, not at startup.
///
/// ```
/// use laravel::config::mail::{Mail, MailerConfig, Resend};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn mail(env: &Env) -> Mail {
///     let mut mail = Mail::from_env(env);
///
///     mail.add_mailer("marketing", Resend::new("re_marketing_key"));
///
///     mail
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Mail {
    /// The name of the mailer that `laravel::mail` uses when a send doesn't name one.
    pub default: String,
    /// The sender of every email that doesn't set its own sender.
    pub from: Address,
    /// The queue connection for queued email, or `None` for the default queue connection.
    pub queue_connection: Option<String>,
    /// The queue for queued email, or `None` for the queue connection's default queue.
    pub queue: Option<String>,
    /// How many times a worker may try to send a queued email that doesn't set its own `tries`.
    pub tries: u32,
    /// How long to wait before each retry of a queued email that doesn't set its own `backoff`, in
    /// order. The last delay repeats once the list runs out.
    pub backoff: Vec<ExactDuration>,
    /// The URL of the image that the `laravel::mail.message` view shows in its header, or `None`
    /// to show the application's name. Mail clients load the image from the URL, so the URL must
    /// be public.
    pub logo: Option<String>,
    /// The mailers, keyed by name.
    pub mailers: BTreeMap<String, MailerConfig>,
}

impl Default for Mail {
    fn default() -> Self {
        let mut mail = Self {
            default: "log".into(),
            from: Address::new("hello@example.com").with_name(App::default().name),
            queue_connection: None,
            queue: None,
            tries: 3,
            backoff: vec![Duration::from_secs(10).into(), Duration::from_secs(60).into()],
            logo: None,
            mailers: BTreeMap::new(),
        };
        mail.add_mailer("resend", Resend::new(""))
            .add_mailer("ses", Ses::new())
            .add_mailer("log", MailerConfig::Log)
            .add_mailer("failover", MailerConfig::failover(["resend", "ses"]));

        mail
    }
}

impl Mail {
    /// Reads the section from the environment, starting from its defaults.
    pub fn from_env(env: &Env) -> Self {
        let mail = Self::default();
        let address = env
            .get::<String>("MAIL_FROM_ADDRESS")
            .unwrap_or_else(|| mail.from.email().to_owned());
        let name = env
            .get::<String>("MAIL_FROM_NAME")
            .or_else(|| env.get("APP_NAME"))
            .unwrap_or_else(|| App::default().name);

        let mut mail = Self {
            default: env.get("MAIL_MAILER").unwrap_or(mail.default),
            from: Address::new(address).with_name(name),
            queue_connection: env.get("MAIL_QUEUE_CONNECTION"),
            queue: env.get("MAIL_QUEUE"),
            tries: env.get("MAIL_TRIES").map_or(mail.tries, NonZeroU32::get),
            backoff: env.get("MAIL_BACKOFF").map_or(mail.backoff, |Backoff(delays)| delays),
            logo: env.get("MAIL_LOGO_URL"),
            ..mail
        };
        mail.add_mailer("resend", Resend::from_env(env))
            .add_mailer("ses", Ses::from_env(env));

        mail
    }

    /// Adds a named mailer, replacing any mailer with the same name.
    ///
    /// ```
    /// use laravel::config::mail::{Mail, MailerConfig, Resend};
    ///
    /// let mut mail = Mail::default();
    /// mail.add_mailer("transactional", Resend::new("re_key"));
    /// mail.add_mailer("postmark", MailerConfig::custom("postmark"));
    /// ```
    pub fn add_mailer(&mut self, name: impl Into<String>, mailer: impl Into<MailerConfig>) -> &mut Self {
        self.mailers.insert(name.into(), mailer.into());

        self
    }
}

/// The delays in `MAIL_BACKOFF`, such as `10,60,600`.
struct Backoff(Vec<ExactDuration>);

impl FromStr for Backoff {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .split(',')
            .map(|delay| delay.trim().parse().map(|__Seconds(delay)| delay.into()))
            .collect::<Result<_, _>>()
            .map(Self)
            .map_err(|_: String| "expected whole seconds separated by commas, such as `10,60,600`".into())
    }
}

/// How a named mailer sends email.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum MailerConfig {
    /// Sends email through Resend's HTTP API.
    Resend(Resend),
    /// Sends email through Amazon SES. Needs the `ses` feature.
    Ses(Ses),
    /// Writes email to the application's log, and sends nothing.
    Log,
    /// Sends email through the first of several other mailers that works. To learn more, read
    /// [`MailerConfig::failover`].
    Failover(FailoverMailer),
    /// Sends email through a transport that the application or a package registers by name. To
    /// learn more, read [`MailerConfig::custom`].
    Custom(CustomMailer),
}

impl MailerConfig {
    /// Returns a mailer that uses a transport registered with
    /// [`Drivers::extend`](crate::mail::Drivers::extend).
    ///
    /// ```
    /// use laravel::config::mail::{Mail, MailerConfig};
    ///
    /// let mut mail = Mail::default();
    /// mail.add_mailer("postmark", MailerConfig::custom("postmark"));
    /// ```
    pub fn custom(driver: impl Into<String>) -> CustomMailer {
        CustomMailer {
            driver: driver.into(),
            settings: None,
        }
    }

    /// Returns a mailer that tries the named mailers in order, and stops at the first mailer that
    /// sends the email.
    ///
    /// When a mailer returns an error, the failover mailer logs a warning with that mailer's name
    /// and the error, and tries the next mailer. If every mailer fails, it returns the last error.
    /// If a provider accepts an email and then times out, the next mailer sends the same email
    /// again.
    ///
    /// ```
    /// use laravel::config::mail::{Mail, MailerConfig};
    ///
    /// let mut mail = Mail::default();
    /// mail.add_mailer("resilient", MailerConfig::failover(["resend", "ses"]));
    /// ```
    pub fn failover(mailers: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Failover(FailoverMailer {
            mailers: mailers.into_iter().map(Into::into).collect(),
        })
    }

    /// Returns the name of the transport that sends the mailer's email.
    #[must_use]
    pub fn driver(&self) -> &str {
        match self {
            Self::Resend(_) => "resend",
            Self::Ses(_) => "ses",
            Self::Log => "log",
            Self::Failover(_) => "failover",
            Self::Custom(mailer) => &mailer.driver,
        }
    }
}

/// A mailer that sends email through Resend's HTTP API, with the `resend` transport.
///
/// Each request sends the email's ID as its `Idempotency-Key`, so a retry after a timeout doesn't
/// send the email twice. When an email has no `text` body, Resend generates one from the HTML.
///
/// ```
/// use laravel::config::mail::Resend;
///
/// let resend = Resend::new("re_123");
/// ```
#[derive(Clone)]
pub struct Resend {
    /// The API key. The `Debug` output never includes it.
    pub key: String,
    /// The API's origin. The default is `https://api.resend.com`. Change it for a test server or
    /// a proxy.
    pub endpoint: String,
    /// How long one request may take. The default is ten seconds.
    pub timeout: ExactDuration,
}

impl Resend {
    /// Returns a mailer that uses the given API key, the endpoint `https://api.resend.com`, and a
    /// ten-second timeout.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            endpoint: "https://api.resend.com".into(),
            timeout: ExactDuration::new(Duration::from_secs(10)),
        }
    }

    /// Returns a mailer that uses the key in `RESEND_API_KEY`, or an empty key when the variable
    /// isn't set. Sending with an empty key fails.
    pub fn from_env(env: &Env) -> Self {
        Self::new(env.get::<String>("RESEND_API_KEY").unwrap_or_default())
    }

    /// Sends requests to another origin, such as a proxy.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }
}

impl fmt::Debug for Resend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resend")
            .field("key", &"[redacted]")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl From<Resend> for MailerConfig {
    fn from(mailer: Resend) -> Self {
        Self::Resend(mailer)
    }
}

/// A mailer that sends email through Amazon SES, with the `ses` transport. Needs the `ses`
/// feature.
///
/// The mailer passes attachments, inline images, and custom headers to SES, and turns tags into
/// SES message tags. SES needs an `html` or `text` body, and sends only the bodies that the email
/// has. SES has no idempotency key, so if a request times out after SES accepts the email, a
/// retry can send the email twice.
///
/// ```
/// use laravel::config::mail::Ses;
///
/// let ses = Ses::new().region("eu-west-1").configuration_set("transactional");
/// ```
#[derive(Debug, Clone, Default)]
pub struct Ses {
    /// The AWS region, or `None` for the region that the AWS SDK finds, such as from
    /// `AWS_REGION`.
    pub region: Option<String>,
    /// Another SES endpoint, such as a local emulator's endpoint.
    pub endpoint: Option<String>,
    /// An access key, or `None` for the credentials that the AWS SDK finds, such as an instance's
    /// role.
    pub credentials: Option<AwsCredentials>,
    /// The configuration set that every email uses, for event publishing and dedicated IP pools.
    pub configuration_set: Option<String>,
}

impl Ses {
    /// Returns a mailer that uses the region and credentials that the AWS SDK finds.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns a mailer that reads these variables when they're set:
    ///
    /// | Variable | Setting |
    /// | --- | --- |
    /// | `AWS_DEFAULT_REGION` | `region` |
    /// | `AWS_ENDPOINT_URL_SESV2` | `endpoint` |
    /// | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | `credentials`, when both the key and the secret are set |
    /// | `SES_CONFIGURATION_SET` | `configuration_set` |
    pub fn from_env(env: &Env) -> Self {
        Self {
            region: env.get("AWS_DEFAULT_REGION"),
            endpoint: env.get("AWS_ENDPOINT_URL_SESV2"),
            credentials: AwsCredentials::from_env(env),
            configuration_set: env.get("SES_CONFIGURATION_SET"),
        }
    }

    /// Sets the AWS region.
    #[must_use]
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Sends requests to another endpoint, such as a local emulator.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Signs requests with the given access key, instead of the credentials that the AWS SDK
    /// finds.
    #[must_use]
    pub fn credentials(mut self, key: impl Into<String>, secret: impl Into<String>) -> Self {
        self.credentials = Some(AwsCredentials::new(key, secret));
        self
    }

    /// Sends every email with the given configuration set.
    #[must_use]
    pub fn configuration_set(mut self, name: impl Into<String>) -> Self {
        self.configuration_set = Some(name.into());
        self
    }
}

impl From<Ses> for MailerConfig {
    fn from(mailer: Ses) -> Self {
        Self::Ses(mailer)
    }
}

/// A mailer that uses other mailers in order, with the `failover` transport.
///
/// [`MailerConfig::failover`] describes how the mailer chooses between them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverMailer {
    /// The names of the mailers to try, first to last.
    pub mailers: Vec<String>,
}

/// A mailer that uses a transport the application or a package registers by name.
///
/// [`MailerConfig::custom`] returns one.
#[derive(Debug, Clone)]
pub struct CustomMailer {
    /// The driver's name, matched case-insensitively.
    pub driver: String,
    /// The mailer's own settings, which the driver's factory reads with
    /// [`MailerDefinition::settings`](crate::mail::MailerDefinition::settings).
    pub settings: Option<DriverSettings>,
}

impl CustomMailer {
    /// Gives the mailer settings of a type that the driver defines, for a driver that several
    /// mailers use with different options.
    ///
    /// ```
    /// use laravel::config::mail::{Mail, MailerConfig};
    ///
    /// #[derive(Debug)]
    /// struct PostmarkSettings {
    ///     stream: String,
    /// }
    ///
    /// let mut mail = Mail::default();
    /// mail.add_mailer(
    ///     "broadcasts",
    ///     MailerConfig::custom("postmark").settings(PostmarkSettings {
    ///         stream: "broadcast".into(),
    ///     }),
    /// );
    /// ```
    #[must_use]
    pub fn settings<T: fmt::Debug + Send + Sync + 'static>(mut self, settings: T) -> Self {
        self.settings = Some(DriverSettings::new(settings));
        self
    }
}

impl From<CustomMailer> for MailerConfig {
    fn from(mailer: CustomMailer) -> Self {
        Self::Custom(mailer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_selects_the_mailer_sender_and_credentials() {
        let env = Env::from_iter([
            ("MAIL_MAILER", "resend"),
            ("MAIL_FROM_ADDRESS", "orders@example.com"),
            ("APP_NAME", "Acme"),
            ("RESEND_API_KEY", "re_123"),
            ("MAIL_QUEUE", "mail"),
            ("MAIL_TRIES", "8"),
            ("MAIL_BACKOFF", "10, 60,600"),
        ]);
        let mail = Mail::from_env(&env);

        assert_eq!(mail.default, "resend");
        assert_eq!(mail.from, Address::new("orders@example.com").with_name("Acme"));
        assert_eq!(mail.queue.as_deref(), Some("mail"));
        assert_eq!(mail.tries, 8);
        assert_eq!(mail.backoff, [10, 60, 600].map(Duration::from_secs));
        let Some(MailerConfig::Resend(resend)) = mail.mailers.get("resend") else {
            panic!("the resend mailer is defined");
        };
        assert_eq!(resend.key, "re_123");
        assert!(!format!("{resend:?}").contains("re_123"));
    }

    #[test]
    fn invalid_tries_and_backoff_are_reported() {
        let env = Env::from_iter([("MAIL_TRIES", "0"), ("MAIL_BACKOFF", "10,1m")]);
        Mail::from_env(&env);

        let problems = env.validate().unwrap_err().to_string();
        assert!(problems.contains("`MAIL_TRIES` is set to `0`"), "{problems}");
        assert!(problems.contains("`MAIL_BACKOFF` is set to `10,1m`"), "{problems}");
    }

    #[test]
    fn the_sender_name_prefers_mail_from_name() {
        let env = Env::from_iter([("APP_NAME", "Acme"), ("MAIL_FROM_NAME", "Acme Orders")]);

        assert_eq!(Mail::from_env(&env).from.name(), Some("Acme Orders"));
    }
}

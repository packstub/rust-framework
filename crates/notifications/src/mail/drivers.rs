use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::Transport;
use super::transport::ErasedTransport;
use crate::config::mail::{CustomMailer, MailerConfig};
use crate::config::{Config, DriverSettings};
use crate::container::Container;
use crate::error::Result;

pub(super) type Factory =
    Arc<dyn Fn(Container, MailerDefinition) -> BoxFuture<'static, Result<Arc<dyn ErasedTransport>>> + Send + Sync>;

pub struct Factories(pub(super) HashMap<String, Factory>);

impl fmt::Debug for Factories {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Factories").finish_non_exhaustive()
    }
}

/// Mail transport factories, registered before the application boots.
///
/// A mailer configured with [`MailerConfig::custom`] names its driver. On the mailer's first send,
/// the driver's factory creates the mailer's transport. A later registration under the same name
/// replaces an earlier one, including the built-in `resend`, `ses`, `log`, and `failover` drivers.
///
/// ```
/// use laravel::Application;
/// use laravel::config::mail::MailerConfig;
/// use laravel::mail::{Email, SentMessage, Transport};
///
/// struct Postmark { token: String }
///
/// impl Transport for Postmark {
///     async fn send(&self, email: &Email) -> laravel::Result<SentMessage> {
///         // POST https://api.postmarkapp.com/email...
///         # let _ = (&self.token, email);
///         Ok(SentMessage::default())
///     }
/// }
///
/// Application::configure()
///     .with_config(|config, _| {
///         config.mail.add_mailer("postmark", MailerConfig::custom("postmark"));
///     })
///     .with_services(|app| {
///         app.mail().extend("postmark", async |_app, _definition| Ok(Postmark { token: "secret".into() }));
///     });
/// ```
///
/// The factory runs once for each mailer that uses the driver and receives that mailer's
/// [`MailerDefinition`]. To configure one driver differently for several mailers, give each mailer
/// its own [settings](crate::config::mail::CustomMailer::settings) and read them with
/// [`MailerDefinition::settings`].
#[derive(Default)]
pub struct Drivers {
    factories: HashMap<String, Factory>,
}

impl fmt::Debug for Drivers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<_> = self.factories.keys().collect();
        names.sort();
        f.debug_struct("Drivers").field("drivers", &names).finish()
    }
}

impl Drivers {
    /// Register a transport factory under a case-insensitive driver name.
    ///
    /// The factory receives the container and the definition of the mailer that needs a
    /// transport. The container has the final configuration and resolves services
    /// asynchronously. The factory runs on the mailer's first send, in its own context, as a
    /// service's factory does. If the factory fails or panics, that send fails, and the next send
    /// calls the factory again.
    pub fn extend<T, F, Fut>(&mut self, name: &str, factory: F) -> &mut Self
    where
        T: Transport,
        F: Fn(Container, MailerDefinition) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        self.factories.insert(
            name.to_ascii_lowercase(),
            Arc::new(move |app, definition| {
                let transport = factory(app, definition);
                Box::pin(async move { Ok(Arc::new(transport.await?) as Arc<dyn ErasedTransport>) })
            }),
        );
        self
    }
}

/// Framework-only helpers on [`Drivers`].
pub trait DriversInternals {
    /// Validates configured custom mail drivers and returns their factories.
    ///
    /// # Errors
    ///
    /// Fails when the default mailer is missing, a custom driver isn't registered, or failover/queue config is invalid.
    fn register(self, config: &Config) -> Result<Factories, String>;
}

impl DriversInternals for Drivers {
    fn register(self, config: &Config) -> Result<Factories, String> {
        let mail = &config.mail;
        if !mail.mailers.contains_key(&mail.default) {
            return Err(format!("default mailer `{}` isn't defined", mail.default));
        }
        for (name, mailer) in &mail.mailers {
            if let MailerConfig::Custom(CustomMailer { driver, .. }) = mailer
                && !self.factories.contains_key(&driver.to_ascii_lowercase())
            {
                return Err(format!(
                    "mailer `{name}` uses driver `{driver}`, which isn't registered"
                ));
            }
        }
        check_failovers(&mail.mailers)?;
        if let Some(connection) = &mail.queue_connection
            && !config.queue.connections.contains_key(connection)
        {
            return Err(format!("mail queue connection `{connection}` isn't configured"));
        }

        Ok(Factories(self.factories))
    }
}

fn check_failovers(mailers: &BTreeMap<String, MailerConfig>) -> Result<(), String> {
    fn visit<'a>(
        name: &'a str,
        mailers: &'a BTreeMap<String, MailerConfig>,
        path: &mut Vec<&'a str>,
    ) -> Result<(), String> {
        let Some(MailerConfig::Failover(failover)) = mailers.get(name) else {
            return Ok(());
        };
        if path.contains(&name) {
            return Err(format!("mailer `{name}` fails over to itself"));
        }
        if failover.mailers.is_empty() {
            return Err(format!("failover mailer `{name}` has no mailers"));
        }

        path.push(name);
        for mailer in &failover.mailers {
            if !mailers.contains_key(mailer) {
                return Err(format!(
                    "failover mailer `{name}` uses mailer `{mailer}`, which isn't defined"
                ));
            }
            visit(mailer, mailers, path)?;
        }
        path.pop();

        Ok(())
    }

    mailers
        .keys()
        .try_for_each(|name| visit(name, mailers, &mut Vec::new()))
}

/// The name and configuration of the mailer that a driver's factory creates a transport for.
#[derive(Debug, Clone)]
pub struct MailerDefinition {
    name: String,
    config: MailerConfig,
}

impl MailerDefinition {
    pub(super) fn new(name: &str, config: MailerConfig) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    /// The mailer's name, as configured.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The mailer's configuration.
    ///
    /// When an application replaces a built-in driver's factory, this holds the built-in
    /// transport's settings.
    #[must_use]
    pub const fn config(&self) -> &MailerConfig {
        &self.config
    }

    /// The mailer's own settings, deserialized as the driver's settings type.
    ///
    /// An application gives these settings with
    /// [`CustomMailer::settings`](crate::config::mail::CustomMailer::settings).
    ///
    /// # Errors
    ///
    /// Fails when the mailer has no settings or its settings are of another type.
    pub fn settings<T: 'static>(&self) -> Result<&T> {
        let settings = match &self.config {
            MailerConfig::Custom(CustomMailer { settings, .. }) => settings.as_ref(),
            _ => None,
        };

        DriverSettings::downcast(settings, format_args!("mailer `{}`", self.name))
    }
}

//! The `broadcasting` configuration section, which holds the named broadcast connections and
//! the queue that delivers broadcast events.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use super::Env;
use crate::time::ExactDuration;

/// The named broadcast connections, and the queue that delivers broadcast events.
///
/// The defaults define the `reverb`, `log`, and `discard` connections, and select `discard`,
/// which delivers nothing. The application refuses to start in these cases:
///
/// - The default connection isn't defined.
/// - The default connection is a Reverb connection with invalid settings.
/// - `queue_connection` names a queue connection that isn't defined.
#[derive(Clone, Debug)]
pub struct Broadcasting {
    /// The name of the connection that broadcasts use, read from `BROADCAST_CONNECTION`. The
    /// default is `discard`, which delivers nothing.
    pub default: String,
    /// The connections, keyed by the names the application gives them.
    pub connections: BTreeMap<String, ConnectionConfig>,
    /// The queue connection for broadcast jobs, read from `BROADCAST_QUEUE_CONNECTION`. `None`
    /// uses the default queue connection.
    pub queue_connection: Option<String>,
    /// The queue for broadcast jobs, read from `BROADCAST_QUEUE`. `None` uses the queue
    /// connection's default queue.
    pub queue: Option<String>,
}

impl Default for Broadcasting {
    fn default() -> Self {
        Self {
            default: "discard".into(),
            connections: BTreeMap::from([
                ("reverb".into(), Reverb::default().into()),
                ("log".into(), ConnectionConfig::Log),
                ("discard".into(), ConnectionConfig::Discard),
            ]),
            queue_connection: None,
            queue: None,
        }
    }
}

impl Broadcasting {
    /// Reads the section from `BROADCAST_CONNECTION`, `BROADCAST_QUEUE_CONNECTION`, and
    /// `BROADCAST_QUEUE`, and reads the `reverb` connection with [`Reverb::from_env`]. A missing
    /// or empty `BROADCAST_CONNECTION` selects `discard`.
    pub fn from_env(env: &Env) -> Self {
        let mut config = Self {
            default: env.get("BROADCAST_CONNECTION").unwrap_or_else(|| "discard".into()),
            queue_connection: env.get("BROADCAST_QUEUE_CONNECTION"),
            queue: env.get("BROADCAST_QUEUE"),
            ..Self::default()
        };
        config.add_connection("reverb", Reverb::from_env(env));

        config
    }

    /// Adds a named connection, replacing any connection with that name.
    ///
    /// ```
    /// use laravel::config::broadcasting::{Broadcasting, Reverb};
    ///
    /// let mut broadcasting = Broadcasting::default();
    /// broadcasting.add_connection("reverb", Reverb::new("app", "key", "secret"));
    /// broadcasting.default = "reverb".into();
    /// ```
    pub fn add_connection(&mut self, name: impl Into<String>, connection: impl Into<ConnectionConfig>) -> &mut Self {
        self.connections.insert(name.into(), connection.into());

        self
    }

    /// Returns the named connection, or an error when it isn't defined or its Reverb settings are
    /// invalid.
    #[doc(hidden)]
    pub fn connection(&self, name: &str) -> Result<&ConnectionConfig, String> {
        let connection = self
            .connections
            .get(name)
            .ok_or_else(|| format!("broadcast connection `{name}` isn't configured"))?;
        if let ConnectionConfig::Reverb(settings) = connection {
            validate(settings)?;
        }

        Ok(connection)
    }
}

/// The transport settings of a named broadcast connection.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum ConnectionConfig {
    /// Publishes events to a Reverb server.
    Reverb(Reverb),
    /// Logs each event's name, channels, payload, and excluded socket at the `info` level, and
    /// publishes nothing.
    Log,
    /// Delivers nothing, and logs nothing.
    Discard,
}

impl From<Reverb> for ConnectionConfig {
    fn from(settings: Reverb) -> Self {
        Self::Reverb(settings)
    }
}

/// The credentials and HTTP endpoint of a Reverb server.
///
/// [`Reverb::default`] and [`Reverb::new`] don't read the environment, and the default
/// credentials are empty. When the default connection is a Reverb connection, the application
/// refuses to start unless the connection meets these conditions:
///
/// - Its app ID, key, and secret are set.
/// - Its endpoint is an HTTP or HTTPS origin.
/// - Its timeout is nonzero.
///
/// The `Debug` output never includes the credentials or the endpoint.
#[derive(Clone)]
pub struct Reverb {
    /// The application ID, which may contain only ASCII letters, digits, underscores, and hyphens.
    pub app_id: String,
    /// The application key that authenticates requests.
    pub key: String,
    /// The secret that signs requests.
    pub secret: String,
    /// The server's HTTP or HTTPS origin, without a path, query, fragment, or credentials.
    pub endpoint: String,
    /// How long each request to the server may take. The default is ten seconds, and the timeout
    /// must be nonzero.
    pub timeout: ExactDuration,
}

impl Default for Reverb {
    fn default() -> Self {
        Self::new("", "", "")
    }
}

impl fmt::Debug for Reverb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reverb")
            .field("app_id", &"[redacted]")
            .field("key", &"[redacted]")
            .field("secret", &"[redacted]")
            .field("endpoint", &"[redacted]")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Reverb {
    /// Returns a connection with the given credentials, the endpoint `http://localhost:8080`, and
    /// a ten-second timeout.
    pub fn new(app_id: impl Into<String>, key: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            app_id: app_id.into(),
            key: key.into(),
            secret: secret.into(),
            endpoint: "http://localhost:8080".into(),
            timeout: Duration::from_secs(10).into(),
        }
    }

    /// Reads the connection from `REVERB_APP_ID`, `REVERB_APP_KEY`, `REVERB_APP_SECRET`,
    /// `REVERB_HOST`, `REVERB_PORT`, and `REVERB_SCHEME`. The host defaults to `localhost`, the
    /// port to `8080`, and the scheme to `http`. You may write an IPv6 host without brackets,
    /// such as `REVERB_HOST=::1`.
    pub fn from_env(env: &Env) -> Self {
        let host = env.get::<String>("REVERB_HOST").unwrap_or_else(|| "localhost".into());
        let host = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{host}]")
        } else {
            host
        };
        let port = env.get::<u16>("REVERB_PORT").unwrap_or(8080);
        let scheme = env.get::<String>("REVERB_SCHEME").unwrap_or_else(|| "http".into());

        Self::new(
            env.get::<String>("REVERB_APP_ID").unwrap_or_default(),
            env.get::<String>("REVERB_APP_KEY").unwrap_or_default(),
            env.get::<String>("REVERB_APP_SECRET").unwrap_or_default(),
        )
        .endpoint(format!("{scheme}://{host}:{port}"))
    }

    /// Sets the HTTP or HTTPS origin that events are published to.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();

        self
    }
}

fn validate(settings: &Reverb) -> Result<(), String> {
    if settings.app_id.is_empty()
        || !settings
            .app_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(
            "Reverb requires an application ID containing only ASCII letters, digits, underscores, or hyphens".into(),
        );
    }

    if settings.key.is_empty() || settings.secret.is_empty() {
        return Err("Reverb requires an application key and secret".into());
    }

    let endpoint = url::Url::parse(&settings.endpoint).map_err(|_| "Reverb requires a valid HTTP or HTTPS origin")?;
    if !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.host_str().is_none()
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path() != "/"
    {
        return Err(
            "Reverb endpoint must be an HTTP or HTTPS origin without credentials, path, query, or fragment".into(),
        );
    }

    if settings.timeout.is_zero() || crate::wasm::Instant::now().checked_add(*settings.timeout).is_none() {
        return Err("Reverb requires a finite, nonzero request timeout".into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_broadcast_and_reverb_environment_settings() {
        let env = Env::from_iter([
            ("BROADCAST_CONNECTION", "reverb"),
            ("BROADCAST_QUEUE_CONNECTION", "redis"),
            ("BROADCAST_QUEUE", "broadcasts"),
            ("REVERB_APP_ID", "app-1"),
            ("REVERB_APP_KEY", "key"),
            ("REVERB_APP_SECRET", "secret"),
            ("REVERB_HOST", "::1"),
            ("REVERB_PORT", "8443"),
            ("REVERB_SCHEME", "https"),
        ]);
        let broadcasting = Broadcasting::from_env(&env);
        let ConnectionConfig::Reverb(settings) = &broadcasting.connections["reverb"] else {
            panic!("expected Reverb settings");
        };

        assert_eq!(broadcasting.default, "reverb");
        assert_eq!(broadcasting.queue_connection.as_deref(), Some("redis"));
        assert_eq!(broadcasting.queue.as_deref(), Some("broadcasts"));
        assert_eq!(settings.app_id, "app-1");
        assert_eq!(settings.key, "key");
        assert_eq!(settings.secret, "secret");
        assert_eq!(settings.endpoint, "https://[::1]:8443");
        assert!(validate(settings).is_ok());
    }

    #[test]
    fn rejects_unsafe_endpoints_and_app_ids_without_exposing_them() {
        for endpoint in [
            "ftp://localhost",
            "https://key:secret@localhost",
            "https://localhost/path",
            "https://localhost?secret=value",
            "https://localhost#secret",
        ] {
            let settings = Reverb::new("app", "key", "secret").endpoint(endpoint);
            let error = validate(&settings).unwrap_err();
            assert!(!error.contains(endpoint));
        }

        for app_id in ["", "../app", "app/id", "app?query", "äpp"] {
            assert!(validate(&Reverb::new(app_id, "key", "secret")).is_err());
        }

        let mut settings = Reverb::new("app", "key", "secret");
        settings.timeout = Duration::ZERO.into();
        assert!(validate(&settings).is_err());
    }

    #[test]
    fn debug_redacts_credentials_including_an_invalid_endpoint() {
        let settings = Reverb::new("unique-app", "unique-key", "unique-secret")
            .endpoint("https://unique-user:unique-password@localhost");
        let debug = format!("{settings:?}");

        for credential in [
            "unique-app",
            "unique-key",
            "unique-secret",
            "unique-user",
            "unique-password",
        ] {
            assert!(!debug.contains(credential));
        }
    }
}

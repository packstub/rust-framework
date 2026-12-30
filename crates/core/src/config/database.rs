//! The `database` configuration section, which holds the named database connections and their
//! pool settings.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;
#[cfg(any(
    feature = "database-sqlite",
    feature = "database-postgres",
    feature = "database-mysql"
))]
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;

use super::Env;
use crate::db::{SqlSafeStr, SqlStr};
use crate::time::ExactDuration;

/// The named database connections, each to SQLite, PostgreSQL, MySQL, or MariaDB.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `DB_CONNECTION` | `postgres` |
/// | `connections` | `DATABASE_URL`, `DB_MAX_CONNECTIONS`, `DB_TIME_PRECISION`, `DB_READ_HOSTS`, `DB_WRITE_URL`, and `DB_STICKY` set up the default connection | None |
///
/// Reading the configuration doesn't open any database connection.
///
/// ```
/// use laravel::config::database::{ConnectionConfig, Database};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn database(env: &Env) -> Database {
///     let mut database = Database::from_env(env);
///
///     database.add_connection(
///         "reporting",
///         ConnectionConfig::new("sqlite://storage/app/reporting.sqlite?mode=rwc"),
///     );
///
///     database
/// }
/// ```
#[derive(Debug, Clone)]
pub struct Database {
    /// The name of the connection that the `laravel::db` helpers use.
    pub default: String,
    /// The connections, keyed by name.
    pub connections: BTreeMap<String, ConnectionConfig>,
}

impl Default for Database {
    fn default() -> Self {
        Self {
            default: "postgres".into(),
            connections: BTreeMap::new(),
        }
    }
}

impl Database {
    /// Reads the section from the environment, starting from its defaults.
    pub fn from_env(env: &Env) -> Self {
        let mut database = Self::default();
        database.default = env.get("DB_CONNECTION").unwrap_or(database.default);
        database.apply_env(env);

        database
    }

    /// Applies the environment to the default connection.
    ///
    /// Each variable that's set replaces one setting, and the connection's other settings stay as
    /// they are:
    ///
    /// | Variable | Setting |
    /// | --- | --- |
    /// | `DATABASE_URL` | The URL, in `source` |
    /// | `DB_MAX_CONNECTIONS` | `max_connections` |
    /// | `DB_TIME_PRECISION` | `time_precision` |
    /// | `DB_READ_HOSTS` | `read`, as a comma-separated list of hosts such as `replica-1:5432,replica-2:5432`. An entry that contains `://`, such as `postgres://reader:secret@replica-3/app`, is a URL used as written. Other entries keep `DATABASE_URL`'s credentials, database, and options |
    /// | `DB_WRITE_URL` | `write`, the URL that writes and transactions use |
    /// | `DB_STICKY` | `sticky` |
    ///
    /// When no default connection is defined, `DATABASE_URL` defines one, and the other variables
    /// do nothing without it.
    ///
    /// [`from_env`](Self::from_env) calls `apply_env` on the connections it starts with. If you
    /// define the default connection yourself, call `apply_env` again afterward:
    ///
    /// ```
    /// use laravel::config::database::{ConnectionConfig, Database};
    /// use laravel::config::{self, Env};
    ///
    /// #[config::section]
    /// fn database(env: &Env) -> Database {
    ///     let mut database = Database::from_env(env);
    ///
    ///     database
    ///         .add_connection(
    ///             "postgres",
    ///             ConnectionConfig::new("postgres://postgres@127.0.0.1/laravel"),
    ///         )
    ///         .apply_env(env);
    ///
    ///     database
    /// }
    /// ```
    pub fn apply_env(&mut self, env: &Env) -> &mut Self {
        if let Some(mut url) = env.get::<String>("DATABASE_URL") {
            if env.get::<bool>("LARAVEL_CLOUD").unwrap_or(false) {
                normalize_cloud_credentials(&mut url);
            }
            match self.connections.get_mut(&self.default) {
                Some(connection) => connection.source = Source::Url(url),
                None => {
                    let name = self.default.clone();
                    self.add_connection(name, ConnectionConfig::new(url));
                }
            }
        }
        // Read every variable first, so an invalid value is reported even without a default connection...
        let max_connections = env.get("DB_MAX_CONNECTIONS");
        let time_precision = env.get("DB_TIME_PRECISION");
        let read = env.get("DB_READ_HOSTS");
        let write = env.get::<String>("DB_WRITE_URL");
        let sticky = env.get("DB_STICKY");

        if let Some(connection) = self.connections.get_mut(&self.default) {
            connection.max_connections = max_connections.unwrap_or(connection.max_connections);
            connection.time_precision = time_precision.unwrap_or(connection.time_precision);
            connection.read = read.or(connection.read.take());
            connection.write = write.map(Endpoint::new).or(connection.write.take());
            connection.sticky = sticky.unwrap_or(connection.sticky);
        }

        self
    }

    /// Adds a named connection, replacing any connection with the same name.
    ///
    /// ```
    /// use laravel::config::database::{ConnectionConfig, Database};
    ///
    /// let mut database = Database::default();
    /// database.add_connection(
    ///     "reporting",
    ///     ConnectionConfig::new("sqlite://storage/app/reporting.sqlite?mode=rwc"),
    /// );
    /// ```
    pub fn add_connection(&mut self, name: impl Into<String>, connection: ConnectionConfig) -> &mut Self {
        self.connections.insert(name.into(), connection);

        self
    }
}

fn normalize_cloud_credentials(url: &mut String) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return;
    };
    if !matches!(scheme, "postgres" | "postgresql" | "mysql" | "mariadb") {
        return;
    }

    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some((credentials, _)) = authority.rsplit_once('@')
        && credentials.contains('+')
    {
        let start = scheme.len() + 3;
        url.replace_range(start..start + credentials.len(), &credentials.replace('+', "%20"));
    }
}

/// A database connection: what it connects to, the SQL that starts each session, and its pool
/// settings.
///
/// The `Debug` output redacts the source, which may contain credentials, and the initialization
/// SQL.
///
/// ```
/// use laravel::config::database::ConnectionConfig;
///
/// let mut connection = ConnectionConfig::new("postgres://app:secret@localhost/app");
/// connection.max_connections = 20;
/// ```
#[derive(Clone)]
pub struct ConnectionConfig {
    /// What the connection connects to, as a URL or as typed options for one driver.
    pub source: Source,
    /// Trusted SQL that runs on every new physical connection. Add it with
    /// [`initialize`](Self::initialize).
    pub init_sql: Vec<SqlStr>,
    /// The most physical connections that each host's pool opens. The default is 10. Use 1 for
    /// an in-memory SQLite database.
    pub max_connections: u32,
    /// The number of fractional digits of seconds that times keep, from 0 for whole seconds to 6
    /// for microseconds. The default is 6. Timestamps, date-times, and times are truncated to this
    /// precision before they reach the database. The schema builder's time columns use it too,
    /// unless they set their own [`precision`](crate::db::schema::ColumnDefinition::precision).
    pub time_precision: u8,
    /// How long acquiring a connection from each host's pool may take, including opening the
    /// connection. The default is 30 seconds.
    pub acquire_timeout: ExactDuration,
    /// How long an unused physical connection stays open. The default is 10 minutes.
    pub idle_timeout: Option<ExactDuration>,
    /// How long the pool uses a physical connection before replacing it. The default is 30
    /// minutes.
    pub max_lifetime: Option<ExactDuration>,
    /// Where writes go instead of the connection's source.
    pub write: Option<Endpoint>,
    /// Where reads go. Without a reader, reads use the writer. When the reader can't connect, the
    /// read returns an error instead of falling back to the writer.
    pub read: Option<Endpoint>,
    /// Whether reads use the writer after the current request, command, or scope has written. A
    /// read that runs concurrently with a write may still use a reader, so await the write first.
    /// Defaults to `true`.
    pub sticky: bool,
    /// Returns the password for each new physical connection instead of the source's password.
    /// Set it with [`password_provider`](Self::password_provider).
    pub password_provider: Option<PasswordProvider>,
}

impl ConnectionConfig {
    /// Returns a connection to a URL. The application parses the URL and creates the pool when the
    /// connection is first used.
    pub fn new(url: impl Into<String>) -> Self {
        Self::from_source(Source::Url(url.into()))
    }

    /// Returns a SQLite connection that uses typed options.
    ///
    /// ```
    /// # #[cfg(feature = "database-sqlite")] {
    /// use laravel::config::database::{ConnectionConfig, SqliteOptions};
    ///
    /// let options = SqliteOptions::new()
    ///     .filename("app.sqlite")
    ///     .create_if_missing(true);
    ///
    /// let config = ConnectionConfig::sqlite(options);
    /// # }
    /// ```
    #[cfg(feature = "database-sqlite")]
    #[must_use]
    pub const fn sqlite(options: SqliteOptions) -> Self {
        Self::from_source(Source::Sqlite(options))
    }

    /// Returns a PostgreSQL connection that uses typed options.
    ///
    /// ```
    /// # #[cfg(feature = "database-postgres")] {
    /// use laravel::config::database::{ConnectionConfig, PostgresOptions};
    ///
    /// let options = PostgresOptions::new().host("localhost").database("app");
    ///
    /// let config = ConnectionConfig::postgres(options);
    /// # }
    /// ```
    #[cfg(feature = "database-postgres")]
    #[must_use]
    pub const fn postgres(options: PostgresOptions) -> Self {
        Self::from_source(Source::Postgres(options))
    }

    /// Returns a MySQL connection that uses typed options. For MariaDB, use
    /// [`Self::mariadb`].
    ///
    /// ```
    /// # #[cfg(feature = "database-mysql")] {
    /// use laravel::config::database::{ConnectionConfig, MySqlOptions};
    ///
    /// let options = MySqlOptions::new().host("localhost").database("app");
    ///
    /// let config = ConnectionConfig::mysql(options);
    /// # }
    /// ```
    #[cfg(feature = "database-mysql")]
    #[must_use]
    pub const fn mysql(options: MySqlOptions) -> Self {
        Self::from_source(Source::MySql(options))
    }

    /// Returns a MariaDB connection that uses MySQL options, which MariaDB shares.
    ///
    /// ```
    /// # #[cfg(feature = "database-mysql")] {
    /// use laravel::config::database::{ConnectionConfig, MySqlOptions};
    ///
    /// let options = MySqlOptions::new().host("localhost").database("app");
    ///
    /// let config = ConnectionConfig::mariadb(options);
    /// # }
    /// ```
    #[cfg(feature = "database-mysql")]
    #[must_use]
    pub const fn mariadb(options: MySqlOptions) -> Self {
        Self::from_source(Source::MariaDb(options))
    }

    const fn from_source(source: Source) -> Self {
        Self {
            source,
            init_sql: Vec::new(),
            max_connections: 10,
            time_precision: 6,
            acquire_timeout: ExactDuration::new(Duration::from_secs(30)),
            idle_timeout: Some(ExactDuration::new(Duration::from_secs(600))),
            max_lifetime: Some(ExactDuration::new(Duration::from_mins(30))),
            write: None,
            read: None,
            sticky: true,
            password_provider: None,
        }
    }

    /// Runs trusted SQL on every new physical connection, after the SQL added before it.
    ///
    /// The SQL runs each time a connection opens, including a connection that replaces a lost
    /// one, but not each time the pool hands out a connection. When initialization fails, the pool
    /// discards the connection and returns the error. SQL that isn't a string literal needs
    /// [`AssertSqlSafe`](crate::db::AssertSqlSafe). Never build that SQL from user input.
    ///
    /// ```
    /// use laravel::config::database::ConnectionConfig;
    ///
    /// let config = ConnectionConfig::new("sqlite::memory:")
    ///     .initialize("PRAGMA foreign_keys = ON");
    /// ```
    #[must_use]
    pub fn initialize(mut self, sql: impl SqlSafeStr) -> Self {
        self.init_sql.push(sql.into_sql_str());

        self
    }

    /// Sets how long acquiring a connection may take, including opening the connection, such as
    /// `5.seconds()`. The default is 30 seconds.
    ///
    /// ```
    /// use laravel::config::database::ConnectionConfig;
    /// use laravel::time::ToSpan;
    ///
    /// let connection = ConnectionConfig::new("postgres://app@10.0.0.5/reporting")
    ///     .acquire_timeout(5.seconds())
    ///     .idle_timeout(5.minutes())
    ///     .max_lifetime(60.minutes());
    ///
    /// assert_eq!(connection.acquire_timeout, 5.seconds());
    /// assert_eq!(connection.idle_timeout, Some(5.minutes().into()));
    /// ```
    #[must_use]
    pub fn acquire_timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.acquire_timeout = crate::clock::exact_duration(timeout).into();

        self
    }

    /// Sets how long an unused connection stays open, such as `5.minutes()`. The default is 10
    /// minutes. To keep unused connections open, set the `idle_timeout` field to `None`.
    #[must_use]
    pub fn idle_timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.idle_timeout = Some(crate::clock::exact_duration(timeout).into());

        self
    }

    /// Sets how long the pool uses a connection before replacing it, such as `60.minutes()`. The
    /// default is 30 minutes. To keep connections until they fail, set the `max_lifetime` field to
    /// `None`.
    #[must_use]
    pub fn max_lifetime(mut self, lifetime: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.max_lifetime = Some(crate::clock::exact_duration(lifetime).into());

        self
    }

    /// Sets the maximum number of open connections in each host's pool. The default is 10.
    ///
    /// ```
    /// use laravel::config::database::ConnectionConfig;
    ///
    /// let connection = ConnectionConfig::new("postgres://app@10.0.0.5/reporting").max_connections(20);
    ///
    /// assert_eq!(connection.max_connections, 20);
    /// ```
    #[must_use]
    pub const fn max_connections(mut self, max: u32) -> Self {
        self.max_connections = max;

        self
    }

    /// Sets the number of fractional digits of seconds that times keep, from 0 for whole seconds
    /// to 6 for microseconds. The default is 6.
    ///
    /// ```
    /// use laravel::config::database::ConnectionConfig;
    ///
    /// let connection = ConnectionConfig::new("mysql://app@10.0.0.5/legacy").time_precision(0);
    ///
    /// assert_eq!(connection.time_precision, 0);
    /// ```
    #[must_use]
    pub const fn time_precision(mut self, digits: u8) -> Self {
        self.time_precision = digits;

        self
    }

    /// Sends write queries to `endpoint` instead of the connection's source.
    #[must_use]
    pub fn write(mut self, endpoint: Endpoint) -> Self {
        self.write = Some(endpoint);

        self
    }

    /// Sends read queries to `endpoint`, such as a set of read replicas.
    ///
    /// ```
    /// use laravel::config::database::{ConnectionConfig, Endpoint};
    ///
    /// let connection = ConnectionConfig::new("postgres://app@primary/app")
    ///     .read(Endpoint::hosts(["replica-1", "replica-2"]));
    ///
    /// assert!(connection.read.is_some());
    /// assert!(connection.sticky);
    /// ```
    #[must_use]
    pub fn read(mut self, endpoint: Endpoint) -> Self {
        self.read = Some(endpoint);

        self
    }

    /// Sets whether later reads in the same request, command, or scope go to the writer after
    /// that request, command, or scope has written to this connection.
    #[must_use]
    pub const fn sticky(mut self, sticky: bool) -> Self {
        self.sticky = sticky;

        self
    }

    /// Asks `provider` for the password each time a pool opens a physical connection, instead of
    /// using the source's password. Use it for credentials that expire, such as an RDS IAM
    /// authentication token, or that a secrets manager rotates.
    ///
    /// The provider is told the host, port, and user the connection logs in to, so each reader
    /// and writer gets its own password. It runs within the
    /// [`acquire_timeout`](Self::acquire_timeout), and not when the pool hands out a connection
    /// that's already open, so a password only needs to stay valid until the connection has
    /// logged in. When the provider fails, acquiring the connection fails with its error.
    /// PostgreSQL and MySQL connections use it; SQLite connections have no password and refuse it.
    ///
    /// ```
    /// use laravel::config::database::ConnectionConfig;
    ///
    /// let connection = ConnectionConfig::new("postgres://app@db.internal/app")
    ///     .password_provider(|request| async move {
    ///         Ok(format!("token-for-{}@{}", request.username, request.host))
    ///     });
    ///
    /// assert!(connection.password_provider.is_some());
    /// ```
    #[must_use]
    pub fn password_provider<F, Fut>(mut self, provider: F) -> Self
    where
        F: Fn(PasswordRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<String>> + Send + 'static,
    {
        self.password_provider = Some(PasswordProvider::new(provider));

        self
    }
}

/// Returns the password a new physical connection logs in with. Set it with
/// [`ConnectionConfig::password_provider`].
///
/// The `Debug` output shows only that there's a provider.
#[derive(Clone)]
pub struct PasswordProvider(Arc<dyn Fn(PasswordRequest) -> BoxFuture<'static, crate::Result<String>> + Send + Sync>);

impl PasswordProvider {
    /// Returns a provider that calls `provider` for each new physical connection.
    pub fn new<F, Fut>(provider: F) -> Self
    where
        F: Fn(PasswordRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<String>> + Send + 'static,
    {
        Self(Arc::new(move |request| provider(request).boxed()))
    }

    /// Returns the password for the connection that `request` describes.
    ///
    /// # Errors
    ///
    /// Returns the provider's error.
    pub fn password(&self, request: PasswordRequest) -> impl Future<Output = crate::Result<String>> + Send + use<> {
        (self.0)(request)
    }
}

impl fmt::Debug for PasswordProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordProvider")
    }
}

/// The server and user that a new physical connection logs in to, which a
/// [`PasswordProvider`] returns the password for.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct PasswordRequest {
    /// The server's hostname or IP address, or the path of its Unix socket.
    pub host: String,
    /// The server's TCP port.
    pub port: u16,
    /// The user that the connection logs in as.
    pub username: String,
}

impl PasswordRequest {
    /// Returns a request for `username` on the server at `host` and `port`.
    pub fn new(host: impl Into<String>, port: u16, username: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
        }
    }
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("source", &self.source)
            .field("init_sql", &"[redacted]")
            .field("max_connections", &self.max_connections)
            .field("time_precision", &self.time_precision)
            .field("acquire_timeout", &self.acquire_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_lifetime", &self.max_lifetime)
            .field("write", &self.write)
            .field("read", &self.read)
            .field("sticky", &self.sticky)
            .field("password_provider", &self.password_provider)
            .finish()
    }
}

/// What a connection connects to, as a URL or as typed options for one driver.
///
/// A URL's scheme selects its driver: `sqlite:`, `postgres://` or `postgresql://`, `mysql://`, or
/// `mariadb://`. MySQL and MariaDB share a driver but not every statement, so the scheme also
/// tells the query and schema builders which of the two to write SQL for. SQLite paths, including
/// the filenames in typed options, are relative to the application's base path. Each typed
/// options variant needs its driver's Cargo feature.
///
/// ```
/// use laravel::config::database::{ConnectionConfig, Source};
///
/// let mut connection = ConnectionConfig::new("sqlite::memory:");
/// connection.source = Source::Url("postgres://app:secret@localhost/app".into());
/// ```
#[allow(
    clippy::large_enum_variant,
    reason = "fires only for some driver features; settings are built once at boot, so boxing would only cost callers"
)]
#[derive(Clone)]
#[non_exhaustive]
pub enum Source {
    /// A URL, such as `postgres://app:secret@localhost/app`, including any credentials.
    Url(String),
    /// Typed SQLite options, such as the file, pragmas, and connection settings.
    #[cfg(feature = "database-sqlite")]
    Sqlite(SqliteOptions),
    /// Typed PostgreSQL options, such as credentials, TLS, and startup settings.
    #[cfg(feature = "database-postgres")]
    Postgres(PostgresOptions),
    /// Typed MySQL options, such as credentials, TLS, charset, and connection settings.
    #[cfg(feature = "database-mysql")]
    MySql(MySqlOptions),
    /// Typed MySQL options for a MariaDB server.
    #[cfg(feature = "database-mysql")]
    MariaDb(MySqlOptions),
}

/// TLS mode for PostgreSQL and MySQL connections.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SslMode {
    /// Never use TLS.
    Disable,
    /// Use TLS when the server supports it, falling back to plaintext otherwise.
    #[default]
    Prefer,
    /// Require TLS without verifying the server certificate or hostname.
    Require,
    /// Require TLS and verify the server certificate chain against trusted CAs.
    VerifyCa,
    /// Require TLS and verify both the server certificate chain and hostname.
    VerifyFull,
}

impl SslMode {
    /// Returns the libpq-compatible string representation (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Prefer => "prefer",
            Self::Require => "require",
            Self::VerifyCa => "verify-ca",
            Self::VerifyFull => "verify-full",
        }
    }
}

impl fmt::Display for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SslMode {
    type Err = crate::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "disable" | "disabled" => Ok(Self::Disable),
            "allow" | "prefer" | "preferred" => Ok(Self::Prefer),
            "require" | "required" => Ok(Self::Require),
            "verify-ca" | "verify_ca" => Ok(Self::VerifyCa),
            "verify-full" | "verify_full" | "verify-identity" | "verify_identity" => Ok(Self::VerifyFull),
            _ => Err(crate::error::fail(format!("unknown SSL mode `{value}`"))),
        }
    }
}

/// Connection options for PostgreSQL.
///
/// The `Debug` output redacts the password.
#[cfg(feature = "database-postgres")]
#[derive(Clone)]
#[non_exhaustive]
pub struct PostgresOptions {
    /// Server hostname or IP address. Defaults to `"localhost"`.
    pub host: String,
    /// Server TCP port. Defaults to `5432`.
    pub port: u16,
    /// Optional Unix domain socket directory or path.
    pub socket: Option<PathBuf>,
    /// Database user name. Defaults to `"postgres"`.
    pub username: String,
    /// Optional password.
    pub password: Option<String>,
    /// Database name.
    pub database: Option<String>,
    /// TLS mode. Defaults to [`SslMode::Prefer`].
    pub ssl_mode: SslMode,
    /// Optional PEM file of trusted root CA certificates.
    pub ssl_root_cert: Option<PathBuf>,
    /// Optional client certificate PEM file for mutual TLS.
    pub ssl_client_cert: Option<PathBuf>,
    /// Optional client private key PEM file for mutual TLS.
    pub ssl_client_key: Option<PathBuf>,
    /// Optional PostgreSQL `application_name`.
    pub application_name: Option<String>,
    /// Optional PostgreSQL startup `options` string.
    pub options: Option<String>,
    /// Maximum prepared statements cached per physical connection. Defaults to `100`.
    /// Set to `0` for transaction-mode poolers that don't support named prepared statements.
    pub statement_cache_capacity: usize,
}

#[cfg(feature = "database-postgres")]
impl Default for PostgresOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "database-postgres")]
impl PostgresOptions {
    /// Creates PostgreSQL options with defaults (`localhost:5432`, user `postgres`, `Prefer` TLS).
    #[must_use]
    pub fn new() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            socket: None,
            username: "postgres".into(),
            password: None,
            database: None,
            ssl_mode: SslMode::Prefer,
            ssl_root_cert: None,
            ssl_client_cert: None,
            ssl_client_key: None,
            application_name: None,
            options: None,
            statement_cache_capacity: 100,
        }
    }

    #[must_use]
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    #[must_use]
    pub const fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    #[must_use]
    pub fn socket(mut self, path: impl AsRef<Path>) -> Self {
        self.socket = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn username(mut self, username: impl Into<String>) -> Self {
        self.username = username.into();
        self
    }

    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    #[must_use]
    pub fn database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    #[must_use]
    pub const fn ssl_mode(mut self, mode: SslMode) -> Self {
        self.ssl_mode = mode;
        self
    }

    #[must_use]
    pub fn ssl_root_cert(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_root_cert = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn ssl_client_cert(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_client_cert = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn ssl_client_key(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_client_key = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn application_name(mut self, name: impl Into<String>) -> Self {
        self.application_name = Some(name.into());
        self
    }

    #[must_use]
    pub fn options(mut self, options: impl Into<String>) -> Self {
        self.options = Some(options.into());
        self
    }

    #[must_use]
    pub const fn statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }
}

#[cfg(feature = "database-postgres")]
impl fmt::Debug for PostgresOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("socket", &self.socket)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("database", &self.database)
            .field("ssl_mode", &self.ssl_mode)
            .field("statement_cache_capacity", &self.statement_cache_capacity)
            .finish_non_exhaustive()
    }
}

/// Connection options for MySQL and MariaDB.
///
/// The `Debug` output redacts the password.
#[cfg(feature = "database-mysql")]
#[derive(Clone)]
#[non_exhaustive]
pub struct MySqlOptions {
    /// Server hostname or IP address. Defaults to `"localhost"`.
    pub host: String,
    /// Server TCP port. Defaults to `3306`.
    pub port: u16,
    /// Optional Unix domain socket path.
    pub socket: Option<PathBuf>,
    /// Database user name. Defaults to `"root"`.
    pub username: String,
    /// Optional password.
    pub password: Option<String>,
    /// Database name.
    pub database: Option<String>,
    /// TLS mode. Defaults to [`SslMode::Prefer`].
    pub ssl_mode: SslMode,
    /// Optional PEM file of trusted root CA certificates.
    pub ssl_root_cert: Option<PathBuf>,
    /// Optional client certificate PEM file for mutual TLS.
    pub ssl_client_cert: Option<PathBuf>,
    /// Optional client private key PEM file for mutual TLS.
    pub ssl_client_key: Option<PathBuf>,
    /// Connection character set. Defaults to `"utf8mb4"`.
    pub charset: String,
    /// Maximum prepared statements cached per physical connection. Defaults to `100`.
    pub statement_cache_capacity: usize,
    /// Enables MySQL's `mysql_clear_password` client authentication plugin, which Amazon RDS and
    /// Aurora IAM authentication require. Requires TLS (`SslMode::Require`, `SslMode::VerifyCa`,
    /// or `SslMode::VerifyFull`). Defaults to `false`.
    pub enable_cleartext_plugin: bool,
}

#[cfg(feature = "database-mysql")]
impl Default for MySqlOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "database-mysql")]
impl MySqlOptions {
    /// Creates MySQL options with defaults (`localhost:3306`, user `root`, `utf8mb4`, `Prefer` TLS).
    #[must_use]
    pub fn new() -> Self {
        Self {
            host: "localhost".into(),
            port: 3306,
            socket: None,
            username: "root".into(),
            password: None,
            database: None,
            ssl_mode: SslMode::Prefer,
            ssl_root_cert: None,
            ssl_client_cert: None,
            ssl_client_key: None,
            charset: "utf8mb4".into(),
            statement_cache_capacity: 100,
            enable_cleartext_plugin: false,
        }
    }

    #[must_use]
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    #[must_use]
    pub const fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    #[must_use]
    pub fn socket(mut self, path: impl AsRef<Path>) -> Self {
        self.socket = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn username(mut self, username: impl Into<String>) -> Self {
        self.username = username.into();
        self
    }

    #[must_use]
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }

    #[must_use]
    pub fn database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    #[must_use]
    pub const fn ssl_mode(mut self, mode: SslMode) -> Self {
        self.ssl_mode = mode;
        self
    }

    #[must_use]
    pub fn ssl_root_cert(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_root_cert = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn ssl_client_cert(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_client_cert = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn ssl_client_key(mut self, path: impl AsRef<Path>) -> Self {
        self.ssl_client_key = Some(path.as_ref().to_path_buf());
        self
    }

    #[must_use]
    pub fn charset(mut self, charset: impl Into<String>) -> Self {
        self.charset = charset.into();
        self
    }

    #[must_use]
    pub const fn statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }

    /// Enables or disables MySQL's `mysql_clear_password` client authentication plugin.
    ///
    /// Amazon RDS and Aurora IAM authentication require this plugin along with mandatory TLS
    /// ([`SslMode::Require`], [`SslMode::VerifyCa`], or [`SslMode::VerifyFull`]).
    #[must_use]
    pub const fn enable_cleartext_plugin(mut self, enable: bool) -> Self {
        self.enable_cleartext_plugin = enable;
        self
    }
}

#[cfg(feature = "database-mysql")]
impl fmt::Debug for MySqlOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MySqlOptions")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("socket", &self.socket)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[redacted]"))
            .field("database", &self.database)
            .field("ssl_mode", &self.ssl_mode)
            .field("charset", &self.charset)
            .field("statement_cache_capacity", &self.statement_cache_capacity)
            .field("enable_cleartext_plugin", &self.enable_cleartext_plugin)
            .finish_non_exhaustive()
    }
}

/// SQLite `PRAGMA journal_mode` setting.
#[cfg(feature = "database-sqlite")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqliteJournalMode {
    Delete,
    Truncate,
    Persist,
    Memory,
    Wal,
    Off,
}

#[cfg(feature = "database-sqlite")]
impl SqliteJournalMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
            Self::Persist => "PERSIST",
            Self::Memory => "MEMORY",
            Self::Wal => "WAL",
            Self::Off => "OFF",
        }
    }
}

#[cfg(feature = "database-sqlite")]
impl FromStr for SqliteJournalMode {
    type Err = crate::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "delete" => Ok(Self::Delete),
            "truncate" => Ok(Self::Truncate),
            "persist" => Ok(Self::Persist),
            "memory" => Ok(Self::Memory),
            "wal" => Ok(Self::Wal),
            "off" => Ok(Self::Off),
            _ => Err(crate::error::fail(format!(
                "unknown value {value:?} for `journal_mode`"
            ))),
        }
    }
}

/// SQLite `PRAGMA synchronous` setting.
#[cfg(feature = "database-sqlite")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SqliteSynchronous {
    Off,
    Normal,
    Full,
    Extra,
}

#[cfg(feature = "database-sqlite")]
impl SqliteSynchronous {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Normal => "NORMAL",
            Self::Full => "FULL",
            Self::Extra => "EXTRA",
        }
    }
}

#[cfg(feature = "database-sqlite")]
impl FromStr for SqliteSynchronous {
    type Err = crate::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "off" | "0" => Ok(Self::Off),
            "normal" | "1" => Ok(Self::Normal),
            "full" | "2" => Ok(Self::Full),
            "extra" | "3" => Ok(Self::Extra),
            _ => Err(crate::error::fail(format!("unknown value {value:?} for `synchronous`"))),
        }
    }
}

/// Connection options for SQLite.
#[cfg(feature = "database-sqlite")]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct SqliteOptions {
    /// Database file path, relative to the application's base path unless absolute.
    pub filename: PathBuf,
    /// Open an in-memory database instead of a file.
    pub in_memory: bool,
    /// Name of the registered [VFS](https://www.sqlite.org/vfs.html) that opens the database file,
    /// such as `unix-dotfile`. Defaults to SQLite's default VFS. In-memory databases ignore it.
    pub vfs: Option<String>,
    /// Create the database file if it doesn't exist. Defaults to `false`.
    pub create_if_missing: bool,
    /// Open the database in read-only mode. Defaults to `false`.
    pub read_only: bool,
    /// Enable SQLite shared-cache mode (`cache=shared`). Defaults to `false`.
    pub shared_cache: bool,
    /// Journal mode applied on open. Defaults to `WAL` for writable file databases.
    pub journal_mode: Option<SqliteJournalMode>,
    /// Synchronous mode applied on open.
    pub synchronous: Option<SqliteSynchronous>,
    /// How long SQLite waits on a locked database before returning `SQLITE_BUSY`. Defaults to 5 seconds.
    pub busy_timeout: ExactDuration,
    /// Whether `PRAGMA foreign_keys` is enforced on open. Defaults to `true`.
    pub foreign_keys: bool,
    /// Maximum prepared statements cached per physical connection. Defaults to `100`.
    pub statement_cache_capacity: usize,
}

#[cfg(feature = "database-sqlite")]
impl Default for SqliteOptions {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "database-sqlite")]
impl SqliteOptions {
    /// Creates SQLite options with defaults (5-second busy timeout, `foreign_keys = ON`, `WAL` for files).
    #[must_use]
    pub fn new() -> Self {
        Self {
            filename: PathBuf::from(":memory:"),
            in_memory: true,
            vfs: None,
            create_if_missing: false,
            read_only: false,
            shared_cache: false,
            journal_mode: None,
            synchronous: None,
            busy_timeout: ExactDuration::new(Duration::from_secs(5)),
            foreign_keys: true,
            statement_cache_capacity: 100,
        }
    }

    #[must_use]
    pub fn filename(mut self, path: impl AsRef<Path>) -> Self {
        self.filename = path.as_ref().to_path_buf();
        self.in_memory = self.filename == Path::new(":memory:");
        self
    }

    #[must_use]
    pub fn in_memory(mut self, in_memory: bool) -> Self {
        self.in_memory = in_memory;
        if in_memory {
            self.filename = PathBuf::from(":memory:");
        }
        self
    }

    #[must_use]
    pub fn vfs(mut self, name: impl Into<String>) -> Self {
        self.vfs = Some(name.into());
        self
    }

    #[must_use]
    pub const fn create_if_missing(mut self, create: bool) -> Self {
        self.create_if_missing = create;
        self
    }

    #[must_use]
    pub const fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    #[must_use]
    pub const fn shared_cache(mut self, shared: bool) -> Self {
        self.shared_cache = shared;
        self
    }

    #[must_use]
    pub const fn journal_mode(mut self, mode: SqliteJournalMode) -> Self {
        self.journal_mode = Some(mode);
        self
    }

    #[must_use]
    pub const fn synchronous(mut self, mode: SqliteSynchronous) -> Self {
        self.synchronous = Some(mode);
        self
    }

    #[must_use]
    pub fn busy_timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.busy_timeout = crate::clock::exact_duration(timeout).into();
        self
    }

    #[must_use]
    pub const fn foreign_keys(mut self, enabled: bool) -> Self {
        self.foreign_keys = enabled;
        self
    }

    #[must_use]
    pub const fn statement_cache_capacity(mut self, capacity: usize) -> Self {
        self.statement_cache_capacity = capacity;
        self
    }
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::Url(_) => "Url",
            #[cfg(feature = "database-sqlite")]
            Self::Sqlite(_) => "Sqlite",
            #[cfg(feature = "database-postgres")]
            Self::Postgres(_) => "Postgres",
            #[cfg(feature = "database-mysql")]
            Self::MySql(_) => "MySql",
            #[cfg(feature = "database-mysql")]
            Self::MariaDb(_) => "MariaDb",
        };

        write!(f, "{variant}([redacted])")
    }
}

/// Where a connection's reads or writes go instead of the connection's source: one or more hosts,
/// tried in random order.
///
/// Each [`Host`] is either an address, which replaces the source's host and keeps its
/// credentials, database, and options, or a URL, which replaces the source. An endpoint without
/// hosts connects to the source. Reads and writes share the connection's pool settings and
/// initialization SQL.
///
/// ```
/// use laravel::config::database::{ConnectionConfig, Endpoint, Host};
///
/// let mut connection = ConnectionConfig::new("postgres://app:secret@primary/app");
/// connection.read = Some(Endpoint::hosts(["replica-1", "replica-2:6432"]));
///
/// let mixed: Endpoint = "replica-1:5432,postgres://reader:secret@replica-2/app".parse().unwrap();
/// assert!(matches!(mixed.hosts[1], Host::Url(_)));
/// ```
#[derive(Debug, Clone, Default)]
pub struct Endpoint {
    /// The hosts to connect to, tried in random order.
    pub hosts: Vec<Host>,
}

impl Endpoint {
    /// Returns an endpoint that connects to another URL, such as a URL with different credentials.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            hosts: vec![Host::Url(url.into())],
        }
    }

    /// Returns an endpoint that connects to other PostgreSQL or MySQL hosts, such as `replica-1`
    /// or `10.0.0.6:5432`, and keeps the source's credentials, database, and options.
    pub fn hosts(addresses: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self {
            hosts: addresses
                .into_iter()
                .map(|address| Host::Address(address.into()))
                .collect(),
        }
    }
}

/// Parses a comma-separated list of hosts, as `DB_READ_HOSTS` holds them. An entry that contains
/// `://` is a [`Host::Url`], and any other entry is a [`Host::Address`]. Spaces around entries
/// and empty entries are left out. Parsing never fails, so an invalid entry fails when the
/// connection first connects to it.
impl FromStr for Endpoint {
    type Err = Infallible;

    fn from_str(list: &str) -> Result<Self, Self::Err> {
        let hosts = list
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
            .map(|entry| {
                if entry.contains("://") {
                    Host::Url(entry.to_owned())
                } else {
                    Host::Address(entry.to_owned())
                }
            })
            .collect();

        Ok(Self { hosts })
    }
}

/// One host of an [`Endpoint`].
///
/// The `Debug` output redacts URLs, which may contain credentials.
#[derive(Clone)]
pub enum Host {
    /// A PostgreSQL or MySQL host, with an optional port, such as `replica-1`, `10.0.0.6:5432`,
    /// or `[::1]:5432`. It replaces the source's host and keeps the source's credentials,
    /// database, and options, and its port when the address has none.
    Address(String),
    /// A URL to connect to instead of the source, such as a URL with different credentials.
    Url(String),
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Address(address) => f.debug_tuple("Address").field(address).finish(),
            Self::Url(_) => f.write_str("Url([redacted])"),
        }
    }
}

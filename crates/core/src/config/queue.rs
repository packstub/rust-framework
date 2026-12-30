//! The `queue` configuration section, which holds the named connections that keep queued jobs,
//! and says where failed jobs are kept.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use jiff::ZonedDateTimeArithmetic;
use serde::Deserialize;

use super::{DriverSettings, Env};
use crate::time::ExactDuration;

/// The named queue connections, each using a driver, and where failed jobs and batches are kept.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `QUEUE_CONNECTION` | `database` |
/// | `connections` | | `database`, `redis`, `sqs`, `sync`, and `discard`, plus `cloud` on Laravel Cloud |
/// | `failed` | `DB_QUEUE_FAILED_CONNECTION`, `DB_QUEUE_FAILED_TABLE` | The `failed_jobs` table |
///
/// The `database` connection reads `DB_QUEUE_CONNECTION`, `DB_QUEUE_TABLE`, and `DB_QUEUE`. The
/// `redis` connection reads `REDIS_QUEUE_CONNECTION` and `REDIS_QUEUE`, and the `sqs` connection
/// reads the variables that [`SqsQueue::from_env`] lists. Laravel Cloud sets
/// `LARAVEL_CLOUD_MANAGED_QUEUES_CONFIG` for an application with managed queues. When that
/// variable is set, the `cloud` connection uses the managed queues it describes. Reading the
/// configuration doesn't open any connection.
///
/// ```
/// use laravel::config::queue::{DatabaseQueue, Queue};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn queue(env: &Env) -> Queue {
///     let mut queue = Queue::from_env(env);
///
///     queue.add_connection(
///         "reports",
///         DatabaseQueue::new().connection("reporting").queue("reports"),
///     );
///
///     queue
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queue {
    /// The name of the connection that jobs are dispatched to when they don't choose one.
    pub default: String,
    /// The connections, keyed by name.
    pub connections: BTreeMap<String, ConnectionConfig>,
    /// Where jobs that have failed for good are kept, so you can retry them.
    pub failed: FailedJobs,
    /// Where batches keep their job counts and the outcome of each of their jobs.
    pub batches: DatabaseBatches,
}

impl Default for Queue {
    fn default() -> Self {
        let mut queue = Self {
            default: "database".into(),
            connections: BTreeMap::new(),
            failed: FailedJobs::default(),
            batches: DatabaseBatches::new(),
        };
        queue
            .add_connection("database", DatabaseQueue::new())
            .add_connection("redis", RedisQueue::new())
            .add_connection("sqs", SqsQueue::new())
            .add_connection("sync", ConnectionConfig::Sync)
            .add_connection("discard", ConnectionConfig::Discard);

        queue
    }
}

impl Queue {
    /// Reads the section from the environment, starting from its defaults.
    pub fn from_env(env: &Env) -> Self {
        let mut queue = Self::default();
        queue.default = env.get("QUEUE_CONNECTION").unwrap_or(queue.default);
        queue.add_connection("database", DatabaseQueue::from_env(env));
        queue.add_connection("redis", RedisQueue::from_env(env));
        queue.add_connection("sqs", SqsQueue::from_env(env));
        if let Some(mut cloud) = env.get::<CloudQueue>("LARAVEL_CLOUD_MANAGED_QUEUES_CONFIG") {
            cloud.events = env.get("LARAVEL_CLOUD_LOG_SOCKET").unwrap_or(cloud.events);
            if cloud.connection.overflow.is_none() && env.get("CLOUD_QUEUE_OVERFLOW_ENABLED").unwrap_or(false) {
                cloud.connection.overflow = Some(SqsOverflow {
                    store: env.get("CLOUD_QUEUE_OVERFLOW_STORE"),
                    always: env.get("CLOUD_QUEUE_OVERFLOW_ALWAYS").unwrap_or(false),
                });
            }
            queue.add_connection("cloud", cloud);
        }
        queue.failed = DatabaseFailedJobs::from_env(env).into();

        queue
    }

    /// Adds a named connection, replacing any connection with the same name.
    ///
    /// ```
    /// use laravel::config::queue::{ConnectionConfig, DatabaseQueue, Queue};
    ///
    /// let mut queue = Queue::default();
    /// queue.add_connection("testing", ConnectionConfig::Sync);
    /// queue.add_connection("reports", DatabaseQueue::new().table("report_jobs"));
    /// ```
    pub fn add_connection(&mut self, name: impl Into<String>, connection: impl Into<ConnectionConfig>) -> &mut Self {
        self.connections.insert(name.into(), connection.into());

        self
    }
}

/// Where a named connection keeps its jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectionConfig {
    /// Keeps jobs in a database table. The application creates the table with the jobs table
    /// schema.
    Database(DatabaseQueue),
    /// Keeps jobs in Redis, through a named Redis connection. Needs the `redis` feature.
    Redis(RedisQueue),
    /// Keeps jobs in Amazon SQS queues. Needs the `sqs` feature.
    Sqs(SqsQueue),
    /// Keeps jobs in Laravel Cloud's managed queues, which are SQS queues. Needs the `sqs`
    /// feature.
    Cloud(CloudQueue),
    /// Keeps no jobs. Each job runs as soon as it's dispatched, in the dispatching process.
    Sync,
    /// Keeps no jobs. Each job is discarded, so use it to turn queued work off.
    Discard,
    /// Keeps jobs with a driver that the application or a package registers by name. To learn
    /// more, read [`ConnectionConfig::custom`].
    Custom(CustomConnection),
}

impl ConnectionConfig {
    /// Returns a connection that uses a driver registered with
    /// [`Drivers::extend`](crate::queue::Drivers::extend).
    ///
    /// ```
    /// use laravel::config::queue::{ConnectionConfig, Queue};
    ///
    /// let mut queue = Queue::default();
    /// queue.add_connection(
    ///     "beanstalkd",
    ///     ConnectionConfig::custom("beanstalkd").queue("emails"),
    /// );
    /// ```
    ///
    /// When several connections use the same driver with different options, give each connection
    /// its own [settings](CustomConnection::settings).
    pub fn custom(driver: impl Into<String>) -> CustomConnection {
        CustomConnection {
            driver: driver.into(),
            queue: "default".into(),
            settings: None,
        }
    }

    /// Returns the name of the connection's driver: `database`, `redis`, `sqs`, `cloud`, `sync`,
    /// `discard`, or a registered driver's name.
    #[must_use]
    pub fn driver(&self) -> &str {
        match self {
            Self::Database(_) => "database",
            Self::Redis(_) => "redis",
            Self::Sqs(_) => "sqs",
            Self::Cloud(_) => "cloud",
            Self::Sync => "sync",
            Self::Discard => "discard",
            Self::Custom(connection) => &connection.driver,
        }
    }

    /// Returns the queue that the connection's jobs join when neither the job nor its dispatch
    /// names one.
    #[must_use]
    pub fn queue(&self) -> &str {
        match self {
            Self::Database(database) => &database.queue,
            Self::Redis(redis) => &redis.queue,
            Self::Sqs(sqs) => &sqs.queue,
            Self::Cloud(cloud) => &cloud.connection.queue,
            Self::Sync | Self::Discard => "default",
            Self::Custom(connection) => &connection.queue,
        }
    }
}

impl From<DatabaseQueue> for ConnectionConfig {
    fn from(queue: DatabaseQueue) -> Self {
        Self::Database(queue)
    }
}

impl From<RedisQueue> for ConnectionConfig {
    fn from(queue: RedisQueue) -> Self {
        Self::Redis(queue)
    }
}

impl From<SqsQueue> for ConnectionConfig {
    fn from(queue: SqsQueue) -> Self {
        Self::Sqs(queue)
    }
}

impl From<CloudQueue> for ConnectionConfig {
    fn from(queue: CloudQueue) -> Self {
        Self::Cloud(queue)
    }
}

impl From<CustomConnection> for ConnectionConfig {
    fn from(connection: CustomConnection) -> Self {
        Self::Custom(connection)
    }
}

/// A connection that uses a driver the application or a package registers by name.
///
/// [`ConnectionConfig::custom`] returns one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomConnection {
    /// The driver's name, matched case-insensitively.
    pub driver: String,
    /// The queue that jobs join when they don't name one.
    pub queue: String,
    /// The connection's own settings, which the driver's factory reads with
    /// [`ConnectionDefinition::settings`](crate::queue::ConnectionDefinition::settings).
    pub settings: Option<DriverSettings>,
}

impl CustomConnection {
    /// Sets the queue that jobs join when they don't name one.
    #[must_use]
    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }

    /// Gives the connection settings of a type that the driver defines, for a driver that several
    /// connections use with different options.
    ///
    /// ```
    /// use laravel::config::queue::{ConnectionConfig, Queue};
    ///
    /// #[derive(Debug)]
    /// struct BeanstalkdSettings {
    ///     host: String,
    /// }
    ///
    /// let mut queue = Queue::default();
    /// queue.add_connection(
    ///     "beanstalkd",
    ///     ConnectionConfig::custom("beanstalkd").settings(BeanstalkdSettings {
    ///         host: "localhost".into(),
    ///     }),
    /// );
    /// ```
    #[must_use]
    pub fn settings<T: fmt::Debug + Send + Sync + 'static>(mut self, settings: T) -> Self {
        self.settings = Some(DriverSettings::new(settings));
        self
    }
}

/// A connection that keeps jobs in a database table, with the `database` driver.
///
/// ```
/// use laravel::config::queue::DatabaseQueue;
///
/// let queue = DatabaseQueue::new()
///     .connection("reporting")
///     .table("report_jobs")
///     .queue("reports");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseQueue {
    /// The name of the database connection, or `None` for the default connection.
    pub connection: Option<String>,
    /// The table, optionally qualified by its schema, such as `queue.jobs`.
    pub table: String,
    /// The queue that jobs join when they don't name one.
    pub queue: String,
}

impl DatabaseQueue {
    /// Returns a connection that uses the default database connection, the `jobs` table, and the
    /// `default` queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: None,
            table: "jobs".into(),
            queue: "default".into(),
        }
    }

    /// Returns a connection that reads `DB_QUEUE_CONNECTION`, `DB_QUEUE_TABLE`, and `DB_QUEUE`. A
    /// variable that isn't set keeps the default from [`DatabaseQueue::new`].
    pub fn from_env(env: &Env) -> Self {
        let queue = Self::new();

        Self {
            connection: env.get("DB_QUEUE_CONNECTION").or(queue.connection),
            table: env.get("DB_QUEUE_TABLE").unwrap_or(queue.table),
            queue: env.get("DB_QUEUE").unwrap_or(queue.queue),
        }
    }

    /// Sets the named database connection to use instead of the default connection.
    #[must_use]
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.connection = Some(name.into());
        self
    }

    /// Sets the table, optionally qualified by its schema.
    #[must_use]
    pub fn table(mut self, table: impl Into<String>) -> Self {
        self.table = table.into();
        self
    }

    /// Sets the queue that jobs join when they don't name one.
    #[must_use]
    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }
}

impl Default for DatabaseQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A connection that keeps jobs in Redis through a named Redis connection, with the `redis`
/// driver. Needs the `redis` feature.
///
/// ```
/// use laravel::config::queue::RedisQueue;
/// use laravel::time::ToSpan;
///
/// let queue = RedisQueue::new()
///     .connection("queues")
///     .queue("emails")
///     .block_for(5.seconds());
/// ```
///
/// A queue's keys start with `queues:{name}` and have no prefix, so applications that share a
/// Redis server need different databases. The `queue:clear` command deletes every job on the
/// queue, including running jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisQueue {
    /// The name of the Redis connection. The default is `default`.
    pub connection: String,
    /// The queue that jobs join when they don't name one.
    pub queue: String,
    /// How long a worker waits for a job to be pushed when none is available, or `None` to return
    /// at once. Waiting needs a connection to one server, not to a cluster.
    pub block_for: Option<ExactDuration>,
}

impl RedisQueue {
    /// Returns a connection that uses the `default` Redis connection and the `default` queue, and
    /// doesn't wait for jobs.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: "default".into(),
            queue: "default".into(),
            block_for: None,
        }
    }

    /// Returns a connection that reads `REDIS_QUEUE_CONNECTION` and `REDIS_QUEUE`. A variable that
    /// isn't set keeps the default from [`RedisQueue::new`].
    pub fn from_env(env: &Env) -> Self {
        let queue = Self::new();

        Self {
            connection: env.get("REDIS_QUEUE_CONNECTION").unwrap_or(queue.connection),
            queue: env.get("REDIS_QUEUE").unwrap_or(queue.queue),
            block_for: queue.block_for,
        }
    }

    /// Sets the Redis connection.
    #[must_use]
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.connection = name.into();
        self
    }

    /// Sets the queue that jobs join when they don't name one.
    #[must_use]
    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }

    /// Makes a worker wait up to `block_for` for a job to be pushed when none is available, so the
    /// worker takes the job as soon as it's pushed. A zero duration doesn't wait.
    #[must_use]
    pub fn block_for(mut self, block_for: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.block_for = Some(crate::clock::exact_duration(block_for).into());
        self
    }
}

impl Default for RedisQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A connection that keeps jobs in Amazon SQS queues, with the `sqs` driver. Needs the `sqs`
/// feature.
///
/// Each queue name is an SQS queue. The queue's URL is `prefix`, a slash, the name, and then
/// `suffix`, such as `https://sqs.us-east-1.amazonaws.com/123456789012/emails-production`. Without
/// a `prefix`, the connection looks up the URL by the queue's name. A name that's already a URL is
/// used as it is.
///
/// ```
/// use laravel::config::queue::SqsQueue;
///
/// let queue = SqsQueue::new()
///     .region("eu-west-1")
///     .prefix("https://sqs.eu-west-1.amazonaws.com/123456789012")
///     .suffix("-production")
///     .queue("emails");
/// ```
///
/// A job's attempt number is SQS's approximate receive count, so a job can occasionally run once
/// more or once less than its allowed tries. A release or backoff ends at most 12 hours after the
/// worker took the job. The `queue:clear` command purges the queue, which SQS allows once a minute
/// per queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqsQueue {
    /// The AWS region, or `None` for the region that the AWS SDK finds, such as from
    /// `AWS_REGION`.
    pub region: Option<String>,
    /// The start of every queue's URL, up to the queue's name, or empty to look up URLs by name.
    pub prefix: String,
    /// The text added to the end of every queue's name, such as an environment's name.
    pub suffix: String,
    /// The queue that jobs join when they don't name one.
    pub queue: String,
    /// Another SQS endpoint, such as a local emulator's `http://localhost:4566`.
    pub endpoint: Option<String>,
    /// An access key, or `None` for the credentials that the AWS SDK finds, such as an instance's
    /// role.
    pub credentials: Option<AwsCredentials>,
    /// Where payloads too large for an SQS message are kept, or `None` to make dispatching them
    /// fail.
    pub overflow: Option<SqsOverflow>,
}

impl SqsQueue {
    /// Returns a connection that uses the AWS SDK's region and credentials, looks up queue URLs by
    /// name, and uses the `default` queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            region: None,
            prefix: String::new(),
            suffix: String::new(),
            queue: "default".into(),
            endpoint: None,
            credentials: None,
            overflow: None,
        }
    }

    /// Returns a connection that reads these variables when they're set:
    ///
    /// | Variable | Setting |
    /// | --- | --- |
    /// | `SQS_REGION`, then `AWS_DEFAULT_REGION` | `region` |
    /// | `SQS_PREFIX` | `prefix` |
    /// | `SQS_SUFFIX` | `suffix` |
    /// | `SQS_QUEUE` | `queue` |
    /// | `AWS_ENDPOINT_URL_SQS` | `endpoint` |
    /// | `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN` | `credentials`, when both the key and the secret are set |
    /// | `SQS_OVERFLOW_ENABLED`, `SQS_OVERFLOW_STORE` | `overflow`, in the named cache store or the default store, when enabled |
    pub fn from_env(env: &Env) -> Self {
        let queue = Self::new();

        Self {
            region: env.get("SQS_REGION").or_else(|| env.get("AWS_DEFAULT_REGION")),
            prefix: env.get("SQS_PREFIX").unwrap_or(queue.prefix),
            suffix: env.get("SQS_SUFFIX").unwrap_or(queue.suffix),
            queue: env.get("SQS_QUEUE").unwrap_or(queue.queue),
            endpoint: env.get("AWS_ENDPOINT_URL_SQS").or(queue.endpoint),
            credentials: AwsCredentials::from_env(env),
            overflow: env.get("SQS_OVERFLOW_ENABLED").unwrap_or(false).then(|| SqsOverflow {
                store: env.get("SQS_OVERFLOW_STORE"),
                always: false,
            }),
        }
    }

    /// Sets the AWS region.
    #[must_use]
    pub fn region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// Sets the start of every queue's URL, such as
    /// `https://sqs.us-east-1.amazonaws.com/123456789012`.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// Sets the text added to the end of every queue's name.
    #[must_use]
    pub fn suffix(mut self, suffix: impl Into<String>) -> Self {
        self.suffix = suffix.into();
        self
    }

    /// Sets the queue that jobs join when they don't name one.
    #[must_use]
    pub fn queue(mut self, queue: impl Into<String>) -> Self {
        self.queue = queue.into();
        self
    }

    /// Sends requests to another endpoint, such as a local emulator.
    #[must_use]
    pub fn endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// Keeps payloads that are too large for an SQS message in a cache store.
    #[must_use]
    pub fn overflow(mut self, overflow: SqsOverflow) -> Self {
        self.overflow = Some(overflow);
        self
    }

    /// Signs requests with the given access key, instead of the credentials that the AWS SDK
    /// finds.
    #[must_use]
    pub fn credentials(mut self, key: impl Into<String>, secret: impl Into<String>) -> Self {
        self.credentials = Some(AwsCredentials::new(key, secret));
        self
    }
}

impl Default for SqsQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// The cache store where an SQS connection keeps payloads that are too large for an SQS message.
///
/// An SQS message holds at most 1 MiB. A larger payload goes into the cache, and the message
/// carries the payload's cache key instead. The worker reads the payload back from the cache, and
/// removes it when the job is finished. Use a store that every process shares, such as `database`
/// or `redis`. The cache keeps a payload for 14 days after dispatch, so a job that hasn't finished
/// by then fails for good.
///
/// ```
/// use laravel::config::queue::{SqsOverflow, SqsQueue};
///
/// let queue = SqsQueue::new()
///     .queue("exports")
///     .overflow(SqsOverflow::new().store("redis"));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SqsOverflow {
    /// The cache store, or `None` for the default store.
    pub store: Option<String>,
    /// Whether every payload goes into the cache, not only the payloads too large for SQS.
    pub always: bool,
}

impl SqsOverflow {
    /// Returns an overflow that keeps payloads too large for SQS in the default cache store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the cache store.
    #[must_use]
    pub fn store(mut self, store: impl Into<String>) -> Self {
        self.store = Some(store.into());
        self
    }

    /// Keeps every payload in the cache, not only the payloads too large for SQS.
    #[must_use]
    pub const fn always(mut self) -> Self {
        self.always = true;
        self
    }
}

/// An AWS access key. The `Debug` output shows only the key's ID.
#[derive(Clone, PartialEq, Eq)]
pub struct AwsCredentials {
    /// The access key's ID.
    pub key: String,
    /// The secret access key.
    pub secret: String,
    /// A session token, for temporary credentials.
    pub token: Option<String>,
}

impl AwsCredentials {
    pub(super) fn new(key: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            secret: secret.into(),
            token: None,
        }
    }

    pub(super) fn from_env(env: &Env) -> Option<Self> {
        Some(Self {
            key: env.get("AWS_ACCESS_KEY_ID")?,
            secret: env.get("AWS_SECRET_ACCESS_KEY")?,
            token: env.get("AWS_SESSION_TOKEN"),
        })
    }
}

impl fmt::Debug for AwsCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AwsCredentials")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// A connection to Laravel Cloud's managed queues, with the `cloud` driver. Needs the `sqs`
/// feature.
///
/// Laravel Cloud describes an application's managed queues in
/// `LARAVEL_CLOUD_MANAGED_QUEUES_CONFIG`, and [`Queue::from_env`] reads that variable into the
/// `cloud` connection, so applications don't build the connection themselves. Managed queues are
/// SQS queues. A worker for a single queue takes its jobs from Laravel Cloud's agent when the
/// agent is enabled, and from SQS otherwise.
///
/// The connection reports each job's progress, and each job that fails for good, to Laravel
/// Cloud's event socket, which `LARAVEL_CLOUD_LOG_SOCKET` names. The `queue:failed`,
/// `queue:forget`, and `queue:flush` commands don't see the failed jobs that Laravel Cloud keeps.
/// The Laravel Cloud dashboard retries those jobs by running `queue:retry` with a Laravel Cloud
/// URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudQueue {
    /// The SQS connection behind the managed queues.
    pub connection: SqsQueue,
    /// The agent's Unix socket, when the agent is enabled.
    pub agent: Option<PathBuf>,
    /// The socket where Laravel Cloud receives queue events and failed jobs, such as
    /// `unix:///tmp/cloud-init.sock` or `tcp://127.0.0.1:9000`.
    pub events: String,
}

/// Laravel Cloud's description of an application's managed queues.
#[derive(Deserialize)]
struct CloudConfig {
    connection: CloudConnection,
    agent: Option<CloudAgent>,
}

#[derive(Deserialize)]
struct CloudConnection {
    region: Option<String>,
    #[serde(default)]
    prefix: String,
    #[serde(default)]
    suffix: String,
    #[serde(default = "default_queue")]
    queue: String,
    key: Option<String>,
    secret: Option<String>,
    token: Option<String>,
    overflow: Option<CloudOverflow>,
}

#[derive(Deserialize)]
struct CloudOverflow {
    #[serde(default)]
    enabled: bool,
    store: Option<String>,
    #[serde(default)]
    always: bool,
}

#[derive(Deserialize)]
struct CloudAgent {
    #[serde(default)]
    enabled: bool,
    socket: Option<PathBuf>,
}

fn default_queue() -> String {
    "default".into()
}

impl FromStr for CloudQueue {
    type Err = serde_json::Error;

    /// Parses Laravel Cloud's JSON description of managed queues.
    fn from_str(json: &str) -> Result<Self, Self::Err> {
        let config: CloudConfig = serde_json::from_str(json)?;
        let connection = config.connection;
        let credentials = connection
            .key
            .filter(|key| !key.is_empty())
            .zip(connection.secret.filter(|secret| !secret.is_empty()))
            .map(|(key, secret)| AwsCredentials {
                key,
                secret,
                token: connection.token.filter(|token| !token.is_empty()),
            });

        Ok(Self {
            connection: SqsQueue {
                region: connection.region,
                prefix: connection.prefix,
                suffix: connection.suffix,
                queue: connection.queue,
                endpoint: None,
                credentials,
                overflow: connection
                    .overflow
                    .filter(|overflow| overflow.enabled)
                    .map(|overflow| SqsOverflow {
                        store: overflow.store.filter(|store| !store.is_empty()),
                        always: overflow.always,
                    }),
            },
            agent: config
                .agent
                .filter(|agent| agent.enabled)
                .map(|agent| agent.socket.unwrap_or_else(|| "/tmp/cloud-agent.sock".into())),
            events: "unix:///tmp/cloud-init.sock".into(),
        })
    }
}

/// Where jobs that have failed for good are kept.
///
/// Failed jobs from every driver except `cloud` go here, so the `redis` and `sqs` drivers need a
/// database feature unless failed jobs are discarded. When the table is missing, the worker
/// reports that it couldn't keep the job, and the job is lost.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailedJobs {
    /// Keeps failed jobs in a database table. The application creates the table with the failed
    /// jobs table schema.
    Database(DatabaseFailedJobs),
    /// Keeps no failed jobs. A job that fails for good is reported, then discarded.
    Discard,
}

impl Default for FailedJobs {
    fn default() -> Self {
        Self::Database(DatabaseFailedJobs::new())
    }
}

impl From<DatabaseFailedJobs> for FailedJobs {
    fn from(failed: DatabaseFailedJobs) -> Self {
        Self::Database(failed)
    }
}

/// The database table where failed jobs are kept.
///
/// ```
/// use laravel::config::queue::DatabaseFailedJobs;
///
/// let failed = DatabaseFailedJobs::new()
///     .connection("reporting")
///     .table("failed_report_jobs");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseFailedJobs {
    /// The name of the database connection, or `None` for the default connection.
    pub connection: Option<String>,
    /// The table, optionally qualified by its schema, such as `queue.failed_jobs`.
    pub table: String,
}

impl DatabaseFailedJobs {
    /// Returns failed jobs kept in the `failed_jobs` table of the default database connection.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: None,
            table: "failed_jobs".into(),
        }
    }

    /// Returns failed jobs that read `DB_QUEUE_FAILED_CONNECTION` and `DB_QUEUE_FAILED_TABLE`. A
    /// variable that isn't set keeps the default from [`DatabaseFailedJobs::new`].
    pub fn from_env(env: &Env) -> Self {
        let failed = Self::new();

        Self {
            connection: env.get("DB_QUEUE_FAILED_CONNECTION").or(failed.connection),
            table: env.get("DB_QUEUE_FAILED_TABLE").unwrap_or(failed.table),
        }
    }

    /// Sets the named database connection to use instead of the default connection.
    #[must_use]
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.connection = Some(name.into());
        self
    }

    /// Sets the table, optionally qualified by its schema.
    #[must_use]
    pub fn table(mut self, table: impl Into<String>) -> Self {
        self.table = table.into();
        self
    }
}

impl Default for DatabaseFailedJobs {
    fn default() -> Self {
        Self::new()
    }
}

/// The two database tables where batches are kept, with one row for each batch and one row for
/// each of its jobs.
///
/// ```
/// use laravel::config::queue::DatabaseBatches;
///
/// let batches = DatabaseBatches::new()
///     .connection("reporting")
///     .table("report_batches")
///     .jobs_table("report_batch_jobs");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseBatches {
    /// The name of the database connection, or `None` for the default connection.
    pub connection: Option<String>,
    /// The table of batches, optionally qualified by its schema.
    pub table: String,
    /// The table of the batches' jobs, optionally qualified by its schema.
    pub jobs_table: String,
}

impl DatabaseBatches {
    /// Returns batches kept in the `job_batches` and `job_batch_jobs` tables of the default
    /// database connection.
    #[must_use]
    pub fn new() -> Self {
        Self {
            connection: None,
            table: "job_batches".into(),
            jobs_table: "job_batch_jobs".into(),
        }
    }

    /// Sets the named database connection to use instead of the default connection.
    #[must_use]
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.connection = Some(name.into());
        self
    }

    /// Sets the table for the batches.
    #[must_use]
    pub fn table(mut self, table: impl Into<String>) -> Self {
        self.table = table.into();
        self
    }

    /// Sets the table for the batches' jobs.
    #[must_use]
    pub fn jobs_table(mut self, table: impl Into<String>) -> Self {
        self.jobs_table = table.into();
        self
    }
}

impl Default for DatabaseBatches {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_environment_chooses_the_default_connection_and_database_settings() {
        let env = Env::from_iter([
            ("QUEUE_CONNECTION", "sync"),
            ("DB_QUEUE_CONNECTION", "jobs"),
            ("DB_QUEUE_TABLE", "queued_jobs"),
            ("DB_QUEUE", "emails"),
            ("DB_QUEUE_FAILED_CONNECTION", "audit"),
            ("DB_QUEUE_FAILED_TABLE", "dead_jobs"),
            ("REDIS_QUEUE_CONNECTION", "queues"),
            ("REDIS_QUEUE", "mail"),
        ]);
        let queue = Queue::from_env(&env);

        assert_eq!(queue.default, "sync");
        assert_eq!(
            queue.connections["database"],
            ConnectionConfig::Database(DatabaseQueue {
                connection: Some("jobs".into()),
                table: "queued_jobs".into(),
                queue: "emails".into(),
            })
        );
        assert_eq!(
            queue.connections["redis"],
            RedisQueue::new().connection("queues").queue("mail").into()
        );
        assert_eq!(
            queue.failed,
            FailedJobs::Database(DatabaseFailedJobs {
                connection: Some("audit".into()),
                table: "dead_jobs".into(),
            })
        );
        assert_eq!(Queue::from_env(&Env::default()), Queue::default());
    }

    #[test]
    fn sqs_uses_its_own_region_unless_it_is_empty() {
        for (region, expected) in [("ap-southeast-1", "ap-southeast-1"), ("", "us-east-1")] {
            let env = Env::from_iter([("AWS_DEFAULT_REGION", "us-east-1"), ("SQS_REGION", region)]);

            assert_eq!(SqsQueue::from_env(&env).region.as_deref(), Some(expected));
        }
    }

    #[test]
    fn the_environment_configures_sqs_and_laravel_clouds_managed_queues() {
        let env = Env::from_iter([
            ("AWS_DEFAULT_REGION", "eu-west-1"),
            ("AWS_ACCESS_KEY_ID", "AKIAEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("SQS_PREFIX", "https://sqs.eu-west-1.amazonaws.com/123456789012"),
            ("SQS_SUFFIX", "-production"),
            ("SQS_QUEUE", "emails"),
            ("SQS_OVERFLOW_ENABLED", "true"),
            ("SQS_OVERFLOW_STORE", "redis"),
            ("CLOUD_QUEUE_OVERFLOW_ENABLED", "true"),
            ("LARAVEL_CLOUD_LOG_SOCKET", "unix:///run/cloud-events.sock"),
            (
                "LARAVEL_CLOUD_MANAGED_QUEUES_CONFIG",
                r#"{"driver":"cloud","connection":{"driver":"sqs","region":"us-east-2",
                    "prefix":"https://sqs.us-east-2.amazonaws.com/1234567","suffix":"-env-8280","queue":"default"},
                    "queues":{"default":{},"emails":{}},"agent":{"enabled":true}}"#,
            ),
        ]);
        let queue = Queue::from_env(&env);

        let ConnectionConfig::Sqs(sqs) = &queue.connections["sqs"] else {
            panic!("the sqs connection uses the sqs driver");
        };
        assert_eq!(sqs.region.as_deref(), Some("eu-west-1"));
        assert_eq!(
            (sqs.prefix.as_str(), sqs.suffix.as_str(), sqs.queue.as_str()),
            (
                "https://sqs.eu-west-1.amazonaws.com/123456789012",
                "-production",
                "emails"
            )
        );
        assert_eq!(
            sqs.credentials.as_ref().map(|credentials| credentials.key.as_str()),
            Some("AKIAEXAMPLE")
        );
        assert!(!format!("{sqs:?}").contains("secret"), "debug output hides the secret");
        assert_eq!(sqs.overflow, Some(SqsOverflow::new().store("redis")));

        let ConnectionConfig::Cloud(cloud) = &queue.connections["cloud"] else {
            panic!("Laravel Cloud's managed queues use the cloud driver");
        };
        assert_eq!(cloud.connection.region.as_deref(), Some("us-east-2"));
        assert_eq!(cloud.connection.suffix, "-env-8280");
        assert_eq!(
            cloud.connection.credentials, None,
            "Laravel Cloud's own credentials apply"
        );
        assert_eq!(
            cloud.agent.as_deref(),
            Some(std::path::Path::new("/tmp/cloud-agent.sock"))
        );
        assert_eq!(cloud.events, "unix:///run/cloud-events.sock");
        assert_eq!(cloud.connection.overflow, Some(SqsOverflow::new()));
        assert!(!Queue::default().connections.contains_key("cloud"));
    }

    #[test]
    fn invalid_managed_queue_config_is_reported() {
        let env = Env::from_iter([("LARAVEL_CLOUD_MANAGED_QUEUES_CONFIG", "{\"connection\":")]);

        assert!(!Queue::from_env(&env).connections.contains_key("cloud"));
        assert!(env.validate().is_err());
    }
}

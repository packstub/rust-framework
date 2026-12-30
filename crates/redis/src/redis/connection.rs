use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use ::redis::aio::{ConnectionLike, ConnectionManager, ConnectionManagerConfig, MultiplexedConnection};
use ::redis::cluster::ClusterClient;
use ::redis::cluster_async::ClusterConnection;
use ::redis::{
    Arg, AsyncConnectionConfig, Client, Cmd, FromRedisValue, Pipeline, RedisError, RedisFuture, RedisResult,
    ServerErrorKind, ToRedisArgs, Value,
};
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use serde::Serialize;
use tracing::Instrument;

use super::message;
use super::pending::{PendingCommand, PendingScript};
use super::subscription::{Subscription, Topics};
use crate::Result;
use crate::config::redis::{ConnectionConfig, Source};
use crate::foundation::telemetry::Summary;

/// A named Redis connection: one server, or a cluster.
///
/// Clones share one multiplexed connection, which opens on the first command.
///
/// A connection is lost when its socket closes, when a command gets no response in time, or when the server answers
/// `READONLY`, as a primary does after a failover demotes it. The next command then opens a new connection, which
/// looks the host up again and selects the same database. A command that the demoted primary refused never ran, so
/// it runs once more on the new connection instead of failing. After a closed socket, the command may have run, so
/// only reads, such as `GET` and `HGETALL`, run again, and writes fail. Pipelines and transactions never run again.
/// If the server hasn't answered for over five seconds, the next command sends `PING` first. If the check finds
/// that the connection is lost, the command runs on a new connection.
/// When Redis is unreachable, opening the connection tries three more times, waiting up to a second between
/// attempts, before the command fails.
///
/// Every command of the [`client`](crate::redis::client) crate runs on a connection: the typed
/// [`Commands`](crate::redis::Commands), [pipelines](crate::redis::client::Pipeline), and
/// [scripts](crate::redis::client::Script). [`command`](Self::command) runs any other command, and
/// [`eval`](Self::eval) runs a Lua script.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::redis::{self, Commands};
///
/// let mut redis = redis::default_connection()?;
/// redis.set("name", "Taylor").await?;
/// let name = redis.get("name").await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Connection(Arc<Inner>);

struct Inner {
    name: String,
    target: Target,
}

enum Target {
    Server(Server),
    Cluster(Cluster),
}

impl Connection {
    pub(super) fn new(name: &str, config: &ConnectionConfig) -> Result<Self> {
        crate::tls::install_crypto_provider();

        let invalid = |error| crate::error::fail(format!("Redis connection `{name}` is invalid: {error}"));
        let target = match &config.source {
            Source::Url(url) => Target::Server(Server::new(url, config).map_err(invalid)?),
            Source::Cluster(_) if config.database.is_some_and(|database| database != 0) => {
                return Err(crate::error::fail(format!(
                    "Redis connection `{name}` is a cluster, which only has database 0"
                )));
            }
            Source::Cluster(nodes) => Target::Cluster(Cluster::new(nodes, config).map_err(invalid)?),
            _ => unreachable!("all Redis `Source` variants are handled"),
        };

        Ok(Self(Arc::new(Inner {
            name: name.to_owned(),
            target,
        })))
    }

    /// The connection's name.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// Run commands in one transaction, with `MULTI` and `EXEC`, and return their results.
    ///
    /// No other client's command runs between them. Redis runs them only once it receives the whole transaction, so
    /// one command can't use another's result. When it needs to, use a [script](Self::eval) instead. A command marked
    /// with `ignore` leaves its result out of the returned value.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis;
    ///
    /// let (user_visits, total_visits): (i64, i64) = redis::default_connection()?
    ///     .transaction(|tx| {
    ///         tx.incr("user_visits", 1).incr("total_visits", 1);
    ///     })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when a command fails, or the results don't decode as `T`.
    pub async fn transaction<T: FromRedisValue>(&self, commands: impl FnOnce(&mut Pipeline)) -> Result<T> {
        self.pipeline(|pipeline| commands(pipeline.atomic())).await
    }

    /// Send commands in one round trip, and return their results. Redis runs them in order, but may run other
    /// clients' commands between them. A command marked with `ignore` leaves its result out of the returned value.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis;
    ///
    /// let () = redis::default_connection()?
    ///     .pipeline(|pipe| {
    ///         for i in 0..1000 {
    ///             pipe.set(format!("key:{i}"), i).ignore();
    ///         }
    ///     })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when a command fails, or the results don't decode as `T`.
    pub async fn pipeline<T: FromRedisValue>(&self, commands: impl FnOnce(&mut Pipeline)) -> Result<T> {
        let mut pipeline = ::redis::pipe();
        commands(&mut pipeline);

        Ok(pipeline.query_async(&mut self.clone()).await?)
    }

    /// Build a command that has no [`Commands`](crate::redis::Commands) method, then `.await` it for the reply.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis;
    ///
    /// let redis = redis::default_connection()?;
    /// let info: String = redis.command("CLIENT").arg("INFO").await?;
    /// let () = redis.command("CLIENT").arg("SETNAME").arg("worker").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Awaiting it fails when the command fails, or the reply doesn't decode as `T`.
    pub fn command<T>(&self, name: &str) -> PendingCommand<T> {
        PendingCommand::new(self.clone(), name)
    }

    /// Build a call to a Lua script, then `.await` it for the script's return value.
    ///
    /// The script runs on the server as one atomic operation, and reads its keys from `KEYS` and other values
    /// from `ARGV`. Each call sends the script's SHA-1 hash, and sends the whole script only when the server
    /// hasn't cached it yet.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis;
    ///
    /// let visits: i64 = redis::default_connection()?
    ///     .eval("return redis.call('INCRBY', KEYS[1], ARGV[1])")
    ///     .key("visits")
    ///     .arg(5)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Awaiting it fails when the script fails, or its return value doesn't decode as `T`.
    pub fn eval<T>(&self, script: &str) -> PendingScript<T> {
        PendingScript::new(self.clone(), script)
    }

    /// Publish a message on a channel, and return how many subscribers received it.
    ///
    /// `publish` sends strings, numbers, booleans, and fieldless enum variants as they are. It sends structs, maps,
    /// and collections as JSON, which [`Message::json`](crate::redis::Message::json) reads.
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize)] struct OrderShipped { id: u64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis;
    ///
    /// redis::default_connection()?.publish("orders", OrderShipped { id: 42 }).await?;
    /// redis::default_connection()?.publish("news", "We're open").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the message doesn't serialize, or the command fails.
    pub async fn publish(&self, channel: &str, message: impl Serialize) -> Result<usize> {
        let body = message::body(message)?;

        Ok(::redis::cmd("PUBLISH")
            .arg(channel)
            .arg(body)
            .query_async(&mut self.clone())
            .await?)
    }

    /// Open a dedicated connection for commands that would hold up the shared connection, such as `BLPOP`,
    /// or that keep state on it, such as `WATCH`.
    ///
    /// The dedicated connection selects the same database, has no response timeout, and closes when it's dropped.
    /// It doesn't reconnect, so a lost connection fails the next command instead of silently dropping a `WATCH`.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::redis::{self, Commands};
    ///
    /// let mut worker = redis::default_connection()?.dedicated().await?;
    /// let job = worker.blpop("queue:default", 5.0).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the connection can't be opened, or when it's a cluster.
    pub async fn dedicated(&self) -> Result<MultiplexedConnection> {
        let server = self.server("dedicated connections")?;
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(server.connect_timeout))
            .set_response_timeout(None);

        Ok(server
            .client
            .get_multiplexed_async_connection_with_config(&config)
            .await?)
    }

    /// Subscribe to channels on a dedicated connection, and receive their [messages](crate::redis::Message) as
    /// a stream. Dropping the stream unsubscribes. After a lost connection, the subscription reconnects for up to
    /// 30 seconds, as [`Subscription`] describes.
    ///
    /// ```no_run
    /// # #[derive(serde::Deserialize)] struct OrderShipped { id: u64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::stream::StreamExt;
    /// use laravel::redis;
    ///
    /// let mut messages = redis::default_connection()?.subscribe(&["orders", "refunds"]).await?;
    /// while let Some(message) = messages.next().await {
    ///     let order: OrderShipped = message.json()?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the connection can't be opened, or when it's a cluster.
    pub async fn subscribe(&self, channels: impl ToRedisArgs) -> Result<Subscription> {
        self.listen(Topics::Channels(channels.to_redis_args())).await
    }

    /// Subscribe to every channel that matches one of the patterns, such as `users.*`, as
    /// [`subscribe`](Self::subscribe) does. Each message's [`pattern`](crate::redis::Message::pattern) is the
    /// pattern it matched.
    ///
    /// # Errors
    ///
    /// Fails when the connection can't be opened, or when it's a cluster.
    pub async fn psubscribe(&self, patterns: impl ToRedisArgs) -> Result<Subscription> {
        self.listen(Topics::Patterns(patterns.to_redis_args())).await
    }

    async fn listen(&self, topics: Topics) -> Result<Subscription> {
        let server = self.server("subscriptions")?;

        Subscription::open(server.client.clone(), server.connect_timeout, topics).await
    }

    fn server(&self, feature: &str) -> Result<&Server> {
        match &self.0.target {
            Target::Server(server) => Ok(server),
            Target::Cluster(_) => Err(crate::error::fail(format!(
                "Redis connection `{}` is a cluster, which doesn't support {feature}",
                self.0.name
            ))),
        }
    }
}

impl ConnectionLike for Connection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a Cmd) -> RedisFuture<'a, Value> {
        let target = &self.0.target;
        let send = async move {
            match target.send(cmd).await {
                reply if should_repeat(cmd, &reply) => target.send(cmd).await,
                reply => reply,
            }
        };

        self.traced(Some(cmd), 1, send, server_error)
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        let send = self.0.target.send_pipeline(pipeline, offset, count);

        self.traced(None, pipeline.len(), send, |replies| {
            replies.iter().find_map(server_error)
        })
    }

    fn get_db(&self) -> i64 {
        match &self.0.target {
            Target::Server(server) => server.client.get_connection_info().redis_settings().db(),
            Target::Cluster(_) => 0,
        }
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("name", &self.0.name)
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Keep error messages in logs only. Redis can quote command arguments in them, so spans get just the summary.
    fn traced<'a, T: Send + 'a>(
        &'a self,
        cmd: Option<&'a Cmd>,
        commands: usize,
        send: impl Future<Output = RedisResult<T>> + Send + 'a,
        reply_error: impl FnOnce(&T) -> Option<(Summary, String)> + Send + 'a,
    ) -> RedisFuture<'a, T> {
        let span = self.span(cmd);
        let recorded = span.clone();
        let traced = async move {
            let started = Instant::now();
            let reply = send.await;
            let error = match &reply {
                Ok(value) => reply_error(value),
                Err(error) => Some((summary(error.code()), error.to_string())),
            };
            if let Some((summary, _)) = &error {
                crate::foundation::telemetry::fail(&recorded, summary);
            }
            self.log(cmd, commands, error, started);

            reply
        };

        Box::pin(traced.instrument(span))
    }

    /// A `debug` span for tracing tools, for a command, or for a pipeline when there's no command. The span is
    /// named by the command, such as `GET`. Arguments are left out, since they may hold secrets.
    fn span(&self, cmd: Option<&Cmd>) -> tracing::Span {
        let span = tracing::debug_span!(
            target: crate::foundation::telemetry::REDIS_TARGET,
            "redis",
            otel.name = tracing::field::Empty,
            otel.kind = "client",
            sentry.name = tracing::field::Empty,
            sentry.op = "db.redis",
            otel.status_code = tracing::field::Empty,
            db.system.name = "redis",
            db.operation.name = tracing::field::Empty,
        );
        if !span.is_disabled() {
            let command = command_name(cmd);
            span.record("otel.name", command.as_str());
            span.record("sentry.name", command.as_str());
            span.record("db.operation.name", command.as_str());
        }

        span
    }

    fn log(&self, cmd: Option<&Cmd>, commands: usize, error: Option<(Summary, String)>, started: Instant) {
        if !tracing::enabled!(target: crate::foundation::telemetry::REDIS_TARGET, tracing::Level::DEBUG) {
            return;
        }

        let command = command_name(cmd);
        let duration_ms = crate::foundation::telemetry::duration_ms(started.elapsed());
        match error {
            None => tracing::debug!(
                target: crate::foundation::telemetry::REDIS_TARGET,
                connection = %self.0.name,
                command,
                commands,
                duration_ms,
                "Redis command executed",
            ),
            Some((summary, error)) => {
                crate::foundation::telemetry::logging_text(error.clone(), summary, || {
                    tracing::debug!(
                        target: crate::foundation::telemetry::REDIS_TARGET,
                        connection = %self.0.name,
                        command,
                        commands,
                        duration_ms,
                        error,
                        "Redis command failed",
                    );
                });
            }
        }
    }
}

fn command_name(cmd: Option<&Cmd>) -> String {
    let Some(cmd) = cmd else {
        return "PIPELINE".to_owned();
    };

    match cmd.args_iter().next() {
        Some(Arg::Simple(name)) if !name.is_empty() => String::from_utf8_lossy(name).to_ascii_uppercase(),
        _ => "REDIS".to_owned(),
    }
}

fn server_error(value: &Value) -> Option<(Summary, String)> {
    match value {
        Value::ServerError(error) => Some((summary(Some(error.code())), error.to_string())),
        _ => None,
    }
}

inventory::submit! {
    crate::foundation::telemetry::Summarizer(|error| error.downcast_ref::<RedisError>().map(|error| summary(error.code())))
}

/// The summary for an error with Redis's code, such as `WRONGTYPE`, or with none.
fn summary(code: Option<&str>) -> Summary {
    match code.filter(|code| !code.is_empty()) {
        Some(code) => Summary::new(code, format!("redis error {code}")).with_response_status_code(code),
        None => Summary::new("_OTHER", "redis error"),
    }
}

impl Target {
    async fn send(&self, cmd: &Cmd) -> RedisResult<Value> {
        match self {
            Self::Server(server) => {
                server
                    .send(async |mut manager| manager.req_packed_command(cmd).await, is_read_only)
                    .await
            }
            Self::Cluster(cluster) => cluster.connection().await?.req_packed_command(cmd).await,
        }
    }

    async fn send_pipeline(&self, pipeline: &Pipeline, offset: usize, count: usize) -> RedisResult<Vec<Value>> {
        match self {
            Self::Server(server) => {
                server
                    .send(
                        async |mut manager| manager.req_packed_commands(pipeline, offset, count).await,
                        |replies: &Vec<Value>| replies.iter().any(is_read_only),
                    )
                    .await
            }
            Self::Cluster(cluster) => {
                cluster
                    .connection()
                    .await?
                    .req_packed_commands(pipeline, offset, count)
                    .await
            }
        }
    }
}

struct Server {
    client: Client,
    connect_timeout: Duration,
    response_timeout: Option<Duration>,
    shared: Mutex<Option<Arc<SharedConnection>>>,
}

/// The connection that commands share, and when the server last answered on it.
struct SharedConnection {
    manager: ConnectionManager,
    answered_at: Mutex<Moment>,
}

impl SharedConnection {
    fn answered(&self) {
        *self.answered_at.lock().unwrap_or_else(PoisonError::into_inner) = Moment::now();
    }

    fn idle_for(&self) -> Duration {
        self.answered_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .elapsed(Moment::now())
    }
}

/// How long the shared connection may go without an answer before it's pinged ahead of the next command.
/// Keep this below the ten-second idle timeout of hibernating Valkey caches on Laravel Cloud.
const PING_IDLE_AFTER: Duration = Duration::from_secs(5);

/// A point in time on both clocks so suspend and checkpoint restores that pause `Instant` still count.
#[derive(Clone, Copy)]
struct Moment {
    monotonic: tokio::time::Instant,
    system: SystemTime,
}

impl Moment {
    fn now() -> Self {
        Self {
            monotonic: tokio::time::Instant::now(),
            system: SystemTime::now(),
        }
    }

    fn elapsed(self, now: Self) -> Duration {
        let monotonic = now.monotonic.saturating_duration_since(self.monotonic);
        let system = now.system.duration_since(self.system).unwrap_or_default();
        monotonic.max(system)
    }
}

impl Server {
    fn new(url: &str, config: &ConnectionConfig) -> RedisResult<Self> {
        let mut info = ::redis::IntoConnectionInfo::into_connection_info(url)?;
        if let Some(database) = config.database {
            let settings = info.redis_settings().clone().set_db(database.into());
            info = info.set_redis_settings(settings);
        }

        Ok(Self {
            client: Client::open(info)?,
            connect_timeout: *config.connect_timeout,
            response_timeout: config.response_timeout.map(Duration::from),
            shared: Mutex::new(None),
        })
    }

    /// The shared connection, pinged first when it sat idle. A server's `timeout` or a proxy may close an idle
    /// socket, and a command sent after that fails before it's written, with the same error as a command that
    /// was cut off after it ran. The `PING` is safe to lose, and a lost connection is replaced before the command.
    async fn checked(&self) -> Arc<SharedConnection> {
        let shared = self.shared();
        if shared.idle_for() <= PING_IDLE_AFTER {
            return shared;
        }

        match shared.manager.clone().req_packed_command(&::redis::cmd("PING")).await {
            Ok(_) => {
                shared.answered();
                shared
            }
            Err(error) if is_unusable(&error) => {
                self.forget(&shared);
                self.shared()
            }
            Err(_) => shared,
        }
    }

    /// Send on the shared connection, and forget it when the reply shows it's lost: an unusable socket, or a
    /// reply that `read_only` says came from a demoted primary.
    async fn send<T>(
        &self,
        send: impl AsyncFnOnce(ConnectionManager) -> RedisResult<T>,
        read_only: impl Fn(&T) -> bool,
    ) -> RedisResult<T> {
        let shared = self.checked().await;
        let reply = send(shared.manager.clone()).await;
        let lost = match &reply {
            Ok(reply) => read_only(reply),
            Err(error) => is_unusable(error),
        };
        if lost {
            self.forget(&shared);
        } else if reply.is_ok() {
            shared.answered();
        }

        reply
    }

    fn shared(&self) -> Arc<SharedConnection> {
        // Created on first use rather than at lookup, since it needs a Tokio runtime...
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        let shared = shared.get_or_insert_with(|| {
            let config = ConnectionManagerConfig::new()
                .set_connection_timeout(Some(self.connect_timeout))
                .set_response_timeout(self.response_timeout)
                .set_number_of_retries(3)
                .set_max_delay(Duration::from_secs(1));

            let manager = ConnectionManager::new_lazy_with_config(self.client.clone(), config)
                .expect("the configuration subscribes to nothing, so it has no push sender to require");

            Arc::new(SharedConnection {
                manager,
                answered_at: Mutex::new(Moment::now()),
            })
        });

        Arc::clone(shared)
    }

    /// After a lost connection, give the next command a fresh connection, which looks the host up again.
    /// A demoted primary keeps its socket open but answers writes with `READONLY`, so reconnecting in place
    /// would stay on it. Only the connection that failed is forgotten, not one another command already replaced.
    fn forget(&self, used: &Arc<SharedConnection>) {
        let mut shared = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if shared.as_ref().is_some_and(|current| Arc::ptr_eq(current, used)) {
            *shared = None;
        }
    }
}

type Connecting = Shared<BoxFuture<'static, RedisResult<ClusterConnection>>>;

struct Cluster {
    client: ClusterClient,
    connecting: Mutex<Option<Connecting>>,
}

impl Cluster {
    fn new(nodes: &[String], config: &ConnectionConfig) -> RedisResult<Self> {
        let mut builder = ClusterClient::builder(nodes.to_vec()).connection_timeout(*config.connect_timeout);
        if let Some(timeout) = config.response_timeout {
            builder = builder.response_timeout(*timeout);
        }

        Ok(Self {
            client: builder.build()?,
            connecting: Mutex::new(None),
        })
    }

    async fn connection(&self) -> RedisResult<ClusterConnection> {
        let connecting = {
            let mut connecting = self.connecting.lock().unwrap_or_else(PoisonError::into_inner);
            match &*connecting {
                Some(attempt) if !matches!(attempt.peek(), Some(Err(_))) => attempt.clone(),
                _ => {
                    let client = self.client.clone();
                    let attempt = async move { client.get_async_connection().await }.boxed().shared();
                    *connecting = Some(attempt.clone());
                    attempt
                }
            }
        };

        connecting.await
    }
}

/// Whether to run a command again on a new connection. A server that a failover demoted to a replica refuses
/// every write with `READONLY`, so the command never ran. When the socket drops, the command may have run, so
/// only a read runs again. Server errors arrive as replies, not as `Err`.
fn should_repeat(cmd: &Cmd, reply: &RedisResult<Value>) -> bool {
    match reply {
        Ok(value) => is_read_only(value),
        Err(error) => error.is_connection_dropped() && is_read(cmd),
    }
}

/// Whether a failed command leaves its connection unusable: the socket dropped, or it stopped answering and
/// never closes.
fn is_unusable(error: &RedisError) -> bool {
    error.is_connection_dropped() || error.is_timeout()
}

fn is_read_only(value: &Value) -> bool {
    matches!(value, Value::ServerError(error) if error.kind() == Some(ServerErrorKind::ReadOnly))
}

/// Whether a command only reads, so it can run again whether or not it ran the first time.
fn is_read(cmd: &Cmd) -> bool {
    let Some(Arg::Simple(name)) = cmd.args_iter().next() else {
        return false;
    };

    READS.iter().any(|read| name.eq_ignore_ascii_case(read.as_bytes()))
}

const READS: &[&str] = &[
    "bitcount",
    "bitpos",
    "dbsize",
    "dump",
    "exists",
    "geodist",
    "geohash",
    "geopos",
    "geosearch",
    "get",
    "getbit",
    "getrange",
    "hexists",
    "hget",
    "hgetall",
    "hkeys",
    "hlen",
    "hmget",
    "hstrlen",
    "hvals",
    "keys",
    "lindex",
    "llen",
    "lpos",
    "lrange",
    "mget",
    "ping",
    "pttl",
    "randomkey",
    "scard",
    "sdiff",
    "sinter",
    "sismember",
    "smembers",
    "smismember",
    "srandmember",
    "strlen",
    "sunion",
    "time",
    "ttl",
    "type",
    "xinfo",
    "xlen",
    "xpending",
    "xrange",
    "xrevrange",
    "zcard",
    "zcount",
    "zlexcount",
    "zmscore",
    "zrange",
    "zrank",
    "zrevrank",
    "zscore",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_told_apart_from_writes() {
        assert!(is_read(::redis::cmd("GET").arg("name")));
        assert!(is_read(::redis::cmd("hgetall").arg("user:1")));

        assert!(!is_read(::redis::cmd("SET").arg("name").arg("Taylor")));
        assert!(!is_read(::redis::cmd("INCR").arg("visits")));
        assert!(!is_read(::redis::cmd("EVALSHA").arg("abc").arg(0)));
    }

    #[test]
    fn moment_elapsed_counts_suspended_time_and_ignores_backward_clock_steps() {
        let now = Moment::now();
        let before_suspend = Moment {
            monotonic: now.monotonic,
            system: now.system - Duration::from_mins(5),
        };
        assert_eq!(before_suspend.elapsed(now), Duration::from_mins(5));

        let after_step_back = Moment {
            monotonic: now.monotonic + Duration::from_mins(2),
            system: now.system - Duration::from_hours(1),
        };
        assert_eq!(now.elapsed(after_step_back), Duration::from_mins(2));
    }
}

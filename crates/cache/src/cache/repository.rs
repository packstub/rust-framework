use crate::wasm::Instant;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use jiff::ZonedDateTimeArithmetic;
use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::Instrument;

use super::lock::Lock;
use super::store::ErasedStore;
use crate::clock::exact_duration;
use crate::context::{Context, Internals};
use crate::error::{Error, Result};
use crate::foundation::telemetry::duration_ms;

const TARGET: &str = crate::foundation::telemetry::CACHE_TARGET;

/// A named cache store that reads and writes typed values. [`laravel::cache::store`](super::store)
/// returns one.
///
/// The repository encodes values as JSON, so it can cache anything Serde can serialize. Reading
/// a value back as another type is an error rather than a miss, except in [`remember`](Self::remember)
/// and [`flexible`](Self::flexible), which compute a new value. The repository prefixes every key with
/// the cache prefix. Repositories are cheap to clone and share their store.
///
/// The repository stores `None` like any other value, so [`remember`](Self::remember) doesn't run
/// again for a callback that returned `None`. Lifetimes in calendar units count from
/// `laravel::now()` in UTC. Values expire on the application's clock, so time travel in tests
/// expires them, except in the Redis store, which expires values on Redis's clock. The database
/// store rounds expiration times up to its connection's time precision.
///
/// Each key the repository reads, writes, or removes, and each flush, logs a `debug` line on the
/// `laravel::cache` target with the store's name, the key without the prefix, and `duration_ms`.
/// Writes also log `ttl_seconds`. For `many` and `put_many`, each key's line has the whole batch's
/// duration. Counters, `touch`, locks, and the keys `flexible` keeps for itself aren't logged.
///
/// A repository's operations panic outside the application. To use a repository in a task,
/// spawn the task with [`laravel::task::spawn`](crate::task::spawn), not `tokio::spawn`.
///
/// ```no_run
/// # #[derive(serde::Serialize, serde::Deserialize)] struct Report;
/// # async fn generate_report() -> laravel::Result<Report> { Ok(Report) }
/// use laravel::time::ToSpan;
///
/// # async fn example() -> laravel::Result<()> {
/// let reports = laravel::cache::store("reports")?;
///
/// let report: Report = reports
///     .remember("monthly", 10.minutes(), || async { generate_report().await })
///     .await?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Repository {
    name: Arc<str>,
    prefix: Arc<str>,
    store: Arc<dyn ErasedStore>,
    id: u64,
    memoized: bool,
}

impl Repository {
    pub(super) fn new(name: &str, prefix: Arc<str>, store: Arc<dyn ErasedStore>, id: u64) -> Self {
        Self {
            name: name.into(),
            prefix,
            store,
            id,
            memoized: false,
        }
    }

    /// The store's name, as configured.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// This store with a memo, which remembers the values it reads for the rest of the current
    /// request, command, or [scope](crate::Application::scope). Reading a key again uses the
    /// remembered value instead of the store. The memo remembers misses too.
    ///
    /// Writing a key through any repository for the store forgets the value remembered for that
    /// key, and flushing forgets every value. The repository doesn't log a read of a remembered
    /// value as a cache hit or miss again. When another process writes a value, the next request's
    /// memo reads it. Work spawned with [`laravel::task`](crate::task) shares its caller's
    /// memo.
    ///
    /// ```no_run
    /// # #[derive(serde::Deserialize)] struct Settings;
    /// # async fn example() -> laravel::Result<()> {
    /// let cache = laravel::cache::memo()?;
    ///
    /// let settings: Option<Settings> = cache.get("settings").await?; // Reads the store...
    /// let settings: Option<Settings> = cache.get("settings").await?; // Uses the remembered value...
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn memo(&self) -> Self {
        Self {
            memoized: true,
            ..self.clone()
        }
    }

    /// The value of a key, or `None` when it's missing or expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read, or when the value can't be read as a `T`.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let (value, span) = self.read(key).await?;
        let Some(value) = value else {
            return Ok(None);
        };

        Ok(Some(self.decode_read(&span, key, &value)?))
    }

    /// Whether a key has a value that hasn't expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn has(&self, key: &str) -> Result<bool> {
        Ok(self.read(key).await?.0.is_some())
    }

    /// The values of several keys, in the order of `keys`, with `None` for each key that's missing
    /// or expired. The database store reads them in one query.
    ///
    /// ```no_run
    /// # #[derive(serde::Deserialize)] struct User;
    /// # async fn example() -> laravel::Result<()> {
    /// let users: Vec<Option<User>> = laravel::cache::many(["user:1", "user:2"]).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read, or when a value can't be read as a `T`.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn many<T: DeserializeOwned>(
        &self,
        keys: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Vec<Option<T>>> {
        let keys: Vec<String> = keys.into_iter().map(|key| key.as_ref().to_owned()).collect();

        let (values, span) = self.read_many(&keys, |_| true).await?;

        values
            .into_iter()
            .zip(&keys)
            .map(|(value, key)| value.map(|value| self.decode_read(&span, key, &value)).transpose())
            .collect()
    }

    /// Remove a key and return the value it had.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written, or when the value can't be read as a `T`.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn pull<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let value = self.get(key).await?;
        self.forget(key).await?;

        Ok(value)
    }

    /// Store a value for `ttl`, such as `5.minutes()` with [`ToSpan`](crate::time::ToSpan) in
    /// scope, or a `std::time::Duration`. A zero TTL removes the key instead.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::cache::put("greeting", "Hello", 5.minutes()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the value can't be serialized, or when the store can't be written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn put(&self, key: &str, value: impl Serialize, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<()> {
        let context = context();
        let ttl = exact_duration(ttl);
        if ttl.is_zero() {
            self.forget(key).await?;
            return Ok(());
        }

        let value = self.encode(key, value)?;

        let started = Instant::now();
        let prefixed = self.key(key);
        let span = self.span("cache.put", Some(key));
        self.trace(&span, self.store.put(&prefixed, value, ttl)).await?;
        self.forget_memoized(&context, [prefixed.as_str()]);
        span.in_scope(|| self.written(key, ttl, started.elapsed()));

        Ok(())
    }

    /// Store several values for `ttl`. A zero TTL removes the keys instead. The database store
    /// writes them in one query.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::cache::put_many([("user:1", "Taylor"), ("user:2", "Abigail")], 1.minute()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when a value can't be serialized, or when the store can't be written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn put_many<K: AsRef<str>, V: Serialize>(
        &self,
        values: impl IntoIterator<Item = (K, V)>,
        ttl: impl Into<ZonedDateTimeArithmetic>,
    ) -> Result<()> {
        let context = context();
        let ttl = exact_duration(ttl);
        let values = values
            .into_iter()
            .map(|(key, value)| Ok((key.as_ref().to_owned(), self.encode(key.as_ref(), value)?)))
            .collect::<Result<Vec<_>>>()?;
        if ttl.is_zero() {
            for (key, _) in &values {
                self.forget(key).await?;
            }
            return Ok(());
        }

        let (keys, prefixed): (Vec<String>, Vec<(String, String)>) = values
            .into_iter()
            .map(|(key, value)| {
                let prefixed = self.key(&key);
                (key, (prefixed, value))
            })
            .unzip();
        let prefixed_keys: Vec<String> = prefixed.iter().map(|(key, _)| key.clone()).collect();

        let started = Instant::now();
        let span = self.span("cache.put", None);
        self.trace(&span, self.store.put_many(prefixed, ttl)).await?;
        self.forget_memoized(&context, prefixed_keys.iter().map(String::as_str));

        let duration = started.elapsed();
        span.in_scope(|| {
            for key in &keys {
                self.written(key, ttl, duration);
            }
        });

        Ok(())
    }

    /// Store a value only when the key has none, and say whether it was stored. Checking
    /// and storing are one atomic operation, so concurrent callers can use `add` as a claim.
    /// A zero TTL stores nothing.
    ///
    /// # Errors
    ///
    /// Fails when the value can't be serialized, or when the store can't be written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn add(&self, key: &str, value: impl Serialize, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<bool> {
        let context = context();
        let ttl = exact_duration(ttl);
        if ttl.is_zero() {
            return Ok(false);
        }

        let value = self.encode(key, value)?;

        let started = Instant::now();
        let prefixed = self.key(key);
        let span = self.span("cache.put", Some(key));
        let added = self.trace(&span, self.store.add(&prefixed, value, ttl)).await?;
        self.forget_memoized(&context, [prefixed.as_str()]);
        if added {
            span.in_scope(|| self.written(key, ttl, started.elapsed()));
        }

        Ok(added)
    }

    /// Add `by` to an integer value atomically, keeping its expiry, and return the result.
    /// A missing or expired key returns `None` and stays missing. To start a count,
    /// [`add`](Self::add) a starting value first.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let cache = laravel::cache::store("database")?;
    /// cache.add("visits", 0, 1.hour()).await?;
    /// let visits = cache.increment("visits", 1).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, when the value isn't an integer, or on overflow.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        let context = context();
        let prefixed = self.key(key);
        let span = self.span("cache.increment", Some(key));
        let value = self.trace(&span, self.store.increment(&prefixed, by)).await;
        self.forget_memoized(&context, [prefixed.as_str()]);

        value
    }

    /// Add `by` to an integer value atomically, keeping its expiry, and return the result.
    ///
    /// When the key is missing or expired, `increment_or_add` [adds](Self::add) it with `by` as its
    /// value for `ttl` instead. The lifetime applies only when the key is added, so to refresh an
    /// existing key, use [`touch`](Self::touch). A negative `by` counts down. With a zero lifetime,
    /// only an existing value changes.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let hits = laravel::cache::increment_or_add("hits:203.0.113.7", 1, 1.minute()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, when the value isn't an integer, or on overflow.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn increment_or_add(&self, key: &str, by: i64, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<i64> {
        let context = context();
        let ttl = exact_duration(ttl);
        if ttl.is_zero() {
            return Ok(self.increment(key, by).await?.unwrap_or(by));
        }

        let prefixed = self.key(key);
        let span = self.span("cache.increment", Some(key));
        let value = self.trace(&span, self.store.increment_or_add(&prefixed, by, ttl)).await;
        self.forget_memoized(&context, [prefixed.as_str()]);

        value
    }

    /// Store `new` for `ttl` only when the key's value is `current`, encoded as JSON, atomically.
    /// See [`Store::compare_and_swap`](super::Store::compare_and_swap).
    pub(crate) async fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> Result<bool> {
        let context = context();
        let prefixed = self.key(key);
        let span = self.span("cache.put", Some(key));
        let swapped = self
            .trace(&span, self.store.compare_and_swap(&prefixed, current, new, ttl))
            .await;
        self.forget_memoized(&context, [prefixed.as_str()]);

        swapped
    }

    /// Subtract `by` from an integer value atomically. See [`increment`](Self::increment).
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, when the value isn't an integer, or on overflow.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn decrement(&self, key: &str, by: i64) -> Result<Option<i64>> {
        let Some(by) = by.checked_neg() else {
            return Err(crate::error::fail(format!("decrementing `{key}` by {by} overflows")));
        };

        self.increment(key, by).await
    }

    /// Remove a key, and say whether it had a value that hadn't expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn forget(&self, key: &str) -> Result<bool> {
        let context = context();
        let started = Instant::now();
        let prefixed = self.key(key);
        let span = self.span("cache.remove", Some(key));
        let removed = self.trace(&span, self.store.forget(&prefixed)).await?;
        self.forget_memoized(&context, [prefixed.as_str()]);

        span.in_scope(|| {
            tracing::debug!(
                target: TARGET,
                store = %self.name,
                key,
                duration_ms = duration_ms(started.elapsed()),
                "Cache key forgotten",
            );
        });

        Ok(removed)
    }

    /// Give a value that hasn't expired a new lifetime, `ttl` from now, without rewriting it,
    /// and say whether the key had a value. A zero lifetime removes the key instead.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::cache::touch("session:summary", 30.minutes()).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn touch(&self, key: &str, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<bool> {
        let context = context();
        let ttl = exact_duration(ttl);
        if ttl.is_zero() {
            return self.forget(key).await;
        }

        let prefixed = self.key(key);
        let touched = self.store.touch(&prefixed, ttl).await;
        self.forget_memoized(&context, [prefixed.as_str()]);

        touched
    }

    /// The cached value of a key, or else the callback's value, which `remember` stores for `ttl`.
    ///
    /// Concurrent misses each run the callback. When the work must happen once, use
    /// [`add`](Self::add) as a claim. When the callback fails, `remember` returns its error and
    /// stores nothing. A cached value that can't be read as a `T`, such as one cached before the
    /// type changed, counts as a miss, so the callback replaces it.
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize)] struct User;
    /// # async fn find_users() -> laravel::Result<Vec<User>> { Ok(Vec::new()) }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let users: Vec<User> = laravel::cache::remember("users", 1.minute(), || async {
    ///     find_users().await
    /// }).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written, or with the callback's error.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn remember<T, F, Fut>(
        &self,
        key: &str,
        ttl: impl Into<ZonedDateTimeArithmetic>,
        callback: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let ttl = exact_duration(ttl);
        if let (Some(value), _) = self.read(key).await?
            && let Ok(value) = serde_json::from_str(&value)
        {
            return Ok(value);
        }

        let value = callback().await?;
        self.put(key, &value, ttl).await?;

        Ok(value)
    }

    /// The cached value of a key, served while it's stale and refreshed in the background.
    ///
    /// For `fresh` after the callback computes a value, `flexible` returns the cached value. After
    /// that, until `stale` has passed since the value was computed, `flexible` still returns the
    /// stale value at once, while a [background task](crate::task::background) runs the callback
    /// and stores the new value. The task holds a [lock](Self::lock), so only one process refreshes
    /// the value. Once `stale` has passed, the value has expired, and the callback runs before
    /// `flexible` returns, as in [`remember`](Self::remember).
    ///
    /// ```no_run
    /// # #[derive(serde::Serialize, serde::Deserialize)] struct Stats;
    /// # async fn compute_stats() -> laravel::Result<Stats> { Ok(Stats) }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let stats: Stats = laravel::cache::flexible("stats", 5.seconds(), 10.seconds(), || async {
    ///     compute_stats().await
    /// }).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// The callback may run after the request has finished, so it must own what it uses. Clone
    /// or move values into it. When the background task fails, `flexible` reports the error
    /// instead of returning it.
    /// A cached value that can't be read as a `T` counts as expired, as in `remember`.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written, or with the callback's error when it runs
    /// before returning.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn flexible<T, F, Fut>(
        &self,
        key: &str,
        fresh: impl Into<ZonedDateTimeArithmetic>,
        stale: impl Into<ZonedDateTimeArithmetic>,
        callback: F,
    ) -> Result<T>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let (fresh, stale) = (exact_duration(fresh), exact_duration(stale));
        let keys = [key.to_owned(), flexible_created_key(key)];
        let mut found = self.read_many(&keys, |read| read == key).await?.0.into_iter();
        let (value, created) = (found.next().flatten(), found.next().flatten());

        if let (Some(value), Some(created)) = (value, created)
            && let Ok(value) = serde_json::from_str::<T>(&value)
        {
            let created: i64 = serde_json::from_str(&created)?;
            if milliseconds_now() < created.saturating_add(milliseconds(fresh)) {
                return Ok(value);
            }

            self.refresh_flexible(key, created, stale, callback);
            return Ok(value);
        }

        let value = callback().await?;
        self.put_flexible(key, self.encode(key, &value)?, stale).await?;

        Ok(value)
    }

    /// Remove expired values and locks from the store now, and return whether the store prunes
    /// entries itself rather than expiring them automatically. The database store also prunes in
    /// the background, at most once per its `prune_every` interval. The memory store removes
    /// expired values as it writes new ones.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    pub async fn prune(&self) -> Result<bool> {
        self.store.prune().await
    }

    /// Remove every value in the store, including values stored under other prefixes. Flushing a
    /// database store empties its table.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn flush(&self) -> Result<()> {
        let context = context();
        let started = Instant::now();
        let span = self.span("cache.flush", None);
        self.trace(&span, self.store.flush()).await?;
        context.local::<crate::cache::Memos>().clear(self.id);

        span.in_scope(|| {
            tracing::debug!(
                target: TARGET,
                store = %self.name,
                duration_ms = duration_ms(started.elapsed()),
                "Cache flushed",
            );
        });

        Ok(())
    }

    /// A lock in this store, held for `ttl` once it's taken. Creating the lock does no I/O.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let lock = laravel::cache::store("database")?.lock("reports", 10.seconds());
    ///
    /// if lock.acquire().await? {
    ///     // Generate the reports...
    ///
    ///     lock.release().await?;
    /// }
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn lock(&self, name: &str, ttl: impl Into<ZonedDateTimeArithmetic>) -> Lock {
        Lock::new(Arc::clone(&self.store), name, self.key(name), exact_duration(ttl), None)
    }

    /// A lock that `owner` holds, where `owner` is the token from another lock's
    /// [`owner`](Lock::owner). Use it to release or check the lock in another task or process,
    /// and refresh it with [`refresh_for`](Lock::refresh_for).
    ///
    /// ```no_run
    /// # async fn example(owner: String) -> laravel::Result<()> {
    /// laravel::cache::restore_lock("processing", &owner)?.release().await?;
    /// # Ok(()) }
    /// ```
    #[must_use]
    pub fn restore_lock(&self, name: &str, owner: &str) -> Lock {
        Lock::new(
            Arc::clone(&self.store),
            name,
            self.key(name),
            Duration::ZERO,
            Some(owner),
        )
    }

    fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    fn encode(&self, key: &str, value: impl Serialize) -> Result<String> {
        serde_json::to_string(&value).map_err(|error| {
            Error::from(error).context(format!(
                "the value for `{key}` in cache store `{}` can't be cached",
                self.name
            ))
        })
    }

    /// Decode a value read in `span`, failing the span when the value can't be decoded.
    fn decode_read<T: DeserializeOwned>(&self, span: &tracing::Span, key: &str, value: &str) -> Result<T> {
        let decoded = self.decode(key, value);
        if decoded.is_err() {
            crate::foundation::telemetry::fail(
                span,
                &crate::foundation::telemetry::Summary::new("decode", "cache decode failed"),
            );
        }

        decoded
    }

    fn decode<T: DeserializeOwned>(&self, key: &str, value: &str) -> Result<T> {
        serde_json::from_str(value).map_err(|error| {
            Error::from(error).context(format!(
                "the cached value of `{key}` in cache store `{}` can't be read",
                self.name
            ))
        })
    }

    /// The key's value, and the span of the read, which a memoized value doesn't have.
    async fn read(&self, key: &str) -> Result<(Option<String>, tracing::Span)> {
        let prefixed = self.key(key);
        let memos = self.memos();
        if let Some(value) = memos.as_ref().and_then(|memos| memos.get(self.id, &prefixed)) {
            return Ok((value, tracing::Span::none()));
        }

        let started = Instant::now();
        let span = self.span("cache.get", Some(key));
        let value = self.trace(&span, self.store.get(&prefixed)).await?;
        span.record("cache.hit", value.is_some());
        span.in_scope(|| self.retrieved(key, value.is_some(), started.elapsed()));

        if let Some(memos) = memos {
            memos.remember(self.id, prefixed, value.clone());
        }

        Ok((value, span))
    }

    /// The keys' values, and the span of the read, which has none when every value is memoized.
    async fn read_many(
        &self,
        keys: &[String],
        logged: impl Fn(&str) -> bool,
    ) -> Result<(Vec<Option<String>>, tracing::Span)> {
        let prefixed: Vec<String> = keys.iter().map(|key| self.key(key)).collect();
        let memos = self.memos();
        let mut values: Vec<Option<Option<String>>> = prefixed
            .iter()
            .map(|key| memos.as_ref().and_then(|memos| memos.get(self.id, key)))
            .collect();

        let missing: Vec<usize> = (0..keys.len()).filter(|&index| values[index].is_none()).collect();
        let mut read_span = tracing::Span::none();
        if !missing.is_empty() {
            let unread: Vec<String> = missing.iter().map(|&index| prefixed[index].clone()).collect();
            let started = Instant::now();
            let span = self.span("cache.get", None);
            let read = self.trace(&span, self.store.many(&unread)).await?;
            let duration = started.elapsed();

            for (&index, value) in missing.iter().zip(read) {
                if logged(&keys[index]) {
                    span.in_scope(|| self.retrieved(&keys[index], value.is_some(), duration));
                }
                if let Some(memos) = &memos {
                    memos.remember(self.id, prefixed[index].clone(), value.clone());
                }
                values[index] = Some(value);
            }
            read_span = span;
        }

        Ok((values.into_iter().map(Option::flatten).collect(), read_span))
    }

    fn memos(&self) -> Option<Arc<crate::cache::Memos>> {
        // Find the context even without a memo, so every read panics outside an application...
        let context = context();

        self.memoized.then(|| context.local::<crate::cache::Memos>())
    }

    fn forget_memoized<'a>(&self, context: &Context, keys: impl IntoIterator<Item = &'a str>) {
        context.local::<crate::cache::Memos>().forget(self.id, keys);
    }

    fn span(&self, operation: &'static str, key: Option<&str>) -> tracing::Span {
        tracing::debug_span!(
            target: TARGET,
            "cache",
            otel.name = operation,
            otel.kind = "client",
            otel.status_code = tracing::field::Empty,
            cache.store = %self.name,
            cache.key = key,
            cache.hit = tracing::field::Empty,
        )
    }

    async fn trace<T>(&self, span: &tracing::Span, work: impl Future<Output = Result<T>>) -> Result<T> {
        let outcome = work.instrument(span.clone()).await;
        if let Err(error) = &outcome {
            crate::foundation::telemetry::fail(span, error);
        }

        outcome
    }

    fn retrieved(&self, key: &str, hit: bool, duration: Duration) {
        let duration_ms = duration_ms(duration);
        if hit {
            tracing::debug!(target: TARGET, store = %self.name, key, duration_ms, "Cache hit");
        } else {
            tracing::debug!(target: TARGET, store = %self.name, key, duration_ms, "Cache missed");
        }
    }

    fn written(&self, key: &str, ttl: Duration, duration: Duration) {
        tracing::debug!(
            target: TARGET,
            store = %self.name,
            key,
            ttl_seconds = ttl.as_secs(),
            duration_ms = duration_ms(duration),
            "Cache key written",
        );
    }

    async fn put_flexible(&self, key: &str, value: String, stale: Duration) -> Result<()> {
        let context = context();
        let created_key = self.key(&flexible_created_key(key));
        if stale.is_zero() {
            self.store.forget(&created_key).await?;
            self.forget_memoized(&context, [created_key.as_str()]);
            self.forget(key).await?;
            return Ok(());
        }

        let value_key = self.key(key);
        let values = vec![
            (value_key.clone(), value),
            (created_key.clone(), milliseconds_now().to_string()),
        ];

        let started = Instant::now();
        let span = self.span("cache.put", Some(key));
        self.trace(&span, self.store.put_many(values, stale)).await?;
        self.forget_memoized(&context, [value_key.as_str(), created_key.as_str()]);
        span.in_scope(|| self.written(key, stale, started.elapsed()));

        Ok(())
    }

    fn refresh_flexible<T, F, Fut>(&self, key: &str, created: i64, stale: Duration, callback: F)
    where
        T: Serialize + DeserializeOwned + Send + 'static,
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let repository = self.clone();
        let key = key.to_owned();
        let refresh = async move {
            let lock = repository.lock(
                &format!("laravel:flexible:lock:{key}"),
                stale.max(Duration::from_secs(1)),
            );

            lock.get(|| async {
                let current = repository
                    .store
                    .get(&repository.key(&flexible_created_key(&key)))
                    .await?;
                if current.and_then(|current| current.parse::<i64>().ok()) != Some(created) {
                    return Ok(());
                }

                let value = repository.encode(&key, callback().await?)?;
                repository.put_flexible(&key, value, stale).await
            })
            .await?;

            Ok(())
        };

        let _ = crate::task::background(refresh);
    }
}

#[track_caller]
pub(super) fn context() -> Context {
    Context::expect("laravel::cache")
}

fn flexible_created_key(key: &str) -> String {
    format!("laravel:flexible:created:{key}")
}

fn milliseconds_now() -> i64 {
    let elapsed = crate::clock::system_now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();

    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

fn milliseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

impl fmt::Debug for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repository")
            .field("name", &self.name)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

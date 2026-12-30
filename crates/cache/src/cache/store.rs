use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;

use crate::error::{Error, Result};

/// A cache backend that keeps encoded values by key. Every cache driver creates one.
///
/// The framework provides [`MemoryStore`](super::MemoryStore), [`DiscardStore`](super::DiscardStore),
/// and database and Redis stores. To add another, implement this trait and register a named factory
/// with [`Drivers::extend`](super::Drivers::extend):
///
/// ```
/// use std::time::Duration;
///
/// use laravel::cache::Store;
///
/// struct MemcachedStore { /* a client */ }
///
/// impl Store for MemcachedStore {
///     async fn get(&self, key: &str) -> laravel::Result<Option<String>> {
///         // get key...
///         # Ok(None)
///     }
///
///     async fn put(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<()> {
///         // set key 0 ttl value...
///         # Ok(())
///     }
///
///     async fn add(&self, key: &str, value: String, ttl: Duration) -> laravel::Result<bool> {
///         // add key 0 ttl value...
///         # Ok(true)
///     }
///
///     async fn increment(&self, key: &str, by: i64) -> laravel::Result<Option<i64>> {
///         // incr key by, which misses when the key doesn't exist...
///         # Ok(None)
///     }
///
///     async fn forget(&self, key: &str) -> laravel::Result<bool> {
///         // delete key...
///         # Ok(false)
///     }
///
///     async fn flush(&self) -> laravel::Result<()> {
///         // flush_all...
///         # Ok(())
///     }
/// }
/// ```
///
/// Keys arrive with the cache prefix already applied. Values are JSON that the
/// [`Repository`](super::Repository) encodes. An integer is stored as its decimal digits, so a
/// store can increment it in place. Every value arrives with a TTL, which is never zero.
///
/// By default, `increment_or_add`, `touch`, `many`, and `put_many` call the required methods. A
/// store may override them to do the work in one step. `compare_and_swap` fails by default, and
/// [rate limiting](crate::rate_limit) needs it.
///
/// [Locks](super::Lock) are optional. A store supports them by implementing the five lock methods,
/// from [`acquire_lock`](Self::acquire_lock) to [`lock_owner`](Self::lock_owner), which fail by
/// default. Lock names arrive with the cache prefix already applied. An owner is a random token
/// that identifies one [`Lock`](super::Lock).
pub trait Store: Send + Sync + 'static {
    /// The value of a key that hasn't expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read. A missing or expired key returns `None` rather than an
    /// error.
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<String>>> + Send;

    /// Store a value, replacing any value and expiry the key had.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn put(&self, key: &str, value: String, ttl: Duration) -> impl Future<Output = Result<()>> + Send;

    /// Store a value only when the key has none, atomically, and say whether it was stored.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn add(&self, key: &str, value: String, ttl: Duration) -> impl Future<Output = Result<bool>> + Send;

    /// Add `by` to an integer value atomically, keeping its expiry, and return the result.
    /// A missing or expired key returns `None` and stays missing.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, when the value isn't an integer, or on overflow.
    fn increment(&self, key: &str, by: i64) -> impl Future<Output = Result<Option<i64>>> + Send;

    /// Remove a key, and say whether it had a value that hadn't expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn forget(&self, key: &str) -> impl Future<Output = Result<bool>> + Send;

    /// Remove every value in the store, whatever its prefix. Locks stay held.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn flush(&self) -> impl Future<Output = Result<()>> + Send;

    /// Add `by` to an integer value, keeping its expiry, or [add](Self::add) `by` for `ttl` when
    /// the key has no value, and return the result. By default, it tries `increment` and then
    /// `add`, and tries both again if another caller changed the key in between.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, when the value isn't an integer, or on overflow.
    fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> impl Future<Output = Result<i64>> + Send {
        async move {
            for _ in 0..3 {
                if let Some(value) = self.increment(key, by).await? {
                    return Ok(value);
                }
                if self.add(key, by.to_string(), ttl).await? {
                    return Ok(by);
                }
            }

            Err(crate::error::fail(format!(
                "the cached value of `{key}` kept changing while it was incremented"
            )))
        }
    }

    /// Store `new` for `ttl` only when the key's value is `current`, atomically, and say whether
    /// it was stored. A `current` of `None` means the key has no value that hasn't expired, as with
    /// [`add`](Self::add).
    ///
    /// [Rate limiting](crate::rate_limit) needs it. By default it fails, so a store that doesn't
    /// implement it can't rate limit.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written, or when it doesn't implement
    /// `compare_and_swap`.
    fn compare_and_swap(
        &self,
        key: &str,
        current: Option<&str>,
        new: String,
        ttl: Duration,
    ) -> impl Future<Output = Result<bool>> + Send {
        let _ = (current, new, ttl);
        let key = key.to_owned();

        async move {
            Err(crate::error::fail(format!(
                "the cache store can't compare and swap `{key}`, which rate limiting needs"
            )))
        }
    }

    /// Give a value that hasn't expired a new expiry, `ttl` from now, and say whether the key had
    /// a value.
    /// By default, `touch` reads the value and stores it again. A store can override `touch` to do
    /// it in one step.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read or written.
    fn touch(&self, key: &str, ttl: Duration) -> impl Future<Output = Result<bool>> + Send {
        async move {
            let Some(value) = self.get(key).await? else {
                return Ok(false);
            };
            self.put(key, value, ttl).await?;

            Ok(true)
        }
    }

    /// The values of several keys, in the order of `keys`. By default, `many` reads each key in turn.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read.
    fn many(&self, keys: &[String]) -> impl Future<Output = Result<Vec<Option<String>>>> + Send {
        async move {
            let mut values = Vec::with_capacity(keys.len());
            for key in keys {
                values.push(self.get(key).await?);
            }

            Ok(values)
        }
    }

    /// Store several values with one expiry. By default, `put_many` stores each value in turn.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> impl Future<Output = Result<()>> + Send {
        async move {
            for (key, value) in values {
                self.put(&key, value, ttl).await?;
            }

            Ok(())
        }
    }

    /// Remove expired values and locks now, and return whether the store prunes entries itself
    /// rather than expiring them automatically. Returns `false` by default, for stores that expire
    /// data themselves.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written.
    fn prune(&self) -> impl Future<Output = Result<bool>> + Send {
        async { Ok(false) }
    }

    /// Take a lock for `owner` until `ttl` passes, unless the lock is already held, and say whether
    /// it was taken.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> impl Future<Output = Result<bool>> + Send {
        let _ = (name, owner, ttl);
        async { Err(locks_unsupported()) }
    }

    /// Release a lock if `owner` holds it, and say whether it was released.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    fn release_lock(&self, name: &str, owner: &str) -> impl Future<Output = Result<bool>> + Send {
        let _ = (name, owner);
        async { Err(locks_unsupported()) }
    }

    /// Release a lock, whoever holds it.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    fn force_release_lock(&self, name: &str) -> impl Future<Output = Result<()>> + Send {
        let _ = name;
        async { Err(locks_unsupported()) }
    }

    /// Extend a lock that `owner` holds and that hasn't expired to `ttl` from now, and say whether
    /// it was extended.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> impl Future<Output = Result<bool>> + Send {
        let _ = (name, owner, ttl);
        async { Err(locks_unsupported()) }
    }

    /// The owner of a lock that's held and hasn't expired.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read, or when it doesn't support locks.
    fn lock_owner(&self, name: &str) -> impl Future<Output = Result<Option<String>>> + Send {
        let _ = name;
        async { Err(locks_unsupported()) }
    }
}

impl<S: Store> Store for Arc<S> {
    async fn get(&self, key: &str) -> Result<Option<String>> {
        self.as_ref().get(key).await
    }

    async fn put(&self, key: &str, value: String, ttl: Duration) -> Result<()> {
        self.as_ref().put(key, value, ttl).await
    }

    async fn add(&self, key: &str, value: String, ttl: Duration) -> Result<bool> {
        self.as_ref().add(key, value, ttl).await
    }

    async fn increment(&self, key: &str, by: i64) -> Result<Option<i64>> {
        self.as_ref().increment(key, by).await
    }

    async fn forget(&self, key: &str) -> Result<bool> {
        self.as_ref().forget(key).await
    }

    async fn flush(&self) -> Result<()> {
        self.as_ref().flush().await
    }

    async fn increment_or_add(&self, key: &str, by: i64, ttl: Duration) -> Result<i64> {
        self.as_ref().increment_or_add(key, by, ttl).await
    }

    async fn compare_and_swap(&self, key: &str, current: Option<&str>, new: String, ttl: Duration) -> Result<bool> {
        self.as_ref().compare_and_swap(key, current, new, ttl).await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> Result<bool> {
        self.as_ref().touch(key, ttl).await
    }

    async fn many(&self, keys: &[String]) -> Result<Vec<Option<String>>> {
        self.as_ref().many(keys).await
    }

    async fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> Result<()> {
        self.as_ref().put_many(values, ttl).await
    }

    async fn prune(&self) -> Result<bool> {
        self.as_ref().prune().await
    }

    async fn acquire_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.as_ref().acquire_lock(name, owner, ttl).await
    }

    async fn release_lock(&self, name: &str, owner: &str) -> Result<bool> {
        self.as_ref().release_lock(name, owner).await
    }

    async fn force_release_lock(&self, name: &str) -> Result<()> {
        self.as_ref().force_release_lock(name).await
    }

    async fn refresh_lock(&self, name: &str, owner: &str, ttl: Duration) -> Result<bool> {
        self.as_ref().refresh_lock(name, owner, ttl).await
    }

    async fn lock_owner(&self, name: &str) -> Result<Option<String>> {
        self.as_ref().lock_owner(name).await
    }
}

/// A store that keeps nothing, so every read misses. `DiscardStore` is the `discard` driver.
///
/// `add` returns `false`, and `increment` returns `None`. Acquiring or releasing one of its locks
/// always succeeds, so its locks exclude nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiscardStore;

impl Store for DiscardStore {
    async fn get(&self, _key: &str) -> Result<Option<String>> {
        Ok(None)
    }

    async fn put(&self, _key: &str, _value: String, _ttl: Duration) -> Result<()> {
        Ok(())
    }

    async fn add(&self, _key: &str, _value: String, _ttl: Duration) -> Result<bool> {
        Ok(false)
    }

    async fn increment(&self, _key: &str, _by: i64) -> Result<Option<i64>> {
        Ok(None)
    }

    async fn forget(&self, _key: &str) -> Result<bool> {
        Ok(false)
    }

    async fn flush(&self) -> Result<()> {
        Ok(())
    }

    async fn increment_or_add(&self, _key: &str, by: i64, _ttl: Duration) -> Result<i64> {
        Ok(by)
    }

    async fn compare_and_swap(&self, _key: &str, current: Option<&str>, _new: String, _ttl: Duration) -> Result<bool> {
        Ok(current.is_none())
    }

    async fn acquire_lock(&self, _name: &str, _owner: &str, _ttl: Duration) -> Result<bool> {
        Ok(true)
    }

    async fn release_lock(&self, _name: &str, _owner: &str) -> Result<bool> {
        Ok(true)
    }

    async fn force_release_lock(&self, _name: &str) -> Result<()> {
        Ok(())
    }

    async fn refresh_lock(&self, _name: &str, _owner: &str, _ttl: Duration) -> Result<bool> {
        Ok(true)
    }

    async fn lock_owner(&self, _name: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

fn locks_unsupported() -> Error {
    crate::error::fail("this cache store doesn't support locks")
}

/// Parse `value` as an `i64` and add `by`.
///
/// # Errors
///
/// Fails when `value` isn't an integer or adding `by` overflows `i64`.
pub fn add_to_integer(key: &str, value: &str, by: i64) -> Result<i64> {
    let Ok(current) = value.parse::<i64>() else {
        return Err(not_an_integer(key));
    };

    current.checked_add(by).ok_or_else(|| overflow(key))
}

pub(super) fn not_an_integer(key: &str) -> Error {
    Error::new(
        500,
        UnusableValue(format!("the cached value of `{key}` isn't an integer")),
    )
}

pub(super) fn overflow(key: &str) -> Error {
    Error::new(
        500,
        UnusableValue(format!("incrementing the cached value of `{key}` overflows")),
    )
}

/// A cached value an operation can't use, such as a counter that isn't an integer. The store
/// works, so a failover store returns the error rather than trying its next store.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(super) struct UnusableValue(String);

pub trait ErasedStore: Send + Sync {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>>;
    fn put<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> BoxFuture<'a, Result<()>>;
    fn add<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> BoxFuture<'a, Result<bool>>;
    fn increment<'a>(&'a self, key: &'a str, by: i64) -> BoxFuture<'a, Result<Option<i64>>>;
    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool>>;
    fn flush(&self) -> BoxFuture<'_, Result<()>>;
    fn increment_or_add<'a>(&'a self, key: &'a str, by: i64, ttl: Duration) -> BoxFuture<'a, Result<i64>>;
    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        current: Option<&'a str>,
        new: String,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<bool>>;
    fn touch<'a>(&'a self, key: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>>;
    fn many<'a>(&'a self, keys: &'a [String]) -> BoxFuture<'a, Result<Vec<Option<String>>>>;
    fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> BoxFuture<'_, Result<()>>;
    fn prune(&self) -> BoxFuture<'_, Result<bool>>;
    fn acquire_lock<'a>(&'a self, name: &'a str, owner: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>>;
    fn release_lock<'a>(&'a self, name: &'a str, owner: &'a str) -> BoxFuture<'a, Result<bool>>;
    fn force_release_lock<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn refresh_lock<'a>(&'a self, name: &'a str, owner: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>>;
    fn lock_owner<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<String>>>;
}

impl<S: Store> ErasedStore for S {
    fn get<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(Store::get(self, key))
    }

    fn put<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> BoxFuture<'a, Result<()>> {
        Box::pin(Store::put(self, key, value, ttl))
    }

    fn add<'a>(&'a self, key: &'a str, value: String, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::add(self, key, value, ttl))
    }

    fn increment<'a>(&'a self, key: &'a str, by: i64) -> BoxFuture<'a, Result<Option<i64>>> {
        Box::pin(Store::increment(self, key, by))
    }

    fn forget<'a>(&'a self, key: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::forget(self, key))
    }

    fn flush(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(Store::flush(self))
    }

    fn increment_or_add<'a>(&'a self, key: &'a str, by: i64, ttl: Duration) -> BoxFuture<'a, Result<i64>> {
        Box::pin(Store::increment_or_add(self, key, by, ttl))
    }

    fn compare_and_swap<'a>(
        &'a self,
        key: &'a str,
        current: Option<&'a str>,
        new: String,
        ttl: Duration,
    ) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::compare_and_swap(self, key, current, new, ttl))
    }

    fn touch<'a>(&'a self, key: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::touch(self, key, ttl))
    }

    fn many<'a>(&'a self, keys: &'a [String]) -> BoxFuture<'a, Result<Vec<Option<String>>>> {
        Box::pin(Store::many(self, keys))
    }

    fn put_many(&self, values: Vec<(String, String)>, ttl: Duration) -> BoxFuture<'_, Result<()>> {
        Box::pin(Store::put_many(self, values, ttl))
    }

    fn prune(&self) -> BoxFuture<'_, Result<bool>> {
        Box::pin(Store::prune(self))
    }

    fn acquire_lock<'a>(&'a self, name: &'a str, owner: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::acquire_lock(self, name, owner, ttl))
    }

    fn release_lock<'a>(&'a self, name: &'a str, owner: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::release_lock(self, name, owner))
    }

    fn force_release_lock<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(Store::force_release_lock(self, name))
    }

    fn refresh_lock<'a>(&'a self, name: &'a str, owner: &'a str, ttl: Duration) -> BoxFuture<'a, Result<bool>> {
        Box::pin(Store::refresh_lock(self, name, owner, ttl))
    }

    fn lock_owner<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(Store::lock_owner(self, name))
    }
}

use std::fmt;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use jiff::ZonedDateTimeArithmetic;

use super::store::ErasedStore;
use crate::clock::exact_duration;
use crate::context::{Context, Internals};
use crate::error::{Error, Result};
use crate::time::ExactDuration;

/// A named lock in a cache store, held by its owner until it's released or its duration passes.
///
/// Only one owner holds a lock at a time, across every process using the store. Getting a
/// `Lock` does no I/O. The [`acquire`](Self::acquire), [`get`](Self::get), and [`block`](Self::block)
/// methods take the lock.
///
/// ```no_run
/// use laravel::cache;
/// use laravel::time::ToSpan;
///
/// # async fn example() -> laravel::Result<()> {
/// let lock = cache::lock("reports", 10.seconds())?;
///
/// if lock.acquire().await? {
///     // Held for up to 10 seconds...
///
///     lock.release().await?;
/// }
///
/// // Released when the callback finishes...
/// cache::lock("reports", 10.seconds())?
///     .get(|| async { Ok(()) })
///     .await?;
/// # Ok(()) }
/// ```
///
/// A lock's operations panic outside the application, as a [`Repository`](super::Repository)'s do.
///
/// [`get`](Self::get) releases the lock even when its caller stops waiting, such as a request that
/// times out. Otherwise, dropping a lock doesn't release it, and neither does a panic in the task
/// holding it. In those cases, the lock stays held until its duration passes. Choose a duration
/// longer than the work the lock protects, or [refresh](Self::refresh) the lock.
#[derive(Clone)]
pub struct Lock {
    store: Arc<dyn ErasedStore>,
    name: String,
    key: String,
    owner: String,
    ttl: Duration,
    between_attempts: Duration,
}

impl Lock {
    pub(super) fn new(
        store: Arc<dyn ErasedStore>,
        name: &str,
        key: String,
        ttl: Duration,
        owner: Option<&str>,
    ) -> Self {
        Self {
            store,
            name: name.to_owned(),
            key,
            owner: owner.map_or_else(owner_token, str::to_owned),
            ttl,
            between_attempts: Duration::from_millis(250),
        }
    }

    /// The lock's name, without the cache prefix.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The owner token that identifies this lock's holder. Pass it to another process, such as a
    /// queued job, to release the lock there with [`restore_lock`](super::Repository::restore_lock).
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Wait this long between attempts while [blocking](Self::block). Defaults to 250 milliseconds.
    #[must_use]
    pub fn between_attempts(mut self, wait: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.between_attempts = exact_duration(wait);
        self
    }

    /// Take the lock, unless it's already held, and say whether it was taken. A lock this owner
    /// already holds isn't taken again, so `acquire` returns `false`. To keep holding the lock,
    /// [refresh](Self::refresh) it instead.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written or doesn't support locks, or when the lock's
    /// duration is zero, as a [restored](super::Repository::restore_lock) lock's is.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn acquire(&self) -> Result<bool> {
        self.store()
            .acquire_lock(&self.key, &self.owner, self.positive_ttl(self.ttl)?)
            .await
    }

    /// Take the lock, run the callback, and release the lock, even when the callback fails or the
    /// caller stops waiting. Returns `None` without running the callback when someone else holds the lock.
    ///
    /// ```no_run
    /// # async fn send_invoices() -> laravel::Result<usize> { Ok(0) }
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let sent = laravel::cache::lock("invoices", 2.minutes())?
    ///     .get(|| async { send_invoices().await })
    ///     .await?;
    ///
    /// if sent.is_none() {
    ///     // Another process is sending them...
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails as [`acquire`](Self::acquire) and [`release`](Self::release) do, or with the callback's
    /// error.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn get<T, F, Fut>(&self, callback: F) -> Result<Option<T>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let (mut guard, callback) = self.release_on_drop(callback);
        if !guard.acquire().await? {
            return Ok(None);
        }

        self.run_and_release(guard, callback).await.map(Some)
    }

    /// Wait up to `wait` for the lock, trying again every [`between_attempts`](Self::between_attempts).
    /// Await the returned [`Block`] to take the lock, or call [`get`](Block::get) on it to run a
    /// callback while holding the lock. Awaiting it fails with [`LockTimeout`] when the lock isn't
    /// free in time.
    ///
    /// ```no_run
    /// use laravel::cache::{self, LockTimeout};
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let lock = cache::lock("reports", 10.seconds())?;
    ///
    /// match lock.block(5.seconds()).await {
    ///     Ok(()) => {
    ///         // Held, after waiting up to 5 seconds...
    ///         lock.release().await?;
    ///     }
    ///     Err(error) if error.is::<LockTimeout>() => {
    ///         // Still held by someone else...
    ///     }
    ///     Err(error) => return Err(error),
    /// }
    ///
    /// let report = lock.block(5.seconds()).get(|| async { Ok("generated") }).await?;
    /// # Ok(()) }
    /// ```
    pub fn block(&self, wait: impl Into<ZonedDateTimeArithmetic>) -> Block<'_> {
        Block {
            lock: self,
            wait: exact_duration(wait),
        }
    }

    /// Release the lock if this owner holds it, and say whether it did.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn release(&self) -> Result<bool> {
        self.store().release_lock(&self.key, &self.owner).await
    }

    /// Release the lock, whoever holds it.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written, or when it doesn't support locks.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn force_release(&self) -> Result<()> {
        self.store().force_release_lock(&self.key).await
    }

    /// Extend the lock to its duration from now, if this owner still holds it, and say whether it
    /// was extended.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written or doesn't support locks, or when the lock's
    /// duration is zero. Refresh a restored lock with [`refresh_for`](Self::refresh_for).
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn refresh(&self) -> Result<bool> {
        self.refresh_for(self.ttl).await
    }

    /// Extend the lock to `ttl` from now, if this owner still holds it, and say whether it was
    /// extended.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be written or doesn't support locks, or when `ttl` is zero.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn refresh_for(&self, ttl: impl Into<ZonedDateTimeArithmetic>) -> Result<bool> {
        let ttl = self.positive_ttl(exact_duration(ttl))?;

        self.store().refresh_lock(&self.key, &self.owner, ttl).await
    }

    /// Whether anyone holds the lock.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read, or when it doesn't support locks.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn is_locked(&self) -> Result<bool> {
        Ok(self.store().lock_owner(&self.key).await?.is_some())
    }

    /// Whether this owner holds the lock.
    ///
    /// # Errors
    ///
    /// Fails when the store can't be read, or when it doesn't support locks.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn is_owned(&self) -> Result<bool> {
        Ok(self.store().lock_owner(&self.key).await?.as_deref() == Some(self.owner.as_str()))
    }

    fn store(&self) -> &dyn ErasedStore {
        super::repository::context();

        self.store.as_ref()
    }

    /// The release for a caller that stops waiting, which [`ReleaseOnDrop::acquire`] arms, and the
    /// callback's future, which isn't run until awaited.
    fn release_on_drop<T, F, Fut>(&self, callback: F) -> (ReleaseOnDrop<'_>, impl Future<Output = Result<T>>)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        // Wait for any commit the callback began before releasing on drop...
        #[cfg(feature = "database")]
        let (commits, callback) = crate::db::callbacks::Commits::track(async move { callback().await });
        #[cfg(not(feature = "database"))]
        let callback = async move { callback().await };
        let guard = ReleaseOnDrop {
            lock: self,
            armed: false,
            context: super::repository::context(),
            #[cfg(feature = "database")]
            commits,
        };
        (guard, callback)
    }

    async fn run_and_release<T>(
        &self,
        guard: ReleaseOnDrop<'_>,
        callback: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let result = callback.await;
        let released = self.release().await;
        guard.disarm();

        let value = result?;
        released?;

        Ok(value)
    }

    fn positive_ttl(&self, ttl: Duration) -> Result<Duration> {
        if ttl.is_zero() {
            return Err(crate::error::fail(format!(
                "the cache lock `{}` needs a duration longer than zero",
                self.name
            )));
        }

        Ok(ttl)
    }
}

/// Transfer a lock to another process only if `send` succeeds. Returns `false` without sending
/// when another owner holds the lock.
///
/// # Errors
///
/// Fails if the store can't take the lock or `send` fails.
pub async fn hand_off(lock: &Lock, send: impl Future<Output = Result<()>>) -> Result<bool> {
    let (mut guard, send) = lock.release_on_drop(|| send);
    if !guard.acquire().await? {
        return Ok(false);
    }

    let result = send.await;
    if result.is_err()
        && let Err(error) = lock.release().await
    {
        guard.context.report(error);
    }
    guard.disarm();

    result.map(|()| true)
}

/// Releases a lock if its caller stops waiting before the release or handoff finishes.
struct ReleaseOnDrop<'a> {
    lock: &'a Lock,
    /// Whether this owner may hold the lock, so dropping the guard releases it.
    armed: bool,
    context: Context,
    /// Commits the callback began, which the release waits for.
    #[cfg(feature = "database")]
    commits: Arc<crate::db::callbacks::Commits>,
}

impl ReleaseOnDrop<'_> {
    /// Try to take the lock. The guard is armed while the store answers, since the store can take
    /// the lock before the caller stops waiting for its answer, and stays armed only if it took it.
    /// A lock the store refused isn't released, so a later attempt with this owner keeps the lock.
    async fn acquire(&mut self) -> Result<bool> {
        self.armed = true;
        let taken = self.lock.acquire().await?;
        self.armed = taken;

        Ok(taken)
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let lock = self.lock.clone();

        // Admit releases until the shutdown cut-off so cancelled requests don't leave locks held until expiry...
        #[cfg(feature = "database")]
        let commits = Arc::clone(&self.commits);
        let Ok((runtime, work)) = crate::task::admit(&self.context, Context::committed_work, "cache lock release")
        else {
            return;
        };
        crate::task::run_background(self.context.clone(), &runtime, work, async move {
            #[cfg(feature = "database")]
            commits.finished().await;
            lock.release().await.map(drop)
        });
    }
}

impl fmt::Debug for Lock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lock")
            .field("name", &self.name)
            .field("owner", &self.owner)
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

/// A wait for a [`Lock`], which [`Lock::block`] returns. Await it to take the lock, or call
/// [`get`](Self::get) to run a callback while holding the lock.
///
/// Awaiting a `Block` fails with [`LockTimeout`] when the lock isn't free within the wait, and
/// otherwise fails as [`Lock::acquire`] does. Awaiting it outside an application context panics.
#[derive(Debug)]
#[must_use = "a lock is only taken when this is awaited"]
pub struct Block<'a> {
    lock: &'a Lock,
    wait: Duration,
}

impl Block<'_> {
    /// Take the lock, run the callback, and release the lock, even when the callback fails or the
    /// caller stops waiting. Returns the callback's value.
    ///
    /// # Errors
    ///
    /// Fails with [`LockTimeout`], a `423 Locked` error, when the lock isn't free in time. Also fails
    /// as [`Lock::acquire`] and [`Lock::release`] do, or with the callback's error.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    pub async fn get<T, F, Fut>(self, callback: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let lock = self.lock;
        let (mut guard, callback) = lock.release_on_drop(callback);
        self.wait(Some(&mut guard)).await?;

        lock.run_and_release(guard, callback).await
    }

    /// Try to take the lock until the wait runs out, through `guard` when a callback runs holding it.
    async fn wait(self, mut guard: Option<&mut ReleaseOnDrop<'_>>) -> Result<()> {
        let started = tokio::time::Instant::now();

        loop {
            let taken = match guard.as_deref_mut() {
                Some(guard) => guard.acquire().await?,
                None => self.lock.acquire().await?,
            };
            if taken {
                return Ok(());
            }

            if started.elapsed() + self.lock.between_attempts > self.wait {
                return Err(Error::new(
                    423,
                    LockTimeout {
                        name: self.lock.name.clone(),
                        wait: self.wait,
                    },
                ));
            }

            tokio::time::sleep(self.lock.between_attempts).await;
        }
    }
}

impl<'a> IntoFuture for Block<'a> {
    type Output = Result<()>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.wait(None))
    }
}

/// The error for a lock that wasn't free within the time [`Lock::block`] waited. Match it with
/// `error.is::<LockTimeout>()`.
///
/// When a handler returns it, the response is `423 Locked`, and the error isn't reported. The
/// message is for the user, so it doesn't name the lock. Read the lock's details with
/// [`name`](Self::name) and [`wait`](Self::wait).
#[derive(Debug, thiserror::Error)]
#[error("This resource is busy. Please try again.")]
pub struct LockTimeout {
    name: String,
    wait: Duration,
}

impl LockTimeout {
    /// The lock's name, without the cache prefix.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How long [`Lock::block`] waited.
    #[must_use]
    pub fn wait(&self) -> ExactDuration {
        self.wait.into()
    }
}

pub fn owner_token() -> String {
    crate::str::random(32)
}

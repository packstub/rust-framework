//! The implementation of `laravel::rate_limit`. The `laravel-rust` package documents this module.

use std::time::{Duration, UNIX_EPOCH};

use http::{HeaderMap, HeaderValue};
use jiff::ZonedDateTimeArithmetic;
use sha2::{Digest, Sha256};

use crate::Result;
use crate::cache;
use crate::errors::Status;
use crate::time::ExactDuration;

/// A number of attempts allowed within a span of time, such as 60 a minute.
///
/// ```
/// use laravel::rate_limit::Limit;
/// use laravel::time::ToSpan;
///
/// const LOGIN: Limit = Limit::per_minute(5);
///
/// let exports = Limit::per(100, 5.minutes());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Limit {
    max: u32,
    millis: u64,
}

impl Limit {
    /// `max` attempts a second.
    ///
    /// # Panics
    ///
    /// Panics when `max` is zero.
    #[must_use]
    #[track_caller]
    pub const fn per_second(max: u32) -> Self {
        Self::new(max, 1_000)
    }

    /// `max` attempts a minute.
    ///
    /// # Panics
    ///
    /// Panics when `max` is zero.
    #[must_use]
    #[track_caller]
    pub const fn per_minute(max: u32) -> Self {
        Self::new(max, 60 * 1_000)
    }

    /// `max` attempts an hour.
    ///
    /// # Panics
    ///
    /// Panics when `max` is zero.
    #[must_use]
    #[track_caller]
    pub const fn per_hour(max: u32) -> Self {
        Self::new(max, 60 * 60 * 1_000)
    }

    /// `max` attempts a day.
    ///
    /// # Panics
    ///
    /// Panics when `max` is zero.
    #[must_use]
    #[track_caller]
    pub const fn per_day(max: u32) -> Self {
        Self::new(max, 24 * 60 * 60 * 1_000)
    }

    /// `max` attempts within a span, such as `5.minutes()`.
    ///
    /// # Panics
    ///
    /// Panics when `max` is zero, or the span is shorter than a millisecond.
    #[must_use]
    #[track_caller]
    pub fn per(max: u32, span: impl Into<ZonedDateTimeArithmetic>) -> Self {
        let millis = crate::clock::exact_duration(span).as_millis();

        Self::new(max, u64::try_from(millis).unwrap_or(u64::MAX))
    }

    #[track_caller]
    const fn new(max: u32, millis: u64) -> Self {
        assert!(max > 0, "a rate limit must allow at least one attempt");
        assert!(millis > 0, "a rate limit's span must be at least a millisecond");

        Self { max, millis }
    }
}

/// What's left of a [`Limit`] after an attempt within it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    limit: u32,
    remaining: u32,
}

impl Quota {
    /// The number of attempts the limit allows.
    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// The number of attempts left now.
    #[must_use]
    pub const fn remaining(&self) -> u32 {
        self.remaining
    }
}

/// The error for an attempt over a [`Limit`]. It responds with a `429 Too Many Requests` and the
/// `Retry-After`, `X-RateLimit-Limit`, `X-RateLimit-Remaining`, and `X-RateLimit-Reset` headers.
/// `Retry-After` is the number of seconds until the next attempt is allowed, and
/// `X-RateLimit-Reset` is that time as a Unix timestamp.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Status)]
#[error("Too Many Attempts.")]
#[status(429)]
pub struct TooManyAttempts {
    limit: u32,
    retry_after: Duration,
}

impl TooManyAttempts {
    /// The number of attempts the limit allows.
    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// How long until the limit allows the next attempt.
    #[must_use]
    pub fn retry_after(&self) -> ExactDuration {
        self.retry_after.into()
    }
}

/// Count an attempt for the key if it's within the limit.
///
/// Returns the [`Quota`] left after the attempt, or [`TooManyAttempts`] without counting it. In a
/// handler, `??` turns an attempt over the limit into a `429` response:
///
/// ```no_run
/// use laravel::rate_limit::{self, Limit};
///
/// # async fn store() -> laravel::Result<&'static str> {
/// rate_limit::attempt("imports", Limit::per_hour(10)).await??;
/// # Ok("") }
/// ```
///
/// # Errors
///
/// Fails when the cache store can't be read or written, when it can't compare and swap, or with
/// a `500` when other attempts for the key keep changing the count after 100 tries.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn attempt(key: &str, limit: Limit) -> Result<Result<Quota, TooManyAttempts>> {
    Bucket::new(key, limit).take(Take::IfAllowed).await
}

/// Say whether an attempt for the key would be within the limit, without counting one.
///
/// Returns the [`Quota`] left now, or [`TooManyAttempts`]. Count the attempt later with [`hit`].
///
/// # Errors
///
/// Fails when the cache store can't be read.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn check(key: &str, limit: Limit) -> Result<Result<Quota, TooManyAttempts>> {
    Bucket::new(key, limit).take(Take::Never).await
}

/// Count an attempt for the key, whether or not it's within the limit.
///
/// # Errors
///
/// Fails when the cache store can't be read or written, when it can't compare and swap, or with
/// a `500` when other attempts for the key keep changing the count after 100 tries.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn hit(key: &str, limit: Limit) -> Result<()> {
    let _ = Bucket::new(key, limit).take(Take::Always).await?;

    Ok(())
}

/// Forget the key's attempts, such as after a successful login.
///
/// # Errors
///
/// Fails when the cache store can't be written.
///
/// # Panics
///
/// Panics outside an application context.
pub async fn clear(key: &str) -> Result<()> {
    cache::forget(&cache_key(key)).await?;

    Ok(())
}

/// Where the cache keeps a key's bucket. The limit isn't part of it, so a key keeps the share of
/// its limit it has used when the limit changes.
fn cache_key(key: &str) -> String {
    format!("rate_limit:{}", hex::encode(&Sha256::digest(key.as_bytes())[..16]))
}

/// How many times to read and swap a bucket before giving up, when other attempts keep changing it.
const TRIES: u32 = 100;

/// A key's bucket for a limit, which holds up to `max` attempts and gets one back every
/// `span / max`. The cache keeps the time at which the bucket will be full again, in nanoseconds
/// since the Unix epoch, as the generic cell rate algorithm (GCRA) does. A key without a value
/// has a full bucket.
#[derive(Debug)]
pub struct Bucket {
    key: String,
    rate: Rate,
}

/// Whether reading a bucket takes an attempt from it.
#[derive(Clone, Copy)]
enum Take {
    /// Only when the attempt is within the limit, as [`attempt`] does.
    IfAllowed,
    /// Never, as [`check`] does.
    Never,
    /// Even when it's over the limit, as [`hit`] does.
    Always,
}

impl Bucket {
    pub fn new(key: &str, limit: Limit) -> Self {
        Self {
            key: cache_key(key),
            rate: Rate::of(limit),
        }
    }

    /// Take an attempt from the bucket when it's within the limit, and return the bucket, so the
    /// caller can [give the attempt back](Self::give_back).
    ///
    /// # Errors
    ///
    /// Fails when the default cache store is unavailable, or when other attempts keep changing the
    /// bucket after 100 tries.
    pub async fn attempt(self) -> Result<Result<(Quota, Self), TooManyAttempts>> {
        Ok(self.take(Take::IfAllowed).await?.map(|quota| (quota, self)))
    }

    async fn take(&self, take: Take) -> Result<Result<Quota, TooManyAttempts>> {
        self.update(|stored, now| self.rate.decide(stored, now, take)).await
    }

    /// Give back an attempt that [`attempt`](Self::attempt) took.
    ///
    /// # Errors
    ///
    /// Fails when the default cache store is unavailable, or when other attempts keep changing the
    /// bucket after 100 tries.
    pub async fn give_back(&self) -> Result<()> {
        self.update(|stored, now| {
            let full_at = stored.map(|stored| stored.saturating_sub(self.rate.interval).max(now));

            (full_at, ())
        })
        .await
    }

    /// Read the bucket, and swap in the time `change` says it's full again, or leave it when that's
    /// `None`. Reads and swaps again when another attempt changed the bucket in between.
    async fn update<T>(&self, mut change: impl FnMut(Option<u64>, u64) -> (Option<u64>, T)) -> Result<T> {
        let cache = cache::manager().default_store()?;

        for lost in 0..TRIES {
            let now = now();
            let stored = cache.get::<u64>(&self.key).await?;
            let (full_at, outcome) = change(stored, now);
            let Some(full_at) = full_at else {
                return Ok(outcome);
            };

            let current = stored.map(|stored| stored.to_string());
            let new = full_at.to_string();
            if cache
                .compare_and_swap(&self.key, current.as_deref(), new, lifetime(full_at, now))
                .await?
            {
                return Ok(outcome);
            }
            back_off(lost).await;
        }

        Err(crate::error::fail(format!(
            "the rate limit `{}` kept changing while it was counted",
            self.key
        )))
    }
}

/// A limit's rate, in nanoseconds.
#[derive(Debug, Clone, Copy)]
struct Rate {
    max: u32,
    /// How long the bucket takes to get one attempt back.
    interval: u64,
    /// How long an empty bucket takes to fill.
    span: u64,
}

impl Rate {
    fn of(limit: Limit) -> Self {
        let span = limit.millis.saturating_mul(1_000_000);

        Self {
            max: limit.max,
            interval: (span / u64::from(limit.max)).max(1),
            span,
        }
    }

    /// Return the new time to store, if any, and the outcome of the attempt.
    fn decide(self, stored: Option<u64>, now: u64, take: Take) -> (Option<u64>, Result<Quota, TooManyAttempts>) {
        let full_at = stored.unwrap_or(now).max(now).saturating_add(self.interval);
        let wait = full_at.saturating_sub(now.saturating_add(self.span));
        let update = match take {
            Take::IfAllowed => (wait == 0).then_some(full_at),
            Take::Never => None,
            Take::Always => Some(full_at),
        };

        if wait > 0 {
            let error = TooManyAttempts {
                limit: self.max,
                retry_after: Duration::from_nanos(wait),
            };
            return (update, Err(error));
        }

        (update, Ok(self.quota(update.or(stored), now)))
    }

    /// The attempts left in a bucket that's full again at `stored`.
    fn quota(self, stored: Option<u64>, now: u64) -> Quota {
        let used = stored.unwrap_or(0).saturating_sub(now);
        let left = self.span.saturating_sub(used) / self.interval;

        Quota {
            limit: self.max,
            remaining: u32::try_from(left).unwrap_or(u32::MAX).min(self.max),
        }
    }
}

/// The current time, in nanoseconds since the Unix epoch.
fn now() -> u64 {
    let since_epoch = crate::clock::system_now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();

    u64::try_from(since_epoch.as_nanos()).unwrap_or(u64::MAX)
}

/// Wait a random time before reading a bucket again after losing a swap, of up to a limit that
/// doubles with each loss to 64 milliseconds, so attempts that lost to the same swap don't all read
/// and swap again at once.
async fn back_off(lost: u32) {
    let mut bytes = [0; 8];
    let _ = getrandom::fill(&mut bytes);
    let longest = 1 << lost.min(6);

    tokio::time::sleep(Duration::from_millis(u64::from_le_bytes(bytes) % longest)).await;
}

/// How long the cache keeps a bucket: until it's full again, when it's no different from a bucket
/// without a value.
fn lifetime(full_at: u64, now: u64) -> Duration {
    Duration::from_nanos(full_at.saturating_sub(now)).max(Duration::from_millis(1))
}

/// What Laravel's own crates read from a [`Limit`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait LimitInternals {
    /// The number of attempts the limit allows.
    fn max(self) -> u32;

    /// The limit's span in milliseconds.
    fn millis(self) -> u64;
}

impl LimitInternals for Limit {
    fn max(self) -> u32 {
        self.max
    }

    fn millis(self) -> u64 {
        self.millis
    }
}

/// What Laravel's own crates read from a [`TooManyAttempts`] error.
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait TooManyAttemptsInternals {
    /// The wait to show the client, rounded up to whole seconds.
    fn retry_after_seconds(&self) -> u64;

    /// The headers of the error's response.
    fn headers(&self) -> HeaderMap;
}

impl TooManyAttemptsInternals for TooManyAttempts {
    fn retry_after_seconds(&self) -> u64 {
        u64::try_from(self.retry_after.as_nanos().div_ceil(1_000_000_000))
            .unwrap_or(u64::MAX)
            .max(1)
    }

    fn headers(&self) -> HeaderMap {
        let seconds = self.retry_after_seconds();
        let now = crate::clock::system_now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let reset = now.as_secs().saturating_add(seconds);

        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, HeaderValue::from(seconds));
        headers.insert("x-ratelimit-limit", HeaderValue::from(self.limit));
        headers.insert("x-ratelimit-remaining", HeaderValue::from(0));
        headers.insert("x-ratelimit-reset", HeaderValue::from(reset));
        headers
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    /// Take attempts at `now` until one is over the limit, and return the stored time and the wait.
    fn burst(rate: Rate, mut stored: Option<u64>, now: u64) -> (usize, Option<u64>, Duration) {
        let mut allowed = 0;
        loop {
            let (update, outcome) = rate.decide(stored, now, Take::IfAllowed);
            if let Err(error) = outcome {
                assert_eq!(update, None);
                return (allowed, stored, error.retry_after);
            }
            assert!(update > stored, "an allowed attempt advances the bucket");
            stored = update;
            allowed += 1;
        }
    }

    #[test]
    fn a_full_bucket_allows_a_burst_of_the_limit_then_one_attempt_each_interval() {
        let rate = Rate::of(Limit::per_minute(60));

        let (allowed, stored, wait) = burst(rate, None, 0);
        assert_eq!((allowed, wait), (60, Duration::from_secs(1)));
        assert_eq!(rate.quota(stored, 0).remaining, 0);

        let (allowed, stored, wait) = burst(rate, stored, SECOND);
        assert_eq!((allowed, wait), (1, Duration::from_secs(1)));
        assert_eq!(rate.quota(stored, 62 * SECOND).remaining, 60);
    }

    #[test]
    fn a_limit_of_one_waits_exactly_its_span() {
        let rate = Rate::of(Limit::per_hour(1));

        let (allowed, stored, wait) = burst(rate, None, 0);
        assert_eq!((allowed, wait), (1, Duration::from_hours(1)));
        assert!(rate.decide(stored, 3_600 * SECOND - 1, Take::Never).1.is_err());
        assert!(rate.decide(stored, 3_600 * SECOND, Take::Never).1.is_ok());
    }

    #[test]
    fn limits_that_dont_divide_their_span_still_allow_exactly_the_limit() {
        for max in [3, 7, 1_000] {
            let rate = Rate::of(Limit::per_second(max));

            assert_eq!(burst(rate, None, 0).0, max as usize, "per_second({max})");
        }
    }
}

use std::sync::Arc;
use std::time::Duration;

use http::StatusCode;
use jiff::{Timestamp, ZonedDateTimeArithmetic};

use super::{Error, Response};
use crate::clock::{exact_duration, system_now};

/// How long a request waits between its attempts.
///
/// A span such as `100.milliseconds()` converts into a backoff that waits the same time after
/// each attempt. [`exponential`](Self::exponential) makes a backoff whose wait doubles after each
/// attempt.
///
/// ```
/// use laravel::http::client::Backoff;
/// use laravel::time::ToSpan;
///
/// let fixed = Backoff::from(100.milliseconds());
///
/// // Waits 100ms, then 200ms, then 400ms...
/// let growing = Backoff::exponential(100.milliseconds());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    base: Duration,
    exponential: bool,
}

impl Backoff {
    /// Wait `base` after the first attempt, then double the wait after each one.
    pub fn exponential(base: impl Into<ZonedDateTimeArithmetic>) -> Self {
        Self {
            base: exact_duration(base),
            exponential: true,
        }
    }

    pub(super) fn delay(self, attempt: u32) -> Duration {
        if !self.exponential {
            return self.base;
        }

        let factor = 2_u32.saturating_pow(attempt.saturating_sub(1));
        self.base.saturating_mul(factor)
    }
}

/// The same wait after every attempt.
impl<T: Into<ZonedDateTimeArithmetic>> From<T> for Backoff {
    fn from(base: T) -> Self {
        Self {
            base: exact_duration(base),
            exponential: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Retry {
    pub(super) times: u32,
    pub(super) backoff: Backoff,
}

pub(super) type RetryWhen = Arc<dyn Fn(&Error, u32) -> bool + Send + Sync>;

/// How long a `429` or `503` response asks clients to wait before trying again, from its
/// `Retry-After` header: a number of seconds, or an HTTP date read against the application's clock.
pub(super) fn retry_after(response: &Response) -> Option<Duration> {
    if !matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) {
        return None;
    }

    let value = response.header("retry-after")?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = jiff::fmt::rfc2822::DateTimeParser::new().parse_timestamp(value).ok()?;
    let now = Timestamp::try_from(system_now()).ok()?;

    Some(Duration::try_from(date.duration_since(now)).unwrap_or(Duration::ZERO))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exponential_backoff_doubles_and_saturates() {
        let backoff = Backoff::exponential(Duration::from_millis(100));

        assert_eq!(backoff.delay(1), Duration::from_millis(100));
        assert_eq!(backoff.delay(2), Duration::from_millis(200));
        assert_eq!(backoff.delay(4), Duration::from_millis(800));
        assert_eq!(backoff.delay(u32::MAX), Duration::from_millis(100) * u32::MAX);
    }
}

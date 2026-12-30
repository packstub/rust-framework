use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime, ZonedDateTimeArithmetic};

use crate::context::{Context, Internals};

/// The current time in UTC.
///
/// It's the system's time, unless a test has [traveled](crate::Application::travel) to another.
///
/// Signed URLs and sessions read the time through `now`. Read it the same way in your code, so
/// tests can move the time instead of waiting.
///
/// The result is a [`ZonedDateTime`](crate::time::ZonedDateTime), from [`laravel::time`](crate::time),
/// which formats, compares and does calendar math:
///
/// ```
/// use laravel::time::ToSpan;
///
/// # fn example() -> Result<(), laravel::time::Error> {
/// let next_week = laravel::now().checked_add(1.week())?;
/// let today = laravel::now().strftime("%B %-d").to_string();
/// # Ok(())
/// # }
/// ```
///
/// # Panics
///
/// Panics outside of the application, such as in a task spawned without its
/// [`Context`]. A test can't move the time in such a task.
#[track_caller]
#[must_use]
pub fn now() -> ZonedDateTime {
    utc(Context::expect("laravel::now()").clock().now())
}

pub fn system_now() -> SystemTime {
    Context::current().map_or_else(crate::wasm::system_time, |context| context.clock().now())
}

/// [`system_now`] as a [`Timestamp`].
pub fn system_timestamp() -> Timestamp {
    Timestamp::try_from(system_now()).unwrap_or(Timestamp::MAX)
}

pub fn exact_duration(lifetime: impl Into<ZonedDateTimeArithmetic>) -> Duration {
    let now = utc(system_now());
    let Ok(later) = now.checked_add(lifetime) else {
        return Duration::MAX;
    };

    Duration::try_from(later.timestamp().duration_since(now.timestamp())).unwrap_or(Duration::ZERO)
}

pub fn utc(time: SystemTime) -> ZonedDateTime {
    Timestamp::try_from(time)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .to_zoned_datetime(TimeZone::UTC)
}

#[derive(Debug, Default)]
pub struct Clock {
    // Nanoseconds since the epoch plus one, so `0` means running and the clock can stop at the epoch...
    stopped_at: AtomicU64,
}

impl Clock {
    pub fn now(&self) -> SystemTime {
        match self.stopped_at.load(Ordering::Relaxed) {
            0 => crate::wasm::system_time(),
            stored => UNIX_EPOCH + Duration::from_nanos(stored - 1),
        }
    }

    /// Move the time forward by `amount`, and stop it there.
    #[track_caller]
    pub fn travel(&self, amount: impl Into<ZonedDateTimeArithmetic>) {
        let Ok(time) = utc(self.now()).checked_add(amount) else {
            panic!("tests can only travel to times between 1970 and 2554");
        };

        self.stop_at(Some(time.timestamp()));
    }

    #[track_caller]
    pub fn stop_at(&self, time: Option<Timestamp>) {
        let stored = match time {
            None => 0,
            Some(time) => match u64::try_from(time.as_nanosecond())
                .ok()
                .and_then(|nanos| nanos.checked_add(1))
            {
                Some(stored) => stored,
                None => panic!("tests can only travel to times between 1970 and 2554, not {time}"),
            },
        };

        self.stopped_at.store(stored, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "`laravel::now()` can only be used inside the application")]
    fn outside_the_application_there_is_no_time() {
        let _ = now();
    }
}

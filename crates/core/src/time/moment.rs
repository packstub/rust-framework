use std::time::{Duration, SystemTime};

use jiff::{SignedDuration, Span, Timestamp, ZonedDateTime};

use crate::clock::{system_now, system_timestamp};

/// A point in time, given as a span from now or as the time itself, such as a queued job's delay
/// or a temporary URL's expiration.
///
/// Spans such as `10.minutes()`, durations, timestamps, and `ZonedDateTime` values convert into a
/// `Moment`. Calendar units count from [`laravel::now()`](crate::now) in UTC. A span counts from
/// when the framework uses it, such as when a job is pushed, and a negative span counts as zero.
///
/// ```no_run
/// # mod invoices { pub async fn download() {} }
/// use laravel::time::ToSpan;
///
/// # fn handler() -> laravel::Result<()> {
/// let url = laravel::url::temporary_signed_route(invoices::download, 30.minutes(), 1)?;
/// let url = laravel::url::temporary_signed_route(invoices::download, laravel::now().end_of_day()?, 1)?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment(Kind);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    After(Duration),
    At(Timestamp),
}

/// What Laravel's own crates read from a [`Moment`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait MomentInternals {
    /// How long from now until the moment, or zero once it has passed.
    fn remaining(self) -> Duration;

    /// The time of the moment, counting a span from now.
    fn time(self) -> SystemTime;
}

impl MomentInternals for Moment {
    fn remaining(self) -> Duration {
        match self.0 {
            Kind::After(duration) => duration,
            Kind::At(time) => Duration::try_from(time.duration_since(system_timestamp())).unwrap_or(Duration::ZERO),
        }
    }

    fn time(self) -> SystemTime {
        let system_time =
            |time: Timestamp| SystemTime::try_from(time).expect("a 64-bit SystemTime holds every timestamp");

        match self.0 {
            Kind::After(duration) => system_now()
                .checked_add(duration)
                .unwrap_or_else(|| system_time(Timestamp::MAX)),
            Kind::At(time) => system_time(time),
        }
    }
}

impl From<Span> for Moment {
    fn from(span: Span) -> Self {
        Self(Kind::After(crate::clock::exact_duration(span)))
    }
}

impl From<SignedDuration> for Moment {
    fn from(duration: SignedDuration) -> Self {
        Self(Kind::After(Duration::try_from(duration).unwrap_or(Duration::ZERO)))
    }
}

impl From<Duration> for Moment {
    fn from(duration: Duration) -> Self {
        Self(Kind::After(duration))
    }
}

impl From<crate::time::ExactDuration> for Moment {
    fn from(duration: crate::time::ExactDuration) -> Self {
        Self(Kind::After(duration.into()))
    }
}

impl From<Timestamp> for Moment {
    fn from(time: Timestamp) -> Self {
        Self(Kind::At(time))
    }
}

impl From<ZonedDateTime> for Moment {
    fn from(time: ZonedDateTime) -> Self {
        Self(Kind::At(time.timestamp()))
    }
}

impl From<&ZonedDateTime> for Moment {
    fn from(time: &ZonedDateTime) -> Self {
        Self(Kind::At(time.timestamp()))
    }
}

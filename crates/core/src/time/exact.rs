use std::cmp::Ordering;
use std::fmt;
use std::iter::Sum;
use std::ops::{Add, AddAssign, Deref, Sub, SubAssign};
use std::time::Duration;

use jiff::{SignedDuration, Span, ZonedDateTimeArithmetic};
use serde::{Deserialize, Serialize};

/// An exact length of time, such as a queued job's delay, a process's timeout, or a session's
/// lifetime in config.
///
/// Framework APIs report lengths of time as `ExactDuration`. It compares and orders with
/// `std::time::Duration` values and with spans such as `5.minutes()`, whose calendar units count
/// from `laravel::now()` in UTC. It dereferences to a `Duration` and converts from a `Duration` or
/// a span. A negative span or `SignedDuration` converts to zero.
///
/// It adds and subtracts another `ExactDuration` or a `Duration`, and panics on overflow as a
/// `Duration` does. It serializes as a `Duration` does. It displays in Jiff's friendly format,
/// such as `5m` or `1h 30m`, so you may log it with `%`.
///
/// ```
/// use std::time::Duration;
///
/// use laravel::time::{ExactDuration, ToSpan};
///
/// let timeout = ExactDuration::from(Duration::from_secs(300));
///
/// assert_eq!(timeout, 5.minutes());
/// assert!(timeout > 100.seconds());
/// assert_eq!(timeout.as_secs(), 300);
/// assert_eq!(Some(timeout), Some(5.minutes().into()));
///
/// let mut total = Duration::ZERO;
/// total += timeout;
///
/// assert_eq!(timeout + Duration::from_secs(60), 6.minutes());
/// assert_eq!([timeout, timeout].into_iter().sum::<ExactDuration>(), 10.minutes());
///
/// let json = serde_json::to_string(&timeout).unwrap();
/// assert_eq!(json, serde_json::to_string(&Duration::from_secs(300)).unwrap());
/// assert_eq!(serde_json::from_str::<ExactDuration>(&json).unwrap(), timeout);
///
/// assert_eq!(timeout.to_string(), "5m");
/// assert_eq!(ExactDuration::from(Duration::from_millis(5_400_250)).to_string(), "1h 30m 250ms");
/// ```
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExactDuration(Duration);

impl ExactDuration {
    pub(crate) const fn new(duration: Duration) -> Self {
        Self(duration)
    }
}

impl Deref for ExactDuration {
    type Target = Duration;

    fn deref(&self) -> &Duration {
        &self.0
    }
}

impl fmt::Debug for ExactDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Display for ExactDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&jiff::fmt::friendly::SpanPrinter::new().unsigned_duration_to_string(&self.0))
    }
}

impl From<Duration> for ExactDuration {
    fn from(duration: Duration) -> Self {
        Self(duration)
    }
}

impl From<Span> for ExactDuration {
    fn from(span: Span) -> Self {
        Self(crate::clock::exact_duration(span))
    }
}

impl From<SignedDuration> for ExactDuration {
    fn from(duration: SignedDuration) -> Self {
        Self(Duration::try_from(duration).unwrap_or(Duration::ZERO))
    }
}

impl From<ExactDuration> for Duration {
    fn from(duration: ExactDuration) -> Self {
        duration.0
    }
}

impl From<ExactDuration> for ZonedDateTimeArithmetic {
    fn from(duration: ExactDuration) -> Self {
        duration.0.into()
    }
}

impl PartialEq<Duration> for ExactDuration {
    fn eq(&self, duration: &Duration) -> bool {
        self.0 == *duration
    }
}

impl PartialEq<Span> for ExactDuration {
    fn eq(&self, span: &Span) -> bool {
        *self == Self::from(*span)
    }
}

impl PartialEq<SignedDuration> for ExactDuration {
    fn eq(&self, duration: &SignedDuration) -> bool {
        SignedDuration::try_from(self.0).is_ok_and(|exact| exact == *duration)
    }
}

impl PartialOrd<Duration> for ExactDuration {
    fn partial_cmp(&self, duration: &Duration) -> Option<Ordering> {
        self.0.partial_cmp(duration)
    }
}

impl PartialOrd<Span> for ExactDuration {
    fn partial_cmp(&self, span: &Span) -> Option<Ordering> {
        self.partial_cmp(&Self::from(*span))
    }
}

macro_rules! impl_op {
    ($trait:ident, $method:ident, $assign_trait:ident, $assign_method:ident) => {
        impl $trait for ExactDuration {
            type Output = Self;

            fn $method(self, other: Self) -> Self {
                Self(self.0.$method(other.0))
            }
        }

        impl $trait<Duration> for ExactDuration {
            type Output = Self;

            fn $method(self, other: Duration) -> Self {
                Self(self.0.$method(other))
            }
        }

        impl $trait<ExactDuration> for Duration {
            type Output = Self;

            fn $method(self, other: ExactDuration) -> Self {
                self.$method(other.0)
            }
        }

        impl $assign_trait for ExactDuration {
            fn $assign_method(&mut self, other: Self) {
                self.0.$assign_method(other.0);
            }
        }

        impl $assign_trait<Duration> for ExactDuration {
            fn $assign_method(&mut self, other: Duration) {
                self.0.$assign_method(other);
            }
        }

        impl $assign_trait<ExactDuration> for Duration {
            fn $assign_method(&mut self, other: ExactDuration) {
                self.$assign_method(other.0);
            }
        }
    };
}

impl_op!(Add, add, AddAssign, add_assign);
impl_op!(Sub, sub, SubAssign, sub_assign);

impl Sum for ExactDuration {
    fn sum<I: Iterator<Item = Self>>(durations: I) -> Self {
        Self(durations.map(|duration| duration.0).sum())
    }
}

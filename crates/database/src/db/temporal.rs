//! Temporal precision helpers and SQLite ISO-8601 text formatting/parsing.

use jiff::Timestamp;

/// `value` truncated to `precision`, as a bind of it on a connection with that precision stores it.
/// Models and personal access tokens use this to report the timestamps the database stores.
#[expect(
    clippy::missing_panics_doc,
    reason = "Timestamp::MIN is a whole second, so dropping fractional digits stays in range"
)]
pub fn truncate_timestamp(value: Timestamp, precision: u8) -> Timestamp {
    let step = i128::from(step(precision));
    let nanos = value.as_nanosecond();

    Timestamp::from_nanosecond(nanos - nanos.rem_euclid(step)).expect("truncating a timestamp stays in range")
}

/// Nanoseconds of a second, truncated to `precision` digits. Databases round a fraction to a column's
/// precision, so a bind with more digits could be stored later than it is.
pub(crate) const fn truncated(nanos: u32, precision: u8) -> u32 {
    nanos - nanos % step(precision)
}

const fn step(precision: u8) -> u32 {
    10_u32.pow(9 - if precision > 9 { 9 } else { precision as u32 })
}

/// SQLite stores dates and times as text, so Laravel writes and reads that text itself: `2024-02-29`,
/// `23:17:41.123456`, `1999-12-31 23:17:41.5`, and `2024-02-29T17:47:41+00:00`, with 0, 3, 6, or 9
/// fractional digits. Reads also accept a `T` or space between the date and time, minutes without
/// seconds, and a `Z` or `+hh:mm` offset, which a timestamp applies and the others ignore.
#[cfg(feature = "database-sqlite")]
pub(crate) mod sqlite {
    use std::fmt::Write as _;

    use jiff::civil::{Date, DateTime, Time};
    use jiff::tz::Offset;
    use jiff::{Span, Timestamp};

    use crate::Result;
    use crate::db::driver::sqlite::{SqliteCell, SqliteRow};
    use crate::error::fail;

    pub(crate) fn date(value: Date) -> String {
        let mut text = String::new();
        write_date(&mut text, value);
        text
    }

    pub(crate) fn time(value: Time, precision: u8) -> String {
        let mut text = String::new();
        write_time(&mut text, value, precision);
        text
    }

    pub(crate) fn datetime(value: DateTime, precision: u8) -> String {
        let mut text = String::new();
        write_date(&mut text, value.date());
        text.push(' ');
        write_time(&mut text, value.time(), precision);
        text
    }

    pub(crate) fn timestamp(value: Timestamp, precision: u8) -> String {
        let value = Offset::UTC.to_datetime(super::truncate_timestamp(value, precision));
        let mut text = String::new();
        write_date(&mut text, value.date());
        text.push('T');
        write_time(&mut text, value.time(), 9);
        text.push_str("+00:00");
        text
    }

    fn write_date(text: &mut String, value: Date) {
        let year = value.year();
        let sign = if year < 0 { "-" } else { "" };
        write!(
            text,
            "{sign}{:04}-{:02}-{:02}",
            year.unsigned_abs(),
            value.month(),
            value.day()
        )
        .expect("writing to a string succeeds");
    }

    fn write_time(text: &mut String, value: Time, precision: u8) {
        write!(text, "{:02}:{:02}:{:02}", value.hour(), value.minute(), value.second())
            .expect("writing to a string succeeds");
        let nanos = super::truncated(value.subsec_nanosecond() as u32, precision);
        let written = if nanos == 0 {
            Ok(())
        } else if nanos.is_multiple_of(1_000_000) {
            write!(text, ".{:03}", nanos / 1_000_000)
        } else if nanos.is_multiple_of(1_000) {
            write!(text, ".{:06}", nanos / 1_000)
        } else {
            write!(text, ".{nanos:09}")
        };
        written.expect("writing to a string succeeds");
    }

    pub(crate) fn decode_date(row: &SqliteRow, index: usize) -> Result<Date> {
        let text = text(row, index)?;
        let mut parser = Parser(text.as_bytes());
        parser
            .date()
            .filter(|_| parser.0.is_empty())
            .ok_or_else(|| invalid("date", text))
    }

    pub(crate) fn decode_time(row: &SqliteRow, index: usize) -> Result<Time> {
        let text = text(row, index)?;
        let mut parser = Parser(text.as_bytes());
        parser
            .time()
            .filter(|_| parser.offset().is_some())
            .ok_or_else(|| invalid("time", text))
    }

    /// A date and time in the zone it was written in, ignoring any offset.
    pub(crate) fn decode_datetime(row: &SqliteRow, index: usize) -> Result<DateTime> {
        match number(row, index)? {
            Some((seconds, nanos)) => {
                let days = Span::new().try_days(seconds.div_euclid(86_400))?;
                let seconds = seconds.rem_euclid(86_400);
                let time = Time::new(
                    (seconds / 3_600) as i8,
                    (seconds / 60 % 60) as i8,
                    (seconds % 60) as i8,
                    nanos as i32,
                )?;
                Ok(Date::constant(1970, 1, 1).checked_add(days)?.to_datetime(time))
            }
            None => {
                let text = text(row, index)?;
                parse(text)
                    .map(|(datetime, _)| datetime)
                    .ok_or_else(|| invalid("datetime", text))
            }
        }
    }

    /// An instant, where a date and time without an offset is in UTC.
    pub(crate) fn decode_timestamp(row: &SqliteRow, index: usize) -> Result<Timestamp> {
        match number(row, index)? {
            Some((seconds, nanos)) => Ok(Timestamp::new(seconds, nanos as i32)?),
            None => {
                let text = text(row, index)?;
                let (datetime, offset) = parse(text).ok_or_else(|| invalid("timestamp", text))?;
                Ok(offset.unwrap_or(Offset::UTC).to_timestamp(datetime)?)
            }
        }
    }

    fn text(row: &SqliteRow, index: usize) -> Result<&str> {
        match row.cell(index)? {
            SqliteCell::Text(text) => Ok(text.as_str()),
            other => Err(fail(format!("expected SQLite text temporal value, found {other:?}"))),
        }
    }

    fn number(row: &SqliteRow, index: usize) -> Result<Option<(i64, u32)>> {
        match row.cell(index)? {
            SqliteCell::Integer(seconds) => Ok(Some((*seconds, 0))),
            SqliteCell::Real(day) => julian(*day).map(Some),
            _ => Ok(None),
        }
    }

    fn julian(day: f64) -> Result<(i64, u32)> {
        let timestamp = (day - 2_440_587.5) * 86_400.0;
        let seconds = timestamp.floor();
        let out_of_range = || fail("database Julian day is outside the supported finite range");
        if !timestamp.is_finite() || !(i64::MIN as f64..-(i64::MIN as f64)).contains(&seconds) {
            return Err(out_of_range());
        }

        let nanos = ((timestamp - seconds) * 1_000_000_000.0) as u32;
        let seconds = (seconds as i64)
            .checked_add(i64::from(nanos / 1_000_000_000))
            .ok_or_else(out_of_range)?;
        Ok((seconds, nanos % 1_000_000_000))
    }

    fn parse(text: &str) -> Option<(DateTime, Option<Offset>)> {
        let mut parser = Parser(text.as_bytes());
        let date = parser.date()?;
        parser.byte(b"T ")?;
        let time = parser.time()?;
        Some((date.to_datetime(time), parser.offset()?))
    }

    fn invalid(kind: &str, text: &str) -> crate::Error {
        fail(format!("invalid {kind}: {text}"))
    }

    struct Parser<'a>(&'a [u8]);

    impl Parser<'_> {
        fn date(&mut self) -> Option<Date> {
            let negative = self.byte(b"-+") == Some(b'-');
            let year = i16::try_from(self.number(1, 5)?).ok()?;
            self.byte(b"-")?;
            let month = self.number(1, 2)? as i8;
            self.byte(b"-")?;
            let day = self.number(1, 2)? as i8;

            Date::new(if negative { -year } else { year }, month, day).ok()
        }

        fn time(&mut self) -> Option<Time> {
            let hour = self.number(1, 2)? as i8;
            self.byte(b":")?;
            let minute = self.number(1, 2)? as i8;
            let (mut second, mut nanos) = (0, 0);
            if self.byte(b":").is_some() {
                second = self.number(1, 2)? as i8;
                if self.byte(b".").is_some() {
                    let fraction = self.0.iter().take_while(|byte| byte.is_ascii_digit()).count();
                    if fraction == 0 {
                        return None;
                    }
                    let kept = fraction.min(9);
                    nanos = self.digits(kept)? * 10_u32.pow(9 - kept as u32);
                    self.0 = &self.0[fraction - kept..];
                }
            }

            Time::new(hour, minute, second, nanos as i32).ok()
        }

        fn offset(&mut self) -> Option<Option<Offset>> {
            let offset = match self.byte(b"Zz+-") {
                None => None,
                Some(b'Z' | b'z') => Some(Offset::UTC),
                Some(sign) => {
                    let hours = self.digits(2).filter(|hours| *hours < 24)? as i32;
                    self.byte(b":");
                    let minutes = self.digits(2).filter(|minutes| *minutes < 60)? as i32;
                    let seconds = hours * 3_600 + minutes * 60;
                    Some(Offset::from_seconds(if sign == b'-' { -seconds } else { seconds }).ok()?)
                }
            };

            self.0.is_empty().then_some(offset)
        }

        fn byte(&mut self, allowed: &[u8]) -> Option<u8> {
            let (&byte, rest) = self.0.split_first()?;
            allowed.contains(&byte).then(|| {
                self.0 = rest;
                byte
            })
        }

        fn number(&mut self, min: usize, max: usize) -> Option<u32> {
            let count = self.0.iter().take(max).take_while(|byte| byte.is_ascii_digit()).count();
            if count < min {
                return None;
            }

            self.digits(count)
        }

        fn digits(&mut self, count: usize) -> Option<u32> {
            let digits = self.0.get(..count)?;
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            self.0 = &self.0[count..];

            Some(
                digits
                    .iter()
                    .fold(0, |value, digit| value * 10 + u32::from(digit - b'0')),
            )
        }
    }
}

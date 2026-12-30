//! Driver-neutral parameter values bound to database queries.

use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use crate::str::Ulid;
use jiff::civil::{Date, DateTime, Time};
use jiff::{Timestamp, ZonedDateTime};
use uuid::Uuid;

use crate::numeric::Decimal;

/// A value to bind to a query, which keeps its SQL type even when it's NULL.
///
/// Every type `Query::bind` and `db::query!` accept converts into a `Value`, including references
/// and `Option`s, with `None` as a typed NULL. Bytes bind as binary. Collections of
/// [`JsonElement`](super::JsonElement) types, and types that derive `db::Json`, bind as JSON.
///
/// Dates and times keep their instant, not the timezone they were shown in. Connections run in UTC,
/// so a value stored without a timezone is a UTC time. PostgreSQL and MySQL keep times to the
/// microsecond, and SQLite's text format keeps nanoseconds.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Value<'a> {
    /// Boolean or SQL NULL.
    Boolean(Option<bool>),
    /// Signed 16-bit integer or SQL NULL.
    SmallInteger(Option<i16>),
    /// Signed 32-bit integer or SQL NULL.
    Integer(Option<i32>),
    /// Signed 64-bit integer or SQL NULL.
    BigInteger(Option<i64>),
    /// Unsigned integer or SQL NULL. PostgreSQL and SQLite reject values above `i64::MAX`.
    UnsignedInteger(Option<u64>),
    /// 32-bit floating-point value or SQL NULL.
    Real(Option<f32>),
    /// 64-bit floating-point value or SQL NULL.
    Double(Option<f64>),
    /// Unicode text or SQL NULL.
    Text(Option<Cow<'a, str>>),
    /// Binary bytes or SQL NULL.
    Binary(Option<Cow<'a, [u8]>>),
    /// A calendar date, without a time or timezone.
    Date(Option<Date>),
    /// A time of day, not an elapsed duration.
    Time(Option<Time>),
    /// A local date-time without a timezone.
    DateTime(Option<DateTime>),
    /// An instant on the UTC timeline.
    Timestamp(Option<Timestamp>),
    /// An exact decimal. SQLite encodes this as text and requires TEXT-affinity storage.
    Decimal(Option<Cow<'a, Decimal>>),
    /// JSON or SQL NULL. Build it with [`Value::json`]. If serialization failed, the query
    /// returns that error when it executes.
    Json(Option<EncodedJson>),
    /// A UUID, native on PostgreSQL and text on MySQL and SQLite.
    Uuid(Option<Uuid>),
    /// A ULID stored as text.
    Ulid(Option<Ulid>),
    /// A vector embedding or SQL NULL, on PostgreSQL with pgvector and on MariaDB 11.7 or later.
    Vector(Option<Cow<'a, [f32]>>),
}

impl Value<'_> {
    /// Bind any serializable value as JSON, such as a JSON scalar, bytes as a JSON array, or a struct
    /// that doesn't derive `db::Json`. If serialization fails, the query returns the error when it
    /// runs.
    pub fn json(value: impl serde::Serialize) -> Self {
        Self::Json(Some(EncodedJson(
            serde_json::to_value(value).map(JsonPayload::Value).map_err(Arc::new),
        )))
    }

    #[doc(hidden)]
    pub fn __enum(value: impl serde::Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(serde_json::Value::String(value)) => Self::Text(Some(Cow::Owned(value))),
            Ok(_) => Self::Json(Some(EncodedJson(Err(Arc::new(serde::ser::Error::custom(
                "Enum requires a Serde string representation; use db::Json for other representations",
            )))))),
            Err(error) => Self::Json(Some(EncodedJson(Err(Arc::new(error))))),
        }
    }

    /// Copy borrowed text, bytes, and decimals, so the value can outlive what it borrowed.
    #[doc(hidden)]
    pub fn into_owned(self) -> Value<'static> {
        match self {
            Self::Boolean(value) => Value::Boolean(value),
            Self::SmallInteger(value) => Value::SmallInteger(value),
            Self::Integer(value) => Value::Integer(value),
            Self::BigInteger(value) => Value::BigInteger(value),
            Self::UnsignedInteger(value) => Value::UnsignedInteger(value),
            Self::Real(value) => Value::Real(value),
            Self::Double(value) => Value::Double(value),
            Self::Text(value) => Value::Text(value.map(|value| Cow::Owned(value.into_owned()))),
            Self::Binary(value) => Value::Binary(value.map(|value| Cow::Owned(value.into_owned()))),
            Self::Date(value) => Value::Date(value),
            Self::Time(value) => Value::Time(value),
            Self::DateTime(value) => Value::DateTime(value),
            Self::Timestamp(value) => Value::Timestamp(value),
            Self::Decimal(value) => Value::Decimal(value.map(|value| Cow::Owned(value.into_owned()))),
            Self::Json(value) => Value::Json(value),
            Self::Uuid(value) => Value::Uuid(value),
            Self::Ulid(value) => Value::Ulid(value),
            Self::Vector(value) => Value::Vector(value.map(|value| Cow::Owned(value.into_owned()))),
        }
    }

    pub(crate) const fn is_null(&self) -> bool {
        match self {
            Self::Boolean(value) => value.is_none(),
            Self::SmallInteger(value) => value.is_none(),
            Self::Integer(value) => value.is_none(),
            Self::BigInteger(value) => value.is_none(),
            Self::UnsignedInteger(value) => value.is_none(),
            Self::Real(value) => value.is_none(),
            Self::Double(value) => value.is_none(),
            Self::Text(value) => value.is_none(),
            Self::Binary(value) => value.is_none(),
            Self::Date(value) => value.is_none(),
            Self::Time(value) => value.is_none(),
            Self::DateTime(value) => value.is_none(),
            Self::Timestamp(value) => value.is_none(),
            Self::Decimal(value) => value.is_none(),
            Self::Json(value) => value.is_none(),
            Self::Uuid(value) => value.is_none(),
            Self::Ulid(value) => value.is_none(),
            Self::Vector(value) => value.is_none(),
        }
    }

    /// This value as an encoded JSON document. SQL NULL becomes JSON null, and decimals become exact numbers.
    pub(crate) fn to_encoded_json(&self) -> crate::Result<EncodedJson> {
        Ok(EncodedJson(Ok(self.json_payload()?)))
    }

    /// This value serialized as a JSON string, preserving exact decimal numbers.
    pub(crate) fn to_json_string(&self) -> crate::Result<String> {
        Ok(self.json_payload()?.to_json_string())
    }

    /// This value as a [`serde_json::Value`]. Decimals that fit in `i64`/`f64` become JSON numbers.
    pub(crate) fn to_json_value(&self) -> crate::Result<serde_json::Value> {
        match self.json_payload()? {
            JsonPayload::Value(value) => Ok(value),
            JsonPayload::Raw(raw) => Ok(serde_json::from_str(raw.get())?),
        }
    }

    fn json_payload(&self) -> crate::Result<JsonPayload> {
        let value = match self {
            Self::Boolean(value) => serde_json::to_value(value),
            Self::SmallInteger(value) => serde_json::to_value(value),
            Self::Integer(value) => serde_json::to_value(value),
            Self::BigInteger(value) => serde_json::to_value(value),
            Self::UnsignedInteger(value) => serde_json::to_value(value),
            Self::Real(value) => serde_json::to_value(value),
            Self::Double(value) => serde_json::to_value(value),
            Self::Text(value) => serde_json::to_value(value),
            Self::Binary(value) => serde_json::to_value(value),
            Self::Date(value) => serde_json::to_value(value),
            Self::Time(value) => serde_json::to_value(value),
            Self::DateTime(value) => serde_json::to_value(value),
            Self::Timestamp(value) => serde_json::to_value(value),
            Self::Decimal(None) | Self::Json(None) => Ok(serde_json::Value::Null),
            Self::Decimal(Some(value)) => {
                return Ok(JsonPayload::Raw(serde_json::value::RawValue::from_string(
                    value.to_string(),
                )?));
            }
            Self::Json(Some(EncodedJson(json))) => return json.clone().map_err(crate::Error::from),
            Self::Uuid(value) => serde_json::to_value(value),
            Self::Ulid(value) => serde_json::to_value(value),
            Self::Vector(value) => serde_json::to_value(value),
        };

        Ok(JsonPayload::Value(value?))
    }
}

/// The JSON payload inside an [`EncodedJson`].
#[derive(Clone, Debug)]
pub(crate) enum JsonPayload {
    Value(serde_json::Value),
    Raw(Box<serde_json::value::RawValue>),
}

impl JsonPayload {
    pub(crate) fn to_json_string(&self) -> String {
        match self {
            Self::Value(value) => value.to_string(),
            Self::Raw(raw) => raw.get().to_owned(),
        }
    }
}

impl PartialEq for JsonPayload {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(left), Self::Value(right)) => left == right,
            (Self::Raw(left), Self::Raw(right)) => left.get() == right.get(),
            (Self::Value(value), Self::Raw(raw)) | (Self::Raw(raw), Self::Value(value)) => {
                serde_json::to_string(value).ok().as_deref() == Some(raw.get())
            }
        }
    }
}

impl serde::Serialize for JsonPayload {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Value(value) => value.serialize(serializer),
            Self::Raw(raw) => raw.serialize(serializer),
        }
    }
}

/// The JSON that a [`Value::Json`] binds, or the error from serializing it. The query returns
/// that error when it executes.
#[derive(Clone, Debug)]
pub struct EncodedJson(pub(crate) Result<JsonPayload, Arc<serde_json::Error>>);

/// Equal when both hold the same JSON. A serialization error equals nothing.
impl PartialEq for EncodedJson {
    fn eq(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Ok(left), Ok(right)) if left == right)
    }
}

impl serde::Serialize for EncodedJson {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            Ok(value) => value.serialize(serializer),
            Err(error) => Err(serde::ser::Error::custom(error)),
        }
    }
}

macro_rules! address {
    ($($type:ty),+) => { $(
        impl Nullable for $type {
            fn null() -> Value<'static> { Value::Text(None) }
        }
        impl From<$type> for Value<'_> {
            fn from(value: $type) -> Self { Self::Text(Some(Cow::Owned(value.to_string()))) }
        }
        impl From<&$type> for Value<'_> {
            fn from(value: &$type) -> Self { (*value).into() }
        }
        impl From<&&$type> for Value<'_> {
            fn from(value: &&$type) -> Self { (**value).into() }
        }
    )+ };
}

address!(IpAddr, Ipv4Addr, Ipv6Addr);

macro_rules! primitive {
    ($type:ty, $variant:ident) => {
        primitive!($type, $variant, std::convert::identity);
    };
    ($type:ty, $variant:ident, $convert:expr) => {
        impl Nullable for $type {
            fn null() -> Value<'static> {
                Value::$variant(None)
            }
        }
        impl From<$type> for Value<'_> {
            fn from(value: $type) -> Self {
                Self::$variant(Some(($convert)(value)))
            }
        }
        impl From<&$type> for Value<'_> {
            fn from(value: &$type) -> Self {
                (*value).into()
            }
        }
        impl From<&&$type> for Value<'_> {
            fn from(value: &&$type) -> Self {
                (**value).into()
            }
        }
    };
}

primitive!(bool, Boolean);
primitive!(i8, SmallInteger, i16::from);
primitive!(i16, SmallInteger);
primitive!(i32, Integer);
primitive!(i64, BigInteger);
primitive!(u8, UnsignedInteger, u64::from);
primitive!(u16, UnsignedInteger, u64::from);
primitive!(u32, UnsignedInteger, u64::from);
primitive!(u64, UnsignedInteger);
primitive!(usize, UnsignedInteger, |value| value as u64);
primitive!(f32, Real);
primitive!(f64, Double);
primitive!(Date, Date);
primitive!(Time, Time);
primitive!(DateTime, DateTime);
primitive!(Timestamp, Timestamp);
primitive!(Uuid, Uuid);
primitive!(Ulid, Ulid);

/// A `ZonedDateTime`, such as `laravel::now()`, binds as its instant.
impl Nullable for ZonedDateTime {
    fn null() -> Value<'static> {
        Value::Timestamp(None)
    }
}

impl From<ZonedDateTime> for Value<'_> {
    fn from(value: ZonedDateTime) -> Self {
        Self::Timestamp(Some(value.timestamp()))
    }
}

impl From<&ZonedDateTime> for Value<'_> {
    fn from(value: &ZonedDateTime) -> Self {
        Self::Timestamp(Some(value.timestamp()))
    }
}

impl From<&&ZonedDateTime> for Value<'_> {
    fn from(value: &&ZonedDateTime) -> Self {
        (*value).into()
    }
}

impl Nullable for Decimal {
    fn null() -> Value<'static> {
        Value::Decimal(None)
    }
}

impl From<Decimal> for Value<'_> {
    fn from(value: Decimal) -> Self {
        Self::Decimal(Some(Cow::Owned(value)))
    }
}

impl<'a> From<&'a Decimal> for Value<'a> {
    fn from(value: &'a Decimal) -> Self {
        Self::Decimal(Some(Cow::Borrowed(value)))
    }
}

impl<'a> From<&&'a Decimal> for Value<'a> {
    fn from(value: &&'a Decimal) -> Self {
        Self::Decimal(Some(Cow::Borrowed(*value)))
    }
}

impl Nullable for crate::db::Vector {
    fn null() -> Value<'static> {
        Value::Vector(None)
    }
}

impl From<crate::db::Vector> for Value<'_> {
    fn from(value: crate::db::Vector) -> Self {
        Self::Vector(Some(Cow::Owned(value.into())))
    }
}

impl<'a> From<&'a crate::db::Vector> for Value<'a> {
    fn from(value: &'a crate::db::Vector) -> Self {
        Self::Vector(Some(Cow::Borrowed(value)))
    }
}

impl<'a> From<&&'a crate::db::Vector> for Value<'a> {
    fn from(value: &&'a crate::db::Vector) -> Self {
        Self::Vector(Some(Cow::Borrowed(*value)))
    }
}

impl<T: Nullable + Into<Self>> From<Option<T>> for Value<'_> {
    fn from(value: Option<T>) -> Self {
        if let Some(value) = value {
            return value.into();
        }

        T::null()
    }
}

impl<'a, T: Nullable> From<&'a Option<T>> for Value<'a>
where
    &'a T: Into<Self>,
{
    fn from(value: &'a Option<T>) -> Self {
        value.as_ref().map_or_else(|| T::null(), Into::into)
    }
}

impl<'a, T: Nullable> From<&&'a Option<T>> for Value<'a>
where
    &'a T: Into<Self>,
{
    fn from(value: &&'a Option<T>) -> Self {
        (*value).into()
    }
}

/// A type whose `Option` binds as a typed SQL NULL.
///
/// Implement it alongside `From<T> for Value` so `Option<T>` binds too. Return the NULL of the
/// variant that `T` encodes as. For a struct with one field, derive `Newtype` instead.
pub trait Nullable {
    /// SQL NULL with this type's encoding.
    fn null() -> Value<'static>;
}

impl<T: Nullable + ?Sized> Nullable for &T {
    fn null() -> Value<'static> {
        T::null()
    }
}

macro_rules! buffer {
    ($owned:ty, $borrowed:ty, $variant:ident) => {
        impl Nullable for $owned {
            fn null() -> Value<'static> {
                Value::$variant(None)
            }
        }
        impl Nullable for $borrowed {
            fn null() -> Value<'static> {
                Value::$variant(None)
            }
        }
        impl From<$owned> for Value<'_> {
            fn from(value: $owned) -> Self {
                Self::$variant(Some(Cow::Owned(value)))
            }
        }
        impl<'a> From<&'a $borrowed> for Value<'a> {
            fn from(value: &'a $borrowed) -> Self {
                Self::$variant(Some(Cow::Borrowed(value)))
            }
        }
        impl<'a> From<&'a $owned> for Value<'a> {
            fn from(value: &'a $owned) -> Self {
                Self::$variant(Some(Cow::Borrowed(value)))
            }
        }
        impl<'a> From<&&'a $borrowed> for Value<'a> {
            fn from(value: &&'a $borrowed) -> Self {
                Self::$variant(Some(Cow::Borrowed(*value)))
            }
        }
        impl<'a> From<&&'a $owned> for Value<'a> {
            fn from(value: &&'a $owned) -> Self {
                Self::$variant(Some(Cow::Borrowed(*value)))
            }
        }
    };
}

buffer!(String, str, Text);
buffer!(Vec<u8>, [u8], Binary);

impl<const N: usize> Nullable for [u8; N] {
    fn null() -> Value<'static> {
        Value::Binary(None)
    }
}

impl<'a, const N: usize> From<&'a [u8; N]> for Value<'a> {
    fn from(value: &'a [u8; N]) -> Self {
        Self::Binary(Some(Cow::Borrowed(value)))
    }
}

impl From<&Self> for Value<'_> {
    fn from(value: &Self) -> Self {
        value.clone()
    }
}

/// Bind and decode a newtype over a `String` as text in queries, where the newtype's field is visible.
macro_rules! text_newtype_values {
    ($type:ty) => {
        impl $crate::db::Nullable for $type {
            fn null() -> $crate::db::Value<'static> {
                $crate::db::Value::Text(None)
            }
        }

        impl From<$type> for $crate::db::Value<'_> {
            fn from(value: $type) -> Self {
                Self::Text(Some(::std::borrow::Cow::Owned(value.0)))
            }
        }

        impl<'a> From<&'a $type> for $crate::db::Value<'a> {
            fn from(value: &'a $type) -> Self {
                Self::Text(Some(::std::borrow::Cow::Borrowed(&value.0)))
            }
        }

        impl<'a> From<&&'a $type> for $crate::db::Value<'a> {
            fn from(value: &&'a $type) -> Self {
                (*value).into()
            }
        }

        impl $crate::db::Decode for $type {
            fn decode(row: &$crate::db::Row, index: usize) -> $crate::Result<Self> {
                <String as $crate::db::Decode>::decode(row, index).map(Self)
            }
        }
    };
}

text_newtype_values!(crate::hash::PasswordHash);
text_newtype_values!(laravel_core::auth::RememberToken);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_to_encoded_json_preserves_exact_precision() {
        for raw in ["0.1", "12.00", "0.00", "-12345678901234567890.1234567890"] {
            let decimal: Decimal = raw.parse().unwrap();
            let value = Value::Decimal(Some(Cow::Borrowed(&decimal)));
            let encoded = value.to_encoded_json().unwrap();
            assert_eq!(value.to_json_string().unwrap(), raw);
            assert_eq!(serde_json::to_string(&encoded).unwrap(), raw);
        }

        let null_decimal = Value::Decimal(None);
        assert_eq!(null_decimal.to_json_string().unwrap(), "null");
        assert_eq!(
            serde_json::to_string(&null_decimal.to_encoded_json().unwrap()).unwrap(),
            "null"
        );
    }
}

use std::fmt;
use std::str::FromStr;

use ::ulid::DecodeError;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// A ULID, a 26-character ID that holds the system time in milliseconds followed by random bits.
///
/// It displays, serializes, and is stored in lowercase, as Laravel's `HasUlids` does. Parsing
/// accepts either case, so rows that were written in uppercase still load.
///
/// ```
/// use laravel::str::{self, Ulid};
///
/// let id: Ulid = str::ulid();
/// assert_eq!(id.to_string(), id.to_string().to_lowercase());
///
/// let id: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
/// assert_eq!(id.to_string(), "01arz3ndektsv4rrffq69g5fav");
/// ```
///
/// [`str::ulid`](super::ulid) generates one, and a model whose key is a `Ulid` generates it on
/// create. Convert to and from the `ulid` crate's `Ulid` with `From`.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ulid(::ulid::Ulid);

impl Ulid {
    /// Returns the time the ULID holds, in milliseconds since the Unix epoch.
    #[must_use]
    pub const fn timestamp_ms(&self) -> u64 {
        self.0.timestamp_ms()
    }
}

impl fmt::Debug for Ulid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl fmt::Display for Ulid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buffer = [0; ::ulid::ULID_LEN];
        let text = self.0.array_to_str(&mut buffer);
        text.make_ascii_lowercase();

        formatter.pad(text)
    }
}

impl FromStr for Ulid {
    type Err = DecodeError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != ::ulid::ULID_LEN {
            return Err(DecodeError::InvalidLength);
        }
        // The `ulid` crate shifts 26 five-bit symbols into 128 bits and drops the top two bits,
        // so reject values whose first character exceeds `7`.
        if !matches!(text.as_bytes()[0], b'0'..=b'7') {
            return Err(DecodeError::InvalidChar);
        }
        ::ulid::Ulid::from_string(text).map(Self)
    }
}

impl From<::ulid::Ulid> for Ulid {
    fn from(ulid: ::ulid::Ulid) -> Self {
        Self(ulid)
    }
}

impl From<Ulid> for ::ulid::Ulid {
    fn from(ulid: Ulid) -> Self {
        ulid.0
    }
}

impl Serialize for Ulid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Ulid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UlidVisitor;

        impl de::Visitor<'_> for UlidVisitor {
            type Value = Ulid;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 26-character ULID string")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Ulid, E> {
                value.parse().map_err(E::custom)
            }
        }

        deserializer.deserialize_str(UlidVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_serializes_in_lowercase_and_parses_either_case() {
        let id: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();

        assert_eq!(id.to_string(), "01arz3ndektsv4rrffq69g5fav");
        assert_eq!(format!("{id:?}"), "01arz3ndektsv4rrffq69g5fav");
        assert_eq!(format!("{id:>28}"), "  01arz3ndektsv4rrffq69g5fav");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"01arz3ndektsv4rrffq69g5fav\"");
        assert_eq!(
            serde_json::from_str::<Ulid>("\"01arz3ndektsv4rrffq69g5fav\"").unwrap(),
            id
        );
        assert_eq!(
            serde_json::from_str::<Ulid>("\"01ARZ3NDEKTSV4RRFFQ69G5FAV\"").unwrap(),
            id
        );
        assert!("7ZZZZZZZZZZZZZZZZZZZZZZZZZ".parse::<Ulid>().is_ok());
        assert_eq!(
            "80000000000000000000000000".parse::<Ulid>(),
            Err(DecodeError::InvalidChar)
        );
        assert!(serde_json::from_str::<Ulid>("\"80000000000000000000000000\"").is_err());
        assert!("not-a-ulid".parse::<Ulid>().is_err());
    }
}

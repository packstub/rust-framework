use std::fmt;

use serde::{Deserialize, Serialize};

use crate::Result;

/// A phone number in E.164 form, such as `+15555550123`.
///
/// Creating a `PhoneNumber` never fails. A send checks the number, so a send to an invalid number
/// fails before any sender runs. The check allows spaces, dashes, dots, and parentheses and
/// removes them, so `+1 (555) 555-0123` becomes `+15555550123`.
///
/// A number needs its leading `+` and country code, because a national number such as
/// `555-0123` could belong to any country. The `+` must be followed by 7 to 15 digits, and the
/// first digit can't be `0`.
///
/// ```
/// use laravel::sms::PhoneNumber;
///
/// let number = PhoneNumber::new("+1 (555) 555-0123");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PhoneNumber(String);

impl PhoneNumber {
    /// Wrap a phone number without checking it.
    ///
    /// A send checks the number.
    pub fn new(number: impl Into<String>) -> Self {
        Self(number.into())
    }

    /// The number as it was given.
    ///
    /// On a sent [`Sms`], the number is in E.164 form.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The number in E.164 form, or an error naming the number.
    fn normalized(&self) -> Result<Self> {
        let number: String = self
            .0
            .chars()
            .filter(|c| !matches!(c, ' ' | '-' | '.' | '(' | ')'))
            .collect();
        let digits = number.strip_prefix('+').unwrap_or_default();
        let valid = (7..=15).contains(&digits.len())
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && !digits.starts_with('0');
        if !valid {
            return Err(crate::error::fail(format!(
                "phone number `{}` must be in E.164 form, such as `+15555550123`",
                self.0.escape_debug()
            )));
        }

        Ok(Self(number))
    }
}

impl fmt::Display for PhoneNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for PhoneNumber {
    fn from(number: &str) -> Self {
        Self::new(number)
    }
}

impl From<String> for PhoneNumber {
    fn from(number: String) -> Self {
        Self::new(number)
    }
}

impl From<&String> for PhoneNumber {
    fn from(number: &String) -> Self {
        Self::new(number)
    }
}

impl From<&Self> for PhoneNumber {
    fn from(number: &Self) -> Self {
        number.clone()
    }
}

impl PartialEq<str> for PhoneNumber {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for PhoneNumber {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// The text and sender of a text message before Laravel checks it.
///
/// `send` and `queue` also accept a `&str` or a `String` in place of a `Message`.
///
/// ```
/// use laravel::sms::Message;
///
/// let message = Message::new("Your order shipped.").from("+15555550199");
/// ```
#[derive(Debug, Clone)]
#[must_use = "a message does nothing until it's sent"]
pub struct Message {
    text: String,
    from: Option<String>,
}

impl Message {
    /// Create a message with this text.
    ///
    /// Empty text fails the send.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            from: None,
        }
    }

    /// Send from this number, short code, or alphanumeric sender ID.
    ///
    /// This value takes precedence over the sender's `from` setting and `SMS_FROM`. An empty value
    /// or a value with control characters fails the send.
    pub fn from(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Check the message and address it to one number.
    pub(crate) fn render(self, to: &PhoneNumber, default_from: Option<&str>) -> Result<Sms> {
        let to = to.normalized()?;
        if self.text.is_empty() {
            return Err(crate::error::fail("the SMS has no text"));
        }
        let from = self.from.or_else(|| default_from.map(str::to_owned));
        if let Some(from) = &from
            && (from.is_empty() || from.chars().any(char::is_control))
        {
            return Err(crate::error::fail(format!(
                "SMS sender `{}` must be a number or a sender ID",
                from.escape_debug()
            )));
        }

        Ok(Sms {
            id: crate::str::uuid7().to_string(),
            from,
            to,
            text: self.text,
        })
    }
}

impl From<&str> for Message {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

impl From<String> for Message {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

/// A checked text message, as a sender receives it, with its recipient in E.164 form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sms {
    id: String,
    from: Option<String>,
    to: PhoneNumber,
    text: String,
}

impl Sms {
    /// The message's ID, a time-ordered UUID that stays the same across a queued message's
    /// retries.
    ///
    /// The `telnyx` sender sends the ID as the request's idempotency key.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The number or sender ID that the message comes from.
    ///
    /// This is the message's own `from`, or else the sender's `from` setting, or else `SMS_FROM`.
    /// Returns `None` when the provider picks the sender itself, such as with a Telnyx messaging
    /// profile.
    #[must_use]
    pub fn from(&self) -> Option<&str> {
        self.from.as_deref()
    }

    /// The recipient, in E.164 form.
    #[must_use]
    pub const fn to(&self) -> &PhoneNumber {
        &self.to
    }

    /// The message's text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Encrypt the message for a queued job, with the application key.
    pub(super) fn encrypt(self) -> Result<String> {
        crate::crypt::encrypt(Sealed {
            id: self.id,
            from: self.from,
            to: self.to.0,
            text: self.text,
        })
    }

    /// Decrypt a message that [`encrypt`](Self::encrypt) sealed, using the current key or a previous key.
    pub(super) fn decrypt(payload: &str) -> Result<Self> {
        let sealed: Sealed = crate::crypt::decrypt(payload)?;

        Ok(Self {
            id: sealed.id,
            from: sealed.from,
            to: PhoneNumber(sealed.to),
            text: sealed.text,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    id: String,
    from: Option<String>,
    to: String,
    text: String,
}

/// What a sender reports about a message it sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SentSms {
    id: Option<String>,
}

impl SentSms {
    pub(super) fn new(id: impl Into<String>) -> Self {
        Self { id: Some(id.into()) }
    }

    /// The provider's ID for the message.
    ///
    /// Returns `None` when no provider sent the message, as with the `log` sender or the fake.
    #[must_use]
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_normalize_to_e164_and_reject_national_or_malformed_numbers() {
        for (number, normalized) in [
            ("+15555550123", "+15555550123"),
            ("+1 (555) 555-0123", "+15555550123"),
            ("+44 20.7946.0958", "+442079460958"),
            ("+6834002", "+6834002"),
        ] {
            assert_eq!(PhoneNumber::new(number).normalized().unwrap(), normalized, "{number}");
        }

        for number in [
            "555-0123",
            "15555550123",
            "+0155555501",
            "+123456",
            "+1234567890123456",
            "+1555555012x",
            "+1555\n5550123",
        ] {
            assert!(
                PhoneNumber::new(number).normalized().is_err(),
                "{number:?} should be rejected"
            );
        }
    }
}

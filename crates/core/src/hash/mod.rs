//! `laravel::hash`, which the `laravel-rust` package documents.

use std::fmt;
use std::ops::RangeInclusive;
use std::str::FromStr;

use bcrypt::{HashParts, Version};

use crate::context::{Context, Internals};
use crate::error::Error;

/// The rounds bcrypt accepts.
const ROUNDS: RangeInclusive<u32> = 4..=31;

/// The rounds, if bcrypt accepts them.
///
/// # Errors
///
/// Fails with a message that gives the accepted range.
pub fn valid_rounds(rounds: u32) -> Result<u32, String> {
    if ROUNDS.contains(&rounds) {
        Ok(rounds)
    } else {
        Err(format!(
            "bcrypt's rounds must be between {} and {}, not {rounds}",
            ROUNDS.start(),
            ROUNDS.end()
        ))
    }
}

/// The most bytes of a password bcrypt uses.
pub const MAX_PASSWORD_BYTES: usize = 72;

/// Internal marker name used when deserializing [`Password`] so the validation deserializer can
/// record password paths and enforce [`MAX_PASSWORD_BYTES`].
pub const PASSWORD_NEWTYPE: &str = "__laravel_password";

/// Hashes a password with the configured rounds and returns the `$2y$` hash to store.
///
/// The hashing runs on Tokio's blocking pool.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// let hash = laravel::hash::make("correct horse battery staple").await?;
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// Fails with a `422` [`PasswordTooLong`] error when the password is longer than
/// [`MAX_PASSWORD_BYTES`], because bcrypt would otherwise cut it short. Fails with a `500` when
/// hashing can't run.
///
/// # Panics
///
/// Panics outside of the application, as described for [`Context`], and without a Tokio runtime.
pub async fn make(password: impl AsRef<str>) -> crate::Result<PasswordHash> {
    let rounds = rounds("laravel::hash::make()");
    let password = password.as_ref();

    if password.len() > MAX_PASSWORD_BYTES {
        return Err(Error::new(422, PasswordTooLong));
    }

    let password = password.to_owned();
    let parts = tokio::task::spawn_blocking(move || bcrypt::hash_with_result(password, rounds)).await??;

    Ok(PasswordHash(parts.format_for_version(Version::TwoY)))
}

/// Returns whether a password matches a stored hash.
///
/// The check runs on Tokio's blocking pool. An empty hash, a malformed hash, or a hash from
/// another algorithm never matches. Bcrypt uses only the first [`MAX_PASSWORD_BYTES`] of a
/// password, so `check` compares only those bytes of a longer password. Hashes that other
/// applications made from long passwords still verify.
///
/// ```no_run
/// # async fn example(stored: String) {
/// if laravel::hash::check("correct horse battery staple", &stored).await {
///     // Log the user in...
/// }
/// # }
/// ```
///
/// # Panics
///
/// Panics without a Tokio runtime.
pub async fn check(password: impl AsRef<str>, hash: impl AsRef<str>) -> bool {
    let hash = hash.as_ref();

    if !is_bcrypt(hash) {
        return false;
    }

    let (password, hash) = (password.as_ref().to_owned(), hash.to_owned());

    tokio::task::spawn_blocking(move || bcrypt::verify(password, &hash).unwrap_or(false))
        .await
        .unwrap_or(false)
}

/// Returns whether a stored hash should be replaced.
///
/// It returns `true` unless the hash is a `$2y$` bcrypt hash with the configured rounds. After
/// [`check`] accepts the password, hash the password again with [`make`] and store the new hash.
///
/// ```no_run
/// # async fn example(password: &str, stored: laravel::hash::PasswordHash) -> laravel::Result<()> {
/// if laravel::hash::check(password, &stored).await && laravel::hash::needs_rehash(&stored) {
///     let rehashed = laravel::hash::make(password).await?;
///     // Store the new hash...
/// }
/// # Ok(()) }
/// ```
///
/// # Panics
///
/// Panics outside of the application, as described for [`Context`].
#[track_caller]
pub fn needs_rehash(hash: impl AsRef<str>) -> bool {
    let rounds = rounds("laravel::hash::needs_rehash()");

    cost(hash.as_ref()) != Some(rounds)
}

/// Whether a login's password matches the account's hash, if the account exists. It takes at least
/// as long as hashing with the configured rounds, so a failed login takes as long whether the
/// account is missing, has no usable hash, or has a hash with fewer rounds.
pub async fn check_login(password: &str, hash: Option<&PasswordHash>) -> bool {
    let Some(hash) = hash.filter(|hash| is_bcrypt(hash.as_str())) else {
        waste_time(password).await;
        return false;
    };

    if !needs_rehash(hash) {
        return check(password, hash).await;
    }

    tokio::join!(check(password, hash), waste_time(password)).0
}

/// Spend the time a [`check`] with the configured rounds takes, without a hash to check against.
async fn waste_time(password: &str) {
    let rounds = rounds("laravel::auth");
    let password = password.as_bytes()[..password.len().min(MAX_PASSWORD_BYTES)].to_vec();

    let _ = tokio::task::spawn_blocking(move || bcrypt::hash(password, rounds)).await;
}

#[track_caller]
fn rounds(helper: &str) -> u32 {
    Context::expect(helper).config().hashing.rounds
}

fn is_bcrypt(hash: &str) -> bool {
    ["$2y$", "$2b$", "$2a$"].iter().any(|prefix| hash.starts_with(prefix))
}

fn cost(hash: &str) -> Option<u32> {
    if !hash.starts_with("$2y$") {
        return None;
    }

    HashParts::from_str(hash).ok().map(|parts| parts.get_cost())
}

/// The error for a password longer than [`MAX_PASSWORD_BYTES`], which [`make`] refuses to hash.
///
/// Declare form fields as [`Password`], so that a password this long fails validation instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("The password may not be longer than 72 bytes.")]
pub struct PasswordTooLong;

/// A stored password hash, such as the value of a user's `password` column.
///
/// The debug output is `PasswordHash([redacted])`, and the type doesn't implement `Serialize`, so a
/// struct that holds a hash can't put it in a JSON response or a log line by accident. With the
/// `database` feature, a `PasswordHash` binds and decodes as text.
///
/// ```
/// use laravel::hash::PasswordHash;
///
/// let hash = PasswordHash::from("$2y$12$L6Bc/AlTQHyd9liGgGEZyOFLPHNgyxeEPfgYfBCVxJ7JIlwxyVU3u");
///
/// assert_eq!(format!("{hash:?}"), "PasswordHash([redacted])");
/// assert!(hash.as_str().starts_with("$2y$12$"));
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash(#[doc(hidden)] pub String);

impl PasswordHash {
    /// Returns the hash as it's stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the hash as an owned string.
    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordHash([redacted])")
    }
}

impl AsRef<str> for PasswordHash {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for PasswordHash {
    fn from(hash: String) -> Self {
        Self(hash)
    }
}

impl From<&str> for PasswordHash {
    fn from(hash: &str) -> Self {
        Self(hash.to_owned())
    }
}

impl From<PasswordHash> for String {
    fn from(hash: PasswordHash) -> Self {
        hash.0
    }
}

/// A plain-text password from a form, such as a login or sign-up form's `password` field.
///
/// A `Password` deserializes from a string. The debug output is `Password([redacted])`, and the
/// type implements neither `Serialize` nor `Display`, so a form struct that holds one can't write
/// the password to a log line or a response by accident. Pass it straight to [`make`] or
/// [`check`].
///
/// In a struct that derives `Validate`, a `Password` field must be a string of at most
/// [`MAX_PASSWORD_BYTES`]. A password too long to hash fails validation with a message on the
/// field.
///
/// ```
/// use laravel::hash::Password;
///
/// #[derive(Debug, serde::Deserialize)]
/// struct Login {
///     email: String,
///     password: Password,
/// }
///
/// # fn main() -> Result<(), serde_json::Error> {
/// let login: Login = serde_json::from_str(r#"{"email": "taylor@example.com", "password": "secret"}"#)?;
///
/// assert_eq!(login.password.as_str(), "secret");
/// assert!(!format!("{login:?}").contains("secret"));
/// # Ok(())
/// # }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Password(String);

impl<'de> serde::Deserialize<'de> for Password {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PasswordVisitor;

        impl<'de> serde::de::Visitor<'de> for PasswordVisitor {
            type Value = Password;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a password string")
            }

            fn visit_newtype_struct<D: serde::Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                <String as serde::Deserialize>::deserialize(deserializer).map(Password)
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Password(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(Password(value))
            }
        }

        deserializer.deserialize_newtype_struct(PASSWORD_NEWTYPE, PasswordVisitor)
    }
}

impl Password {
    /// Returns the password as it was submitted.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Password([redacted])")
    }
}

impl AsRef<str> for Password {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for Password {
    fn from(password: String) -> Self {
        Self(password)
    }
}

impl From<&str> for Password {
    fn from(password: &str) -> Self {
        Self(password.to_owned())
    }
}

#[cfg(test)]
mod tests;

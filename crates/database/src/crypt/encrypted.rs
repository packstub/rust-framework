//! `Encrypted<T>`: a model column that the database stores encrypted with the application's key.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::Hash;
use std::ops::Deref;

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::{Encrypter, EncrypterInternals};
use crate::auth::{CredentialsInternals, TwoFactorCredentials};
use crate::context::{Context, Internals};
use crate::db::{Decode, Nullable, Row, Value};
use crate::model::FillValue;

/// A column that the database stores encrypted with the application's key, such as a user's token
/// for another service.
///
/// An `Encrypted<String>` encrypts its text. An `Encrypted<Vec<T>>`, an `Encrypted` map, or an
/// `Encrypted` struct that derives [`db::Json`](derive@crate::db::Json) encrypts its JSON. Both
/// produce the same format as [`encrypt_string`](super::encrypt_string). Store the column as text,
/// and wrap the field in `Option` when the column is nullable, so NULL stays NULL.
///
/// ```no_run
/// use laravel::crypt::Encrypted;
/// use laravel::model::{model, update};
///
/// #[model]
/// pub struct User {
///     pub id: i64,
///     #[serde(skip)]
///     pub github_token: Option<Encrypted<String>>,
///     #[serde(skip)]
///     pub recovery_codes: Encrypted<Vec<String>>,
/// }
///
/// # async fn example(mut user: User) -> laravel::Result<()> {
/// update!(user { github_token: "ghp_...", recovery_codes: vec!["7f3a-91c2".to_string()] }).await?;
///
/// if let Some(token) = &user.github_token {
///     let token: &str = token;
///     // Call GitHub with the token...
/// }
///
/// let remaining = user.recovery_codes.len();
/// # Ok(()) }
/// ```
///
/// Loading a model decrypts the column with the current key, then with each key in
/// `APP_PREVIOUS_KEYS`, so the field holds the plain value and dereferences to it. When no key
/// decrypts a value, the query fails with an error that names the column. A create or an update
/// takes the plain value and encrypts it with the current key.
///
/// An update that sets the value the column already holds doesn't write the column, unless a
/// previous key encrypted it. In that case, the update encrypts the value again with the current
/// key. [`uses_previous_key`](Self::uses_previous_key) tells you whether a value needs this.
///
/// The debug output of an `Encrypted` is `Encrypted([redacted])`, and it implements neither
/// `Serialize` nor `Display`, so a model can't put the value in a JSON response or a log line by
/// accident. `#[model]` requires `#[serde(skip)]` on the field. Two `Encrypted` values are equal
/// when their plain values are equal.
///
/// Encrypting and decrypting use the application's encrypter, so loading or writing the column
/// outside an application context panics, as [`Context`] describes.
///
/// Each encryption produces a different ciphertext, so the database can't compare an encrypted
/// column with a value. The field's typed column only checks for NULL:
///
/// ```compile_fail
/// # use laravel::crypt::Encrypted;
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, #[serde(skip)] pub github_token: Encrypted<String> }
/// let condition = User::github_token.eq("ghp_...");
/// ```
#[derive(Clone)]
pub struct Encrypted<T> {
    value: T,
    payload: String,
    previous_key: bool,
}

impl<T: Encryptable> Encrypted<T> {
    /// Encrypt `value` with the application's current key.
    fn new(value: T) -> crate::Result<Self> {
        let payload = value.__encrypt(Context::expect("laravel::crypt::Encrypted").encrypter()?)?;

        Ok(Self {
            value,
            payload,
            previous_key: false,
        })
    }
}

impl<T> Encrypted<T> {
    /// Returns the plain value.
    #[must_use]
    pub fn into_inner(self) -> T {
        self.value
    }

    /// Returns whether a key in `APP_PREVIOUS_KEYS` encrypted the value, instead of the current key.
    ///
    /// Setting the value again in an update encrypts it with the current key.
    #[must_use]
    pub const fn uses_previous_key(&self) -> bool {
        self.previous_key
    }
}

impl<T> Deref for Encrypted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl AsRef<str> for Encrypted<String> {
    fn as_ref(&self) -> &str {
        self.value.as_str()
    }
}

impl<T> fmt::Debug for Encrypted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Encrypted([redacted])")
    }
}

impl<T: PartialEq> PartialEq for Encrypted<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Eq> Eq for Encrypted<T> {}

/// A plain value that an [`Encrypted`] column can hold.
///
/// A `String` is encrypted as its text. A `Vec`, a `HashMap` or `BTreeMap`, a `serde_json::Value`,
/// a social login [`Token`](crate::auth::social::Token), and a type that derives
/// [`db::Json`](derive@crate::db::Json) are encrypted as JSON.
#[diagnostic::on_unimplemented(
    message = "an `Encrypted` column can't hold a `{Self}`",
    label = "expected `String`, a list, a map, or a `db::Json` type",
    note = "use `Encrypted<String>` for text, or derive `db::Json` on a struct to encrypt it as JSON, as in `Encrypted<DeployHook>`"
)]
pub trait Encryptable: Clone + Send + Sync + 'static {
    #[doc(hidden)]
    fn __encrypt(&self, encrypter: &Encrypter) -> crate::Result<String>;

    /// The value, and whether a previous key decrypted it.
    #[doc(hidden)]
    fn __decrypt(payload: &str, encrypter: &Encrypter) -> crate::Result<(Self, bool)>;

    /// Whether two values encrypt the same plaintext.
    #[doc(hidden)]
    fn __same(&self, other: &Self) -> bool;
}

impl Encryptable for String {
    fn __encrypt(&self, encrypter: &Encrypter) -> crate::Result<String> {
        Ok(encrypter.encrypt_string(self)?)
    }

    fn __decrypt(payload: &str, encrypter: &Encrypter) -> crate::Result<(Self, bool)> {
        let (value, key) = encrypter.decrypt_string_with_key(payload)?;

        Ok((value, key > 0))
    }

    fn __same(&self, other: &Self) -> bool {
        self == other
    }
}

/// Encrypt a value's JSON, for the [`Encryptable`] impls of lists, maps, and `db::Json` types.
#[doc(hidden)]
pub fn __encrypt_json<T: Serialize>(value: &T, encrypter: &Encrypter) -> crate::Result<String> {
    Ok(encrypter.encrypt(value)?)
}

/// Decrypt a value's JSON, and whether a previous key decrypted it.
#[doc(hidden)]
pub fn __decrypt_json<T: DeserializeOwned>(payload: &str, encrypter: &Encrypter) -> crate::Result<(T, bool)> {
    let (json, key) = encrypter.decrypt_string_with_key(payload)?;

    Ok((serde_json::from_str(&json)?, key > 0))
}

/// Whether two values have the same JSON.
#[doc(hidden)]
pub fn __same_json<T: Serialize>(left: &T, right: &T) -> bool {
    matches!(
        (serde_json::to_value(left), serde_json::to_value(right)),
        (Ok(left), Ok(right)) if left == right
    )
}

macro_rules! encrypted_as_json {
    ($([$($generics:tt)*] $type:ty;)*) => { $(
        impl<$($generics)*> Encryptable for $type {
            fn __encrypt(&self, encrypter: &Encrypter) -> crate::Result<String> {
                __encrypt_json(self, encrypter)
            }

            fn __decrypt(payload: &str, encrypter: &Encrypter) -> crate::Result<(Self, bool)> {
                __decrypt_json(payload, encrypter)
            }

            fn __same(&self, other: &Self) -> bool {
                __same_json(self, other)
            }
        }
    )* };
}

impl Encryptable for TwoFactorCredentials {
    fn __encrypt(&self, encrypter: &Encrypter) -> crate::Result<String> {
        self.encrypt(encrypter)
    }

    fn __decrypt(payload: &str, encrypter: &Encrypter) -> crate::Result<(Self, bool)> {
        Self::decrypt(payload, encrypter)
    }

    fn __same(&self, other: &Self) -> bool {
        self == other
    }
}

encrypted_as_json! {
    [T: Serialize + DeserializeOwned + Clone + Send + Sync + 'static] Vec<T>;
    [
        K: Serialize + DeserializeOwned + Clone + Eq + Hash + Send + Sync + 'static,
        V: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
    ] HashMap<K, V>;
    [
        K: Serialize + DeserializeOwned + Clone + Ord + Send + Sync + 'static,
        V: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
    ] BTreeMap<K, V>;
    [] serde_json::Value;
}

impl<T> Nullable for Encrypted<T> {
    fn null() -> Value<'static> {
        Value::Text(None)
    }
}

impl<T> From<Encrypted<T>> for Value<'_> {
    fn from(value: Encrypted<T>) -> Self {
        Self::Text(Some(Cow::Owned(value.payload)))
    }
}

impl<'a, T> From<&'a Encrypted<T>> for Value<'a> {
    fn from(value: &'a Encrypted<T>) -> Self {
        Self::Text(Some(Cow::Borrowed(&value.payload)))
    }
}

impl<'a, T> From<&&'a Encrypted<T>> for Value<'a> {
    fn from(value: &&'a Encrypted<T>) -> Self {
        (*value).into()
    }
}

impl<T: Encryptable> Decode for Encrypted<T> {
    fn decode(row: &Row, index: usize) -> crate::Result<Self> {
        let payload = String::decode(row, index)?;
        let (value, previous_key) = T::__decrypt(&payload, Context::expect("laravel::crypt::Encrypted").encrypter()?)?;

        Ok(Self {
            value,
            payload,
            previous_key,
        })
    }
}

/// A plain value fills an encrypted column, or an `Option` of one, with its ciphertext. A reference
/// fills it with a clone, and a `&str` fills an `Encrypted<String>`.
macro_rules! plain_values {
    ($([$($generic:ident)?] $value:ty => $plain:ty, |$input:ident| $convert:expr;)*) => { $(
        impl<$($generic: Encryptable)?> FillValue<Encrypted<$plain>> for $value {
            fn fill(self) -> impl Future<Output = crate::Result<Encrypted<$plain>>> + Send + 'static {
                let $input = self;
                let value: $plain = $convert;

                async move { Encrypted::new(value) }
            }
        }

        impl<$($generic: Encryptable)?> FillValue<Option<Encrypted<$plain>>> for $value {
            fn fill(self) -> impl Future<Output = crate::Result<Option<Encrypted<$plain>>>> + Send + 'static {
                let $input = self;
                let value: $plain = $convert;

                async move { Encrypted::new(value).map(Some) }
            }
        }

        impl<$($generic: Encryptable)?> FillValue<Option<Encrypted<$plain>>> for Option<$value> {
            fn fill(self) -> impl Future<Output = crate::Result<Option<Encrypted<$plain>>>> + Send + 'static {
                let value: Option<$plain> = self.map(|$input| $convert);

                async move { value.map(Encrypted::new).transpose() }
            }
        }
    )* };
}

plain_values! {
    [T] T => T, |value| value;
    [T] &T => T, |value| value.clone();
    [] &str => String, |value| value.to_owned();
}

/// Keep the ciphertext from `before` when an update set the value it already encrypts with the
/// current key, so the update doesn't write the column.
#[doc(hidden)]
pub trait __KeepCiphertext {
    fn __keep(&mut self, before: &Self);
}

impl<T: Encryptable> __KeepCiphertext for Encrypted<T> {
    fn __keep(&mut self, before: &Self) {
        if !before.previous_key && self.payload != before.payload && self.value.__same(&before.value) {
            self.payload.clone_from(&before.payload);
        }
    }
}

impl<T: Encryptable> __KeepCiphertext for Option<Encrypted<T>> {
    fn __keep(&mut self, before: &Self) {
        if let (Some(value), Some(before)) = (self, before) {
            value.__keep(before);
        }
    }
}

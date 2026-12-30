use std::fmt;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

/// An email address, with an optional display name.
///
/// Strings, `(email, name)` pairs, and your own types convert into addresses, so an application
/// can send to its users directly:
///
/// ```
/// use laravel::mail::Address;
///
/// struct User { email: String, name: String }
///
/// impl From<&User> for Address {
///     fn from(user: &User) -> Self {
///         Address::new(&user.email).with_name(&user.name)
///     }
/// }
///
/// let user = User { email: "taylor@laravel.com".into(), name: "Taylor Otwell".into() };
///
/// assert_eq!(Address::from(&user).to_string(), "Taylor Otwell <taylor@laravel.com>");
/// ```
///
/// Laravel checks addresses when it renders an email, not when you create them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Address {
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip)]
    locale: Option<String>,
}

/// Addresses are equal when their emails and names are, whatever language they prefer.
impl PartialEq for Address {
    fn eq(&self, other: &Self) -> bool {
        (&self.email, &self.name) == (&other.email, &other.name)
    }
}

impl Eq for Address {}

impl Hash for Address {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (&self.email, &self.name).hash(state);
    }
}

impl Address {
    /// Creates an address without a display name.
    pub fn new(email: impl Into<String>) -> Self {
        Self {
            email: email.into(),
            name: None,
            locale: None,
        }
    }

    /// Sets the display name shown alongside the address, as in
    /// `Taylor Otwell <taylor@laravel.com>`.
    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the language that the person at this address prefers, such as `es`.
    ///
    /// Email sent to the address with [`mail::to`](crate::mail::to) or a notification is built in
    /// this language, unless the send chooses one with `locale`.
    ///
    /// ```
    /// use laravel::mail::Address;
    ///
    /// struct User { email: String, locale: String }
    ///
    /// impl From<&User> for Address {
    ///     fn from(user: &User) -> Self {
    ///         Address::new(&user.email).with_locale(&user.locale)
    ///     }
    /// }
    /// ```
    #[must_use]
    pub fn with_locale(mut self, locale: impl Into<String>) -> Self {
        self.locale = Some(locale.into());
        self
    }

    /// Returns the email address itself, such as `taylor@laravel.com`.
    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    /// Returns the display name, or `None` when the address has none.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Returns the language the person at this address prefers, or `None` when the address doesn't
    /// say.
    #[must_use]
    pub fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }
}

/// The address with an international domain in its ASCII form, as `user@xn--bcher-kva.de`,
/// which providers and MIME headers accept.
#[must_use]
pub fn into_ascii(mut address: Address) -> Address {
    if let Some((local, domain)) = address.email.rsplit_once('@')
        && let Ok(ascii) = idna::domain_to_ascii(domain)
        && ascii != domain
    {
        address.email = format!("{local}@{ascii}");
    }

    address
}

/// Formats the address as a header value, such as `Taylor Otwell <taylor@laravel.com>`.
///
/// The name is quoted when it contains punctuation. An address without a name formats as the bare
/// email address.
impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(name) = self.name.as_deref().filter(|name| !name.is_empty()) else {
            return f.write_str(&self.email);
        };

        let plain = name
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || "!#$%&'*+-/=?^_`{|}~".contains(c));
        if plain {
            write!(f, "{name} <{}>", self.email)
        } else {
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            write!(f, "\"{escaped}\" <{}>", self.email)
        }
    }
}

impl From<&str> for Address {
    fn from(email: &str) -> Self {
        Self::new(email)
    }
}

impl From<String> for Address {
    fn from(email: String) -> Self {
        Self::new(email)
    }
}

impl From<&String> for Address {
    fn from(email: &String) -> Self {
        Self::new(email)
    }
}

impl From<&Self> for Address {
    fn from(address: &Self) -> Self {
        address.clone()
    }
}

impl<E: Into<String>, N: Into<String>> From<(E, N)> for Address {
    fn from((email, name): (E, N)) -> Self {
        Self::new(email).with_name(name)
    }
}

/// One or more recipients of an email.
///
/// Recipients may be anything that converts into an [`Address`], an array, `Vec`, or slice of
/// such values, or an `Authenticated` user whose type converts into an address.
///
/// ```no_run
/// use laravel::mail::{self, Address, Message};
///
/// # struct User { email: String }
/// # impl From<&User> for Address { fn from(user: &User) -> Self { Address::new(&user.email) } }
/// # async fn example(user: User, team: Vec<User>) -> laravel::Result<()> {
/// let message = || Message::new().subject("Hello").text("Hi!");
///
/// mail::to(&user).send(message()).await?;
/// mail::to("taylor@laravel.com").send(message()).await?;
/// mail::to(("taylor@laravel.com", "Taylor Otwell")).send(message()).await?;
/// mail::to(["taylor@laravel.com", "james@laravel.com"]).send(message()).await?;
/// mail::to(&team).send(message()).await?;
/// # Ok(()) }
/// ```
pub trait Recipients {
    /// Returns the recipients' addresses.
    fn into_addresses(self) -> Vec<Address>;
}

impl<T: Into<Address>> Recipients for T {
    fn into_addresses(self) -> Vec<Address> {
        vec![self.into()]
    }
}

impl<T: Into<Address>> Recipients for Vec<T> {
    fn into_addresses(self) -> Vec<Address> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<T: Into<Address>, const N: usize> Recipients for [T; N] {
    fn into_addresses(self) -> Vec<Address> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<'a, T> Recipients for &'a [T]
where
    &'a T: Into<Address>,
{
    fn into_addresses(self) -> Vec<Address> {
        self.iter().map(Into::into).collect()
    }
}

impl<'a, T> Recipients for &'a Vec<T>
where
    &'a T: Into<Address>,
{
    fn into_addresses(self) -> Vec<Address> {
        self.iter().map(Into::into).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_with_punctuation_are_quoted() {
        assert_eq!(Address::new("a@example.com").to_string(), "a@example.com");
        assert_eq!(
            Address::new("a@example.com").with_name("José Núñez").to_string(),
            "José Núñez <a@example.com>"
        );
        assert_eq!(
            Address::new("a@example.com")
                .with_name("Otwell, Taylor \"T\"")
                .to_string(),
            "\"Otwell, Taylor \\\"T\\\"\" <a@example.com>"
        );
    }
}

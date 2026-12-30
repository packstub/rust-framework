use std::fmt;

/// A user's remember token, such as the value of a user's `remember_token` column.
///
/// The session guard stores the token when a user logs in with "remember me", and the remember
/// cookie holds it. The debug output is `RememberToken([redacted])`, and the type implements
/// neither `Serialize` nor `Deserialize`, so a user struct that holds a token can't put it in a
/// page, a JSON response, or a log line by accident. With the `database` feature, a
/// `RememberToken` binds and decodes as text.
///
/// ```
/// use laravel::auth::RememberToken;
///
/// let token = RememberToken::from("pT4Rk0bTwqMHBYBDZnq4e1sh");
///
/// assert_eq!(format!("{token:?}"), "RememberToken([redacted])");
/// assert_eq!(token.as_str(), "pT4Rk0bTwqMHBYBDZnq4e1sh");
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct RememberToken(#[doc(hidden)] pub String);

impl RememberToken {
    /// Returns the token as it's stored.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RememberToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RememberToken([redacted])")
    }
}

impl From<String> for RememberToken {
    fn from(token: String) -> Self {
        Self(token)
    }
}

impl From<&str> for RememberToken {
    fn from(token: &str) -> Self {
        Self(token.to_owned())
    }
}

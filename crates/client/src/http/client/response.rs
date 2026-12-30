use std::any::type_name;
use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;
use url::Url;

use super::Error;
use super::error::{DecodeError, display_url, summarize};

/// A response to an outgoing request, with its body already read.
///
/// ```no_run
/// # #[derive(serde::Deserialize)] struct User;
/// # async fn example() -> laravel::Result<()> {
/// let response = laravel::http::client::get("https://example.com/users/1").await?;
///
/// if response.status() == 404 {
///     return Ok(());
/// }
///
/// let user: User = response.ensure_successful()?.json()?;
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Response {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: Bytes,
    pub(super) url: Url,
    pub(super) redact_url: bool,
}

impl Response {
    pub(super) fn new(status: StatusCode, headers: HeaderMap, body: Bytes, url: Url, redact_url: bool) -> Self {
        Self {
            status,
            headers,
            body,
            url,
            redact_url,
        }
    }

    /// The response's status, which compares with numbers, as in `response.status() == 404`.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Whether the status is `2xx`.
    pub fn successful(&self) -> bool {
        self.status.is_success()
    }

    /// Whether the status is `3xx`.
    ///
    /// The client follows up to 10 redirects, so a response rarely has a `3xx` status.
    pub fn redirect(&self) -> bool {
        self.status.is_redirection()
    }

    /// Whether the status is `4xx` or `5xx`.
    pub fn failed(&self) -> bool {
        self.client_error() || self.server_error()
    }

    /// Whether the status is `4xx`.
    pub fn client_error(&self) -> bool {
        self.status.is_client_error()
    }

    /// Whether the status is `5xx`.
    pub fn server_error(&self) -> bool {
        self.status.is_server_error()
    }

    /// A header's value, if the response has the header and its value is text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// Every header of the response.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The URL that responded, after any redirects.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// The raw body.
    pub fn bytes(&self) -> &Bytes {
        &self.body
    }

    /// The body as text, replacing any invalid UTF-8.
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// The body decoded as JSON, whatever the status.
    ///
    /// To treat an error response as an error, call
    /// [`ensure_successful`](Self::ensure_successful) first.
    ///
    /// # Errors
    ///
    /// Returns an [`Error::Decode`] when the body isn't JSON of this type. The error's message
    /// includes the status and the start of the body.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, Error> {
        serde_json::from_slice(&self.body).map_err(|error| {
            Error::Decode(DecodeError {
                url: self.redacted_url(),
                status: self.status,
                type_name: type_name::<T>(),
                source: Arc::new(error),
                summary: summarize(&self.body),
            })
        })
    }

    /// Return this response when it's [successful](Self::successful), or an [`Error::Status`]
    /// that holds it when its status is outside `2xx`.
    ///
    /// # Errors
    ///
    /// Fails when the status isn't `2xx`.
    pub fn ensure_successful(self) -> Result<Self, Error> {
        if !self.successful() {
            return Err(Error::Status(Box::new(self)));
        }

        Ok(self)
    }

    pub(super) fn redacted_url(&self) -> String {
        display_url(&self.url, self.redact_url)
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("url", &self.redacted_url())
            .field("headers", &self.headers)
            .field("body", &summarize(&self.body))
            .finish()
    }
}

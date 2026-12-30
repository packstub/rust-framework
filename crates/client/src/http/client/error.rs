use std::error::Error as StdError;
use std::fmt;
use std::sync::Arc;

use http::StatusCode;
use url::Url;

use super::Response;

const SUMMARY_LENGTH: usize = 120;

/// Why an outgoing request failed.
///
/// `?` converts it into [`laravel::Error`](crate::Error). A failure that reaches a handler
/// becomes a `500` response, and Laravel reports it with the URL but without the query string.
///
/// ```no_run
/// use laravel::http::client::{self, Error};
///
/// # async fn example() -> laravel::Result<()> {
/// match client::get("https://example.com").ensure_successful().await {
///     Ok(response) => {
///         // Use the response here...
///     }
///     Err(Error::Connection(error)) if error.is_timeout() => {
///         // Try again later...
///     }
///     Err(Error::Status(response)) if response.status() == 404 => {
///         // Treat the record as deleted...
///     }
///     Err(error) => return Err(error.into()),
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// No response arrived, because the host couldn't be found or reached, TLS failed, the
    /// request timed out, or a fake failed the connection.
    #[error(transparent)]
    Connection(ConnectionError),
    /// The response's status was outside `2xx`, and the request called
    /// [`ensure_successful`](super::PendingRequest::ensure_successful) or
    /// [`retry`](super::PendingRequest::retry), or the code called
    /// [`Response::ensure_successful`].
    #[error("{}", status_message(.0))]
    Status(Box<Response>),
    /// The response's body isn't JSON of the expected type.
    #[error(transparent)]
    Decode(DecodeError),
    /// The request couldn't be sent. Its URL, a header, or its body is invalid, the client's
    /// [transport](super::Client::configure_transport) can't be built, or requests are
    /// [faked](super::fake) and no fake answers this one.
    #[error(transparent)]
    Invalid(InvalidRequest),
}

impl Error {
    /// The response that failed, for [`Error::Status`], or `None` for the other variants.
    pub fn response(&self) -> Option<&Response> {
        match self {
            Self::Status(response) => Some(response),
            _ => None,
        }
    }

    /// Whether the request timed out.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Connection(error) if error.is_timeout())
    }

    /// Whether the response refuses the request for good, as [`is_permanent_status`] decides
    /// from its status.
    #[doc(hidden)]
    pub fn is_permanent(&self) -> bool {
        self.response()
            .is_some_and(|response| is_permanent_status(response.status().as_u16()))
    }
}

/// Whether an HTTP status refuses a request for good, so sending the request again can't help.
///
/// Returns `true` for a 4xx status other than `408`, `409`, and `429`, which mean a timeout, a
/// conflict, and a rate limit.
pub fn is_permanent_status(status: u16) -> bool {
    (400..500).contains(&status) && !matches!(status, 408 | 409 | 429)
}

fn status_message(response: &Response) -> String {
    let message = format!(
        "the HTTP request to {} returned {}",
        response.redacted_url(),
        response.status()
    );

    match summarize(response.bytes()) {
        Some(summary) => format!("{message}: {summary}"),
        None => message,
    }
}

/// A request that got no response.
#[derive(Debug, Clone)]
pub struct ConnectionError {
    url: String,
    reason: String,
    timeout: bool,
    /// The failure's `error.type` in traces: `timeout`, `connection_refused`, `tls`, `dns`, or `_OTHER`.
    kind: &'static str,
    source: Option<Arc<dyn StdError + Send + Sync>>,
}

impl ConnectionError {
    pub(super) fn new(url: &Url, redact_url: bool, error: reqwest::Error) -> Self {
        let mut reason: &dyn StdError = &error;
        while let Some(source) = reason.source() {
            reason = source;
        }

        Self {
            url: display_url(url, redact_url),
            reason: reason.to_string(),
            timeout: error.is_timeout(),
            kind: connection_kind(&error),
            // Its own message would repeat the URL with its query string...
            source: Some(Arc::new(error.without_url())),
        }
    }

    pub(super) fn faked(url: &Url, redact_url: bool) -> Self {
        Self {
            url: display_url(url, redact_url),
            reason: "the connection failed (faked)".to_owned(),
            timeout: false,
            kind: "_OTHER",
            source: None,
        }
    }

    pub(super) fn timed_out(url: &Url, redact_url: bool) -> Self {
        Self {
            url: display_url(url, redact_url),
            reason: "operation timed out".to_owned(),
            timeout: true,
            kind: "timeout",
            source: None,
        }
    }

    /// Whether the request timed out.
    pub fn is_timeout(&self) -> bool {
        self.timeout
    }

    /// The URL, without its query string.
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// Why a request got no response, as a trace's `error.type` names it.
fn connection_kind(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        return "timeout";
    }
    let mut source: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(cause) = source {
        #[cfg(not(target_arch = "wasm32"))]
        if cause.is::<rustls::Error>() {
            return "tls";
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            match io.kind() {
                std::io::ErrorKind::ConnectionRefused => return "connection_refused",
                std::io::ErrorKind::TimedOut => return "timeout",
                _ => {}
            }
        }
        // Hyper's connector names a failed lookup only in its message...
        if cause.to_string().starts_with("dns error") {
            return "dns";
        }
        source = cause.source();
    }

    "_OTHER"
}

/// What a failed request's span exports: its status, or why no response arrived, never its body or URL.
fn summary(error: &(dyn StdError + 'static)) -> Option<crate::foundation::telemetry::Summary> {
    use crate::foundation::telemetry::Summary;

    let summary = match error.downcast_ref::<Error>()? {
        Error::Status(response) => Summary::status(response.status().as_u16()),
        Error::Connection(connection) => Summary::new(connection.kind, connection.kind),
        Error::Decode(_) => Summary::new("decode", "HTTP response decode failed"),
        Error::Invalid(invalid) if invalid.is_stray() => Summary::new("stray", "no fake answers the HTTP request"),
        Error::Invalid(_) => Summary::new("invalid", "the HTTP request is invalid"),
    };

    Some(summary)
}

inventory::submit! { crate::foundation::telemetry::Summarizer(summary) }

impl fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the HTTP request to {} failed: {}", self.url, self.reason)
    }
}

impl StdError for ConnectionError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref().map(|source| source as &(dyn StdError + 'static))
    }
}

/// A request that couldn't be sent.
///
/// Its message says what's wrong, and its [`source`](StdError::source) holds the underlying
/// error, if there is one.
///
/// ```
/// use laravel::http::client::{self, Error};
///
/// # async fn example() -> laravel::Result<()> {
/// let _http = client::fake().prevent_stray_requests();
/// match client::get("https://example.com").await {
///     Err(Error::Invalid(error)) if error.is_stray() => {}
///     result => {
///         result?;
///     }
/// }
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct InvalidRequest {
    pub(super) message: String,
    pub(super) kind: InvalidKind,
    pub(super) source: Option<Arc<dyn StdError + Send + Sync>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InvalidKind {
    Request,
    Stray,
}

impl InvalidRequest {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: InvalidKind::Request,
            source: None,
        }
    }

    pub(super) fn stray(message: String) -> Self {
        Self {
            kind: InvalidKind::Stray,
            ..Self::new(message)
        }
    }

    pub(super) fn with_source(mut self, source: impl StdError + Send + Sync + 'static) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    /// Whether the request failed because no [fake](super::fake) answers it and the fake
    /// [prevents stray requests](super::HttpFake::prevent_stray_requests).
    pub fn is_stray(&self) -> bool {
        self.kind == InvalidKind::Stray
    }
}

impl fmt::Display for InvalidRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl StdError for InvalidRequest {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source.as_deref().map(|source| source as &(dyn StdError + 'static))
    }
}

/// A response whose body isn't JSON of the expected type.
///
/// Its [`source`](StdError::source) is the JSON error.
#[derive(Debug, Clone)]
pub struct DecodeError {
    pub(super) url: String,
    pub(super) status: StatusCode,
    pub(super) type_name: &'static str,
    pub(super) source: Arc<serde_json::Error>,
    pub(super) summary: Option<String>,
}

impl DecodeError {
    /// The response's status.
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the response from {} ({}) can't be decoded as `{}`",
            self.url, self.status, self.type_name
        )?;
        match &self.summary {
            Some(summary) => write!(f, " (its body starts: {summary})"),
            None => f.write_str(" (its body is empty)"),
        }
    }
}

impl StdError for DecodeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(&*self.source)
    }
}

/// The URL for messages and logs, without credentials, a query string or a fragment, which may
/// hold secrets. It takes text, so URLs that don't parse are redacted too.
pub(super) fn redact(url: impl AsRef<str>) -> String {
    let url = url.as_ref();
    let url = &url[..url.find(['?', '#']).unwrap_or(url.len())];
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let authority = &rest[..rest.find('/').unwrap_or(rest.len())];

    match authority.rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_owned(),
    }
}

/// The URL for a span's `url.full`: without credentials or a fragment, and with each query value
/// replaced by `REDACTED`, keeping the parameter names.
pub(super) fn full_url(url: &Url) -> String {
    let mut full = url.clone();
    let _ = full.set_username("");
    let _ = full.set_password(None);
    full.set_fragment(None);
    let query = url.query().map(|query| {
        query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((name, _)) => format!("{name}=REDACTED"),
                None => pair.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("&")
    });
    full.set_query(query.as_deref());

    full.into()
}

/// The URL with only its scheme and host, omitting credentials, path, query string, and fragment.
pub(super) fn origin(url: &Url) -> String {
    match url.origin() {
        origin @ url::Origin::Tuple(..) => origin.ascii_serialization(),
        url::Origin::Opaque(_) => "[redacted]".to_owned(),
    }
}

/// The URL for logs, debug output, and errors, keeping only its scheme and host when `redact_url`
/// is set.
pub(super) fn display_url(url: &Url, redact_url: bool) -> String {
    if redact_url { origin(url) } else { redact(url) }
}

/// The URL for a span's `url.full`, keeping only its scheme and host when `redact_url` is set.
pub(super) fn span_url(url: &Url, redact_url: bool) -> String {
    if redact_url { origin(url) } else { full_url(url) }
}

/// Redact an unvalidated URL string for debug output and invalid-URL errors, keeping only its
/// scheme and host (or `[redacted]`) when `redact_url` is set.
pub(super) fn redact_raw(raw: &str, redact_url: bool) -> String {
    if !redact_url {
        return redact(raw);
    }

    Url::parse(raw).map_or_else(|_| "[redacted]".to_owned(), |url| origin(&url))
}

pub(super) fn summarize(body: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }

    match text.char_indices().nth(SUMMARY_LENGTH) {
        Some((end, _)) => Some(format!("{} (truncated...)", &text[..end])),
        None => Some(text.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacting_removes_credentials_queries_and_fragments() {
        let url = Url::parse("https://user:secret@example.com/path?token=secret#top").unwrap();

        assert_eq!(redact(&url), "https://example.com/path");
        assert_eq!(
            redact("https://example.com/users/@taylor"),
            "https://example.com/users/@taylor"
        );
        assert_eq!(redact("/users?token=secret"), "/users");
    }

    #[test]
    fn full_urls_keep_query_names_and_redact_their_values() {
        let url = Url::parse("https://user:secret@example.com/search?q=taylor&flag&page=2#top").unwrap();

        assert_eq!(
            full_url(&url),
            "https://example.com/search?q=REDACTED&flag&page=REDACTED"
        );
        assert_eq!(
            full_url(&Url::parse("https://example.com/orders").unwrap()),
            "https://example.com/orders"
        );
    }

    #[test]
    fn origin_redaction_keeps_only_scheme_and_host() {
        let webhook = Url::parse("https://user:pass@hooks.slack.com/services/T0/B0/SECRET?a=1#frag").unwrap();
        let custom_port = Url::parse("https://hooks.slack.com:8443/services/T0/B0/SECRET").unwrap();

        assert_eq!(display_url(&webhook, true), "https://hooks.slack.com");
        assert_eq!(span_url(&webhook, true), "https://hooks.slack.com");
        assert_eq!(display_url(&custom_port, true), "https://hooks.slack.com:8443");
        assert_eq!(
            redact_raw("ftp://hooks.slack.com/services/SECRET", true),
            "ftp://hooks.slack.com"
        );
        assert_eq!(redact_raw("hooks.slack.com/services/SECRET", true), "[redacted]");
        assert_eq!(redact_raw("data:text/plain,SECRET", true), "[redacted]");
    }

    #[test]
    fn summaries_truncate_long_bodies_on_character_boundaries() {
        assert_eq!(summarize(b"  \n"), None);
        assert_eq!(summarize(b" short "), Some("short".to_owned()));

        let long = "é".repeat(SUMMARY_LENGTH + 1);
        let summary = summarize(long.as_bytes()).unwrap();
        assert_eq!(summary, format!("{} (truncated...)", "é".repeat(SUMMARY_LENGTH)));
    }
}

use std::fmt;
use std::future::{Future, IntoFuture};
use std::panic::Location;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, Method};
use jiff::ZonedDateTimeArithmetic;
use serde::Serialize;
use serde_json::Value;
use url::Url;

use super::body::{FilePart, Payload, encode};
use super::error::redact_raw;
use super::retry::{Backoff, Retry, RetryWhen};
use super::service::{ConfigureTransport, open};
use super::template;
use super::{Attachment, Client, Error, InvalidRequest, Response, StreamedResponse};
use crate::clock::exact_duration;

/// An outgoing request that is still being configured.
///
/// Await the request, or call [`send`](Self::send), to send it. You may set its options in any
/// order. A pending request without a URL is a template: call a verb on it, such as
/// [`get`](Self::get), to start each request from the same options.
///
/// Invalid options, such as a header name with a space, don't panic. Instead, sending the
/// request returns [`Error::Invalid`].
///
/// The request's `Debug` output leaves out values that may hold secrets. It omits the
/// `Authorization`, `Proxy-Authorization`, and `Cookie` headers, the credentials and query
/// strings of its URLs, and the values of its query and URL parameters.
#[derive(Clone, Default)]
#[must_use = "a pending request does nothing unless it's awaited"]
pub struct PendingRequest {
    pub(super) client: Option<Arc<Client>>,
    pub(super) configure_transport: Vec<ConfigureTransport>,
    pub(super) method: Method,
    pub(super) base_url: Option<String>,
    pub(super) url: Option<String>,
    pub(super) query: Vec<String>,
    pub(super) url_parameters: Option<Vec<(String, String)>>,
    pub(super) headers: HeaderMap,
    pub(super) payload: Payload,
    pub(super) attachments: Vec<FilePart>,
    pub(super) timeout: Option<Duration>,
    pub(super) total_timeout: Duration,
    pub(super) retry: Option<Retry>,
    pub(super) retry_when: Option<RetryWhen>,
    pub(super) ensure_successful: bool,
    pub(super) redact_url: bool,
    pub(super) invalid: Option<InvalidRequest>,
}

impl PendingRequest {
    /// A `GET` request without a URL, to configure as a template.
    pub fn new() -> Self {
        Self::default()
    }

    /// The request's method, for inspecting it in a [`Client::before_sending`] hook.
    pub fn method(&self) -> &Method {
        &self.method
    }

    /// The resolved URL, with the base URL, placeholders, and query parameters applied.
    ///
    /// # Errors
    ///
    /// Fails when the request has no URL, when the URL isn't an absolute `http` or `https` URL,
    /// or when its placeholders can't be filled.
    ///
    /// ```
    /// use laravel::http::client;
    ///
    /// let request = client::base_url("https://example.com/v1")
    ///     .get("/users")
    ///     .query([("page", 2)]);
    ///
    /// assert_eq!(request.url()?.as_str(), "https://example.com/v1/users?page=2");
    /// # Ok::<(), laravel::http::client::Error>(())
    /// ```
    pub fn url(&self) -> Result<Url, Error> {
        let Some(url) = &self.url else {
            return Err(Error::Invalid(InvalidRequest::new(
                "the HTTP request has no URL: start it with a verb, such as `get(url)`",
            )));
        };
        let joined = match &self.base_url {
            Some(base_url) if !url.starts_with("http://") && !url.starts_with("https://") => {
                format!("{}/{}", base_url.trim_end_matches('/'), url.trim_start_matches('/'))
            }
            _ => url.to_owned(),
        };
        let expanded = template::expand(&joined, self.url_parameters.as_deref())
            .map_err(|message| Error::Invalid(InvalidRequest::new(message)))?;
        let invalid = |problem: &str| {
            InvalidRequest::new(format!(
                "the HTTP request's URL `{}` {problem}",
                redact_raw(&expanded, self.redact_url)
            ))
        };
        let mut url = match Url::parse(&expanded) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(url),
            Err(url::ParseError::RelativeUrlWithoutBase) if self.base_url.is_none() => {
                Err(invalid("isn't absolute, and the request has no base URL"))
            }
            // A URL such as `localhost:8000` parses with `localhost` as its scheme...
            Ok(_) | Err(url::ParseError::RelativeUrlWithoutBase) => {
                Err(invalid("must start with `http://` or `https://`"))
            }
            Err(error) => Err(invalid("isn't valid").with_source(error)),
        }
        .map_err(Error::Invalid)?;
        if !self.query.is_empty() {
            let query: Vec<&str> = url
                .query()
                .filter(|existing| !existing.is_empty())
                .into_iter()
                .chain(self.query.iter().map(String::as_str))
                .collect();
            url.set_query(Some(&query.join("&")));
        }

        Ok(url)
    }

    /// A configured header's value, if the header is set and its value is text.
    ///
    /// The client's default headers and the headers that the body generates are added when the
    /// request is sent, so this method doesn't see them.
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// The configured headers, without the client's default headers or the headers that the body
    /// generates.
    pub fn header_map(&self) -> &HeaderMap {
        &self.headers
    }

    /// The buffered body, for inspecting or signing a JSON, raw, or URL-encoded form body.
    ///
    /// Returns empty bytes when the request has no body. Returns `None` for a file or multipart
    /// body, because those are streamed when the request is sent rather than buffered.
    ///
    /// ```
    /// use laravel::http::{Method, client};
    ///
    /// let request = client::post("https://example.com/users")
    ///     .header("x-version", "v2")
    ///     .form([("name", "Taylor Otwell")]);
    ///
    /// assert_eq!(request.method(), Method::POST);
    /// assert_eq!(request.header_value("x-version"), Some("v2"));
    /// assert_eq!(request.header_map()["x-version"], "v2");
    /// assert_eq!(request.body_bytes().unwrap(), "name=Taylor+Otwell");
    /// ```
    pub fn body_bytes(&self) -> Option<Bytes> {
        if !self.attachments.is_empty() {
            return None;
        }

        match &self.payload {
            Payload::Empty => Some(Bytes::new()),
            Payload::Bytes(body) => Some(body.clone()),
            Payload::Form(fields) => Some(encode(fields).into()),
            Payload::File(_) => None,
        }
    }

    /// Start a `GET` request to `url` with this request's options.
    pub fn get(&self, url: impl Into<String>) -> Self {
        self.request(Method::GET, url)
    }

    /// Start a `HEAD` request to `url` with this request's options.
    pub fn head(&self, url: impl Into<String>) -> Self {
        self.request(Method::HEAD, url)
    }

    /// Start a `POST` request to `url` with this request's options.
    pub fn post(&self, url: impl Into<String>) -> Self {
        self.request(Method::POST, url)
    }

    /// Start a `PUT` request to `url` with this request's options.
    pub fn put(&self, url: impl Into<String>) -> Self {
        self.request(Method::PUT, url)
    }

    /// Start a `PATCH` request to `url` with this request's options.
    pub fn patch(&self, url: impl Into<String>) -> Self {
        self.request(Method::PATCH, url)
    }

    /// Start a `DELETE` request to `url` with this request's options.
    pub fn delete(&self, url: impl Into<String>) -> Self {
        self.request(Method::DELETE, url)
    }

    /// Start a request with any method to `url` with this request's options.
    ///
    /// The request uses a URL that starts with `http://` or `https://` as it is. Any other URL is
    /// relative to the [base URL](Self::base_url).
    pub fn request(&self, method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: Some(url.into()),
            ..self.clone()
        }
    }

    /// Resolve relative URLs against `url`.
    ///
    /// For example, with a base URL of `https://api.example.com/v1`, a request to `/users` goes to
    /// `https://api.example.com/v1/users`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Add a header, replacing any with the same name.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::http::client::get("https://example.com")
    ///     .header("x-tenant", "acme")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        let value = value.as_ref();
        match (HeaderName::try_from(name), HeaderValue::try_from(value)) {
            (Ok(name), Ok(mut value)) => {
                value.set_sensitive(matches!(
                    name,
                    header::AUTHORIZATION | header::PROXY_AUTHORIZATION | header::COOKIE
                ));
                self.headers.insert(name, value);
            }
            (Err(_), _) => self.invalidate(InvalidRequest::new(format!("`{name}` isn't a valid header name"))),
            (_, Err(_)) => self.invalidate(InvalidRequest::new(format!("the `{name}` header's value isn't valid"))),
        }
        self
    }

    /// Add several headers, replacing any with the same names.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::http::client::get("https://example.com")
    ///     .headers([("x-tenant", "acme"), ("x-request-id", "4f2a9c")])
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn headers<K, V>(self, headers: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        headers
            .into_iter()
            .fold(self, |request, (name, value)| request.header(name.as_ref(), value))
    }

    /// Ask for a response of this content type, by setting the `Accept` header.
    pub fn accept(self, content_type: impl AsRef<str>) -> Self {
        self.header(header::ACCEPT.as_str(), content_type)
    }

    /// Ask for a JSON response, by setting the `Accept` header to `application/json`.
    pub fn accept_json(self) -> Self {
        self.accept("application/json")
    }

    /// Authenticate with a bearer token, which the request sends in the `Authorization` header.
    pub fn token(self, token: impl AsRef<str>) -> Self {
        self.header(header::AUTHORIZATION.as_str(), format!("Bearer {}", token.as_ref()))
    }

    /// Authenticate with HTTP basic authentication.
    pub fn basic_auth(self, username: impl AsRef<str>, password: impl AsRef<str>) -> Self {
        let credentials = format!("{}:{}", username.as_ref(), password.as_ref());
        let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);

        self.header(header::AUTHORIZATION.as_str(), format!("Basic {encoded}"))
    }

    /// Send this `User-Agent` header instead of the [client's](Client::user_agent).
    pub fn user_agent(self, user_agent: impl AsRef<str>) -> Self {
        self.header(header::USER_AGENT.as_str(), user_agent)
    }

    /// Add query parameters after any that the URL already has.
    ///
    /// Pass pairs, a struct, or a map whose values are text, numbers, or booleans. The request
    /// leaves out `None` values. Each call adds to the earlier parameters, so you may pass pairs
    /// with different value types in separate calls. A list or an object nested inside a value
    /// fails the request with an [`Error::Invalid`] that names the key.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// #[derive(serde::Serialize)]
    /// struct Search {
    ///     q: String,
    ///     page: u32,
    ///     sort: Option<String>,
    /// }
    ///
    /// laravel::http::client::get("https://example.com/users")
    ///     .query([("name", "Taylor"), ("role", "admin")])
    ///     .query([("page", 2)])
    ///     .await?;
    ///
    /// laravel::http::client::get("https://example.com/search")
    ///     .query(Search { q: "rust".into(), page: 2, sort: None })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn query(mut self, query: impl Serialize) -> Self {
        match text_pairs(query) {
            Ok(pairs) if pairs.is_empty() => {}
            Ok(pairs) => self.query.push(encode(&pairs)),
            Err(error) => self.invalidate(InvalidRequest::new(format!("the query can't be encoded: {error}"))),
        }
        self
    }

    /// Fill the URL's `{name}` placeholders from pairs, a struct, or a map, as
    /// [`query`](Self::query) accepts.
    ///
    /// The request encodes each value as one path segment, so a value such as `../admin` can't
    /// change the path. A `{+name}` placeholder inserts its value as it is, such as a whole base
    /// URL. A placeholder without a value fails the request with [`Error::Invalid`], and so does a
    /// segment value that's empty, `.`, or `..`.
    ///
    /// ```no_run
    /// # async fn example(owner: &str, repo: &str) -> laravel::Result<()> {
    /// laravel::http::client::get("https://api.github.com/repos/{owner}/{repo}")
    ///     .url_parameters([("owner", owner), ("repo", repo)])
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn url_parameters(mut self, parameters: impl Serialize) -> Self {
        match text_pairs(parameters) {
            Ok(pairs) => self.url_parameters.get_or_insert_default().extend(pairs),
            Err(error) => self.invalidate(InvalidRequest::new(format!(
                "the URL parameters can't be encoded: {error}"
            ))),
        }
        self
    }

    /// Send a JSON body, with a `Content-Type` of `application/json`.
    ///
    /// A value that can't be serialized as JSON fails the request with [`Error::Invalid`].
    pub fn json(mut self, body: impl Serialize) -> Self {
        match serde_json::to_vec(&body) {
            Ok(json) => self.body(json, "application/json"),
            Err(error) => {
                self.invalidate(InvalidRequest::new("the JSON body can't be serialized").with_source(error));
                self
            }
        }
    }

    /// Send a form body, with a `Content-Type` of `application/x-www-form-urlencoded`.
    ///
    /// Pass pairs, a struct, or a map, as [`query`](Self::query) accepts. When the request has
    /// [attachments](Self::attach), it sends the fields in a multipart form alongside the files.
    pub fn form(mut self, body: impl Serialize) -> Self {
        match text_pairs(body) {
            Ok(fields) => self.payload = Payload::Form(fields),
            Err(error) => self.invalidate(InvalidRequest::new(format!("the form body can't be encoded: {error}"))),
        }
        self
    }

    /// Send a raw body of the given content type.
    ///
    /// ```no_run
    /// # async fn example(photo: Vec<u8>) -> laravel::Result<()> {
    /// laravel::http::client::put("https://example.com/photo")
    ///     .body(photo, "image/jpeg")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn body(mut self, body: impl Into<Bytes>, content_type: impl AsRef<str>) -> Self {
        self.payload = Payload::Bytes(body.into());
        self.header(header::CONTENT_TYPE.as_str(), content_type)
    }

    /// Send a file's contents as the raw body.
    ///
    /// The request streams the file from disk as it's sent, rather than reading it into memory
    /// first. A relative path resolves against the application's base path.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::http::client::put("https://example.com/backups/latest")
    ///     .body_file("storage/app/backup.zip", "application/zip")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn body_file(mut self, path: impl AsRef<Path>, content_type: impl AsRef<str>) -> Self {
        self.payload = Payload::File(path.as_ref().to_owned());
        self.header(header::CONTENT_TYPE.as_str(), content_type)
    }

    /// Attach a file under a form field, and send the request as a multipart form.
    ///
    /// The request sends any [`form`](Self::form) fields alongside the files. Pass an
    /// [`Attachment`], or a file that the application received. To attach several files, call
    /// this method once for each file. You may use the same field name more than once to send
    /// several files under it.
    ///
    /// ```no_run
    /// use laravel::http::client::{self, Attachment};
    ///
    /// # async fn example(png: Vec<u8>) -> laravel::Result<()> {
    /// client::post("https://example.com/photos")
    ///     .attach("photo", Attachment::from_data(png, "taylor.png"))
    ///     .attach("report", Attachment::from_path("storage/app/reports/q3.pdf"))
    ///     .form([("caption", "At Laracon")])
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn attach(mut self, name: &str, attachment: impl Into<Attachment>) -> Self {
        self.attachments.push(FilePart {
            name: name.to_owned(),
            attachment: attachment.into(),
        });
        self
    }

    /// Wait this long for the whole response, including its body, such as `3.seconds()`.
    ///
    /// This timeout replaces the [client's](Client::timeout), which is 30 seconds by default. Zero
    /// means no limit.
    ///
    /// ```no_run
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// laravel::http::client::get("https://example.com").timeout(3.seconds()).await?;
    /// # Ok(()) }
    /// ```
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(exact_duration(timeout));
        self
    }

    /// Wait at most this long for the request and all its [retries](Self::retry), including the
    /// waits between them, such as `5.seconds()`.
    ///
    /// Each attempt waits for the shorter of its [`timeout`](Self::timeout) and the time left. The
    /// request stops retrying when the next wait wouldn't end in time. Zero, the default, means
    /// no limit.
    ///
    /// ```no_run
    /// use laravel::http::client::{self, Backoff};
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// client::get("https://example.com")
    ///     .timeout(2.seconds())
    ///     .retry(5, Backoff::exponential(200.milliseconds()))
    ///     .total_timeout(5.seconds())
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn total_timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.total_timeout = exact_duration(timeout);
        self
    }

    /// Configure a transport for this request only.
    ///
    /// The callback runs after the client's own
    /// [`configure_transport`](Client::configure_transport) callbacks, and it doesn't change the
    /// client or the request's other options. Retries reuse the same transport, but each separate
    /// request builds its own. A request that a fake answers on every attempt doesn't build a
    /// transport.
    ///
    /// ```no_run
    /// use laravel::http::client;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// use client::reqwest::redirect::Policy;
    ///
    /// let response = client::get("https://example.com")
    ///     .token("secret")
    ///     .configure_transport(|transport| transport.redirect(Policy::none()))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn configure_transport(
        mut self,
        configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> Self {
        self.configure_transport.push(Arc::new(configure));
        self
    }

    /// Make up to `times` attempts, waiting `backoff` between them, while the request fails to
    /// connect or gets a status outside `2xx`.
    ///
    /// When every attempt fails, sending returns the last attempt's [`Error`], as though the
    /// request called [`ensure_successful`](Self::ensure_successful). A `times` of zero makes one
    /// attempt. The request never retries when it's invalid, or when a fake
    /// [prevents stray requests](super::HttpFake::prevent_stray_requests) and no pattern matches.
    ///
    /// A `429` or `503` response may send a `Retry-After` header, in seconds or as an HTTP date.
    /// The header sets the shortest wait before the next attempt. If the header asks for longer
    /// than the request's [`timeout`](Self::timeout), or for longer than the backoff when the
    /// request has no timeout, sending returns that response's error without waiting. With a
    /// [`total_timeout`](Self::total_timeout), the request instead stops retrying when the next
    /// wait wouldn't end before the total timeout.
    ///
    /// ```no_run
    /// use laravel::http::client::{self, Backoff};
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// client::get("https://example.com").retry(3, 100.milliseconds()).await?;
    /// client::get("https://example.com")
    ///     .retry(5, Backoff::exponential(100.milliseconds()))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn retry(mut self, times: u32, backoff: impl Into<Backoff>) -> Self {
        self.retry = Some(Retry {
            times,
            backoff: backoff.into(),
        });
        self.ensure_successful()
    }

    /// Retry only when the callback returns `true`.
    ///
    /// The callback receives the failed attempt's error and the attempt's number, starting at 1.
    ///
    /// ```no_run
    /// use laravel::http::client::{self, Error};
    /// use laravel::time::ToSpan;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// client::get("https://example.com")
    ///     .retry(3, 100.milliseconds())
    ///     .retry_when(|error, _attempt| matches!(error, Error::Connection(_)))
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn retry_when(mut self, when: impl Fn(&Error, u32) -> bool + Send + Sync + 'static) -> Self {
        self.retry_when = Some(Arc::new(when));
        self
    }

    /// Return an [`Error::Status`] for a response outside `2xx`, rather than the response.
    pub fn ensure_successful(mut self) -> Self {
        self.ensure_successful = true;
        self
    }

    /// Omit the URL's path, query string, and fragment from traces, debug logs, debug output,
    /// and error messages, keeping only its scheme and host (such as `https://hooks.slack.com`).
    ///
    /// Use this for URLs whose path carries a secret, such as Slack or Discord incoming webhooks.
    ///
    /// ```no_run
    /// # async fn example(webhook_url: &str) -> laravel::Result<()> {
    /// laravel::http::client::post(webhook_url)
    ///     .redact_url()
    ///     .json(serde_json::json!({ "content": "Deployed" }))
    ///     .ensure_successful()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn redact_url(mut self) -> Self {
        self.redact_url = true;
        self
    }

    /// Send the request and return its response.
    ///
    /// The request uses the [`Client`] that started it, or the application's client when a module
    /// helper started it. Awaiting the request does the same.
    ///
    /// # Errors
    ///
    /// Fails when the request is invalid or gets no response, after any retries. With
    /// [`ensure_successful`](Self::ensure_successful) or [`retry`](Self::retry), it also fails
    /// for a response outside `2xx`.
    ///
    /// # Panics
    ///
    /// Panics outside an application context. Also panics when a module helper started the
    /// request and the application's [`Client`] isn't registered as an instance.
    #[track_caller]
    pub fn send(self) -> impl Future<Output = Result<Response, Error>> + Send + 'static {
        let caller = Location::caller();

        crate::wasm::assert_send(async move { open(self, caller, false).await?.into_response().await })
    }

    /// Send the request, and return a [`StreamedResponse`] as soon as the response begins, so you
    /// can read its body as it arrives.
    ///
    /// Use this method for large downloads, and for APIs that send their answer in parts, such as
    /// server-sent events. Retries, [`ensure_successful`](Self::ensure_successful), and fakes
    /// work as they do for [`send`](Self::send). When the request doesn't enforce a successful
    /// status, the body stays unread for every status.
    ///
    /// For a status error, the request reads up to 8 KiB of the body to explain the failure. If
    /// that read fails or times out, the error keeps the status, the headers, and the part of
    /// the body read so far.
    ///
    /// # Errors
    ///
    /// Fails as [`send`](Self::send) does, before the body reaches the caller. A status error may
    /// hold only the start of the body rather than the whole body.
    ///
    /// # Panics
    ///
    /// Panics outside an application context. Also panics when a module helper started the
    /// request and the application's [`Client`] isn't registered as an instance.
    #[track_caller]
    pub fn stream(self) -> impl Future<Output = Result<StreamedResponse, Error>> + Send + 'static {
        crate::wasm::assert_send(open(self, Location::caller(), true))
    }

    fn invalidate(&mut self, error: InvalidRequest) {
        self.invalid.get_or_insert(error);
    }
}

fn text_pairs(value: impl Serialize) -> Result<Vec<(String, String)>, String> {
    let pairs: Vec<(Value, Value)> = match serde_json::to_value(value).map_err(|error| error.to_string())? {
        Value::Object(fields) => fields
            .into_iter()
            .map(|(key, value)| (Value::String(key), value))
            .collect(),
        Value::Array(items) => items.into_iter().map(pair).collect::<Result<_, _>>()?,
        _ => return Err("expected pairs, a struct or a map".to_owned()),
    };

    let mut texts = Vec::with_capacity(pairs.len());
    for (key, value) in pairs {
        let key = scalar(key).ok_or("every key must be text or a number")?;
        if value.is_null() {
            continue;
        }
        let Some(value) = scalar(value) else {
            return Err(format!("`{key}` holds a list or an object, which can't be encoded"));
        };
        texts.push((key, value));
    }

    Ok(texts)
}

fn pair(item: Value) -> Result<(Value, Value), String> {
    if let Value::Array(pair) = item
        && let Ok([key, value]) = <[Value; 2]>::try_from(pair)
    {
        return Ok((key, value));
    }

    Err("expected pairs, such as `[(\"page\", 2)]`".to_owned())
}

fn scalar(value: Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(boolean) => Some(boolean.to_string()),
        _ => None,
    }
}

impl IntoFuture for PendingRequest {
    type Output = Result<Response, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    #[track_caller]
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.send())
    }
}

impl fmt::Debug for PendingRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let query = self
            .query
            .iter()
            .flat_map(|pairs| pairs.split('&'))
            .map(|pair| pair.split_once('=').map_or(pair, |(name, _)| name))
            .collect::<Vec<_>>();
        let url_parameters = self
            .url_parameters
            .as_ref()
            .map(|parameters| parameters.iter().map(|(name, _)| name).collect::<Vec<_>>());

        f.debug_struct("PendingRequest")
            .field("method", &self.method)
            .field(
                "base_url",
                &self.base_url.as_deref().map(|url| redact_raw(url, self.redact_url)),
            )
            .field("url", &self.url.as_deref().map(|url| redact_raw(url, self.redact_url)))
            .field("query", &query)
            .field("url_parameters", &url_parameters)
            .field("headers", &self.headers)
            .field("payload", &self.payload)
            .field("attachments", &self.attachments.len())
            .field("timeout", &self.timeout)
            .field("total_timeout", &self.total_timeout)
            .field("retry", &self.retry)
            .field("ensure_successful", &self.ensure_successful)
            .field("redact_url", &self.redact_url)
            .finish_non_exhaustive()
    }
}

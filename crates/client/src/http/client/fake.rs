use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use http::header::{self, HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use serde::Serialize;

use super::{ConnectionError, Error, InvalidRequest, Request, Response};
use crate::context::{Context, Internals};
use crate::http::status::IntoStatusCode;
use crate::str::Str;
use crate::testing::fake_stack::{FakeGuard, FakeStack};

/// Answer this application's outgoing requests with fakes, and record them for assertions.
///
/// Every request gets an empty `200` unless a [`with`](HttpFake::with) pattern matches its URL.
/// A pattern may match anywhere in the URL, and `*` matches any text, so `github.com/*` matches
/// `https://api.github.com/user`. To fail unmatched requests instead, call
/// [`prevent_stray_requests`](HttpFake::prevent_stray_requests).
///
/// Keep the returned handle alive while the test exercises the application. Dropping the handle
/// removes this fake, and any fake that was active before it becomes active again. The
/// application's HTTP requests, console commands, and application scopes share the fake, but
/// separate applications never do. Faked requests run through the client's hooks and retries as
/// real requests do, without waiting between attempts. Each skipped wait still counts toward the
/// request's [`total_timeout`](super::PendingRequest::total_timeout).
///
/// # Panics
///
/// Panics outside a request, a command, or [`Application::scope`](crate::Application::scope).
///
/// ```
/// use laravel::{Application, config::Env, http::client};
/// use serde_json::{Value, json};
///
/// let app = Application::configure().replace_env(Env::default()).create();
/// laravel::testing::__run(app.scope(async || {
///     let http = client::fake().with("api.github.com/*", json!({ "login": "taylor" }));
///
///     let user: Value = client::get("https://api.github.com/users/taylor")
///         .await
///         .unwrap()
///         .json()
///         .unwrap();
///
///     assert_eq!(user["login"], "taylor");
///     http.assert_sent(|request| request.url() == "https://api.github.com/users/taylor");
/// }));
/// ```
#[track_caller]
pub fn fake() -> HttpFake {
    let context = Context::expect("laravel::http::client::fake()");

    HttpFake {
        recording: context.part::<crate::http::client::Fakes>().push(),
    }
}

/// Start a fake response for [`HttpFake::with`], as an empty `200`.
///
/// When a request is [streamed](super::PendingRequest::stream), the fake body arrives one line at
/// a time. A faked error status, sequence, or failed connection applies before the stream begins,
/// and the fake always delivers the whole body. To test a stream that stalls or breaks part way,
/// send the request to a local server instead.
///
/// ```
/// use laravel::http::client;
///
/// let response = client::response()
///     .status(201)
///     .header("x-request-id", "abc")
///     .json(serde_json::json!({ "id": 1 }));
/// ```
pub fn response() -> FakeResponse {
    FakeResponse::default()
}

/// Start a sequence of fake responses for [`HttpFake::with`], which gives one response, in
/// order, to each request that the pattern matches.
///
/// ```
/// use laravel::http::client;
/// use serde_json::json;
///
/// let responses = client::sequence()
///     .push(500)
///     .push(json!({ "id": 1 }))
///     .when_empty(404);
/// ```
pub fn sequence() -> Sequence {
    Sequence::default()
}

/// A fake that fails to connect, as an unreachable host would, for [`HttpFake::with`].
pub fn failed_connection() -> FakeHandler {
    FakeHandler(Kind::FailedConnection)
}

/// An active HTTP fake, with its patterns and the requests it answered.
///
/// The handle can't be cloned, because its lifetime decides when the fake is active.
#[must_use = "bind the HTTP fake to a name, as in `let http = client::fake();`, because dropping it restores real requests, and `let _ = ..` drops it straight away"]
pub struct HttpFake {
    recording: FakeGuard<Recording>,
}

impl HttpFake {
    /// Answer requests whose URL matches `pattern` with this fake.
    ///
    /// The fake may be a status number, a string body, a JSON value, a [`response`], a
    /// [`sequence`], a [`failed_connection`], or a closure that receives the [`Request`] and
    /// returns any of these. When several patterns match a URL, the first one answers.
    ///
    /// ```
    /// # use laravel::{Application, config::Env, http::client};
    /// use laravel::http::client::Request;
    /// use serde_json::json;
    /// # let app = Application::configure().replace_env(Env::default()).create();
    /// # laravel::testing::__run(app.scope(async || {
    ///
    /// let http = client::fake()
    ///     .with("github.com/*", json!({ "login": "taylor" }))
    ///     .with("stripe.com/*", client::sequence().push(500).push(200))
    ///     .with("example.com/*", client::failed_connection())
    ///     .with("api.example.com/*", |request: &Request| {
    ///         if request.has_header("authorization", "Bearer secret") { 200 } else { 401 }
    ///     })
    ///     .with("*", "Hello, world!");
    /// # }));
    /// ```
    pub fn with(self, pattern: &str, fake: impl Into<FakeHandler>) -> Self {
        let handler = (pattern.to_owned(), fake.into());
        self.recording.lock().handlers.push(handler);
        self
    }

    /// Fail requests that no pattern matches with [`Error::Invalid`], instead of giving them an
    /// empty `200`.
    pub fn prevent_stray_requests(self) -> Self {
        self.recording.lock().prevent_stray_requests = true;
        self
    }

    /// Let requests that no pattern matches reach the network when their URL matches one of
    /// these patterns, such as a local service's URL.
    pub fn allow_stray_requests<S: Into<String>>(self, patterns: impl IntoIterator<Item = S>) -> Self {
        let patterns: Vec<String> = patterns.into_iter().map(Into::into).collect();
        self.recording.lock().allowed.extend(patterns);
        self
    }

    /// The requests sent while this fake was active, in order, including requests that got no
    /// response.
    pub fn sent(&self) -> Vec<Request> {
        self.recording
            .lock()
            .sent
            .iter()
            .map(|(request, _)| request.clone())
            .collect()
    }

    /// The requests that got a response while this fake was active, with their responses.
    pub fn recorded(&self) -> Vec<(Request, Response)> {
        self.recording
            .lock()
            .sent
            .iter()
            .filter_map(|(request, response)| Some((request.clone(), response.clone()?)))
            .collect()
    }

    /// Assert that at least one request matching the predicate was sent.
    ///
    /// # Panics
    ///
    /// Panics when no matching request was sent. The message lists the requests that were sent.
    #[track_caller]
    pub fn assert_sent(&self, predicate: impl Fn(&Request) -> bool) -> &Self {
        let sent = self.sent();
        assert!(
            sent.iter().any(predicate),
            "expected a request matching the predicate to be sent; sent: {}",
            describe(&sent),
        );
        self
    }

    /// Assert that no request matching the predicate was sent.
    ///
    /// # Panics
    ///
    /// Panics when a matching request was sent. The message lists the requests that were sent.
    #[track_caller]
    pub fn assert_not_sent(&self, predicate: impl Fn(&Request) -> bool) -> &Self {
        let sent = self.sent();
        assert!(
            !sent.iter().any(predicate),
            "expected no request matching the predicate to be sent; sent: {}",
            describe(&sent),
        );
        self
    }

    /// Assert how many requests were sent, counting each retried attempt.
    ///
    /// # Panics
    ///
    /// Panics when the number of requests sent differs from `expected`.
    #[track_caller]
    pub fn assert_sent_count(&self, expected: usize) -> &Self {
        let sent = self.sent();
        assert_eq!(
            sent.len(),
            expected,
            "expected {expected} request(s) to be sent, but {} were: {}",
            sent.len(),
            describe(&sent),
        );
        self
    }

    /// Assert that no request was sent.
    ///
    /// # Panics
    ///
    /// Panics when any request was sent. The message lists the requests.
    #[track_caller]
    pub fn assert_nothing_sent(&self) -> &Self {
        let sent = self.sent();
        assert!(
            sent.is_empty(),
            "expected no requests to be sent; sent: {}",
            describe(&sent)
        );
        self
    }
}

impl fmt::Debug for HttpFake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpFake")
            .field("sent", &describe(&self.sent()))
            .finish_non_exhaustive()
    }
}

fn describe(requests: &[Request]) -> String {
    if requests.is_empty() {
        return "none".to_owned();
    }

    requests
        .iter()
        .map(|request| format!("{} {}", request.method(), request.url()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A fake response's status, headers, and body.
#[derive(Debug, Clone, Default)]
#[must_use = "a fake response does nothing unless it's given to a fake's `with`"]
pub struct FakeResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl FakeResponse {
    /// Respond with this status, as a number or a [`StatusCode`].
    ///
    /// # Panics
    ///
    /// Panics when the number isn't a status code.
    #[track_caller]
    pub fn status(mut self, status: impl IntoStatusCode) -> Self {
        self.status = status.into_status_code();
        self
    }

    /// Respond with a JSON body.
    ///
    /// # Panics
    ///
    /// Panics when the body can't be serialized as JSON.
    #[track_caller]
    pub fn json(self, body: impl Serialize) -> Self {
        let json = serde_json::to_vec(&body).expect("the fake JSON body should serialize");

        self.header(header::CONTENT_TYPE.as_str(), "application/json")
            .body(json)
    }

    /// Respond with a raw body.
    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }

    /// Respond with a header, replacing any with the same name.
    ///
    /// # Panics
    ///
    /// Panics when the name or value isn't a valid header.
    #[track_caller]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        let name = HeaderName::try_from(name).expect("a valid header name");
        let value = HeaderValue::try_from(value).expect("a valid header value");
        self.headers.insert(name, value);
        self
    }

    fn into_response(self, request: &Request, redact_url: bool) -> Response {
        Response::new(self.status, self.headers, self.body, request.url.clone(), redact_url)
    }
}

/// Fake responses given in order.
#[derive(Debug, Clone, Default)]
#[must_use = "a sequence does nothing unless it's given to a fake's `with`"]
pub struct Sequence {
    responses: VecDeque<FakeHandler>,
    when_empty: Option<FakeHandler>,
}

impl Sequence {
    /// Give this response next, after those already pushed.
    pub fn push(mut self, response: impl Into<FakeHandler>) -> Self {
        self.responses.push_back(response.into());
        self
    }

    /// Give this response once the sequence has given every pushed response, instead of failing
    /// the request.
    pub fn when_empty(mut self, response: impl Into<FakeHandler>) -> Self {
        self.when_empty = Some(response.into());
        self
    }
}

/// A fake for [`HttpFake::with`].
///
/// Status numbers, strings, JSON values, [`FakeResponse`]s, [`Sequence`]s, and closures that
/// receive the [`Request`] convert into it.
#[derive(Clone)]
pub struct FakeHandler(Kind);

type Respond = Arc<dyn Fn(&Request) -> FakeHandler + Send + Sync>;

#[derive(Clone)]
enum Kind {
    Response(FakeResponse),
    Sequence(Arc<Mutex<Sequence>>),
    FailedConnection,
    Callback(Respond),
}

impl FakeHandler {
    /// Answer the request. The framework calls it without holding any fake's lock, so callbacks
    /// may reenter.
    fn respond(self, request: &Request, redact_url: bool) -> Result<Response, Error> {
        match self.0 {
            Kind::Response(response) => Ok(response.into_response(request, redact_url)),
            Kind::FailedConnection => Err(Error::Connection(ConnectionError::faked(&request.url, redact_url))),
            Kind::Callback(respond) => respond(request).respond(request, redact_url),
            Kind::Sequence(sequence) => match next(&sequence) {
                Some(handler) => handler.respond(request, redact_url),
                None => Err(Error::Invalid(InvalidRequest::new(format!(
                    "the fake response sequence for {} {} has no responses left: add more, or one \
                     to give `when_empty`",
                    request.method(),
                    request.url()
                )))),
            },
        }
    }
}

impl fmt::Debug for FakeHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Kind::Response(response) => f.debug_tuple("FakeHandler").field(response).finish(),
            Kind::Sequence(_) => f.write_str("FakeHandler(Sequence)"),
            Kind::FailedConnection => f.write_str("FakeHandler(FailedConnection)"),
            Kind::Callback(_) => f.write_str("FakeHandler(Callback)"),
        }
    }
}

impl From<FakeResponse> for FakeHandler {
    fn from(response: FakeResponse) -> Self {
        Self(Kind::Response(response))
    }
}

impl From<Sequence> for FakeHandler {
    fn from(sequence: Sequence) -> Self {
        Self(Kind::Sequence(Arc::new(Mutex::new(sequence))))
    }
}

/// The sequence's next response, taken without holding its lock while it answers.
fn next(sequence: &Mutex<Sequence>) -> Option<FakeHandler> {
    let mut sequence = sequence.lock().unwrap_or_else(PoisonError::into_inner);

    sequence.responses.pop_front().or_else(|| sequence.when_empty.clone())
}

/// An empty response with this status.
impl From<u16> for FakeHandler {
    #[track_caller]
    fn from(status: u16) -> Self {
        response().status(status).into()
    }
}

/// An empty response with this status.
impl From<StatusCode> for FakeHandler {
    fn from(status: StatusCode) -> Self {
        response().status(status).into()
    }
}

/// A `200` with this body.
impl From<&str> for FakeHandler {
    fn from(body: &str) -> Self {
        response().body(body.to_owned()).into()
    }
}

/// A `200` with this body.
impl From<String> for FakeHandler {
    fn from(body: String) -> Self {
        response().body(body).into()
    }
}

/// A `200` with this JSON body.
impl From<serde_json::Value> for FakeHandler {
    fn from(body: serde_json::Value) -> Self {
        response().json(body).into()
    }
}

/// A closure that receives the request and returns a fake.
impl<F, R> From<F> for FakeHandler
where
    F: Fn(&Request) -> R + Send + Sync + 'static,
    R: Into<FakeHandler>,
{
    fn from(respond: F) -> Self {
        Self(Kind::Callback(Arc::new(move |request| respond(request).into())))
    }
}

pub type Fakes = FakeStack<Recording>;

#[derive(Default)]
pub struct Recording(Mutex<State>);

impl std::fmt::Debug for Recording {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Recording").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct State {
    handlers: Vec<(String, FakeHandler)>,
    prevent_stray_requests: bool,
    allowed: Vec<String>,
    sent: Vec<(Request, Option<Response>)>,
}

pub(crate) enum Answer {
    Faked(Result<Response, Error>),
    Allowed,
    Stray(Error),
}

impl Recording {
    pub(super) fn answer(&self, request: &Request, redact_url: bool) -> Answer {
        let (handler, allowed, prevent_stray_requests) = {
            let state = self.lock();
            let handler = state
                .handlers
                .iter()
                .find(|(pattern, _)| matches(pattern, request.url()))
                .map(|(_, handler)| handler.clone());
            let allowed = handler.is_none() && state.allowed.iter().any(|pattern| matches(pattern, request.url()));

            (handler, allowed, state.prevent_stray_requests)
        };

        match handler {
            Some(handler) => Answer::Faked(handler.respond(request, redact_url)),
            None if allowed => Answer::Allowed,
            None if prevent_stray_requests => Answer::Stray(Error::Invalid(InvalidRequest::stray(format!(
                "no fake matches the request {} {}, and stray requests are prevented: fake it with \
                 `with`, or allow it to reach the network with `allow_stray_requests`",
                request.method(),
                request.url()
            )))),
            None => Answer::Faked(Ok(response().into_response(request, redact_url))),
        }
    }

    pub(super) fn record(&self, request: Request, response: Option<Response>) {
        self.lock().sent.push((request, response));
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn matches(pattern: &str, url: &str) -> bool {
    let pattern = format!("*{}", pattern.trim_start_matches('*'));

    url.resembles(&pattern) || url.strip_suffix('/').is_some_and(|url| url.resembles(&pattern))
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn patterns_match_anywhere_in_the_url_with_wildcards() {
        assert!(matches("github.com/*", "https://api.github.com/users/taylor"));
        assert!(matches(
            "https://example.com/users/*/posts",
            "https://example.com/users/1/posts"
        ));
        assert!(matches("*", "https://example.com/"));
        assert!(matches("https://example.com", "https://example.com/"));
        assert!(matches("example.com/users?page=*", "https://example.com/users?page=2"));

        assert!(!matches("github.com/*", "https://gitlab.com/users"));
        assert!(!matches("https://example.com/users", "https://example.com/users/1"));
        assert!(!matches("https://example.com/a*c", "https://example.com/abd"));
    }
}

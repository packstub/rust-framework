use std::fmt;
use std::panic::Location;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use http::Method;
use http::header::{self, HeaderValue};
use jiff::ZonedDateTimeArithmetic;

use super::body::Outgoing;
use super::request::SentBody;
use super::sending::Prepared;
use super::stream::StreamedResponse;
use super::{Error, InvalidRequest, PendingRequest, Request, Response};
use crate::clock::exact_duration;
use crate::context::{Context, Internals};

type BeforeSending = Arc<dyn Fn(PendingRequest) -> PendingRequest + Send + Sync>;
type AfterResponse = Arc<dyn Fn(&Response) + Send + Sync>;
pub(super) type ConfigureTransport = Arc<dyn Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync>;

/// An HTTP client, which holds the defaults that outgoing requests start from, the hooks that see
/// each request, and the connections the requests share.
///
/// The module helpers, such as [`client::get`](super::get), use the application's client. You may
/// also construct a client and start requests with its [`get`](Self::get) and other methods. A
/// client you construct has its own settings and hooks, but it uses the current application's
/// fakes and file paths. Clones of a client share connections until their transport settings
/// change.
///
/// | Setting | Default |
/// | --- | --- |
/// | [`timeout`](Self::timeout) | 30 seconds |
/// | [`connect_timeout`](Self::connect_timeout) | 10 seconds |
/// | [`user_agent`](Self::user_agent) | `Laravel-Rust/` and the framework's version |
///
/// Laravel registers a client with these defaults. To change them, register your own client as an
/// instance. Because requests read an instance without building it first, requests also work
/// inside other services' factories:
///
/// ```
/// use laravel::Application;
/// use laravel::config::Env;
/// use laravel::http::client::Client;
/// use laravel::time::ToSpan;
///
/// let app = Application::configure()
///     .replace_env(Env::default())
///     .with_services(|app| {
///         app.instance(
///             Client::new()
///                 .timeout(10.seconds())
///                 .user_agent("Acme/1.0")
///                 .before_sending(|request| request.header("x-tenant", "acme"))
///                 .after_response(|response| tracing::debug!(status = %response.status())),
///         );
///     })
///     .create();
/// ```
#[derive(Clone)]
pub struct Client {
    timeout: Duration,
    connect_timeout: Duration,
    user_agent: Result<HeaderValue, InvalidRequest>,
    before_sending: Vec<BeforeSending>,
    pub(super) after_response: Vec<AfterResponse>,
    configure_transport: Vec<ConfigureTransport>,
    transport: Arc<OnceLock<Result<reqwest::Client, InvalidRequest>>>,
}

impl Client {
    /// A client with the default settings.
    pub fn new() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            user_agent: Ok(HeaderValue::from_static(concat!(
                "Laravel-Rust/",
                env!("CARGO_PKG_VERSION")
            ))),
            before_sending: Vec::new(),
            after_response: Vec::new(),
            configure_transport: Vec::new(),
            transport: Arc::new(OnceLock::new()),
        }
    }

    /// A client for a provider's API that follows no redirects, so credentials only reach the
    /// provider, and that the transport never retries, so a queued delivery's tries are the only ones.
    #[doc(hidden)]
    pub fn for_provider() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        return Self::new().configure_transport(|transport| {
            transport
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
        });
        // `fetch` in a Worker has no redirect policy or transport retries of its own to turn off.
        #[cfg(target_arch = "wasm32")]
        Self::new()
    }

    /// Start a `GET` request using this client's settings, hooks, and shared connections.
    ///
    /// The request still uses the current application's fakes and file paths.
    ///
    /// ```no_run
    /// use laravel::http::client::Client;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let client = Client::new().user_agent("Acme/1.0");
    /// let response = client.get("https://example.com/users").await?;
    /// # Ok(()) }
    /// ```
    pub fn get(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::GET, url)
    }

    /// Start a `HEAD` request using this client.
    pub fn head(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::HEAD, url)
    }

    /// Start a `POST` request using this client.
    pub fn post(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::POST, url)
    }

    /// Start a `PUT` request using this client.
    pub fn put(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::PUT, url)
    }

    /// Start a `PATCH` request using this client.
    pub fn patch(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::PATCH, url)
    }

    /// Start a `DELETE` request using this client.
    pub fn delete(&self, url: impl Into<String>) -> PendingRequest {
        self.request(Method::DELETE, url)
    }

    /// Start a request with any method using this client.
    ///
    /// The request holds a shared handle to the client, so it can outlive this value. Clones of a
    /// client share its connection pool, and changing the transport settings on one clone gives
    /// that clone a new pool.
    pub fn request(&self, method: Method, url: impl Into<String>) -> PendingRequest {
        PendingRequest {
            method,
            url: Some(url.into()),
            client: Some(Arc::new(self.clone())),
            ..PendingRequest::new()
        }
    }

    /// Start a reusable request template using this client and base URL.
    ///
    /// ```no_run
    /// use laravel::http::client::Client;
    ///
    /// # async fn example() -> laravel::Result<()> {
    /// let api = Client::new().base_url("https://api.example.com").token("secret");
    /// let response = api.get("/users").await?;
    /// # Ok(()) }
    /// ```
    pub fn base_url(&self, url: impl Into<String>) -> PendingRequest {
        PendingRequest {
            base_url: Some(url.into()),
            client: Some(Arc::new(self.clone())),
            ..PendingRequest::new()
        }
    }

    /// Wait this long for each response, including its body, such as `10.seconds()`.
    ///
    /// A request's own [`timeout`](PendingRequest::timeout) replaces this one. Zero means no
    /// limit.
    #[must_use]
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = exact_duration(timeout);
        self
    }

    /// Wait this long to connect to a server. Zero means no limit.
    #[must_use]
    pub fn connect_timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.connect_timeout = exact_duration(timeout);
        self.transport = Arc::new(OnceLock::new());
        self
    }

    /// Configure the underlying reqwest transport, such as its certificates, proxy, or redirect
    /// policy.
    ///
    /// The callbacks run in order when the client builds the transport, after it sets the connect
    /// timeout. Several first requests sent at once may run the callbacks at the same time, so
    /// keep them free of side effects. Request timeouts, hooks, retries, and fakes still apply.
    ///
    /// Set response deadlines with [`timeout`](Self::timeout) rather than on the transport. A
    /// timeout set on the transport also limits streamed responses, even when the client's
    /// timeout is zero.
    ///
    /// ```
    /// use laravel::http::client::{Client, reqwest};
    ///
    /// let client = Client::new()
    ///     .configure_transport(|transport| transport.redirect(reqwest::redirect::Policy::none()));
    /// ```
    #[must_use]
    pub fn configure_transport(
        mut self,
        configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> Self {
        self.configure_transport.push(Arc::new(configure));
        self.transport = Arc::new(OnceLock::new());
        self
    }

    /// Send this `User-Agent` header with requests that don't set their own.
    ///
    /// A value that isn't a valid header value fails each request the client sends with
    /// [`Error::Invalid`].
    #[must_use]
    pub fn user_agent(mut self, user_agent: &str) -> Self {
        self.user_agent = HeaderValue::try_from(user_agent)
            .map_err(|_| InvalidRequest::new("the client's user agent isn't a valid header value"));
        self
    }

    /// Change every request before it's sent, such as to add a header.
    ///
    /// The hooks run once for each request, in the order you added them, before the client adds
    /// its default headers and the body's headers. To limit a hook to one API or to sign the
    /// buffered body, inspect the request's [`url`](PendingRequest::url),
    /// [`method`](PendingRequest::method), [`header_value`](PendingRequest::header_value), or
    /// [`body_bytes`](PendingRequest::body_bytes). Later hooks can still change the request, so
    /// add a signing hook last.
    ///
    /// ```
    /// use laravel::http::client::Client;
    ///
    /// let client = Client::new().before_sending(|request| {
    ///     if request.url().is_ok_and(|url| url.host_str() == Some("api.example.com")) {
    ///         request.token("secret")
    ///     } else {
    ///         request
    ///     }
    /// });
    /// ```
    #[must_use]
    pub fn before_sending(mut self, hook: impl Fn(PendingRequest) -> PendingRequest + Send + Sync + 'static) -> Self {
        self.before_sending.push(Arc::new(hook));
        self
    }

    /// Run a hook on every response, such as to record metrics.
    ///
    /// The hook sees the response to each attempt, including retried and faked attempts. It sees
    /// a [streamed](PendingRequest::stream) response from the network as soon as the response
    /// begins, without its body. If the response's status fails the request, the hook sees the
    /// start of the body that the request read to explain the failure.
    #[must_use]
    pub fn after_response(mut self, hook: impl Fn(&Response) + Send + Sync + 'static) -> Self {
        self.after_response.push(Arc::new(hook));
        self
    }

    async fn open(
        &self,
        pending: PendingRequest,
        context: &Context,
        streaming: bool,
    ) -> Result<StreamedResponse, Error> {
        let pending = self.before_sending.iter().fold(pending, |pending, hook| hook(pending));
        let request = self.prepare(pending, &context.config().app.base_path, streaming)?;

        request.send(self, context.part::<crate::http::client::Fakes>()).await
    }

    fn prepare(&self, pending: PendingRequest, base_path: &Path, streaming: bool) -> Result<Prepared, Error> {
        let user_agent = match (&pending.invalid, &self.user_agent) {
            (Some(invalid), _) | (None, Err(invalid)) => {
                return Err(Error::Invalid(InvalidRequest {
                    message: format!("the HTTP request is invalid: {}", invalid.message),
                    ..invalid.clone()
                }));
            }
            (None, Ok(user_agent)) => user_agent,
        };
        let url = pending.url()?;
        let mut headers = pending.headers;
        headers.entry(header::USER_AGENT).or_insert_with(|| user_agent.clone());
        let body = Outgoing::prepare(&pending.payload, &pending.attachments, &mut headers, base_path)?;

        Ok(Prepared {
            head: Request {
                method: pending.method,
                url,
                headers,
                body: SentBody::Bytes(Bytes::new()),
            },
            body,
            timeout: pending.timeout.unwrap_or(self.timeout),
            total_timeout: pending.total_timeout,
            streaming,
            ensure_successful: pending.ensure_successful,
            retry: pending.retry,
            retry_when: pending.retry_when,
            configure_transport: pending.configure_transport,
            transport: OnceLock::new(),
        })
    }

    pub(super) fn transport<'a>(&'a self, request: &'a Prepared) -> Result<&'a reqwest::Client, &'a InvalidRequest> {
        let cache = if request.configure_transport.is_empty() {
            &*self.transport
        } else {
            &request.transport
        };
        if let Some(transport) = cache.get() {
            return transport.as_ref();
        }

        let mut builder = reqwest::Client::builder();
        #[cfg(not(target_arch = "wasm32"))]
        if !self.connect_timeout.is_zero() {
            builder = builder.connect_timeout(self.connect_timeout);
        }
        for configure in self.configure_transport.iter().chain(&request.configure_transport) {
            builder = configure(builder);
        }
        let transport = builder
            .build()
            .map_err(|error| InvalidRequest::new("the HTTP client couldn't be created").with_source(error));

        cache.get_or_init(|| transport).as_ref()
    }
}

pub(super) async fn open(
    mut pending: PendingRequest,
    caller: &'static Location<'static>,
    streaming: bool,
) -> Result<StreamedResponse, Error> {
    let context = Context::expect_for("laravel::http::client", caller);
    let Some(client) = pending.client.take().or_else(|| context.services().built::<Client>()) else {
        panic!(
            "`laravel::http::client` needs `laravel::http::client::Client` registered with `app.instance(..)` \
             (called at {caller})"
        )
    };

    client.open(pending, &context, streaming).await
}

impl Default for Client {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("timeout", &self.timeout)
            .field("connect_timeout", &self.connect_timeout)
            .field("user_agent", &self.user_agent)
            .field("before_sending", &self.before_sending.len())
            .field("after_response", &self.after_response.len())
            .finish_non_exhaustive()
    }
}

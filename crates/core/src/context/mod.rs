//! `laravel::context`, which the `laravel-rust` package documents.

mod body;
mod finish;
mod locals;
mod once;
mod values;

use std::any::Any;
use std::fmt;
use std::net::IpAddr;
use std::panic::Location;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};

use futures_util::future::BoxFuture;

#[doc(hidden)]
pub use self::body::{CutOff, InContext};
use self::finish::{Finish, RunWork};
pub use self::finish::{on_finish, on_finish_for};
use self::locals::Locals;
use self::once::Memos;
pub use self::once::{once, once_for};
#[doc(hidden)]
pub use self::values::Values;
pub use self::values::{add, add_hidden, all, forget, forget_hidden, get, get_hidden, has};
use crate::clock::Clock;
use crate::config::Config;
use crate::container::{BuildScope, Services};
use crate::crypt::{Encrypter, KeyError};
use crate::error::Result;
use crate::errors::report::{RecordReports, Reporter};
use crate::foundation::shutdown::{Background, Shutdown};
use crate::type_map::TypeMap;

tokio::task_local! {
    static CURRENT: Context;
}

/// The context of one unit of work: a request, a console command, a job, or
/// work run with [`Application::scope`](crate::Application::scope).
///
/// Helpers find the context of the task they run in, so you rarely touch a `Context` yourself.
/// To carry the context into a task spawned with `tokio::spawn`, get it with
/// [`Context::current`] and wrap the task's future with [`Context::scope`].
///
/// Clones share one context, including its memoized values and the values you [`add`].
#[derive(Clone)]
pub struct Context {
    state: Arc<State>,
    finish: Option<Arc<Finish>>,
    building: Option<BuildScope>,
    /// The language of the email or notification being built, which wins over the shared values.
    locale: Option<Arc<Mutex<String>>>,
    #[cfg(feature = "database")]
    transaction: Option<crate::db::callbacks::Scope>,
    #[cfg(feature = "database")]
    database_defaults: crate::db::defaults::Defaults,
}

static EMPTY_VALUES: LazyLock<Arc<Values>> = LazyLock::new(Arc::default);

struct State {
    app: Arc<App>,
    cold: OnceLock<Box<ColdState>>,
    request: Option<RequestState>,
    finish: Finish,
}

#[derive(Default)]
struct ColdState {
    memos: Memos,
    #[cfg(feature = "database")]
    database_routing: crate::db::routing::States,
    values: Mutex<Arc<Values>>,
    locals: Locals,
}

impl State {
    fn cold(&self) -> &ColdState {
        self.cold.get_or_init(Box::default)
    }
}

/// The application-wide half of the context, which every request and command of one application shares.
#[derive(Debug)]
pub struct App {
    pub config: Arc<Config>,
    pub encrypter: Result<Encrypter, KeyError>,
    pub services: Services,
    pub reporter: Arc<Reporter>,
    pub shutdown: Shutdown,
    pub clock: Clock,
    pub lottery_draws: crate::lottery::Draws,
    /// The kind of process that runs the application, once a server, worker, or command that runs
    /// ticks starts.
    pub host: OnceLock<crate::foundation::Host>,
    /// What the rest of the framework builds for the application, one value per type, such as its
    /// route table and its views. [`Context::part`] reads them.
    pub parts: TypeMap,
}

/// A request's scheme and host, formatted into `scheme://host` only when `origin()` is read.
#[derive(Debug)]
pub struct LazyOrigin {
    scheme: OriginScheme,
    host: OriginHost,
    formatted: OnceLock<String>,
}

#[derive(Debug)]
enum OriginScheme {
    Http,
    Https,
    Other(String),
}

#[derive(Debug)]
enum OriginHost {
    Header(http::HeaderValue),
    Uri(http::Uri),
    Static(&'static str),
    Owned(String),
}

impl LazyOrigin {
    fn from_parts(scheme: &str, host: OriginHost) -> Self {
        let scheme = if scheme.eq_ignore_ascii_case("https") {
            OriginScheme::Https
        } else if scheme.eq_ignore_ascii_case("http") {
            OriginScheme::Http
        } else {
            OriginScheme::Other(scheme.to_ascii_lowercase())
        };
        Self {
            scheme,
            host,
            formatted: OnceLock::new(),
        }
    }

    #[must_use]
    pub fn from_header_host(scheme: &str, host: http::HeaderValue) -> Self {
        Self::from_parts(scheme, OriginHost::Header(host))
    }

    #[must_use]
    pub fn from_uri_host(scheme: &str, uri: http::Uri) -> Self {
        Self::from_parts(scheme, OriginHost::Uri(uri))
    }

    #[must_use]
    pub fn from_static_host(scheme: &str, host: &'static str) -> Self {
        Self::from_parts(scheme, OriginHost::Static(host))
    }

    #[must_use]
    pub fn from_owned_host(scheme: &str, host: String) -> Self {
        Self::from_parts(scheme, OriginHost::Owned(host))
    }

    #[must_use]
    pub fn scheme_str(&self) -> &str {
        match &self.scheme {
            OriginScheme::Http => "http",
            OriginScheme::Https => "https",
            OriginScheme::Other(other) => other.as_str(),
        }
    }

    #[must_use]
    pub fn host_str(&self) -> &str {
        match &self.host {
            OriginHost::Header(value) => value.to_str().unwrap_or("localhost"),
            OriginHost::Uri(uri) => uri.authority().map_or("localhost", http::uri::Authority::as_str),
            OriginHost::Static(host) => host,
            OriginHost::Owned(host) => host.as_str(),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        self.formatted
            .get_or_init(|| format!("{}://{}", self.scheme_str(), self.host_str()))
    }

    #[must_use]
    pub fn into_string(mut self) -> String {
        self.formatted
            .take()
            .unwrap_or_else(|| format!("{}://{}", self.scheme_str(), self.host_str()))
    }
}

impl From<String> for LazyOrigin {
    fn from(origin: String) -> Self {
        Self {
            scheme: OriginScheme::Http,
            host: OriginHost::Static("localhost"),
            formatted: OnceLock::from(origin),
        }
    }
}

/// The matched route as logs and error reports describe it, built once per route when the
/// application starts.
#[derive(Debug)]
pub struct RouteDetails {
    /// The HTTP methods, as `route:list` shows them.
    pub methods: Vec<String>,
    /// The domain pattern, or `None` for a route on any host.
    pub domain: Option<String>,
    /// The URI pattern, such as `/users/{user}`.
    pub uri: String,
    /// The path of the route's handler, such as `app::http::handlers::users::show`, or a
    /// description of a route without one, such as `view about`.
    pub handler: String,
    /// Where the route was registered.
    pub location: &'static Location<'static>,
}

pub struct RequestState {
    id: Option<http::HeaderValue>,
    client_ip: Option<IpAddr>,
    method: http::Method,
    origin: LazyOrigin,
    /// The request's URI, cloned cheaply via its reference-counted bytes.
    uri: http::Uri,
    route: OnceLock<Arc<RouteDetails>>,
    current_route: OnceLock<Arc<dyn Any + Send + Sync>>,
    boundary_snapshot: OnceLock<Arc<http::request::Parts>>,
    boundary_snapshot_clean: AtomicBool,
    referer: Mutex<Option<String>>,
    broadcast_socket: Option<String>,
    cloud_request_id: Option<String>,
    /// Whether the request has the `X-Inertia` header.
    inertia_visit: bool,
    reports: Option<RecordReports>,
    cold: OnceLock<Box<ColdRequestState>>,
}

#[derive(Default)]
struct ColdRequestState {
    input: Mutex<Option<Arc<FormInput>>>,
    locals: Locals,
}

type FormMap = serde_json::Map<String, serde_json::Value>;

/// A request's form input, built only once something flashes it, alongside a lightweight lookup
/// for the submitted `_form` name so error rendering doesn't convert the whole body just to read
/// one field.
struct FormInput {
    submitted_form: Box<dyn Fn() -> Option<String> + Send + Sync>,
    make: Box<dyn Fn() -> FormMap + Send + Sync>,
}

impl std::fmt::Debug for RequestState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RequestState").finish_non_exhaustive()
    }
}

impl RequestState {
    /// The state of a request, once the kernel has trimmed its path's trailing slash.
    pub fn new<B>(request: &http::Request<B>, origin: impl Into<LazyOrigin>) -> Self {
        const X_SOCKET_ID: http::HeaderName = http::HeaderName::from_static("x-socket-id");
        const CLOUD_REQUEST_ID: http::HeaderName = http::HeaderName::from_static("cloud-request-id");
        const X_INERTIA: http::HeaderName = http::HeaderName::from_static("x-inertia");

        let headers = request.headers();

        Self {
            id: None,
            client_ip: None,
            method: request.method().clone(),
            origin: origin.into(),
            uri: request.uri().clone(),
            route: OnceLock::new(),
            current_route: OnceLock::new(),
            boundary_snapshot: OnceLock::new(),
            boundary_snapshot_clean: AtomicBool::new(false),
            referer: Mutex::new(
                headers
                    .get(http::header::REFERER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned),
            ),
            broadcast_socket: headers
                .get(X_SOCKET_ID)
                .map(|value| value.to_str().unwrap_or_default().to_owned()),
            cloud_request_id: headers
                .get(CLOUD_REQUEST_ID)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            inertia_visit: headers.contains_key(X_INERTIA),
            reports: request.extensions().get::<RecordReports>().cloned(),
            cold: OnceLock::new(),
        }
    }

    /// Attach the request's ID so loggers can include it without a tracing span.
    #[must_use]
    pub fn with_id(mut self, id: http::HeaderValue) -> Self {
        self.id = Some(id);
        self
    }

    /// Attach the client's address, as `Request::ip()` resolves it behind trusted proxies.
    #[must_use]
    pub fn with_client_ip(mut self, ip: IpAddr) -> Self {
        self.client_ip = (!ip.is_unspecified()).then_some(ip);
        self
    }

    /// The client's address, when the kernel knows it.
    pub fn client_ip(&self) -> Option<IpAddr> {
        self.client_ip
    }

    /// The request's ID, when the kernel generated or accepted one.
    pub fn id(&self) -> Option<&str> {
        self.id.as_ref().and_then(|value| value.to_str().ok())
    }

    /// Clones the request's ID `HeaderValue` without allocating.
    pub fn id_header(&self) -> Option<http::HeaderValue> {
        self.id.clone()
    }

    /// The request's HTTP method.
    pub fn method(&self) -> &http::Method {
        &self.method
    }

    /// The request's origin, such as `https://example.com`.
    pub fn origin(&self) -> &str {
        self.origin.as_str()
    }

    /// The request's host (with optional port), without formatting `scheme://host`.
    pub fn origin_host(&self) -> &str {
        if let Some(formatted) = self.origin.formatted.get() {
            return formatted.split_once("://").map_or(formatted.as_str(), |(_, rest)| rest);
        }
        self.origin.host_str()
    }

    /// The request's path, without its query or a trailing slash.
    pub fn path(&self) -> &str {
        self.uri.path()
    }

    /// The request's query, still percent-encoded and without its `?`.
    pub fn query(&self) -> &str {
        self.uri.query().unwrap_or_default()
    }

    /// The request's URL with its query, such as `https://example.com/users?page=2`.
    pub fn full_url(&self) -> String {
        let path_and_query = self.uri.path_and_query().map_or("/", |path| path.as_str());

        format!("{}{path_and_query}", self.origin())
    }

    /// The matched route, once routing matches one.
    pub fn route(&self) -> Option<&RouteDetails> {
        self.route.get().map(Arc::as_ref)
    }

    /// Record the matched route.
    pub fn set_route(&self, route: Arc<RouteDetails>) {
        let _ = self.route.set(route);
    }

    /// Record the matched route metadata (erased `CurrentRoute`) so routing doesn't need to
    /// allocate `request.extensions` on every request.
    pub fn set_current_route(&self, route: Arc<dyn Any + Send + Sync>) {
        let _ = self.current_route.set(route);
    }

    /// The matched route metadata recorded by routing.
    pub fn current_route(&self) -> Option<&Arc<dyn Any + Send + Sync>> {
        self.current_route.get()
    }

    /// Record the outer `ResponseBoundary`'s snapshot of the request parts, returning `true` when
    /// this call recorded the first snapshot.
    pub fn set_boundary_snapshot(&self, parts: Arc<http::request::Parts>) -> bool {
        self.boundary_snapshot.set(parts).is_ok()
    }

    /// The outer `ResponseBoundary`'s snapshot of the request parts, if recorded.
    pub fn boundary_snapshot(&self) -> Option<&Arc<http::request::Parts>> {
        self.boundary_snapshot.get()
    }

    /// Marks the outer `ResponseBoundary`'s snapshot as still identical to the current request's
    /// parts (all global middleware ran synchronously without mutating the request), so a leaf
    /// route's `ResponseBoundary` can skip cloning `http::request::Parts`.
    pub fn mark_boundary_snapshot_clean(&self) {
        self.boundary_snapshot_clean.store(true, Ordering::Relaxed);
    }

    /// Whether the outer `ResponseBoundary`'s snapshot is still identical to the current request's
    /// parts.
    pub fn is_boundary_snapshot_clean(&self) -> bool {
        self.boundary_snapshot_clean.load(Ordering::Relaxed) && self.boundary_snapshot.get().is_some()
    }

    pub fn referer(&self) -> Option<String> {
        self.referer.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Updates the request's `Referer` as middleware left it, so rewriting or removing the header
    /// changes where `Redirect::back()` leads.
    pub fn set_referer(&self, referer: Option<&str>) {
        let mut current = self.referer.lock().unwrap_or_else(PoisonError::into_inner);
        if current.as_deref() != referer {
            *current = referer.map(str::to_owned);
        }
    }

    /// The `X-Socket-ID` header, which names the browser's broadcast connection.
    pub fn broadcast_socket(&self) -> Option<&str> {
        self.broadcast_socket.as_deref()
    }

    /// The `Cloud-Request-ID` header, which Laravel Cloud's load balancer sets on each request.
    pub fn cloud_request_id(&self) -> Option<&str> {
        self.cloud_request_id.as_deref()
    }

    /// Whether the request is an Inertia visit, which fetches responses in the background.
    pub const fn is_inertia_visit(&self) -> bool {
        self.inertia_visit
    }

    /// The input the request's form was validated from, which a failed validation flashes.
    pub fn form_input(&self) -> Option<FormMap> {
        let input = self.form_providers()?;
        Some((input.make)())
    }

    /// The request's submitted `_form` field, read without converting the whole body to JSON.
    pub fn submitted_form(&self) -> Option<String> {
        let input = self.form_providers()?;
        (input.submitted_form)()
    }

    fn form_providers(&self) -> Option<Arc<FormInput>> {
        self.cold
            .get()?
            .input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Register lazy providers for the request's submitted `_form` name and flashable form input.
    pub fn set_form_input(
        &self,
        submitted_form: impl Fn() -> Option<String> + Send + Sync + 'static,
        input: impl Fn() -> FormMap + Send + Sync + 'static,
    ) {
        let input = FormInput {
            submitted_form: Box::new(submitted_form),
            make: Box::new(input),
        };
        let previous = self
            .cold
            .get_or_init(Box::default)
            .input
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(Arc::new(input));
        drop(previous);
    }

    /// The request's own `T`, created the first time it's asked for. The session keeps the
    /// request's session here, for example.
    pub fn local<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        self.cold.get_or_init(Box::default).locals.get()
    }
}

impl Context {
    fn from_parts(app: Arc<App>, request: Option<RequestState>, finish: Finish) -> Self {
        Self {
            state: Arc::new(State {
                app,
                cold: OnceLock::new(),
                request,
                finish,
            }),
            finish: None,
            building: None,
            locale: None,
            #[cfg(feature = "database")]
            transaction: None,
            #[cfg(feature = "database")]
            database_defaults: crate::db::defaults::Defaults::default(),
        }
    }

    /// The context a factory runs in. A transient belongs to the one resolution that builds it, so
    /// it runs in the resolving context, such as a request. A singleton outlives that context, so
    /// it runs in one of its own.
    pub(crate) fn building(app: Arc<App>, scope: BuildScope) -> Self {
        let resolving = scope
            .is_transient()
            .then(Self::current)
            .flatten()
            .filter(|context| Arc::ptr_eq(&context.state.app, &app));

        Self {
            building: Some(scope),
            ..resolving.unwrap_or_else(|| Self::unowned(app))
        }
    }

    /// The values that every clone of this context shares.
    fn shared_values(&self) -> Arc<Values> {
        match self.state.cold.get() {
            Some(cold) => Arc::clone(&cold.values.lock().unwrap_or_else(PoisonError::into_inner)),
            None => Arc::clone(&EMPTY_VALUES),
        }
    }

    fn finish_slot(&self) -> &Finish {
        self.finish.as_deref().unwrap_or(&self.state.finish)
    }

    pub(crate) fn build_scope(&self) -> Option<&BuildScope> {
        self.building.as_ref().filter(|scope| scope.active())
    }

    pub(crate) fn without_factory(mut self) -> Self {
        self.building = None;
        self
    }

    pub(crate) fn reporter(&self) -> &Reporter {
        &self.state.app.reporter
    }

    /// Returns the context of the current task, or `None` outside the application, such as in a
    /// task spawned with `tokio::spawn`.
    pub fn current() -> Option<Self> {
        let context = CURRENT.try_with(Self::clone).ok();
        #[cfg(feature = "database")]
        let context = context.map(|mut context| {
            context.transaction = crate::db::callbacks::captured();
            context.database_defaults = crate::db::defaults::current();
            context
        });
        context
    }

    #[cold]
    #[track_caller]
    fn missing(helper: &str, caller: Option<&Location>) -> ! {
        let called_at = caller
            .map(|caller| format!(" (called at {caller})"))
            .unwrap_or_default();

        panic!(
            "`{helper}` can only be used inside the application: while it handles a request or runs a command, \
             in `Application::scope`, or in a task spawned with `laravel::task::spawn`{called_at}"
        )
    }

    /// Returns a future that runs `future` in this context, so helpers work inside it.
    ///
    /// [`laravel::task::spawn`](crate::task::spawn) does this for you and also carries the
    /// tracing span. To use `tokio::spawn` directly, wrap the task's future. The task shares the
    /// context, so [`once`](crate::once()) still computes each value once. `scope` doesn't carry
    /// the tracing span, so instrument the future yourself:
    ///
    /// ```no_run
    /// use laravel::context::Context;
    /// use tracing::Instrument;
    ///
    /// # async fn example() {
    /// let context = Context::current().expect("handling a request");
    ///
    /// let task = context.scope(async {
    ///     let url = laravel::url::to("/users");
    ///     // ...
    /// });
    ///
    /// tokio::spawn(task.instrument(tracing::Span::current()));
    /// # }
    /// ```
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        let future = Box::pin(future);
        #[cfg(feature = "database")]
        return crate::db::defaults::scope(
            self.database_defaults.clone(),
            crate::db::callbacks::restore(self.transaction.clone(), CURRENT.scope(self, future)),
        );
        #[cfg(not(feature = "database"))]
        CURRENT.scope(self, future)
    }

    /// Returns whether this context belongs to an HTTP request, rather than to a command, a job, or
    /// [`Application::scope`](crate::Application::scope).
    #[must_use]
    pub fn is_request(&self) -> bool {
        self.state.request.is_some()
    }

    pub(crate) fn app(&self) -> &Arc<App> {
        &self.state.app
    }

    pub(crate) fn clock(&self) -> &Clock {
        &self.state.app.clock
    }

    pub(crate) fn lottery_draws(&self) -> &crate::lottery::Draws {
        &self.state.app.lottery_draws
    }

    pub(crate) fn memos(&self) -> &Memos {
        &self.state.cold().memos
    }
}

/// What Laravel's own crates read from a [`Context`] and do with one.
///
/// The `laravel` crate doesn't export this trait, so an application can't call these methods. It
/// reaches the same things through helpers, such as `laravel::config()` and `laravel::resolve`.
pub trait Internals: Sized {
    /// A context of the application `app`, for the request `request` or outside any request.
    fn new(app: Arc<App>, request: Option<RequestState>) -> Self;

    /// A context that owns no unit of work, such as application boot or a singleton factory.
    /// Registering `on_finish` callbacks in it panics instead of silently dropping them.
    fn unowned(app: Arc<App>) -> Self;

    /// This context with a finish queue of its own, for detached work (such as `task::background`
    /// or a streamed response producer) that shares the parent's request metadata and values but
    /// finishes independently.
    #[must_use]
    fn with_own_finish(self) -> Self;

    /// Owns a unit of work. Unlike `Context::scope`, which can also wrap a child task,
    /// only the owner runs the context's `on_finish` callbacks and closes the finish queue.
    fn run_work<F: Future>(self, future: F) -> impl Future<Output = F::Output>;

    /// Marks the finish queue closed when empty, or returns a future that drains registered
    /// callbacks and closes the queue. The HTTP fast path only boxes when a callback was registered.
    fn finish(&self) -> Option<BoxFuture<'static, ()>>;

    /// Closes the finish queue and drops any unrun callbacks, such as on shutdown cut-off.
    fn close_finish(&self);

    /// This context in the language `locale`, for work such as building one user's email. It shares
    /// everything else with the original, whose language doesn't change. Without a `locale`, it
    /// keeps this context's language.
    #[must_use]
    fn with_locale(self, locale: Option<String>) -> Self;

    /// The language chosen with [`with_locale`](Self::with_locale) or `lang::set_locale`, if any.
    fn locale(&self) -> Option<String>;

    /// Changes the language, but only for the work that [`with_locale`](Self::with_locale) covers
    /// when it's called inside some.
    fn set_locale(&self, locale: String);

    /// A new context for the same application, in this context's database transaction, so a job
    /// run now with `dispatch_sync` sees its caller's rows.
    #[must_use]
    fn fresh(&self) -> Self;

    /// A new context of the same application, outside any request, as `Application::scope` makes.
    /// The scheduler runs each task in one.
    #[must_use]
    fn of_application(&self) -> Self;

    /// The context of the current task.
    ///
    /// # Panics
    ///
    /// Panics outside the application, with a message that names `helper`.
    #[track_caller]
    fn expect(helper: &str) -> Self;

    /// The context of the current task, for a helper that `caller` called.
    ///
    /// # Panics
    ///
    /// Panics outside the application, with a message that names `helper` and `caller`.
    fn expect_for(helper: &str, caller: &'static Location<'static>) -> Self;

    /// Runs `function` in this context, so helpers work inside it. This is [`Context::scope`] for
    /// code that isn't a future.
    fn sync_scope<R>(self, function: impl FnOnce() -> R) -> R;

    /// Borrows the current task's context without cloning its `Arc`.
    fn with_current<R>(function: impl FnOnce(&Self) -> R) -> Option<R>;

    /// This context outside its database transaction, for work that outlives the code that opened it.
    #[cfg(feature = "database")]
    #[must_use]
    fn without_database_transaction(self) -> Self;

    /// The application's configuration.
    fn config(&self) -> &Arc<Config>;

    /// The application's encrypter.
    ///
    /// # Errors
    ///
    /// Returns an error when the application's key is missing or invalid.
    fn encrypter(&self) -> Result<&Encrypter>;

    /// The application's encrypter, or its key error.
    ///
    /// # Errors
    ///
    /// Returns the application's [`KeyError`] when the key is missing or invalid.
    fn encrypter_result(&self) -> std::result::Result<Encrypter, KeyError>;

    /// The application's container.
    fn services(&self) -> &Services;

    /// What the framework built for the application under the type `T`, such as its route table.
    ///
    /// # Panics
    ///
    /// Panics when the application wasn't built with a `T`, which is a bug in the framework.
    fn part<T: Send + Sync + 'static>(&self) -> &T;

    /// Look up an optional framework part `T` (such as one registered by an optional Cargo feature).
    fn try_part<T: Send + Sync + 'static>(&self) -> Option<&T>;

    /// Reports `error` to the application's reporter, and records it for the request's test response.
    fn report(&self, error: crate::Error);

    /// Report an error the console has already shown, so console log channels skip it.
    fn report_rendered(&self, error: &crate::Error);

    /// A guard for background work, which shutdown waits for. `None` once shutdown no longer waits.
    fn background(&self) -> Option<Background>;

    /// A guard for work that must finish after what it follows already happened, such as callbacks
    /// for a committed transaction or releasing a dropped cache lock. Admitted until the shutdown
    /// cut-off, and awaited by shutdown.
    fn committed_work(&self) -> Option<Background>;

    /// The kind of process that runs the application, or `None` before a server, worker, or
    /// command that runs ticks starts.
    fn host(&self) -> Option<&crate::foundation::Host>;

    /// Resolves once the application starts shutting down.
    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static;

    /// Resolves at the shutdown deadline, when handlers and response bodies must stop.
    fn cutting_off(&self) -> impl Future<Output = ()> + Send + 'static;

    /// Whether the shutdown deadline has already been reached.
    fn is_cut_off(&self) -> bool;

    /// The state of the request this context belongs to, or `None` outside a request.
    fn request(&self) -> Option<&RequestState>;

    /// The request's origin, such as `https://example.com`, or the configured `app.url` outside a request.
    fn origin(&self) -> &str;

    /// The context's own `T`, created the first time it's asked for. The cache keeps its memoized
    /// values here, for example.
    fn local<T: Default + Send + Sync + 'static>(&self) -> Arc<T>;

    /// The values the context carries, which `laravel::context::add` and its siblings change, and
    /// the language that [`locale`](Self::locale) returns.
    fn values(&self) -> Arc<Values>;

    /// Replaces the values the context carries, as a queued job does with the values of its dispatcher.
    fn restore_values(&self, values: Arc<Values>);

    /// The context's read and write routing for the database connection `id`.
    #[cfg(feature = "database")]
    fn database_routing(&self, id: u64) -> Arc<crate::db::routing::RoutingState>;
}

impl Internals for Context {
    fn new(app: Arc<App>, request: Option<RequestState>) -> Self {
        Self::from_parts(app, request, Finish::open())
    }

    fn unowned(app: Arc<App>) -> Self {
        Self::from_parts(app, None, Finish::unowned())
    }

    fn with_own_finish(mut self) -> Self {
        self.finish = Some(Arc::new(Finish::open()));
        self
    }

    fn run_work<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        let scoped = self.clone().scope(future);
        RunWork::new(self, scoped)
    }

    fn finish(&self) -> Option<BoxFuture<'static, ()>> {
        if !self.finish_slot().begin_finish() {
            return None;
        }
        let context = self.clone();
        Some(Box::pin(self.clone().scope(async move {
            context.finish_slot().drain(&context).await;
        })))
    }

    fn close_finish(&self) {
        self.finish_slot().close();
    }

    fn with_locale(mut self, locale: Option<String>) -> Self {
        if let Some(locale) = locale {
            self.locale = Some(Arc::new(Mutex::new(locale)));
        }
        self
    }

    fn locale(&self) -> Option<String> {
        match &self.locale {
            Some(locale) => Some(locale.lock().unwrap_or_else(PoisonError::into_inner).clone()),
            None => self.shared_values().locale.clone(),
        }
    }

    fn set_locale(&self, locale: String) {
        match &self.locale {
            Some(scoped) => *scoped.lock().unwrap_or_else(PoisonError::into_inner) = locale,
            None => self.change_values(|values| values.locale = Some(locale)),
        }
    }

    fn fresh(&self) -> Self {
        Self {
            #[cfg(feature = "database")]
            transaction: self.transaction.clone(),
            ..Self::new(Arc::clone(&self.state.app), None)
        }
    }

    fn of_application(&self) -> Self {
        Self::new(Arc::clone(&self.state.app), None)
    }

    #[track_caller]
    fn expect(helper: &str) -> Self {
        // Avoid `unwrap_or_else` so panics report the caller's location...
        let Some(context) = Self::current() else {
            Self::missing(helper, None)
        };

        context
    }

    fn expect_for(helper: &str, caller: &'static Location<'static>) -> Self {
        Self::current().unwrap_or_else(|| Self::missing(helper, Some(caller)))
    }

    fn sync_scope<R>(self, function: impl FnOnce() -> R) -> R {
        #[cfg(feature = "database")]
        return crate::db::defaults::sync_scope(self.database_defaults.clone(), || {
            crate::db::callbacks::sync_restore(self.transaction.clone(), || CURRENT.sync_scope(self, function))
        });
        #[cfg(not(feature = "database"))]
        CURRENT.sync_scope(self, function)
    }

    fn with_current<R>(function: impl FnOnce(&Self) -> R) -> Option<R> {
        CURRENT.try_with(function).ok()
    }

    #[cfg(feature = "database")]
    fn without_database_transaction(mut self) -> Self {
        self.transaction = None;
        self
    }

    fn config(&self) -> &Arc<Config> {
        &self.state.app.config
    }

    fn encrypter(&self) -> Result<&Encrypter> {
        Ok(self.state.app.encrypter.as_ref().map_err(Clone::clone)?)
    }

    fn encrypter_result(&self) -> std::result::Result<Encrypter, KeyError> {
        self.state.app.encrypter.clone()
    }

    fn services(&self) -> &Services {
        &self.state.app.services
    }

    fn part<T: Send + Sync + 'static>(&self) -> &T {
        self.state.app.part()
    }

    fn try_part<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.state.app.try_part()
    }

    fn report(&self, error: crate::Error) {
        let reported = self.state.app.reporter.report(&error);

        if reported
            && let Some(RecordReports(reports)) =
                self.state.request.as_ref().and_then(|request| request.reports.as_ref())
        {
            reports
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(Arc::new(error));
        }
    }

    fn report_rendered(&self, error: &crate::Error) {
        self.state.app.reporter.report_for_console(error);
    }

    fn background(&self) -> Option<Background> {
        self.state.app.shutdown.background()
    }

    fn committed_work(&self) -> Option<Background> {
        self.state.app.shutdown.committed()
    }

    fn host(&self) -> Option<&crate::foundation::Host> {
        self.state.app.host.get()
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send + 'static {
        self.state.app.shutdown.begun()
    }

    fn cutting_off(&self) -> impl Future<Output = ()> + Send + 'static {
        self.state.app.shutdown.cutting_off()
    }

    fn is_cut_off(&self) -> bool {
        self.state.app.shutdown.is_cut_off()
    }

    fn request(&self) -> Option<&RequestState> {
        self.state.request.as_ref()
    }

    fn origin(&self) -> &str {
        self.state
            .request
            .as_ref()
            .map_or(&self.state.app.config.app.url, RequestState::origin)
    }

    fn local<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        self.state.cold().locals.get()
    }

    fn values(&self) -> Arc<Values> {
        let mut values = self.shared_values();
        if self.locale.is_some() {
            Arc::make_mut(&mut values).locale = self.locale();
        }

        values
    }

    fn restore_values(&self, values: Arc<Values>) {
        *self.state.cold().values.lock().unwrap_or_else(PoisonError::into_inner) = values;
    }

    #[cfg(feature = "database")]
    fn database_routing(&self, id: u64) -> Arc<crate::db::routing::RoutingState> {
        self.state.cold().database_routing.get(id)
    }
}

impl App {
    pub fn part<T: Send + Sync + 'static>(&self) -> &T {
        self.parts.get().unwrap_or_else(|| Self::missing::<T>())
    }

    pub fn try_part<T: Send + Sync + 'static>(&self) -> Option<&T> {
        self.parts.get()
    }

    #[cold]
    fn missing<T>() -> ! {
        panic!(
            "the application was built without its `{}`, which is a bug in Laravel",
            std::any::type_name::<T>()
        )
    }
}

#[cfg(test)]
impl App {
    /// An application with nothing registered, for unit tests of the context.
    pub(crate) fn empty() -> Arc<Self> {
        let config = Arc::new(Config::default());

        Arc::new_cyclic(|shared| Self {
            encrypter: Err(KeyError::Missing),
            services: Services::new(std::sync::Weak::clone(shared), Arc::clone(&config), Vec::new()),
            reporter: Arc::default(),
            shutdown: Shutdown::default(),
            clock: Clock::default(),
            lottery_draws: crate::lottery::Draws::default(),
            host: OnceLock::new(),
            parts: TypeMap::default(),
            config,
        })
    }
}

/// Returns `T` from `extensions`, or reads it from the active [`Context`] when present.
pub fn from_request_or_context<T: Clone + Send + Sync + 'static>(
    extensions: &http::Extensions,
    from_context: impl FnOnce(&Context) -> T,
) -> Option<T> {
    if let Some(value) = extensions.get::<T>() {
        return Some(value.clone());
    }

    Context::with_current(from_context)
}

impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("origin", &self.origin())
            .field("referer", &self.request().and_then(RequestState::referer))
            .finish_non_exhaustive()
    }
}

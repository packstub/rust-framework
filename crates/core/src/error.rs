//! Errors and helpers for returning HTTP failures.

use std::any::type_name;
use std::backtrace::{Backtrace, BacktraceStatus};
use std::error::Error as StdError;
use std::fmt;
use std::panic::Location;
use std::sync::{Arc, OnceLock};

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};

use crate::context::Internals;
use crate::foundation::telemetry::{Failure, Summarizer, Summary};
use crate::http::status::IntoStatusCode;

/// A `Result` whose error renders as an HTTP response.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// An error that handlers and middleware can return.
///
/// Any error type converts into an `Error` with `?`, including [`anyhow::Error`]. A converted
/// error responds with a `500 Internal Server Error`, unless the application
/// [maps its type to a status](crate::errors::Errors::status) or the type
/// [derives one](crate::errors::Status). Context added with [`ErrorContext`] shows on the
/// debug page and in the logs while keeping the original error's type:
///
/// ```no_run
/// use laravel::prelude::*;
///
/// async fn license() -> laravel::Result<String> {
///     let license = tokio::fs::read_to_string("license.txt")
///         .await
///         .context("the license can't be read")?;
///
///     Ok(license)
/// }
/// ```
///
/// [`abort`] and the related helpers create HTTP errors with other statuses. The application's
/// [error handler](crate::errors::Errors) reports and renders every error.
///
/// An error does nothing until it's returned. A `laravel::abort(403);` statement on its own
/// doesn't stop the handler, so the compiler warns about it. The [`abort!`](crate::abort!) macro
/// returns the error for you:
///
/// ```compile_fail
/// #![deny(unused_must_use)]
///
/// fn update(authorized: bool) -> laravel::Result<()> {
///     if !authorized {
///         laravel::abort(403); // Use `laravel::abort!(403);` to return the error...
///     }
///
///     Ok(())
/// }
/// ```
#[must_use = "an error does nothing unless it's returned: use `laravel::abort!(403)`, or `return Err(..)`"]
#[derive(Clone)]
pub struct Error(Arc<Inner>);

/// This file's path as compiled, for trimming backtrace-capture frames from stack traces.
const FILE: &str = file!();

/// One resolved frame from an [`Error`]'s stack trace, returned by [`Error::frames`].
///
/// Error reporters can inspect `frames()` to send structured stack traces without parsing
/// `std::backtrace::Backtrace`'s display output.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Frame {
    /// The demangled function name without rustc's trailing symbol hash, when debug symbols are
    /// present.
    pub function: Option<String>,
    /// The source file path, with Cargo registry and git dependency paths trimmed to their crate
    /// directory.
    pub file: Option<String>,
    /// The 1-based line number in `file`, when debug line info is present.
    pub line: Option<u32>,
    /// The 1-based column number in `file`, when available.
    pub column: Option<u32>,
    /// Whether this frame belongs to the application's own code rather than the Rust standard
    /// library, system libraries, Cargo dependencies, or Laravel itself.
    pub in_app: bool,
}

const _: () = assert!(size_of::<Error>() == size_of::<usize>());

/// An unresolved backtrace whose frames are resolved lazily once on first inspection.
pub(crate) struct Trace {
    unresolved: backtrace::Backtrace,
    resolved: OnceLock<Vec<Frame>>,
}

impl Trace {
    pub(crate) fn capture() -> Arc<Self> {
        Arc::new(Self {
            unresolved: backtrace::Backtrace::new_unresolved(),
            resolved: OnceLock::new(),
        })
    }

    pub(crate) fn frames(&self) -> &[Frame] {
        self.resolved.get_or_init(|| resolve_frames(&self.unresolved))
    }
}

#[derive(Clone)]
struct Inner {
    inner: Arc<anyhow::Error>,
    context: Vec<Message>,
    type_name: &'static str,
    status: Option<StatusCode>,
    headers: Option<Box<HeaderMap>>,
    location: Option<&'static Location<'static>>,
    /// Whether the error's message already says what its causes say, as a failed query's does.
    states_its_causes: bool,
    trace: Option<Arc<Trace>>,
    /// Whether the application recovered from the error and reported it itself with
    /// [`report`](crate::report).
    handled: bool,
}

impl Error {
    /// Wraps an error and gives it a status, as a number or a [`StatusCode`], such as
    /// `Error::new(402, PaymentFailed)`.
    ///
    /// # Panics
    ///
    /// Panics when the number isn't a status code.
    #[track_caller]
    pub fn new<E>(status: impl IntoStatusCode, error: E) -> Self
    where
        E: Into<anyhow::Error>,
    {
        Self::from_error_with_status(Some(status.into_status_code()), error)
    }

    /// Creates a `500` error whose message is for developers, such as
    /// `Error::msg("the import file has no header row")`.
    ///
    /// The error is a failure, so the error handler reports it. Outside debug mode, responses
    /// leave the message out. To show a message to the application's users, use `abort_with`.
    ///
    /// ```
    /// fn header(lines: &[&str]) -> laravel::Result<String> {
    ///     let Some(header) = lines.first() else {
    ///         return Err(laravel::Error::msg("the import file has no header row"));
    ///     };
    ///
    ///     Ok(header.to_string())
    /// }
    ///
    /// let error = header(&[]).unwrap_err();
    ///
    /// assert_eq!(error.status(), 500);
    /// assert_eq!(error.to_string(), "the import file has no header row");
    /// ```
    #[track_caller]
    pub fn msg(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, Message(message.into()))
    }

    #[track_caller]
    fn from_error<E>(error: E) -> Self
    where
        E: Into<anyhow::Error>,
    {
        Self::from_error_with_status(None, error)
    }

    #[track_caller]
    fn from_error_with_status<E>(status: Option<StatusCode>, error: E) -> Self
    where
        E: Into<anyhow::Error>,
    {
        let mut error = Self(Arc::new(Inner {
            inner: Arc::new(error.into()),
            context: Vec::new(),
            type_name: type_name::<E>(),
            status,
            headers: None,
            location: Some(Location::caller()),
            states_its_causes: false,
            trace: None,
            handled: false,
        }));
        if wants_trace_for(&error) {
            Arc::make_mut(&mut error.0).trace = Some(Trace::capture());
        }
        error
    }

    pub(crate) fn from_panic(panic: crate::errors::panic::Panic, trace: Option<Arc<Trace>>) -> Self {
        Self(Arc::new(Inner {
            inner: Arc::new(anyhow::Error::new(panic)),
            context: Vec::new(),
            type_name: type_name::<crate::errors::panic::Panic>(),
            status: Some(StatusCode::INTERNAL_SERVER_ERROR),
            headers: None,
            location: None,
            states_its_causes: false,
            trace,
            handled: false,
        }))
    }

    /// Adds a header to the error's response, such as `Retry-After` on a `429` or
    /// `WWW-Authenticate` on a `401`:
    ///
    /// ```
    /// use laravel::http::header;
    ///
    /// # fn limit() -> laravel::Result<()> {
    /// return Err(laravel::abort(429).with_header(header::RETRY_AFTER, "60"));
    /// # }
    /// ```
    ///
    /// The response includes the header however the error is rendered, unless the response
    /// already has a header with that name.
    ///
    /// If the name or value isn't valid in a header, the response leaves the header out and
    /// Laravel logs a warning. The error keeps its status either way.
    #[track_caller]
    pub fn with_header<K, V>(mut self, name: K, value: V) -> Self
    where
        K: TryInto<HeaderName>,
        K::Error: fmt::Debug,
        V: TryInto<HeaderValue>,
        V::Error: fmt::Debug,
    {
        let location = Location::caller();
        let name = match name.try_into() {
            Ok(name) => name,
            Err(error) => {
                crate::foundation::telemetry::logging_text(
                    format!("{error:?}"),
                    Summary::new("_OTHER", "invalid header name"),
                    || tracing::warn!(%location, ?error, "Skipped an error's header with an invalid name"),
                );
                return self;
            }
        };
        let value = match value.try_into() {
            Ok(value) => value,
            Err(error) => {
                crate::foundation::telemetry::logging_text(
                    format!("{error:?}"),
                    Summary::new("_OTHER", "invalid header value"),
                    || tracing::warn!(header = %name, %location, ?error, "Skipped an error's header with an invalid value"),
                );
                return self;
            }
        };

        Arc::make_mut(&mut self.0)
            .headers
            .get_or_insert_default()
            .append(name, value);

        self
    }

    /// Returns the error's status.
    ///
    /// This is the status that [`abort`] or [`Error::new`] gave the error. If the error wasn't
    /// given one, it's the status its type derives with
    /// [`#[status(..)]`](crate::errors::Status), and otherwise `500`.
    ///
    /// If the error wasn't given a status and the application
    /// [maps its type](crate::errors::Errors::status) to one, the response uses the
    /// mapped status instead of the one `status` returns.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.0
            .status
            .or_else(|| crate::errors::report::derived_status(self).map(|(status, _)| status))
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    pub(crate) fn given_status(&self) -> Option<StatusCode> {
        self.0.status
    }

    pub(crate) fn is_handled(&self) -> bool {
        self.0.handled
    }

    /// Returns the name of the type the error had when it converted into an `Error`, for
    /// diagnostics.
    ///
    /// An error from anyhow is an `anyhow::Error`. As with [`std::any::type_name`], the exact
    /// spelling can change between Rust versions, so use [`is`](Self::is) to check the type.
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        self.0.type_name
    }

    /// Returns whether the error is of type `E`.
    ///
    /// Context added with anyhow doesn't hide the type, so an `io::Error` with context is still
    /// an `io::Error`.
    #[must_use]
    pub fn is<E>(&self) -> bool
    where
        E: StdError + Send + Sync + 'static,
    {
        self.0.inner.is::<E>() || self.boxed().is_some_and(|error| error.is::<E>())
    }

    /// Returns the error as type `E`, or `None` when it's another type.
    ///
    /// Like [`is`](Self::is), it looks through context added with anyhow.
    #[must_use]
    pub fn downcast_ref<E>(&self) -> Option<&E>
    where
        E: StdError + Send + Sync + 'static,
    {
        self.0.inner.downcast_ref().or_else(|| self.boxed()?.downcast_ref())
    }

    /// The error inside a boxed error, which anyhow downcasts only as the box.
    fn boxed(&self) -> Option<&(dyn StdError + Send + Sync + 'static)> {
        let boxed = self.0.inner.downcast_ref::<Box<dyn StdError + Send + Sync>>()?;

        Some(&**boxed)
    }

    /// Returns the error and the errors that caused it, outermost first, starting with any
    /// [context](Self::context).
    pub fn chain(&self) -> impl Iterator<Item = &(dyn StdError + 'static)> {
        self.0
            .context
            .iter()
            .rev()
            .map(|context| context as &(dyn StdError + 'static))
            .chain(self.0.inner.chain())
    }

    /// Adds a message that says what the application was doing when the error happened, for the
    /// logs and the developer.
    ///
    /// The context becomes the error's message, and the earlier message becomes its cause:
    ///
    /// ```
    /// # async fn find(id: u64) -> laravel::Result<String> { Err(laravel::abort(503)) }
    /// async fn invoice(id: u64) -> laravel::Result<String> {
    ///     let invoice = find(id)
    ///         .await
    ///         .map_err(|error| error.context(format!("the invoice `{id}` can't be loaded")))?;
    ///
    ///     Ok(invoice)
    /// }
    /// ```
    ///
    /// The error keeps its type for [`is`](Self::is), its status, its headers, its causes, and
    /// its [location](Self::location).
    ///
    /// Responses leave the context out. A client error, such as a `404`, shows the message of the
    /// error that set its status. A server error shows the context only on the debug page.
    pub fn context(mut self, context: impl fmt::Display) -> Self {
        Arc::make_mut(&mut self.0).context.push(Message(context.to_string()));

        self
    }

    /// Returns where the error originated: the `?` that converted it, or the call to [`abort`] or
    /// [`Error::new`].
    ///
    /// An error that a framework call returns, such as reading a file from a disk or running a
    /// process, points to that call, even when the call is async. An error from a view that fails
    /// to render points to where the view was created, and an error for a missing handler
    /// dependency points to the route's registration. Unlike a
    /// [backtrace](Self::backtrace), the location costs nothing to keep. An error from a
    /// handler's panic has no location, because the panic message already says where it happened.
    #[must_use]
    pub fn location(&self) -> Option<&'static Location<'static>> {
        self.0.location
    }

    /// Returns the backtrace captured where the wrapped error was created.
    ///
    /// It returns `None` unless the `RUST_BACKTRACE` or `RUST_LIB_BACKTRACE` environment variable
    /// enables backtraces.
    #[must_use]
    pub fn backtrace(&self) -> Option<&Backtrace> {
        let backtrace = self.0.inner.backtrace();

        (backtrace.status() == BacktraceStatus::Captured).then_some(backtrace)
    }

    /// Returns the structured stack frames captured when this error or panic was created, ordered
    /// from the most recent call to the oldest. The first frame is the error's origin, the `?` that
    /// converted it or the line that panicked, when the trace includes it.
    ///
    /// Frames are captured automatically in debug mode (`APP_DEBUG=true`) or when
    /// [`Errors::capture_backtraces(true)`](crate::errors::Errors::capture_backtraces) is enabled,
    /// and only for server errors (`5xx`) and panics. Client errors such as `abort(404)` or types
    /// mapped to a `4xx` status never capture a backtrace. Symbols are resolved lazily once on the
    /// first call.
    ///
    /// Release builds need `debug = "line-tables-only"` (or `debug = 1`) under `[profile.release]`
    /// to populate `file`, `line`, `column`, and `in_app`. When no backtrace was captured (or no
    /// symbols could be resolved), falls back to a single frame from [`Error::location`] or the
    /// caught panic's source location when present.
    #[must_use]
    pub fn frames(&self) -> Vec<Frame> {
        let origin = self.origin();

        if let Some(frames) = self.0.trace.as_deref().map(Trace::frames)
            && !frames.is_empty()
        {
            // Frames above the origin belong to recording the trace...
            let start = origin
                .and_then(|(raw, line, _)| {
                    let file = source_path(raw);
                    frames.iter().position(|frame| {
                        frame.line == Some(line)
                            && frame.file.as_deref().is_some_and(|frame_file| {
                                ends_with_path(frame_file, file) || ends_with_path(file, frame_file)
                            })
                    })
                })
                .unwrap_or(0);
            return frames[start..].to_vec();
        }

        origin.map_or_else(Vec::new, |(raw, line, column)| {
            vec![Frame {
                function: None,
                file: Some(source_path(raw).to_owned()),
                line: Some(line),
                column: Some(column),
                in_app: is_app_source_path(raw),
            }]
        })
    }
}

/// What Laravel's own crates read from and configure on an [`Error`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait ErrorInternals: Sized {
    /// Whether `abort` or one of its relatives created the error, as an HTTP error for the user.
    fn is_abort(&self) -> bool;

    /// The error's inner `anyhow::Error`, without any [context](Error::context) added to it.
    fn without_context(&self) -> &anyhow::Error;

    /// Any response headers attached to the error.
    fn headers(&self) -> Option<&HeaderMap>;

    /// The file, line, and column where the error began: the `?` that converted it, or the line
    /// that panicked.
    fn origin(&self) -> Option<(&str, u32, u32)>;

    /// The resolved frames of the backtrace captured when the error was created, if any.
    fn captured_frames(&self) -> Option<&[Frame]>;

    /// The error, with context, as a startup failure: a server error without headers, whatever its status.
    #[must_use]
    fn for_boot(self, context: impl fmt::Display) -> Self;

    /// Marks the error's message as stating its causes, so `{:#}` doesn't repeat them.
    #[cfg(feature = "database")]
    #[must_use]
    fn stating_its_causes(self) -> Self;

    /// Clears the error's recorded call site and backtrace.
    #[must_use]
    fn without_location(self) -> Self;

    /// Points the error at `location` and drops its backtrace.
    #[must_use]
    fn at(self, location: &'static Location<'static>) -> Self;

    /// Points the error at `location`, the application's call that returned it, and keeps the
    /// error's backtrace for the debug page's application frame.
    #[must_use]
    fn returned_at(self, location: &'static Location<'static>) -> Self;

    /// Wraps `error` with `context` as its outer message (and in its cause chain) while keeping
    /// `E`'s type name.
    #[track_caller]
    fn wrap<E, C>(error: E, context: C) -> Self
    where
        E: StdError + Send + Sync + 'static,
        C: fmt::Display + Send + Sync + 'static;

    /// An error that was boxed, such as by a prop callback, named by the type it had before it was boxed.
    #[cfg(feature = "inertia")]
    fn from_boxed(error: Box<dyn StdError + Send + Sync>, type_name: &'static str) -> Self;
}

impl ErrorInternals for Error {
    fn is_abort(&self) -> bool {
        self.0.inner.is::<HttpError>()
    }

    fn without_context(&self) -> &anyhow::Error {
        &self.0.inner
    }

    fn headers(&self) -> Option<&HeaderMap> {
        self.0.headers.as_deref()
    }

    fn origin(&self) -> Option<(&str, u32, u32)> {
        if let Some(location) = self.location() {
            return Some((location.file(), location.line(), location.column()));
        }

        let location = self.downcast_ref::<crate::errors::panic::Panic>()?.location()?;

        Some((&location.file, location.line, location.column))
    }

    fn captured_frames(&self) -> Option<&[Frame]> {
        self.0.trace.as_deref().map(Trace::frames)
    }

    fn for_boot(self, context: impl fmt::Display) -> Self {
        let mut error = self.context(context);
        let inner = Arc::make_mut(&mut error.0);
        inner.status = Some(StatusCode::INTERNAL_SERVER_ERROR);
        inner.headers = None;

        error
    }

    #[cfg(feature = "database")]
    fn stating_its_causes(mut self) -> Self {
        Arc::make_mut(&mut self.0).states_its_causes = true;
        self
    }

    fn without_location(mut self) -> Self {
        let inner = Arc::make_mut(&mut self.0);
        inner.location = None;
        inner.trace = None;

        self
    }

    fn at(mut self, location: &'static Location<'static>) -> Self {
        let inner = Arc::make_mut(&mut self.0);
        inner.location = Some(location);
        inner.trace = None;

        self
    }

    fn returned_at(mut self, location: &'static Location<'static>) -> Self {
        Arc::make_mut(&mut self.0).location = Some(location);

        self
    }

    #[track_caller]
    fn wrap<E, C>(error: E, context: C) -> Self
    where
        E: StdError + Send + Sync + 'static,
        C: fmt::Display + Send + Sync + 'static,
    {
        let mut wrapped = Self::from_error(anyhow::Error::new(error).context(context));
        Arc::make_mut(&mut wrapped.0).type_name = type_name::<E>();

        wrapped
    }

    #[cfg(feature = "inertia")]
    fn from_boxed(error: Box<dyn StdError + Send + Sync>, type_name: &'static str) -> Self {
        match error.downcast::<Boxed>() {
            Ok(boxed) => boxed.0,
            Err(error) => {
                let mut wrapped = Self::from_error(anyhow::Error::from_boxed(error)).without_location();
                Arc::make_mut(&mut wrapped.0).type_name = type_name;
                wrapped
            }
        }
    }
}

/// Anything that converts into `anyhow::Error` converts with `?`. That
/// includes every error type and `anyhow::Error` itself.
impl<E> From<E> for Error
where
    E: Into<anyhow::Error>,
{
    #[track_caller]
    fn from(error: E) -> Self {
        Self::from_error(error)
    }
}

/// An error boxed for a library that takes any error, such as a fallible
/// Inertia prop. Unboxing the error restores it whole, with its status,
/// headers, and location.
impl From<Error> for Box<dyn StdError + Send + Sync> {
    fn from(error: Error) -> Self {
        Box::new(Boxed(error))
    }
}

/// An [`Error`] as a standard error. `Error` can't be a standard error
/// itself, because its blanket `From` would then include `From<Error> for Error`.
#[derive(Debug)]
struct Boxed(Error);

impl fmt::Display for Boxed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Failure for Error {
    fn summary(&self) -> Summary {
        // An abort without a message names only its status, as a response without an error does...
        if self.is_abort() && self.without_context().to_string() == reason(self.status()) {
            return Summary::server_status(self.status());
        }

        summarize(self.chain()).unwrap_or_else(|| Summary::new("_OTHER", self.to_string()))
    }
}

impl<E: StdError + 'static> Failure for E {
    fn summary(&self) -> Summary {
        let chain = std::iter::successors(Some(self as &(dyn StdError + 'static)), |error| (*error).source());

        summarize(chain).unwrap_or_else(|| Summary::new("_OTHER", self.to_string()))
    }
}

/// The summary of the first error in `chain` that a crate's [`Summarizer`] recognizes, looking
/// inside an [`Error`] that was boxed as a standard error.
fn summarize<'a>(mut chain: impl Iterator<Item = &'a (dyn StdError + 'static)>) -> Option<Summary> {
    chain.find_map(|error| match error.downcast_ref::<Boxed>() {
        Some(boxed) => summarize(boxed.0.chain()),
        None => inventory::iter::<Summarizer>
            .into_iter()
            .find_map(|summarizer| (summarizer.0)(error)),
    })
}

impl StdError for Boxed {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.0.inner.source()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for context in self.0.context.iter().rev() {
            write!(f, "{context}: ")?;
        }
        // A failed query's message leads with the database's reason, which its causes only repeat...
        if f.alternate() && !self.0.states_its_causes {
            return f.write_str(&join_causes(self.0.inner.chain()));
        }

        f.write_str(&message(&**self.0.inner))
    }
}

/// Whether a new panic records its backtrace for the debug page or error reporters. Recording an
/// unresolved backtrace costs a few microseconds, and symbols are resolved lazily once on first
/// inspection via [`Error::frames`].
pub(crate) fn wants_trace() -> bool {
    crate::context::Context::current()
        .is_some_and(|context| context.config().app.debug || context.reporter().capture_backtraces())
}

/// Whether `error` records its backtrace. Expected client errors (explicit, derived, or mapped
/// with `errors.status`) and ignored production errors never pay for a stack walk.
fn wants_trace_for(error: &Error) -> bool {
    if error.given_status().is_some_and(|status| !status.is_server_error()) {
        return false;
    }

    crate::context::Context::current().is_some_and(|context| {
        let debug = context.config().app.debug;
        let reporter = context.reporter();
        if !debug && !reporter.capture_backtraces() {
            return false;
        }
        if !reporter.status_of(error).0.is_server_error() {
            return false;
        }
        debug || !reporter.is_ignored(error)
    })
}

fn resolve_frames(trace: &backtrace::Backtrace) -> Vec<Frame> {
    let mut resolved = trace.clone();
    resolved.resolve();

    let mut frames = Vec::new();
    let mut recording = true;
    for symbol in resolved.frames().iter().flat_map(backtrace::BacktraceFrame::symbols) {
        let raw_file = symbol.filename().map(|path| path.to_string_lossy().into_owned());
        // Alternate display strips rustc's per-build `::h...` hash so error trackers group frames cleanly...
        let function = symbol.name().map(|name| format!("{name:#}"));
        if raw_file.is_none() && function.is_none() {
            continue;
        }
        let file = raw_file.as_deref().map(|path| source_path(path).to_owned());
        if recording && records_the_trace(raw_file.as_deref(), file.as_deref(), function.as_deref()) {
            continue;
        }
        recording = false;
        let in_app = is_app_frame(raw_file.as_deref(), function.as_deref());
        frames.push(Frame {
            function,
            file,
            line: symbol.lineno(),
            column: symbol.colno(),
            in_app,
        });
    }

    frames
}

fn capture_files() -> &'static (String, String) {
    static FILES: OnceLock<(String, String)> = OnceLock::new();
    FILES.get_or_init(|| (FILE.replace('\\', "/"), crate::errors::panic::FILE.replace('\\', "/")))
}

fn ends_with_path(path: &str, suffix: &str) -> bool {
    path == suffix || path.strip_suffix(suffix).is_some_and(|prefix| prefix.ends_with('/'))
}

/// Whether a leading frame belongs to capturing the backtrace or Rust's panic machinery rather
/// than the failing code. Matches by compiled file path too so release builds with inlined short
/// symbol names still start at the failing frame.
fn records_the_trace(raw_file: Option<&str>, file: Option<&str>, function: Option<&str>) -> bool {
    let capture_file = file.is_some_and(|path| path.starts_with("backtrace-"))
        || raw_file.is_some_and(|path| {
            let path = path.replace('\\', "/");
            if path.starts_with("/rustc/") || path.contains("/rustlib/src/") {
                return true;
            }
            let (error_file, panic_file) = capture_files();
            ends_with_path(&path, error_file) || ends_with_path(&path, panic_file)
        });
    let capture_symbol = function.is_some_and(|name| {
        [
            "backtrace::",
            "<backtrace::",
            "_Unwind_Backtrace",
            "laravel::error::",
            "<laravel::error::",
            "laravel::errors::panic::",
            "<laravel::errors::panic::",
            "<alloc::boxed::Box<",
            "std::panicking::",
            "core::panicking::",
            "std::sys::backtrace::",
            "std::rt::begin_panic",
            "core::option::expect_failed",
            "core::result::unwrap_failed",
            "rust_begin_unwind",
            "__rustc::rust_begin_unwind",
            "rust_panic",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    });
    capture_file || capture_symbol
}

fn framework_root_prefixes() -> &'static [String] {
    static PREFIXES: OnceLock<Vec<String>> = OnceLock::new();
    PREFIXES.get_or_init(|| {
        let core_manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let normalized_manifest = core_manifest.to_string_lossy().replace('\\', "/");
        // Only treat `../..` as the framework workspace when compiled from its `crates/core` layout...
        if !ends_with_path(&normalized_manifest, "crates/core") {
            return Vec::new();
        }

        let mut roots = Vec::new();
        if let Some(root) = core_manifest.parent().and_then(std::path::Path::parent) {
            roots.push(root.to_string_lossy().replace('\\', "/"));
            if let Ok(canonical) = root.canonicalize() {
                let canonical = canonical.to_string_lossy().replace('\\', "/");
                if !roots.contains(&canonical) {
                    roots.push(canonical);
                }
            }
        }

        roots
            .into_iter()
            .flat_map(|root| {
                let root = root.trim_end_matches('/').to_owned();
                ["src/", "crates/", "macros/"]
                    .into_iter()
                    .map(move |dir| format!("{root}/{dir}"))
            })
            .collect()
    })
}

fn is_app_frame(raw_file: Option<&str>, function: Option<&str>) -> bool {
    let Some(raw) = raw_file else {
        return false;
    };
    if function.is_some_and(|name| name.starts_with("laravel::") || name.starts_with("<laravel::")) {
        return false;
    }
    is_app_source_path(raw)
}

fn is_root_subdir(normalized: &str, dir: &str) -> bool {
    let relative = format!("{dir}/");
    if normalized.starts_with(&relative) {
        return true;
    }
    // Strip Docker's common `/usr/src/` prefix so `/usr/src/app/vendor/...` isn't mistaken for `src/`...
    let rest = normalized.strip_prefix("/usr/src/").unwrap_or(normalized);
    let segment = format!("/{dir}/");
    let Some((before, _)) = rest.split_once(&segment) else {
        return false;
    };
    // App modules like `src/vendor/mod.rs` or `src/target/mod.rs` live under `src/`, not at project root...
    before != "src" && !before.starts_with("src/") && !before.ends_with("/src") && !before.contains("/src/")
}

fn is_app_source_path(raw: &str) -> bool {
    let normalized = raw.replace('\\', "/");
    if normalized.contains("/registry/src/")
        || normalized.contains("/git/checkouts/")
        || normalized.starts_with("/rustc/")
        || normalized.contains("/rustlib/src/")
        || is_root_subdir(&normalized, "vendor")
        || is_root_subdir(&normalized, "target")
        || [
            "/usr/include/",
            "/usr/lib/",
            "/usr/lib64/",
            "/usr/libexec/",
            "/usr/share/",
            "/usr/local/lib/",
            "/usr/local/include/",
            "/lib/",
            "/lib64/",
            "/build/glibc",
            "/nix/store/",
            "/System/",
            "/Library/",
            "/Applications/",
        ]
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return false;
    }

    // Exclude the framework's own crates when built as a workspace or path dependency without filesystem I/O...
    !framework_root_prefixes()
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
}

/// A source file's path for an error's location. A dependency's path starts at its crate's
/// directory, or a git dependency's at its checkout, not in the Cargo home that built it. On
/// Windows, the compiler separates the Cargo home's directories with `\`.
#[doc(hidden)]
pub fn source_path(file: &str) -> &str {
    let after = move |unix: &str, windows: &str| {
        file.split_once(unix)
            .or_else(|| file.split_once(windows))
            .map(|(_, path)| path)
    };
    if let Some(path) = after("/registry/src/", r"\registry\src\") {
        return path.split_once(['/', '\\']).map_or(path, |(_, crate_path)| crate_path);
    }

    after("/git/checkouts/", r"\git\checkouts\").unwrap_or(file)
}

/// A caller location as `file:line:column`, with the file's [`source_path`].
#[doc(hidden)]
pub fn display_location(location: &Location<'_>) -> String {
    format!(
        "{}:{}:{}",
        source_path(location.file()),
        location.line(),
        location.column()
    )
}

/// An error's display message.
pub fn message(error: &(dyn StdError + 'static)) -> String {
    error.to_string()
}

/// Errors' messages joined with `: `. A cause whose message is the last part of the text already,
/// as a SQLx database error's source is, is written once.
pub fn join_causes<'a>(causes: impl Iterator<Item = &'a (dyn StdError + 'static)>) -> String {
    let mut message = String::new();
    for cause in causes {
        let cause = self::message(cause);
        if message == cause || message.ends_with(&format!(": {cause}")) {
            continue;
        }
        if !message.is_empty() {
            message.push_str(": ");
        }
        message.push_str(&cause);
    }

    message
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("status", &self.status())
            .field("type", &self.0.type_name)
            .field("context", &self.0.context)
            .field("error", &self.0.inner)
            .field("location", &self.0.location)
            .finish()
    }
}

/// The cause inside an [`Error`] created by an abort helper: its message, or else its status's reason.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct HttpError(String);

#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
struct Message(String);

/// Returns an HTTP error from the current function.
///
/// Pass the status as a number or a [`StatusCode`], optionally followed by a message with
/// `format!` arguments:
///
/// ```
/// fn update(authorized: bool) -> laravel::Result<&'static str> {
///     if !authorized {
///         laravel::abort!(403);
///     }
///
///     Ok("updated")
/// }
///
/// fn store(name: &str, taken: bool) -> laravel::Result<String> {
///     if taken {
///         laravel::abort!(409, "The name `{name}` is taken.");
///     }
///
///     Ok(name.to_owned())
/// }
/// ```
///
/// `laravel::abort!(403)` is shorthand for `return Err(laravel::abort(403).into())`. To use the
/// error as a value, such as to add [headers](Error::with_header) to it, create it with the
/// [`abort`](fn@abort) function instead.
///
/// # Panics
///
/// Panics when the number isn't a status code, such as `abort!(42)`.
#[macro_export]
macro_rules! abort {
    ($status:expr $(,)?) => {
        return ::core::result::Result::Err(::core::convert::From::from($crate::abort($status)))
    };
    ($status:expr, $message:literal $(,)?) => {
        return ::core::result::Result::Err(::core::convert::From::from($crate::abort_with(
            $status,
            ::std::format!($message),
        )))
    };
    ($status:expr, $format:literal, $($argument:tt)+) => {
        return ::core::result::Result::Err(::core::convert::From::from($crate::abort_with(
            $status,
            ::std::format!($format, $($argument)+),
        )))
    };
    ($status:expr, $message:expr $(,)?) => {
        return ::core::result::Result::Err(::core::convert::From::from($crate::abort_with($status, $message)))
    };
}

/// Creates an HTTP error with the given status, as a number or a [`StatusCode`].
///
/// The error's message is the status's reason, such as `Not Found`. To return the error right
/// away, use the [`abort!`](crate::abort!) macro.
///
/// ```
/// # fn find(id: u64) -> Option<String> { None }
/// fn show(id: u64) -> laravel::Result<String> {
///     let user = find(id).ok_or_else(|| laravel::abort(404))?;
///
///     Ok(user)
/// }
/// ```
///
/// # Panics
///
/// Panics when the number isn't a status code, such as `abort(42)`.
#[track_caller]
pub fn abort(status: impl IntoStatusCode) -> Error {
    http_error(status.into_status_code(), None)
}

/// Creates an HTTP error with the given status and message.
///
/// When the status is a client error, such as `409`, the response shows the message.
///
/// ```
/// fn store(taken: bool) -> laravel::Result<()> {
///     if taken {
///         return Err(laravel::abort_with(409, "That name is taken."));
///     }
///
///     Ok(())
/// }
/// ```
///
/// # Panics
///
/// Panics when the number isn't a status code.
#[track_caller]
pub fn abort_with(status: impl IntoStatusCode, message: impl Into<String>) -> Error {
    http_error(status.into_status_code(), Some(message.into()))
}

/// Returns an HTTP error with the given status when `condition` is true.
///
/// ```
/// # fn update(is_owner: bool) -> laravel::Result<()> {
/// laravel::abort_if(!is_owner, 403)?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns an HTTP error with the status when `condition` is true.
///
/// # Panics
///
/// Panics when the number isn't a status code, even when `condition` is false, so the mistake
/// shows up on the first run.
#[track_caller]
pub fn abort_if(condition: bool, status: impl IntoStatusCode) -> Result<()> {
    let status = status.into_status_code();

    if condition {
        Err(http_error(status, None))
    } else {
        Ok(())
    }
}

/// Returns an HTTP error with the given status unless `condition` is true.
///
/// ```
/// # fn update(is_owner: bool) -> laravel::Result<()> {
/// laravel::abort_unless(is_owner, 403)?;
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// Returns an HTTP error with the status when `condition` is false.
///
/// # Panics
///
/// Panics when the number isn't a status code, even when `condition` is true.
#[track_caller]
pub fn abort_unless(condition: bool, status: impl IntoStatusCode) -> Result<()> {
    abort_if(!condition, status)
}

/// Creates a `500` error whose message is for developers, as [`Error::msg`] does.
#[track_caller]
pub fn fail(message: impl Into<String>) -> Error {
    Error::msg(message)
}

/// Runs `future` and points its error at the call that created it.
///
/// An async framework API that can fail calls this from a `#[track_caller]` function that returns
/// `impl Future`, so its error names the application's line rather than the framework code that
/// built the error while the future ran.
#[track_caller]
pub fn returned_here<T>(future: impl Future<Output = Result<T>>) -> impl Future<Output = Result<T>> {
    let caller = Location::caller();

    // A combinator, not an `async` block, which would store `future` twice in debug builds...
    futures_util::TryFutureExt::map_err(future, move |error| error.returned_at(caller))
}

/// Returns the status's reason phrase, as error pages show it, such as `Not Found`.
pub fn reason(status: StatusCode) -> &'static str {
    match status.as_u16() {
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        500 => "Server Error",
        _ => status.canonical_reason().unwrap_or("Error"),
    }
}

#[track_caller]
fn http_error(status: StatusCode, message: Option<String>) -> Error {
    let message = message.unwrap_or_else(|| reason(status).to_owned());

    Error::new(status, HttpError(message))
}

/// Attaches developer-facing context to a fallible operation while keeping the original error's
/// type and caller location.
///
/// `ErrorContext` is included in [`laravel::prelude`](crate::prelude).
///
/// ```no_run
/// use laravel::prelude::*;
///
/// async fn license() -> laravel::Result<String> {
///     let license = tokio::fs::read_to_string("license.txt")
///         .await
///         .context("the license can't be read")?;
///
///     Ok(license)
/// }
/// ```
pub trait ErrorContext<T> {
    /// Converts an error into [`Error`] and attaches `context` as its outer message.
    ///
    /// # Errors
    ///
    /// Returns the converted error with `context` attached when `self` is `Err`.
    fn context(self, context: impl fmt::Display) -> Result<T>;

    /// Converts an error into [`Error`] and attaches the context returned by `context`.
    ///
    /// # Errors
    ///
    /// Returns the converted error with the computed context attached when `self` is `Err`.
    fn with_context<C>(self, context: impl FnOnce() -> C) -> Result<T>
    where
        C: fmt::Display;
}

impl<T, E> ErrorContext<T> for std::result::Result<T, E>
where
    E: Into<Error>,
{
    #[track_caller]
    fn context(self, context: impl fmt::Display) -> Result<T> {
        // Avoid `map_err` so the error points to the caller rather than a closure...
        match self {
            Ok(value) => Ok(value),
            Err(error) => Err(error.into().context(context)),
        }
    }

    #[track_caller]
    fn with_context<C>(self, context: impl FnOnce() -> C) -> Result<T>
    where
        C: fmt::Display,
    {
        match self {
            Ok(value) => Ok(value),
            Err(error) => Err(error.into().context(context())),
        }
    }
}

/// Converts a missing value into an HTTP error.
///
/// ```
/// use laravel::OrAbort;
///
/// # fn find(id: u64) -> Option<String> { Some("Taylor".into()) }
/// fn show(id: u64) -> laravel::Result<String> {
///     find(id).or_abort(404)
/// }
/// ```
pub trait OrAbort<T> {
    /// Returns the value, or an HTTP error with the given status when there's no value.
    ///
    /// # Errors
    ///
    /// Returns an HTTP error with the status when there's no value.
    ///
    /// # Panics
    ///
    /// Panics when the number isn't a status code, even when there's a value.
    fn or_abort(self, status: impl IntoStatusCode) -> Result<T>;
}

impl<T> OrAbort<T> for Option<T> {
    #[track_caller]
    fn or_abort(self, status: impl IntoStatusCode) -> Result<T> {
        let status = status.into_status_code();

        // Avoid `ok_or_else` so the error points to the caller rather than a closure...
        match self {
            Some(value) => Ok(value),
            None => Err(http_error(status, None)),
        }
    }
}

/// Reports an error and lets the caller carry on.
///
/// Use `report` for an error that the application can recover from but someone should know
/// about:
///
/// ```no_run
/// # struct Product;
/// # async fn fetch_recommendations() -> anyhow::Result<Vec<Product>> { Ok(vec![]) }
/// async fn recommendations() -> Vec<Product> {
///     fetch_recommendations().await.unwrap_or_else(|error| {
///         laravel::report(error);
///         Vec::new()
///     })
/// }
/// ```
///
/// `report` handles the error the way it handles the error of a failed request. It logs the
/// error with the request's fields and [context](crate::context::add), then passes it to the
/// [reporters](crate::errors::Errors::report_all). It skips expected outcomes, such as a
/// `404`, and error types that the application
/// [doesn't report](crate::errors::Errors::dont_report).
///
/// Outside the application, such as in a task spawned without its
/// [`Context`](crate::context::Context), `report` only logs the error.
#[track_caller]
pub fn report(error: impl Into<Error>) {
    let mut error = error.into();
    Arc::make_mut(&mut error.0).handled = true;

    report_from_framework(error);
}

/// Reports an error that Laravel recovered from by itself, such as a failed event listener. Unlike
/// [`report`], it doesn't mark the error as handled.
#[doc(hidden)]
pub fn report_from_framework(error: Error) {
    match crate::context::Context::current() {
        Some(context) => context.report(error),
        None => crate::errors::report::log(&error, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_dependency_path_starts_at_the_crate() {
        assert_eq!(
            source_path(
                "/layers/laravel-cloud_rust/cargo-home/registry/src/pilot.laravel.cloud-969b64190859a95a/laravel-rust-queue-0.1.282/src/queue/database.rs"
            ),
            "laravel-rust-queue-0.1.282/src/queue/database.rs"
        );
        assert_eq!(
            source_path(
                "/home/taylor/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/foo-1.0.0/src/registry/src/x.rs"
            ),
            "foo-1.0.0/src/registry/src/x.rs"
        );
    }

    #[test]
    fn a_windows_registry_dependency_path_starts_at_the_crate() {
        assert_eq!(
            source_path(
                r"C:\Users\taylor\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\laravel-rust-queue-0.1.6\src\queue\database.rs"
            ),
            r"laravel-rust-queue-0.1.6\src\queue\database.rs"
        );
    }

    #[test]
    fn in_app_classification_excludes_dependencies_stdlib_and_framework_crates() {
        assert!(is_app_source_path("src/http/handlers/orders.rs"));
        assert!(is_app_source_path("/app/src/http/handlers/orders.rs"));
        assert!(is_app_source_path("/usr/src/myapp/src/http/handlers/orders.rs"));
        assert!(is_app_source_path("/app/src/vendor/mod.rs"));
        assert!(is_app_source_path("/app/src/http/handlers/target/mod.rs"));
        assert!(is_app_source_path("/usr/src/myapp/src/vendor/orders.rs"));
        assert!(is_app_source_path(r"C:\app\src\http\handlers\orders.rs"));

        assert!(!is_app_source_path(
            "/home/taylor/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.0.0/src/task.rs"
        ));
        assert!(!is_app_source_path(
            r"C:\Users\taylor\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\laravel-rust-0.2.0\src\lib.rs"
        ));
        assert!(!is_app_source_path(
            "/home/taylor/.cargo/git/checkouts/rust-framework-abc/1234/crates/core/src/error.rs"
        ));
        assert!(!is_app_source_path("/rustc/abc123/library/core/src/panicking.rs"));
        assert!(!is_app_source_path("/app/vendor/foo/src/lib.rs"));
        assert!(!is_app_source_path("/usr/src/myapp/vendor/foo/src/lib.rs"));
        assert!(!is_app_source_path("target/debug/build/app/out/generated.rs"));
        assert!(!is_app_source_path(
            "/usr/src/myapp/target/debug/build/app/out/generated.rs"
        ));
        assert!(!is_app_source_path("/usr/lib/x86_64-linux-gnu/libc.so.6"));
        assert!(!is_app_source_path("/lib/x86_64-linux-gnu/libc.so.6"));
        assert!(!is_app_source_path("/nix/store/abc-glibc/lib/libc.so.6"));
        assert!(!is_app_source_path("/System/Library/Frameworks/CoreFoundation"));
        assert!(!is_app_source_path(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/error.rs"
        )));
        assert!(!is_app_frame(
            Some("crates/core/src/error.rs"),
            Some("laravel::error::Error::msg")
        ));
        assert!(!is_app_frame(None, Some("app::http::handlers::orders::show")));
    }

    #[test]
    fn a_git_dependency_path_starts_at_the_checkout() {
        assert_eq!(
            source_path("/home/taylor/.cargo/git/checkouts/sqlx-5a1b2c3d4e5f6a7b/f00ba12/sqlx-core/src/pool.rs"),
            "sqlx-5a1b2c3d4e5f6a7b/f00ba12/sqlx-core/src/pool.rs"
        );
        assert_eq!(
            source_path(r"C:\Users\taylor\.cargo\git\checkouts\sqlx-5a1b2c3d4e5f6a7b\f00ba12\sqlx-core\src\pool.rs"),
            r"sqlx-5a1b2c3d4e5f6a7b\f00ba12\sqlx-core\src\pool.rs"
        );
    }

    #[test]
    fn an_application_path_is_unchanged() {
        assert_eq!(source_path("src/console/mod.rs"), "src/console/mod.rs");
        assert_eq!(source_path(r"src\console\mod.rs"), r"src\console\mod.rs");
    }

    #[test]
    fn any_error_converts_into_a_server_error_that_keeps_its_message_and_type() {
        let error: Error = std::io::Error::other("disk full").into();

        assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(error.to_string(), "disk full");
        assert_eq!(error.type_name(), type_name::<std::io::Error>());
        assert!(error.is::<std::io::Error>());
    }

    #[test]
    fn the_alternate_format_writes_a_repeated_cause_once_and_keeps_one_that_only_ends_a_word() {
        let repeated = anyhow::Error::new(std::io::Error::other("no such table: posts"))
            .context("error returned from database: no such table: posts");
        let partial = anyhow::Error::new(std::io::Error::other("error")).context("network error");

        assert_eq!(
            format!("{:#}", Error::from(repeated)),
            "error returned from database: no such table: posts"
        );
        assert_eq!(format!("{:#}", Error::from(partial)), "network error: error");
    }

    #[test]
    fn abort_without_a_message_says_the_status_reason() {
        assert_eq!(abort(404).to_string(), "Not Found");
    }

    #[test]
    fn the_abort_macro_formats_messages() {
        fn store(name: &str) -> Result<()> {
            crate::abort!(409, "The name `{name}` is taken.");
        }
        fn store_with_arguments(name: &str) -> Result<()> {
            crate::abort!(409, "The name `{}` is taken.", name);
        }
        fn store_with_a_message(message: String) -> Result<()> {
            crate::abort!(StatusCode::CONFLICT, message);
        }

        for error in [
            store("taylor").unwrap_err(),
            store_with_arguments("taylor").unwrap_err(),
            store_with_a_message("The name `taylor` is taken.".to_owned()).unwrap_err(),
        ] {
            assert_eq!(error.status(), StatusCode::CONFLICT);
            assert_eq!(error.to_string(), "The name `taylor` is taken.");
        }
    }

    #[test]
    fn the_abort_macro_converts_into_the_functions_error_type() {
        #[derive(Debug)]
        struct AppError(Error);

        impl From<Error> for AppError {
            fn from(error: Error) -> Self {
                Self(error)
            }
        }

        fn update() -> std::result::Result<(), AppError> {
            crate::abort!(404);
        }

        assert_eq!(update().unwrap_err().0.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    #[should_panic(expected = "`42` isn't an HTTP status code")]
    fn abort_if_checks_the_status_even_when_it_passes() {
        let _ = abort_if(false, 42);
    }

    #[test]
    fn errors_know_where_they_were_made() {
        fn read() -> Result<()> {
            std::fs::read("/no/such/file")?;
            Ok(())
        }

        let line = line!();
        let errors = [
            (read().unwrap_err(), line - 4),
            (abort(404), line + 3),
            (None::<u8>.or_abort(404).unwrap_err(), line + 4),
            (crate::error::fail("broken"), line + 5),
        ];

        for (error, line) in errors {
            let location = error.location().unwrap();
            assert_eq!((location.file(), location.line()), (file!(), line), "{error}");
        }
    }

    #[test]
    fn context_explains_the_error_and_keeps_the_rest() {
        let line = line!() + 1;
        let error = Error::new(503, std::io::Error::other("disk full"))
            .with_header("retry-after", "30")
            .context("the invoice can't be saved")
            .context("checkout failed");

        assert_eq!(
            error.to_string(),
            "checkout failed: the invoice can't be saved: disk full"
        );
        assert_eq!(
            error.chain().map(ToString::to_string).collect::<Vec<_>>(),
            ["checkout failed", "the invoice can't be saved", "disk full"]
        );
        assert!(error.is::<std::io::Error>());
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.headers().unwrap()["retry-after"], "30");
        assert_eq!(error.location().unwrap().line(), line);
    }

    #[test]
    fn result_context_keeps_the_original_type_and_caller_location() {
        let line = line!() + 2;
        let error = std::result::Result::<(), _>::Err(std::io::Error::other("disk full"))
            .context("the upload can't be saved")
            .unwrap_err();

        assert_eq!(error.type_name(), std::any::type_name::<std::io::Error>());
        assert!(error.is::<std::io::Error>());
        assert_eq!(error.location().unwrap().line(), line);
        assert_eq!(error.to_string(), "the upload can't be saved: disk full");

        let with_line = line!() + 2;
        let error = std::result::Result::<(), _>::Err(std::io::Error::other("timed out"))
            .with_context(|| "couldn't reach gateway")
            .unwrap_err();

        assert_eq!(error.type_name(), std::any::type_name::<std::io::Error>());
        assert_eq!(error.location().unwrap().line(), with_line);
        assert_eq!(error.to_string(), "couldn't reach gateway: timed out");

        let existing_line = line!() + 1;
        let existing = Error::new(503, std::io::Error::other("busy")).with_header("retry-after", "10");
        let wrapped = std::result::Result::<(), Error>::Err(existing)
            .context("the request can't be fulfilled")
            .unwrap_err();

        assert_eq!(wrapped.type_name(), std::any::type_name::<std::io::Error>());
        assert_eq!(wrapped.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(wrapped.headers().unwrap()["retry-after"], "10");
        assert_eq!(wrapped.location().unwrap().line(), existing_line);
    }

    #[test]
    fn typed_context_keeps_the_original_type_name_and_downcasts_both_types() {
        #[derive(Debug)]
        struct Query(&'static str);

        impl fmt::Display for Query {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }

        impl StdError for Query {}

        let error = Error::wrap(std::io::Error::other("no such table"), Query("SELECT * FROM posts"));

        assert_eq!(error.type_name(), std::any::type_name::<std::io::Error>());
        assert!(error.is::<std::io::Error>());
        assert_eq!(error.downcast_ref::<Query>().unwrap().0, "SELECT * FROM posts");
        assert_eq!(error.to_string(), "SELECT * FROM posts");
    }
}

//! Reporting errors: the statuses that error types declare, the log line of a reported error, and
//! the reports a request records.

use std::cell::Cell;
use std::error::Error as StdError;
use std::sync::Arc;

use axum_core::body::Body;
use axum_core::response::{IntoResponse, Response};
use http::StatusCode;
use serde_json::Value;

use super::cloud::CloudReporter;
use super::panic;
use crate::error::Error;

pub type Report = Arc<dyn Fn(&Error) + Send + Sync>;
/// Whether an error is of a type, as [`Error::is`] tells.
pub type Matches = fn(&Error) -> bool;
/// The error of a type inside an error, as [`Error::downcast_ref`] finds it.
pub type Find = fn(&Error) -> Option<&(dyn StdError + 'static)>;

#[derive(Debug)]
pub struct __Status {
    pub of: fn(&Error) -> Option<(StatusCode, &(dyn StdError + 'static))>,
}
inventory::collect!(__Status);

/// The status an error's type derives with `#[status(..)]`, and the error of that type.
pub(crate) fn derived_status(error: &Error) -> Option<(StatusCode, &(dyn StdError + 'static))> {
    inventory::iter::<__Status>
        .into_iter()
        .find_map(|status| (status.of)(error))
}

/// Logs a reported error with its message as the line's message, and its type, location, and
/// causes as the line's fields. The causes are a JSON list, which the JSON log format writes as a
/// list, and an error without causes has no `causes` field.
pub(crate) fn log(error: &Error, console_rendered: bool) {
    let causes: Vec<Value> = error
        .chain()
        .skip(1)
        .map(|cause| crate::error::message(cause).into())
        .collect();
    // A panic has no caller location of its own, so its location is where it panicked...
    let location = error.location().map(crate::error::display_location).or_else(|| {
        error
            .downcast_ref::<panic::Panic>()?
            .location()
            .map(ToString::to_string)
    });
    let log = || {
        crate::foundation::telemetry::logging(error, || {
            tracing::error!(
                target: "laravel::errors",
                r#type = error.type_name(),
                location = location.map(tracing::field::display),
                causes = (!causes.is_empty()).then(|| tracing::field::display(serde_json::Value::Array(causes))),
                "{error}"
            )
        });
    };
    if console_rendered { log_rendered(log) } else { log() }
}

/// Logs the lines that `log` writes as lines the console printed already, so the stderr and stdout
/// log channels that write text leave them out.
pub fn log_rendered(log: impl FnOnce()) {
    CONSOLE_RENDERED.set(true);
    log();
    CONSOLE_RENDERED.set(false);
}

thread_local! {
    static CONSOLE_RENDERED: Cell<bool> = const { Cell::new(false) };
}

/// Whether the line that this thread is logging is one the console printed already, so
/// the stderr and stdout log channels that write text leave its line out. Log formatters run on the thread that
/// logs the event, so the line needs no field of its own to say so.
pub fn console_rendered() -> bool {
    CONSOLE_RENDERED.get()
}

#[derive(Clone, Default)]
pub struct RecordReports(pub Arc<std::sync::Mutex<Vec<Arc<Error>>>>);

// Not derived, since formatting the reports under their lock would format application errors...
impl std::fmt::Debug for RecordReports {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordReports").finish_non_exhaustive()
    }
}

/// Reports errors: decides whether an error is a failure, passes it to the application's
/// reporters, and logs it.
#[derive(Default)]
pub struct Reporter {
    statuses: Vec<(Find, StatusCode)>,
    ignored: Vec<Matches>,
    reporters: Vec<Report>,
    capture_backtraces: bool,
    cloud: Option<CloudReporter>,
}

impl Reporter {
    pub const fn new(
        statuses: Vec<(Find, StatusCode)>,
        ignored: Vec<Matches>,
        reporters: Vec<Report>,
        capture_backtraces: bool,
        cloud: Option<CloudReporter>,
    ) -> Self {
        Self {
            statuses,
            ignored,
            reporters,
            capture_backtraces,
            cloud,
        }
    }

    /// Whether new server errors and panics capture an unresolved backtrace outside debug mode:
    /// when the application asks for them, or while Laravel Cloud's error monitoring is on.
    #[must_use]
    pub const fn capture_backtraces(&self) -> bool {
        self.capture_backtraces || self.cloud.is_some()
    }

    /// Whether `error`'s type was registered with `dont_report`.
    #[must_use]
    pub(crate) fn is_ignored(&self, error: &Error) -> bool {
        self.ignored.iter().any(|ignored| ignored(error))
    }

    /// The status the error responds with, and the error whose type gave it, when its type did.
    pub fn status_of<'e>(&self, error: &'e Error) -> (StatusCode, Option<&'e (dyn StdError + 'static)>) {
        if let Some(status) = error.given_status() {
            return (status, None);
        }

        self.statuses
            .iter()
            .rev()
            .find_map(|(find, status)| Some((*status, find(error)?)))
            .or_else(|| derived_status(error))
            .map_or((StatusCode::INTERNAL_SERVER_ERROR, None), |(status, cause)| {
                (status, Some(cause))
            })
    }

    /// The client-facing message for `error`, using `debug` to decide whether server failures
    /// expose their message.
    #[must_use]
    pub fn public_message(&self, error: &Error, debug: bool) -> String {
        let (status, cause) = self.status_of(error);
        Self::public_message_for(error, status, cause, debug)
    }

    /// The client-facing message for `error`, given the `(status, cause)` already resolved by
    /// [`status_of`](Self::status_of).
    #[must_use]
    pub fn public_message_for(
        error: &Error,
        status: StatusCode,
        cause: Option<&(dyn StdError + 'static)>,
        debug: bool,
    ) -> String {
        use crate::error::ErrorInternals as _;

        // An error raised for the user shows its message, and any other failure doesn't...
        // Context is for developers, so a client error shows the message of the error that set its status...
        match (status.is_server_error(), cause) {
            (true, _) if !debug && error.is_abort() => error.without_context().to_string(),
            (true, _) if !debug => "Server Error".to_owned(),
            (true, _) => error.to_string(),
            (false, Some(cause)) => cause.to_string(),
            (false, None) => error.without_context().to_string(),
        }
    }

    pub fn report_with(&self, error: &Error, status: StatusCode, console_rendered: bool) -> bool {
        if !status.is_server_error() || self.is_ignored(error) {
            return false;
        }

        for report in &self.reporters {
            // A reporter's panic would escape every error boundary, so log it instead...
            if let Err(panicked) = panic::catch_unwind_sync(|| report(error)) {
                log(&panic::into_error(&*panicked), false);
            }
        }
        // Laravel Cloud's reporter runs last, so `stop` can only skip the log line...
        if let Some(cloud) = &self.cloud {
            match panic::catch_unwind_sync(|| cloud.report(error)) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(panicked) => log(&panic::into_error(&*panicked), false),
            }
        }
        log(error, console_rendered);

        true
    }

    pub(crate) fn report(&self, error: &Error) -> bool {
        self.report_with(error, self.status_of(error).0, false)
    }

    pub fn report_for_console(&self, error: &Error) {
        self.report_with(error, self.status_of(error).0, true);
    }
}

impl std::fmt::Debug for Reporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reporter")
            .field("statuses", &self.statuses.len())
            .field("ignored", &self.ignored.len())
            .field("reporters", &self.reporters.len())
            .field("capture_backtraces", &self.capture_backtraces)
            .field("cloud", &self.cloud.is_some())
            .finish()
    }
}

/// An error waiting to be rendered by the nearest response boundary.
#[derive(Debug, Clone)]
pub struct PendingError(pub Error);

/// Returning an error from a handler responds with its status. The error
/// boundary around the handler then reports and renders the error.
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = self.status();
        response.extensions_mut().insert(PendingError(self));
        response
    }
}

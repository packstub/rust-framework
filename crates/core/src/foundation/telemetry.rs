//! The tracing targets of the framework's own spans, and trace propagation between services.

/// Carries the active HTTP request's span in request extensions so route matching updates the
/// request span directly even when global middleware enters spans of its own.
#[derive(Clone, Debug)]
pub struct RequestSpan(pub tracing::Span);

/// An HTTP method as OpenTelemetry's semantic conventions record it.
#[derive(Debug)]
pub struct HttpMethod<'a> {
    /// `http.request.method`: the method, or `_OTHER` for a non-standard one.
    pub attribute: &'static str,
    /// `http.request.method_original`: a non-standard method as the request sent it.
    pub original: Option<&'a str>,
    /// The method in the span's name: the method, or `HTTP` for a non-standard one.
    pub name: &'static str,
}

pub fn http_method(raw: &str) -> HttpMethod<'_> {
    let standard = match raw {
        "GET" => "GET",
        "HEAD" => "HEAD",
        "POST" => "POST",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        "CONNECT" => "CONNECT",
        "TRACE" => "TRACE",
        other => {
            return HttpMethod {
                attribute: "_OTHER",
                original: Some(other),
                name: "HTTP",
            };
        }
    };

    HttpMethod {
        attribute: standard,
        original: None,
        name: standard,
    }
}

/// End `span`'s OpenTelemetry span immediately, so cloned handles held by detached background
/// tasks don't extend its duration. No-op when `opentelemetry` is disabled.
pub fn end_now(span: &tracing::Span) {
    #[cfg(feature = "opentelemetry")]
    propagation::end_now(span);
    #[cfg(not(feature = "opentelemetry"))]
    let _ = span;
}

pub fn untraced() -> tracing::Span {
    let span = tracing::debug_span!(target: UNTRACED_TARGET, "untraced");
    #[cfg(feature = "opentelemetry")]
    propagation::suppress(&span);

    span
}

pub fn duration_ms(elapsed: std::time::Duration) -> f64 {
    (elapsed.as_secs_f64() * 1_000_000.0).round() / 1000.0
}

/// The variables that carry `span`'s trace to a child process, `TRACEPARENT` and `TRACESTATE`, as
/// OpenTelemetry's environment carriers name them. Without the `opentelemetry` feature, there are
/// none.
pub fn trace_env(span: &tracing::Span) -> Vec<(String, String)> {
    #[cfg(feature = "opentelemetry")]
    return propagation::job_trace(span)
        .into_iter()
        .map(|(name, value)| (name.to_ascii_uppercase(), value))
        .collect();
    #[cfg(not(feature = "opentelemetry"))]
    {
        let _ = span;
        Vec::new()
    }
}

/// Continue the trace that the process's `TRACEPARENT` and `TRACESTATE` variables name, such as a
/// scheduled command's, when no span is active, so `span` is the root of the process's work.
pub fn continue_from_env(span: &tracing::Span) {
    #[cfg(feature = "opentelemetry")]
    if tracing::Span::current().is_none() {
        let carrier: std::collections::HashMap<String, String> = ["traceparent", "tracestate"]
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), std::env::var(name.to_ascii_uppercase()).ok()?)))
            .collect();
        propagation::continue_from(span, &carrier);
    }
    #[cfg(not(feature = "opentelemetry"))]
    let _ = span;
}

/// What a failed span exports about its failure: a low-cardinality `error.type` and a status
/// description that holds no application data, such as `database error 22P02`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub error_type: String,
    pub description: String,
    /// `db.response.status_code`: the database's or Redis's own code for the error.
    pub response_status_code: Option<String>,
}

impl Summary {
    pub fn new(error_type: impl Into<String>, description: impl Into<String>) -> Self {
        Self {
            error_type: error_type.into(),
            description: description.into(),
            response_status_code: None,
        }
    }

    /// An outgoing request's response that fails its span, such as `HTTP 404`.
    pub fn status(status: u16) -> Self {
        Self::new(status.to_string(), format!("HTTP {status}"))
    }

    /// A response that fails a request's span without an error, or with an abort that gives no
    /// message, described by the status's reason phrase, such as `Bad Gateway`.
    pub fn server_status(status: http::StatusCode) -> Self {
        Self::new(status.as_str(), status.canonical_reason().unwrap_or("Unknown Status"))
    }

    /// A command or process that exited with a failing code without an error.
    pub fn exit_code(code: i64) -> Self {
        Self::new(code.to_string(), format!("exited with code {code}"))
    }

    #[must_use]
    pub fn with_response_status_code(mut self, code: impl Into<String>) -> Self {
        self.response_status_code = Some(code.into());
        self
    }
}

/// Reads the [`Summary`] of a framework error type, such as `DatabaseError`, from one error in a
/// chain. Each crate registers one for the errors it owns, with `inventory::submit!`.
#[derive(Debug)]
pub struct Summarizer(pub fn(&(dyn std::error::Error + 'static)) -> Option<Summary>);

inventory::collect!(Summarizer);

/// A JSON error can quote the value it couldn't encode or decode, so it exports only that it was
/// a JSON error.
fn json_summary(error: &(dyn std::error::Error + 'static)) -> Option<Summary> {
    error
        .is::<serde_json::Error>()
        .then(|| Summary::new("json", "JSON error"))
}

inventory::submit! { Summarizer(json_summary) }

/// A failure that [`fail`] can export: an [`Error`](crate::Error), any standard error, or a
/// [`Summary`] for a failure without an error. The `error` module implements it for errors.
pub trait Failure {
    /// The summary of the first framework error in the failure's chain, or, for an application's
    /// own error, `_OTHER` and its message, which the application wrote.
    fn summary(&self) -> Summary;
}

impl Failure for Summary {
    fn summary(&self) -> Summary {
        self.clone()
    }
}

std::thread_local! {
    static LOGGING: std::cell::RefCell<Option<Logged>> = const { std::cell::RefCell::new(None) };
}

/// The failure that a framework log line being emitted is about: its text, which the local log
/// shows, and the summary that a span event exports in its place.
#[derive(Clone, Debug)]
pub struct Logged {
    pub texts: Vec<String>,
    pub summary: Summary,
}

/// Emit the framework log lines in `log` about `failure`. A span event made from one of them
/// exports the failure's summary as its `error` field, and in place of the failure's text in its
/// message. The local log still shows the whole failure.
pub fn logging<R>(failure: &(impl Failure + std::fmt::Display + ?Sized), log: impl FnOnce() -> R) -> R {
    let texts = vec![format!("{failure:#}"), failure.to_string()];

    logging_texts(texts, failure.summary(), log)
}

/// [`logging`], for a failure known by its text and summary, such as a Redis reply's.
pub fn logging_text<R>(text: String, summary: Summary, log: impl FnOnce() -> R) -> R {
    logging_texts(vec![text], summary, log)
}

fn logging_texts<R>(texts: Vec<String>, summary: Summary, log: impl FnOnce() -> R) -> R {
    let previous = LOGGING.with(|current| current.replace(Some(Logged { texts, summary })));
    let result = log();
    LOGGING.with(|current| *current.borrow_mut() = previous);

    result
}

/// The failure of the framework log line being emitted, set by [`logging`].
pub fn logged() -> Option<Logged> {
    LOGGING.with(|current| current.borrow().clone())
}

/// Mark `span` as failed. This is the only code that fails a span: it records the status,
/// `error.type`, and a description from the failure's [`Summary`], so a framework error never
/// exports its message, which can hold bound values, addresses, or response bodies. The full
/// error still reaches the logs and error reporting.
pub fn fail(span: &tracing::Span, failure: &(impl Failure + ?Sized)) {
    span.record("otel.status_code", "error");
    #[cfg(feature = "opentelemetry")]
    {
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;

        let summary = failure.summary();
        span.set_attribute("error.type", summary.error_type);
        // Only a query's or command's own span records the database's code, not a request it fails...
        let own = span
            .metadata()
            .is_some_and(|metadata| matches!(metadata.target(), DB_TARGET | REDIS_TARGET));
        if let Some(code) = summary.response_status_code.filter(|_| own) {
            span.set_attribute("db.response.status_code", code);
        }
        span.set_status(opentelemetry::trace::Status::error(summary.description));
    }
    #[cfg(not(feature = "opentelemetry"))]
    let _ = failure;
}

/// Rename `span` once its final name is known, such as a request's route. Sentry reads the name
/// from the span's `sentry.name` field, and OpenTelemetry from the exported span.
pub fn rename(span: &tracing::Span, name: String) {
    span.record("sentry.name", name.as_str());
    #[cfg(feature = "opentelemetry")]
    {
        use opentelemetry::trace::TraceContextExt as _;
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;

        span.context().span().update_name(name);
    }
}

pub const REQUEST_TARGET: &str = "laravel::request";

pub const TICK_TARGET: &str = "laravel::tick";

pub const COMMAND_TARGET: &str = "laravel::console";

pub const SCHEDULE_TARGET: &str = "laravel::schedule";

pub const QUEUE_TARGET: &str = "laravel::queue";

pub const WORKFLOW_TARGET: &str = "laravel::workflow";

pub const DB_TARGET: &str = "laravel::db";

pub const CACHE_TARGET: &str = "laravel::cache";

pub const REDIS_TARGET: &str = "laravel::redis";

pub const MAIL_TARGET: &str = "laravel::mail";

pub const SMS_TARGET: &str = "laravel::sms";

pub const UNTRACED_TARGET: &str = "laravel::untraced";

#[cfg(feature = "opentelemetry")]
#[doc(hidden)]
pub use self::propagation::{continue_from, continue_trace, job_trace, propagate};

#[cfg(feature = "opentelemetry")]
mod propagation {
    use std::collections::HashMap;

    use http::{HeaderMap, HeaderName, HeaderValue};
    use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
    use opentelemetry::trace::TraceContextExt;
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use tracing::Span;
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    pub fn end_now(span: &Span) {
        let context = span.context();
        let otel_span = context.span();
        if otel_span.is_recording() {
            otel_span.end();
        }
    }

    pub fn continue_trace(span: &Span, headers: &HeaderMap) {
        continue_from(span, &Headers(headers));
    }

    pub fn propagate(span: &Span, headers: &mut HeaderMap) {
        TraceContextPropagator::new().inject_context(&span.context(), &mut OutgoingHeaders(headers));
    }

    pub fn job_trace(span: &Span) -> HashMap<String, String> {
        let mut trace = HashMap::new();
        TraceContextPropagator::new().inject_context(&span.context(), &mut trace);
        trace.retain(|_, value| !value.is_empty());

        trace
    }

    pub(crate) fn suppress(span: &Span) {
        let _ = span.set_parent(opentelemetry::Context::new().with_telemetry_suppressed());
    }

    pub fn continue_from(span: &Span, carrier: &dyn Extractor) {
        let parent = TraceContextPropagator::new().extract(carrier);
        if parent.span().span_context().is_valid() {
            let _ = span.set_parent(parent);
        }
    }

    struct Headers<'a>(&'a HeaderMap);

    impl Extractor for Headers<'_> {
        fn get(&self, key: &str) -> Option<&str> {
            self.0.get(key).and_then(|value| value.to_str().ok())
        }

        fn keys(&self) -> Vec<&str> {
            self.0.keys().map(HeaderName::as_str).collect()
        }
    }

    struct OutgoingHeaders<'a>(&'a mut HeaderMap);

    impl Injector for OutgoingHeaders<'_> {
        fn set(&mut self, key: &str, value: String) {
            // A trace without vendor state has an empty `tracestate`, so leave the header out...
            if value.is_empty() {
                return;
            }
            if let (Ok(name), Ok(value)) = (HeaderName::try_from(key), HeaderValue::try_from(value)) {
                self.0.insert(name, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_errors_summarize_without_their_values() {
        let parsed = serde_json::from_str::<u64>(r#""secret""#).unwrap_err();
        let custom = <serde_json::Error as serde::de::Error>::custom("secret");
        let encoded = serde_json::to_string(&std::collections::HashMap::from([((1, 2), 3)])).unwrap_err();

        for error in [parsed, custom, encoded] {
            let summary = json_summary(&error).unwrap();
            assert_eq!(
                (summary.error_type.as_str(), summary.description.as_str()),
                ("json", "JSON error")
            );
        }
    }
}

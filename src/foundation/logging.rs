use std::fmt;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::PoisonError;

use serde_json::{Map, Value};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Metadata, Subscriber};
use tracing_appender::non_blocking::{NonBlocking, WorkerGuard};
use tracing_appender::rolling::{self, Rotation};
use tracing_log::{AsLog, AsTrace, NormalizeEvent};
use tracing_subscriber::field::{RecordFields, VisitOutput};
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::fmt::format::{DefaultVisitor, JsonVisitor, Writer};
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, FormattedFields};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer, Registry};

use super::Application;
use super::telemetry::{
    CACHE_TARGET, COMMAND_TARGET, DB_TARGET, MAIL_TARGET, QUEUE_TARGET, REDIS_TARGET, REQUEST_TARGET, SCHEDULE_TARGET,
    SMS_TARGET, TICK_TARGET, UNTRACED_TARGET, WORKFLOW_TARGET,
};
use crate::config::app::Environment;
use crate::config::logging::{Destination, LogChannel, LogFormat, Logging};
use crate::context::{Context, Internals, RequestState};

pub(super) type BoxedLayer = Box<dyn Layer<Registry> + Send + Sync>;

/// Extra destinations for log events, alongside the configured channels.
///
/// Each destination is a `tracing` [`Layer`], such as Sentry's.
///
/// ```no_run
/// # fn sentry_layer() -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync { tracing_subscriber::layer::Identity::new() }
/// use tracing_subscriber::Layer;
/// use tracing_subscriber::filter::LevelFilter;
///
/// laravel::Application::configure().with_logging(|logging, _| {
///     logging.layer(sentry_layer().with_filter(LevelFilter::ERROR));
/// });
/// ```
///
/// Service providers can add layers too, so a package can bring its own.
#[derive(Default)]
pub struct LogLayers {
    layers: Vec<BoxedLayer>,
    #[cfg(feature = "opentelemetry")]
    tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    #[cfg(feature = "opentelemetry")]
    ignore_incoming_traces: bool,
}

impl LogLayers {
    /// Send log events to this layer as well as the configured channels.
    ///
    /// To choose which events the layer gets, such as only errors, filter the layer itself.
    pub fn layer<L>(&mut self, layer: L) -> &mut Self
    where
        L: Layer<Registry> + Send + Sync + 'static,
    {
        self.layers.push(Box::new(layer));
        self
    }

    /// Export spans to this OpenTelemetry tracer provider, instead of the OTLP exporter that the
    /// `OTEL_*` variables configure.
    ///
    /// Dropping the logger's [guard](LogGuard) shuts the provider down, which exports the spans it
    /// still holds.
    ///
    /// [`Application::run`](crate::Application::run) installs the logger before its Tokio runtime
    /// starts, and a batch exporter runs on its own thread. An exporter that needs a Tokio runtime,
    /// such as OTLP over gRPC with `tonic`, therefore panics.
    ///
    /// ```no_run
    /// use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    ///
    /// let exporter = InMemorySpanExporter::default();
    /// let provider = SdkTracerProvider::builder().with_simple_exporter(exporter).build();
    ///
    /// laravel::Application::configure().with_logging(|logging, _| {
    ///     logging.tracer_provider(provider);
    /// });
    /// ```
    #[cfg(feature = "opentelemetry")]
    pub fn tracer_provider(&mut self, provider: opentelemetry_sdk::trace::SdkTracerProvider) -> &mut Self {
        self.tracer_provider = Some(provider);
        self
    }

    /// Sets whether incoming HTTP requests continue the trace named in their W3C `traceparent`
    /// and `tracestate` headers.
    ///
    /// Defaults to `true`, so requests from other instrumented services join the caller's trace.
    /// Pass `false` on applications exposed directly to untrusted clients so callers cannot
    /// choose trace IDs, influence `parentbased_*` sampling decisions, or inject `tracestate`
    /// values that propagate to outgoing requests.
    ///
    /// ```no_run
    /// laravel::Application::configure().with_logging(|logging, _| {
    ///     logging.continue_incoming_traces(false);
    /// });
    /// ```
    #[cfg(feature = "opentelemetry")]
    pub fn continue_incoming_traces(&mut self, enabled: bool) -> &mut Self {
        self.ignore_incoming_traces = !enabled;
        self
    }

    #[cfg(feature = "opentelemetry")]
    pub(super) fn continues_incoming_traces(&self) -> bool {
        !self.ignore_incoming_traces
    }
}

impl fmt::Debug for LogLayers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogLayers")
            .field("layers", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// Keeps the logger writing until it's dropped.
///
/// Background threads write the log lines, and dropping the guard flushes them. With the
/// `opentelemetry` feature, dropping the guard also exports the spans that are still waiting.
/// Hold the guard for as long as the application runs.
#[derive(Debug)]
#[must_use = "logs stop being written when the guard is dropped"]
pub struct LogGuard {
    #[cfg(feature = "opentelemetry")]
    tracer_provider: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
    #[expect(dead_code, reason = "they flush when dropped")]
    writers: Vec<WorkerGuard>,
}

// Export spans before the writers flush, so their lines include any export failure...
#[cfg(feature = "opentelemetry")]
impl Drop for LogGuard {
    fn drop(&mut self) {
        if let Some(provider) = &self.tracer_provider {
            super::opentelemetry::shut_down(provider);
        }
    }
}

/// Why the logger couldn't be installed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LoggingError {
    /// The `daily` channel's directory can't be written.
    #[error("log files can't be written in `{}`", path.display())]
    Files {
        /// The directory.
        path: PathBuf,
        /// Why the directory can't be written.
        source: rolling::InitError,
    },
    /// The process already has a `tracing` subscriber, such as one a test installed.
    #[error("a logger is already installed")]
    AlreadyInstalled,
    /// The OpenTelemetry exporter's configuration is invalid, such as an endpoint that isn't a URL.
    #[cfg(feature = "opentelemetry")]
    #[error("traces can't be exported to OpenTelemetry")]
    OpenTelemetry(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl Application {
    /// Install the application's logger.
    ///
    /// From then on, the logger writes every `tracing` event from the application and its packages
    /// to each configured channel, and sends the event to the layers added with
    /// [`with_logging`](super::ApplicationBuilder::with_logging). [`Application::run`] installs the
    /// logger for every command.
    ///
    /// With the `opentelemetry` feature, the logger also exports spans when the
    /// [`opentelemetry`](crate::config::Config::opentelemetry) section enables exporting, or when
    /// the application set a [tracer provider](LogLayers::tracer_provider).
    ///
    /// # Errors
    ///
    /// Returns an error when the `daily` channel can't write to its directory, when the
    /// OpenTelemetry exporter's configuration is invalid, or when the process already has a
    /// `tracing` subscriber.
    pub fn init_logging(&self) -> Result<LogGuard, LoggingError> {
        let config = &self.config().logging;
        let mut layers = Vec::with_capacity(config.channels.len());
        let mut writers = Vec::with_capacity(config.channels.len());

        for channel in &config.channels {
            let (writer, guard, ansi) = self.writer(channel, config)?;
            layers.push(channel_layer(channel, config, writer, ansi, &self.config().app.env));
            writers.push(guard);
        }

        let pending = self
            .log_layers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        layers.extend(pending.layers);

        #[cfg(feature = "opentelemetry")]
        let tracer_provider = match pending.tracer_provider {
            Some(provider) => Some(provider),
            None => super::opentelemetry::exporter(self.config())?,
        };
        #[cfg(feature = "opentelemetry")]
        if let Some(provider) = &tracer_provider {
            layers.push(super::opentelemetry::layer(provider, self.config()));
        }

        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layers))
            .map_err(|_| LoggingError::AlreadyInstalled)?;
        // An application that installed its own `log` logger keeps receiving `log` records there...
        if log::set_logger(&LogBridge).is_ok() {
            log::set_max_level(LevelFilter::current().as_log());
        }

        Ok(LogGuard {
            #[cfg(feature = "opentelemetry")]
            tracer_provider,
            writers,
        })
    }

    fn writer(&self, channel: &LogChannel, config: &Logging) -> Result<(NonBlocking, WorkerGuard, bool), LoggingError> {
        Ok(match channel.destination {
            Destination::Stderr => {
                let (writer, guard) = tracing_appender::non_blocking(std::io::stderr());
                (writer, guard, use_ansi(std::io::stderr().is_terminal()))
            }
            Destination::Stdout => {
                let (writer, guard) = tracing_appender::non_blocking(std::io::stdout());
                (writer, guard, use_ansi(std::io::stdout().is_terminal()))
            }
            Destination::LaravelCloudSocket => {
                let socket = crate::foundation::cloud::Socket::new(&self.config().cloud.socket);
                let (writer, guard) = tracing_appender::non_blocking(socket);
                (writer, guard, false)
            }
            Destination::Daily => {
                let path = self.config().app.base_path.join(&config.path);
                let files = rolling::Builder::new()
                    .rotation(Rotation::DAILY)
                    .filename_prefix("laravel")
                    .filename_suffix("log")
                    .max_log_files(config.days)
                    .build(&path)
                    .map_err(|source| LoggingError::Files { path, source })?;

                let (writer, guard) = tracing_appender::non_blocking(files);
                (writer, guard, false)
            }
        })
    }
}

/// Sends records from crates that use `log`, such as sqlx, to the logger.
///
/// tracing-log's bridge answers `enabled` by asking the subscriber, and each channel's filter records its decision
/// for the next span or event. `log::log_enabled!` has no next event, so the next event whose callsite is always
/// enabled finds those decisions, and the channels that rejected the check skip it
/// (<https://github.com/tokio-rs/tracing/issues/2519>). sqlx makes that check after every query. This bridge checks
/// only the level, and lets each record's dispatch run the filters before the event that consumes their decisions.
struct LogBridge;

impl log::Log for LogBridge {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level().as_trace() <= LevelFilter::current()
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            // Always `Ok`: it dispatches rather than writes...
            let _ = tracing_log::format_trace(record);
        }
    }

    fn flush(&self) {}
}

fn use_ansi(is_terminal: bool) -> bool {
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    std::env::var_os("FORCE_COLOR").map_or(is_terminal, |value| value != "0")
}

fn channel_layer(
    channel: &LogChannel,
    config: &Logging,
    writer: NonBlocking,
    ansi: bool,
    env: &Environment,
) -> BoxedLayer {
    // Retain work spans at every channel level so warning-only channels keep their fields...
    // Request metadata is rendered lazily from `Context` inside `WithContext` and `JsonLine`, so...
    // channels exclude the framework's `request` span just like operation spans; when no...
    // OpenTelemetry or custom layer is active, requests pay zero span overhead...
    let level = channel.level.as_ref().unwrap_or(&config.level);
    let filter = EnvFilter::new(level.as_str())
        // Work spans are INFO, and the exclusion filter never raises a level: with these hints, `tracing` turns...
        // off every callsite above the channels' levels for good, instead of asking the filters on each call...
        .or(
            filter_fn(|metadata| metadata.is_span() && work_span(metadata).is_some())
                .with_max_level_hint(LevelFilter::INFO),
        )
        .and(
            filter_fn(|metadata| !is_operation_span(metadata) && !is_request_span(metadata))
                .with_max_level_hint(LevelFilter::TRACE),
        );
    let layer = tracing_subscriber::fmt::layer().with_writer(writer);
    let console = matches!(channel.destination, Destination::Stderr | Destination::Stdout);
    let format = channel.format.unwrap_or(config.format);

    // Laravel Cloud reads JSON lines, whatever the channel's format...
    if channel.destination == Destination::LaravelCloudSocket || format == LogFormat::Json {
        return layer
            .fmt_fields(JsonChannelFields)
            .event_format(JsonLine)
            .with_filter(filter)
            .boxed();
    }

    let layer = layer.with_ansi(ansi).event_format(WithContext {
        // Set ANSI on the format too because WithContext may write through a non-terminal buffer...
        format: tracing_subscriber::fmt::format().with_ansi(ansi),
        ansi,
        console,
        lean_requests: env.is_local() && console,
    });
    // Use a field-format type per destination to avoid sharing cached span fields between channels...
    match channel.destination {
        Destination::Stderr => layer.fmt_fields(ChannelFields::<0>).with_filter(filter).boxed(),
        Destination::Stdout => layer.fmt_fields(ChannelFields::<1>).with_filter(filter).boxed(),
        Destination::Daily => layer.fmt_fields(ChannelFields::<2>).with_filter(filter).boxed(),
        Destination::LaravelCloudSocket => unreachable!("the socket's lines are always JSON"),
    }
}

struct WithContext<F> {
    format: F,
    ansi: bool,
    console: bool,
    lean_requests: bool,
}

impl<S, N, F> FormatEvent<S, N> for WithContext<F>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    N: for<'writer> FormatFields<'writer> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        if self.console && crate::errors::report::console_rendered() {
            return Ok(());
        }

        let fields = event.metadata().fields();
        if self.lean_requests
            && event.metadata().target() == REQUEST_TARGET
            && matches!(*event.metadata().level(), tracing::Level::INFO | tracing::Level::DEBUG)
            && fields.field("status").is_some()
            && fields.field("duration_ms").is_some()
            && fields.field("message").is_some()
        {
            let mut message = RequestMessage(String::new());
            event.record(&mut message);
            return message.write(writer, self.ansi);
        }

        let context = Context::current();
        let request = context.as_ref().and_then(|context| context.request());
        let values = context
            .as_ref()
            .map(Context::values)
            .filter(|values| !values.logged.is_empty());

        if request.is_none() && values.is_none() {
            return self.format.format_event(ctx, writer, event);
        }

        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());

        let ansi = self.ansi;
        let now = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%S%.6fZ");
        styled(&mut writer, ansi, "2", now)?;
        writer.write_char(' ')?;

        let level = *metadata.level();
        let color = match level {
            tracing::Level::TRACE => "35",
            tracing::Level::DEBUG => "34",
            tracing::Level::INFO => "32",
            tracing::Level::WARN => "33",
            tracing::Level::ERROR => "31",
        };
        styled(&mut writer, ansi, color, format_args!("{level:>5}"))?;
        writer.write_char(' ')?;

        let mut saw_span = false;
        if let Some(request) = request {
            write_request_span(&mut writer, request, ansi)?;
            saw_span = true;
        }
        if let Some(scope) = ctx.event_scope() {
            for span in scope.from_root() {
                styled(&mut writer, ansi, "1", span.name())?;
                let ext = span.extensions();
                if let Some(fields) = ext.get::<FormattedFields<N>>()
                    && !fields.is_empty()
                {
                    styled(&mut writer, ansi, "1", '{')?;
                    write!(writer, "{fields}")?;
                    styled(&mut writer, ansi, "1", '}')?;
                }
                styled(&mut writer, ansi, "2", ':')?;
                saw_span = true;
            }
        }
        if saw_span {
            writer.write_char(' ')?;
        }

        styled(&mut writer, ansi, "2", format_args!("{}:", metadata.target()))?;
        writer.write_char(' ')?;

        ctx.format_fields(writer.by_ref(), event)?;

        if let Some(values) = values {
            for (key, value) in &values.logged {
                let key = if key.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.')) {
                    key.clone()
                } else {
                    serde_json::to_string(key).map_err(|_| fmt::Error)?
                };
                writer.write_char(' ')?;
                write_field(&mut writer, ansi, &key, value)?;
            }
        }
        writeln!(writer)
    }
}

/// Writes `text` in the ANSI style `code`, such as `2` for dim, when `ansi` is on.
fn styled(writer: &mut Writer<'_>, ansi: bool, code: &str, text: impl fmt::Display) -> fmt::Result {
    if ansi {
        write!(writer, "\x1b[{code}m{text}\x1b[0m")
    } else {
        write!(writer, "{text}")
    }
}

fn write_field(writer: &mut Writer<'_>, ansi: bool, key: &str, value: impl fmt::Display) -> fmt::Result {
    styled(writer, ansi, "3", key)?;
    styled(writer, ansi, "2", '=')?;
    write!(writer, "{value}")
}

fn write_request_span(writer: &mut Writer<'_>, request: &RequestState, ansi: bool) -> fmt::Result {
    styled(writer, ansi, "1", "request{")?;
    let fields = [
        request.id().map(|id| ("id", id)),
        Some(("method", request.method().as_str())),
        Some(("path", request.path())),
        request.route().map(|route| ("route", route.uri.as_str())),
    ];
    for (index, (key, value)) in fields.into_iter().flatten().enumerate() {
        if index > 0 {
            writer.write_char(' ')?;
        }
        write_field(writer, ansi, key, format_args!("{value:?}"))?;
    }
    styled(writer, ansi, "1", '}')?;
    styled(writer, ansi, "2", ':')
}

struct RequestMessage(String);

impl RequestMessage {
    fn write(&self, mut writer: Writer<'_>, ansi: bool) -> fmt::Result {
        let mut parts = self.0.rsplitn(3, ' ');
        let (Some(duration), Some(status), Some(request)) = (parts.next(), parts.next(), parts.next()) else {
            return writeln!(writer, "{}", self.0);
        };
        let Some((method, path)) = request.split_once(' ') else {
            return writeln!(writer, "{}", self.0);
        };
        use crate::console::color::Colors;
        use crate::console::theme::Tone;

        let tone = match status.as_bytes() {
            [b'2', _, _] => Some(Tone::Success),
            [b'3', _, _] => Some(Tone::Info),
            [b'4', _, _] => Some(Tone::Warning),
            [b'5', _, _] => Some(Tone::Error),
            _ => None,
        };
        let colors = Colors::detect(&console::Term::stderr(), ansi);
        let status = tone.map_or_else(|| status.to_owned(), |tone| tone.paint(status, colors));
        let method = Tone::Accent.paint(format!("{method:<7}"), colors);
        let duration = Tone::Muted.paint(duration, colors);
        writeln!(writer, "{method} {status}  {path}  {duration}")
    }
}

impl tracing::field::Visit for RequestMessage {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "message" {
            self.0 = value.to_owned();
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

/// How a text channel formats fields: as `fmt`'s default does, without the
/// [OpenTelemetry fields](is_telemetry_field), and as a type of its own.
/// Layers whose field formats have the same type share each span's
/// formatted fields. Each of those layers appends a field recorded later,
/// such as the request's route, to the shared fields, so the field would
/// appear once for every channel. Each destination has its own type, and
/// `try_create` checks that each destination has at most one channel.
/// Channels that share a destination, such as named files, would need
/// another approach.
struct ChannelFields<const CHANNEL: usize>;

impl<'writer, const CHANNEL: usize> FormatFields<'writer> for ChannelFields<CHANNEL> {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut visitor = DefaultVisitor::new(writer, true);
        fields.record(&mut WithoutTelemetry(&mut Quoted(&mut visitor)));
        visitor.finish()
    }

    fn add_fields(
        &self,
        current: &'writer mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        let is_empty = current.fields.is_empty();
        let mut visitor = DefaultVisitor::new(current.as_writer(), is_empty);
        fields.record(&mut WithoutTelemetry(&mut Quoted(&mut visitor)));
        visitor.finish()
    }
}

/// Quotes a `%` or `?` value when it's empty or has a space or `=`, as `step="charge card"`, so
/// every `key=value` pair parses back. `fmt` already quotes plain strings, and leaves these bare.
/// A value that's already quoted, or a list or object, such as a reported error's causes, stays
/// as it is.
struct Quoted<'a, V>(&'a mut V);

// Numbers, booleans, and bytes reach `record_debug` through `Visit`'s defaults, and never need quotes...
impl<V: tracing::field::Visit> tracing::field::Visit for Quoted<'_, V> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.record_str(field, value);
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        self.0.record_error(field, value);
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            return self.0.record_debug(field, value);
        }
        let mut text = String::with_capacity(64);
        let _ = fmt::Write::write_fmt(&mut text, format_args!("{value:?}"));
        let structured = text.starts_with(['"', '[', '{']);
        if !structured && (text.is_empty() || text.contains(|c: char| c.is_whitespace() || c == '=')) {
            self.0.record_str(field, &text);
        } else {
            self.0.record_debug(field, &format_args!("{text}"));
        }
    }
}

struct JsonChannelFields;

impl<'writer> FormatFields<'writer> for JsonChannelFields {
    fn format_fields<R: RecordFields>(&self, mut writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut object = String::new();
        let mut visitor = JsonVisitor::new(&mut object);
        fields.record(&mut WithoutTelemetry(&mut visitor));
        visitor.finish()?;

        writer.write_str(&object)
    }

    fn add_fields(
        &self,
        current: &'writer mut FormattedFields<Self>,
        fields: &tracing::span::Record<'_>,
    ) -> fmt::Result {
        let mut added = String::new();
        self.format_fields(Writer::new(&mut added), fields)?;
        if added == "{}" {
            return Ok(());
        }
        if current.fields.is_empty() {
            current.fields = added;
            return Ok(());
        }

        let parse = |object: &str| serde_json::from_str::<Map<String, Value>>(object);
        let mut object = parse(&current.fields).map_err(|_| fmt::Error)?;
        object.extend(parse(&added).map_err(|_| fmt::Error)?);
        current.fields = serde_json::to_string(&object).map_err(|_| fmt::Error)?;

        Ok(())
    }
}

/// Writes an event as one JSON object, for the `json` format and Laravel Cloud's socket:
///
/// ```json
/// {"time":"2026-11-26T01:34:45.210307Z","level":"error","message":"…","target":"laravel::errors",
///  "error":{"type":"…","location":"src/routes/api.rs:10:13","causes":["…"]},
///  "request":{"id":"…","cloud_request_id":"…","method":"GET","path":"/api/users","route":"/api/users"},
///  "fields":{"order_id":7},"context":{"tenant":"acme"}}
/// ```
///
/// The level is `trace`, `debug`, `info`, `warning`, or `error`. A reported error's type, location,
/// and causes are its `error`. Each span of the work the event belongs to, a `request`, `command`,
/// `job`, `scheduled_task`, `tick`, or `workflow` (with any active `step` folded in), is an object
/// of its own, which gives the work's name as `name`, and a request's object has its
/// `Cloud-Request-ID` header as `cloud_request_id`. The event's other spans are in `spans`, by
/// name. The event's own fields are its `fields`, and the [context's values](crate::context::add)
/// are its `context`. Empty objects are left out.
///
/// A JSON line is for a log collector rather than a reader, so the line of an error that the
/// console printed is written too, unlike the text format's.
struct JsonLine;

/// How a framework work span maps onto a top-level JSON object.
struct WorkSpan {
    target: &'static str,
    span: &'static str,
    object: &'static str,
    name_field: Option<&'static str>,
    omit: &'static [&'static str],
    /// The namespace the span's fields share, such as `workflow.`, which the object's keys leave
    /// out because the object is already named after it.
    prefix: &'static str,
}

/// Framework work spans, shared between `channel_layer`'s span-retention filter and `JsonLine`.
const WORK_SPANS: &[WorkSpan] = &[
    WorkSpan {
        target: COMMAND_TARGET,
        span: "command",
        object: "command",
        name_field: Some("command"),
        omit: &[],
        prefix: "",
    },
    WorkSpan {
        target: QUEUE_TARGET,
        span: "job",
        object: "job",
        name_field: Some("job"),
        omit: &[],
        prefix: "",
    },
    WorkSpan {
        target: SCHEDULE_TARGET,
        span: "scheduled_task",
        object: "scheduled_task",
        name_field: Some("task"),
        omit: &[],
        prefix: "",
    },
    WorkSpan {
        target: TICK_TARGET,
        span: "tick",
        object: "tick",
        name_field: Some("tick"),
        omit: &[],
        prefix: "",
    },
    WorkSpan {
        target: WORKFLOW_TARGET,
        span: "workflow",
        object: "workflow",
        name_field: Some("name"),
        omit: &[],
        prefix: "workflow.",
    },
    WorkSpan {
        target: WORKFLOW_TARGET,
        span: "step",
        object: "workflow",
        name_field: None,
        omit: &["run", "name"],
        prefix: "workflow.",
    },
];

fn work_span(metadata: &Metadata<'_>) -> Option<&'static WorkSpan> {
    WORK_SPANS
        .iter()
        .find(|work| work.target == metadata.target() && work.span == metadata.name())
}

impl<S, N> FormatEvent<S, N> for JsonLine
where
    S: Subscriber + for<'span> LookupSpan<'span>,
    N: for<'writer> FormatFields<'writer> + 'static,
{
    fn format_event(&self, ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let level = match *metadata.level() {
            tracing::Level::TRACE => "trace",
            tracing::Level::DEBUG => "debug",
            tracing::Level::INFO => "info",
            tracing::Level::WARN => "warning",
            tracing::Level::ERROR => "error",
        };

        let mut fields = event_fields(event);
        let message = fields
            .shift_remove("message")
            .unwrap_or_else(|| Value::String(String::new()));
        let mut error = Map::new();
        if metadata.target() == "laravel::errors" {
            for key in ["type", "location", "causes"] {
                if let Some(value) = fields.shift_remove(key) {
                    error.insert(key.into(), value);
                }
            }
        }

        let mut line = Map::new();
        line.insert(
            "time".into(),
            jiff::Timestamp::now()
                .strftime("%Y-%m-%dT%H:%M:%S%.6fZ")
                .to_string()
                .into(),
        );
        line.insert("level".into(), level.into());
        line.insert("message".into(), message);
        line.insert("target".into(), metadata.target().into());
        #[cfg(feature = "opentelemetry")]
        if let Some((trace_id, span_id)) = trace_ids() {
            line.insert("trace_id".into(), trace_id.into());
            line.insert("span_id".into(), span_id.into());
        }
        if !error.is_empty() {
            line.insert("error".into(), error.into());
        }

        let context = Context::current();
        if let Some(request) = context.as_ref().and_then(|context| context.request()) {
            let mut work = Map::new();
            if let Some(id) = request.id() {
                work.insert("id".into(), id.into());
            }
            if let Some(cloud_id) = request.cloud_request_id() {
                work.insert("cloud_request_id".into(), cloud_id.into());
            }
            work.insert("method".into(), request.method().as_str().into());
            work.insert("path".into(), request.path().into());
            if let Some(route) = request.route() {
                work.insert("route".into(), route.uri.as_str().into());
            }
            line.insert("request".into(), work.into());
        }
        let mut spans = Map::new();
        for span in ctx.event_scope().into_iter().flat_map(|scope| scope.from_root()) {
            let mut span_fields = span
                .extensions()
                .get::<FormattedFields<N>>()
                .and_then(|fields| serde_json::from_str::<Map<String, Value>>(fields).ok())
                .unwrap_or_default();
            let Some(spec) = work_span(span.metadata()) else {
                spans.insert(span.name().to_owned(), Value::Object(span_fields));
                continue;
            };

            if !spec.prefix.is_empty() {
                span_fields = span_fields
                    .into_iter()
                    .map(|(key, value)| match key.strip_prefix(spec.prefix) {
                        Some(key) => (key.to_owned(), value),
                        None => (key, value),
                    })
                    .collect();
            }
            for field in spec.omit {
                span_fields.shift_remove(*field);
            }
            if spec.object != spec.span
                && let Some(Value::Object(parent)) = line.get_mut(spec.object)
            {
                parent.extend(span_fields);
                continue;
            }

            let mut work = Map::new();
            if let Some(value) = spec.name_field.and_then(|field| span_fields.shift_remove(field)) {
                work.insert("name".into(), value);
            }
            work.extend(span_fields);
            line.insert(spec.object.to_owned(), work.into());
        }
        if !spans.is_empty() {
            line.insert("spans".into(), spans.into());
        }
        if !fields.is_empty() {
            line.insert("fields".into(), fields.into());
        }
        if let Some(context) = &context {
            let values = context.values();
            if !values.logged.is_empty() {
                line.insert("context".into(), values.logged.clone().into());
            }
        }

        writeln!(writer, "{}", Value::Object(line))
    }
}

/// The active OpenTelemetry trace and span IDs, when tracing is exporting spans.
#[cfg(feature = "opentelemetry")]
fn trace_ids() -> Option<(String, String)> {
    use opentelemetry::trace::TraceContextExt;

    // `tracing_opentelemetry` attaches each entered traced span to OpenTelemetry's current...
    // context, so reading it avoids re-entering `tracing`'s dispatcher and stays on the nearest...
    // traced span even inside untraced `trace_span!` scopes...
    let otel = opentelemetry::Context::current();
    if otel.is_telemetry_suppressed() {
        return None;
    }
    let span = otel.span();
    let context = span.span_context();
    if !context.is_valid() {
        return None;
    }

    Some((context.trace_id().to_string(), context.span_id().to_string()))
}

/// The event's message and fields, as JSON values. A reported error's `causes`, which its field
/// carries as JSON text, are a list.
fn event_fields(event: &Event<'_>) -> Map<String, Value> {
    let mut fields = EventFields(Map::new());
    event.record(&mut fields);
    if event.metadata().target() == "laravel::errors"
        && let Some(causes) = fields.0.get_mut("causes")
        && let Some(list) = causes.as_str().and_then(|text| serde_json::from_str(text).ok())
    {
        *causes = list;
    }
    fields.0
}

struct EventFields(Map<String, Value>);

impl EventFields {
    fn insert(&mut self, field: &tracing::field::Field, value: Value) {
        let name = field.name();
        // A record from the `log` crate carries its metadata as fields, which the line already has...
        if name.starts_with("log.") {
            return;
        }
        self.0.insert(name.strip_prefix("r#").unwrap_or(name).to_owned(), value);
    }
}

impl tracing::field::Visit for EventFields {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.insert(field, value.into());
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.insert(field, value.into());
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.insert(field, value.into());
    }

    fn record_i128(&mut self, field: &tracing::field::Field, value: i128) {
        self.insert(
            field,
            serde_json::to_value(value).unwrap_or_else(|_| value.to_string().into()),
        );
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        self.insert(
            field,
            serde_json::to_value(value).unwrap_or_else(|_| value.to_string().into()),
        );
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.insert(field, value.into());
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.insert(field, value.into());
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        self.insert(field, value.to_string().into());
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        self.insert(field, format!("{value:?}").into());
    }
}

struct WithoutTelemetry<'a, V>(&'a mut V);

impl<V: tracing::field::Visit> tracing::field::Visit for WithoutTelemetry<'_, V> {
    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_f64(field, value);
        }
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_i64(field, value);
        }
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        if !is_telemetry_field(field.name()) {
            self.0.record_u64(field, value);
        }
    }

    fn record_i128(&mut self, field: &tracing::field::Field, value: i128) {
        if !is_telemetry_field(field.name()) {
            self.0.record_i128(field, value);
        }
    }

    fn record_u128(&mut self, field: &tracing::field::Field, value: u128) {
        if !is_telemetry_field(field.name()) {
            self.0.record_u128(field, value);
        }
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        if !is_telemetry_field(field.name()) {
            self.0.record_bool(field, value);
        }
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if !is_telemetry_field(field.name()) {
            self.0.record_str(field, value);
        }
    }

    fn record_bytes(&mut self, field: &tracing::field::Field, value: &[u8]) {
        if !is_telemetry_field(field.name()) {
            self.0.record_bytes(field, value);
        }
    }

    fn record_error(&mut self, field: &tracing::field::Field, value: &(dyn std::error::Error + 'static)) {
        if !is_telemetry_field(field.name()) {
            self.0.record_error(field, value);
        }
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
        if !is_telemetry_field(field.name()) {
            self.0.record_debug(field, value);
        }
    }
}

fn is_telemetry_field(name: &str) -> bool {
    matches!(
        name,
        "otel.name"
            | "otel.kind"
            | "otel.status_code"
            | "sentry.name"
            | "sentry.op"
            | "http.request.method"
            | "http.request.method_original"
            | "http.route"
            | "http.response.status_code"
            | "http.request.resend_count"
            | "url.path"
            | "url.scheme"
            | "url.full"
            | "server.address"
            | "server.port"
            | "process.exit.code"
            | "messaging.system"
            | "messaging.operation.name"
            | "messaging.operation.type"
            | "messaging.destination.name"
            | "messaging.message.id"
    )
}

fn is_operation_span(metadata: &Metadata<'_>) -> bool {
    metadata.is_span()
        && matches!(
            metadata.target(),
            DB_TARGET | CACHE_TARGET | REDIS_TARGET | MAIL_TARGET | SMS_TARGET | UNTRACED_TARGET
        )
}

fn is_request_span(metadata: &Metadata<'_>) -> bool {
    metadata.is_span() && metadata.target() == REQUEST_TARGET && metadata.name() == "request"
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use serde_json::Value;

    use super::*;

    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Lines {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What `channel` writes while `log` runs.
    fn write(channel: &LogChannel, ansi: bool, log: impl FnOnce()) -> String {
        let lines = Lines::default();
        let (writer, guard) = tracing_appender::non_blocking(lines.clone());
        let layer = channel_layer(channel, &Logging::default(), writer, ansi, &Environment::Production);

        tracing::subscriber::with_default(Registry::default().with(layer), log);
        drop(guard);

        String::from_utf8(lines.0.lock().unwrap().clone()).unwrap()
    }

    fn json_lines(output: &str) -> Vec<Value> {
        output.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn request_context(app: &Application, request: &http::Request<()>, id: Option<&'static str>) -> Context {
        let state = RequestState::new(request, "https://example.com".to_owned());
        let state = match id {
            Some(id) => state.with_id(http::HeaderValue::from_static(id)),
            None => state,
        };

        Context::new(Arc::clone(&app.shared), Some(state))
    }

    #[test]
    fn channels_tag_events_in_spans_of_their_own_with_the_work_spans_whatever_their_level() {
        let app = Application::configure()
            .replace_env(crate::config::Env::default())
            .create();
        let request = http::Request::builder().uri("/orders").body(()).unwrap();
        let request_context = request_context(&app, &request, Some("abc"));

        let output = write(
            &LogChannel::stderr().level("warn").format(LogFormat::Json),
            false,
            || {
                request_context.sync_scope(|| {
                    let span = tracing::info_span!(target: REQUEST_TARGET, "request", id = "abc");
                    assert!(
                        span.is_disabled(),
                        "built-in channels shouldn't activate the request span"
                    );
                    let _charge = tracing::info_span!("charge", cents = 500).entered();

                    tracing::info!("charging");
                    tracing::warn!("the card was declined");
                });
                {
                    let _tick = tracing::info_span!(target: TICK_TARGET, "tick", tick = "flush-view-counts").entered();
                    tracing::warn!("the flush failed");
                }
                {
                    let _job = tracing::info_span!(
                        target: QUEUE_TARGET,
                        "job",
                        id = "job-1",
                        job = "podcasts.process",
                        queue = "podcasts",
                        attempt = 2,
                    )
                    .entered();
                    tracing::warn!("the podcast timed out");
                }
                {
                    let _workflow = tracing::info_span!(
                        target: WORKFLOW_TARGET,
                        "workflow",
                        workflow.run = "run-1",
                        workflow.name = "orders.fulfil",
                    )
                    .entered();
                    tracing::warn!("advancing failed");
                    let _step = tracing::info_span!(
                        target: WORKFLOW_TARGET,
                        "step",
                        workflow.run = "run-1",
                        workflow.name = "orders.fulfil",
                        workflow.step = "charge",
                        workflow.attempt = 2,
                    )
                    .entered();
                    tracing::warn!("step failed");
                }
            },
        );
        let lines = json_lines(&output);

        assert_eq!(lines.len(), 5, "{lines:?}");
        assert_eq!(lines[0]["message"], "the card was declined");
        assert_eq!(lines[0]["level"], "warning");
        assert_eq!(lines[0]["request"]["id"], "abc");
        assert_eq!(lines[1]["message"], "the flush failed");
        assert_eq!(lines[1]["tick"], serde_json::json!({ "name": "flush-view-counts" }));
        assert_eq!(lines[2]["message"], "the podcast timed out");
        assert_eq!(
            lines[2]["job"],
            serde_json::json!({
                "name": "podcasts.process",
                "id": "job-1",
                "queue": "podcasts",
                "attempt": 2,
            })
        );
        assert_eq!(lines[3]["message"], "advancing failed");
        assert_eq!(
            lines[3]["workflow"],
            serde_json::json!({
                "name": "orders.fulfil",
                "run": "run-1",
            })
        );
        assert_eq!(lines[4]["message"], "step failed");
        assert_eq!(
            lines[4]["workflow"],
            serde_json::json!({
                "name": "orders.fulfil",
                "run": "run-1",
                "step": "charge",
                "attempt": 2,
            })
        );
        assert!(lines[4].get("spans").is_none(), "{:?}", lines[4]);
    }

    #[test]
    fn user_spans_named_like_work_spans_stay_in_spans_without_clobbering_the_request() {
        let app = Application::configure()
            .replace_env(crate::config::Env::default())
            .create();
        let post = http::Request::builder()
            .method(http::Method::POST)
            .uri("/orders")
            .header("Cloud-Request-ID", "cloud-req-42")
            .body(())
            .unwrap();
        let get = http::Request::builder()
            .uri("/orders")
            .header("Cloud-Request-ID", "cloud-req-42")
            .body(())
            .unwrap();
        let (with_id, without_id) = (
            request_context(&app, &post, Some("req-1")),
            request_context(&app, &get, None),
        );

        let output = write(&LogChannel::stderr().format(LogFormat::Json), false, || {
            with_id.sync_scope(|| {
                let _user_request = tracing::info_span!("request", upstream = "stripe").entered();
                let _charge = tracing::info_span!("charge", cents = 500).entered();
                tracing::info!(order_id = 7, "charged");
            });
            without_id.sync_scope(|| {
                tracing::info!("without request id");
            });
        });
        let lines = json_lines(&output);

        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(
            lines[0]["request"],
            serde_json::json!({
                "id": "req-1",
                "cloud_request_id": "cloud-req-42",
                "method": "POST",
                "path": "/orders",
            })
        );
        assert_eq!(
            lines[0]["spans"],
            serde_json::json!({
                "request": { "upstream": "stripe" },
                "charge": { "cents": 500 },
            })
        );
        assert_eq!(lines[0]["fields"], serde_json::json!({ "order_id": 7 }));
        assert_eq!(
            lines[1]["request"],
            serde_json::json!({
                "cloud_request_id": "cloud-req-42",
                "method": "GET",
                "path": "/orders",
            })
        );
    }

    #[test]
    fn laravel_cloud_socket_always_writes_json_including_command_errors() {
        let output = write(
            &LogChannel::laravel_cloud_socket().format(LogFormat::Text),
            false,
            || {
                let _command = tracing::info_span!(target: COMMAND_TARGET, "command", command = "migrate").entered();
                let _task = tracing::info_span!(target: SCHEDULE_TARGET, "scheduled_task", task = "prune").entered();
                let error = crate::Error::from(std::io::Error::other("connection refused")).context("migration failed");
                crate::errors::report::Reporter::default().report_for_console(&error);
            },
        );
        let lines = json_lines(&output);

        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = &lines[0];
        assert!(line["time"].as_str().is_some_and(|time| time.ends_with('Z')), "{line}");
        assert_eq!(line["level"], "error");
        assert_eq!(line["message"], "migration failed: connection refused");
        assert_eq!(line["target"], "laravel::errors");
        assert_eq!(line["error"]["type"], std::any::type_name::<std::io::Error>());
        assert!(line["error"]["location"].is_string(), "{line}");
        assert_eq!(line["error"]["causes"], serde_json::json!(["connection refused"]));
        assert_eq!(line["command"], serde_json::json!({ "name": "migrate" }));
        assert_eq!(line["scheduled_task"], serde_json::json!({ "name": "prune" }));
        assert!(line.get("fields").is_none(), "{line}");
    }

    #[test]
    fn fields_recorded_later_are_written_once_by_every_text_channel() {
        let (first, second) = (Lines::default(), Lines::default());
        let (first_writer, first_guard) = tracing_appender::non_blocking(first.clone());
        let (second_writer, second_guard) = tracing_appender::non_blocking(second.clone());
        let config = Logging::default();
        let layers = vec![
            channel_layer(
                &LogChannel::stderr(),
                &config,
                first_writer,
                false,
                &Environment::Production,
            ),
            channel_layer(
                &LogChannel::daily(),
                &config,
                second_writer,
                false,
                &Environment::Production,
            ),
        ];

        tracing::subscriber::with_default(Registry::default().with(layers), || {
            let job = tracing::info_span!(target: QUEUE_TARGET, "job", attempt = tracing::field::Empty);
            let _job = job.enter();
            job.record("attempt", 2);
            tracing::info!("found");
        });
        drop((first_guard, second_guard));

        for lines in [first, second] {
            let output = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
            assert_eq!(output.matches("attempt=").count(), 1, "{output}");
        }
    }

    #[test]
    fn channels_leave_out_opentelemetry_fields_and_operation_spans() {
        let write = |format| {
            write(&LogChannel::stderr().format(format), false, || {
                let job = tracing::info_span!(
                    target: QUEUE_TARGET,
                    "job",
                    job = "orders.charge",
                    attempt = tracing::field::Empty,
                    otel.name = "orders.charge",
                    http.request.method = "GET",
                    http.route = tracing::field::Empty,
                    http.request.resend_count = tracing::field::Empty,
                );
                let _job = job.enter();
                job.record("http.route", "/users");
                job.record("http.request.resend_count", 1_i64);
                job.record("attempt", 2);
                let _query = tracing::info_span!(target: DB_TARGET, "db_query", db.query.text = "select 1").entered();
                tracing::info!("found");
            })
        };

        let text = write(LogFormat::Text);
        assert!(text.contains(r#" job{job="orders.charge" attempt=2}: "#), "{text}");
        assert!(!text.contains("db_query") && !text.contains("select 1"), "{text}");

        let json: Value = serde_json::from_str(&write(LogFormat::Json)).unwrap();
        assert_eq!(
            json["job"],
            serde_json::json!({ "name": "orders.charge", "attempt": 2 })
        );
        assert!(json.get("db_query").is_none(), "{json}");
    }

    fn lines_in_context(format: LogFormat, ansi: bool) -> String {
        let app = Application::configure()
            .replace_env(crate::config::Env::default())
            .create();
        let context = Context::new(Arc::clone(&app.shared), None);

        write(&LogChannel::stderr().format(format), ansi, || {
            tracing::info!("before");
            context.sync_scope(|| {
                tracing::info!("no values yet");
                crate::context::add("user_id", 42);
                crate::context::add("tenant", "acme\nINFO forged");
                crate::context::add("odd key", true);
                crate::context::add_hidden("token", "secret");
                tracing::info!(cents = 500, "charged");
            });
        })
    }

    #[test]
    fn text_lines_carry_the_contexts_values_after_their_fields() {
        let output = lines_in_context(LogFormat::Text, false);
        let lines: Vec<&str> = output.lines().collect();

        assert_eq!(lines.len(), 3, "{output}");
        assert!(lines[0].ends_with("before"), "{output}");
        assert!(lines[1].ends_with("no values yet"), "{output}");
        assert!(
            lines[2].ends_with(r#"charged cents=500 user_id=42 tenant="acme\nINFO forged" "odd key"=true"#),
            "{output}"
        );
        assert!(!output.contains("secret"), "hidden values aren't logged");
    }

    #[test]
    fn text_lines_style_the_contexts_values_as_fields_in_a_terminal() {
        let output = lines_in_context(LogFormat::Text, true);

        assert!(output.contains("\x1b[3muser_id\x1b[0m\x1b[2m=\x1b[0m42"), "{output:?}");
    }

    #[test]
    fn json_lines_carry_the_contexts_values_as_context() {
        let output = lines_in_context(LogFormat::Json, false);
        let lines = json_lines(&output);

        assert_eq!(lines.len(), 3, "{output}");
        assert!(lines[1].get("context").is_none(), "{output}");
        assert_eq!(lines[2]["message"], "charged");
        assert_eq!(lines[2]["fields"]["cents"], 500);
        assert_eq!(
            lines[2]["context"],
            serde_json::json!({ "user_id": 42, "tenant": "acme\nINFO forged", "odd key": true })
        );
    }

    #[cfg(feature = "opentelemetry")]
    #[test]
    fn json_lines_carry_the_active_opentelemetry_trace_and_span_ids() {
        use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let lines = Lines::default();
        let (writer, guard) = tracing_appender::non_blocking(lines.clone());
        let mut config = crate::config::Config::default();
        config.logging.level = "trace".parse().unwrap();
        let json_layer = channel_layer(
            &LogChannel::stderr().format(LogFormat::Json),
            &config.logging,
            writer,
            false,
            &Environment::Production,
        );
        let otel_layer = super::super::opentelemetry::layer(&provider, &config);

        tracing::subscriber::with_default(Registry::default().with(vec![json_layer, otel_layer]), || {
            {
                let _request = tracing::info_span!(target: REQUEST_TARGET, "request", id = "req-1").entered();
                {
                    let _detail = tracing::trace_span!("detail").entered();
                    tracing::info!("inside traced request");
                }
                {
                    let _untraced = super::super::telemetry::untraced().entered();
                    tracing::info!("inside untraced work");
                }
                tracing::info!("back inside traced request");
            }
            tracing::info!("outside traced spans");
        });
        drop(guard);
        let exported = exporter.get_finished_spans().unwrap();
        let _ = provider.shutdown();
        let request_span = exported.iter().find(|span| span.name == "request").unwrap();
        let bytes = lines.0.lock().unwrap();
        let lines = json_lines(&String::from_utf8_lossy(&bytes));

        assert_eq!(lines.len(), 4, "{lines:?}");
        assert_eq!(lines[0]["message"], "inside traced request");
        assert_eq!(lines[0]["trace_id"], request_span.span_context.trace_id().to_string());
        assert_eq!(lines[0]["span_id"], request_span.span_context.span_id().to_string());
        assert_eq!(lines[1]["message"], "inside untraced work");
        assert!(lines[1].get("trace_id").is_none(), "{}", lines[1]);
        assert!(lines[1].get("span_id").is_none(), "{}", lines[1]);
        assert_eq!(lines[2]["message"], "back inside traced request");
        assert_eq!(lines[2]["trace_id"], request_span.span_context.trace_id().to_string());
        assert_eq!(lines[2]["span_id"], request_span.span_context.span_id().to_string());
        assert_eq!(lines[3]["message"], "outside traced spans");
        assert!(lines[3].get("trace_id").is_none(), "{}", lines[3]);
        assert!(lines[3].get("span_id").is_none(), "{}", lines[3]);
        assert!(
            lines[0].get("spans").and_then(|s| s.get("request")).is_none(),
            "{}",
            lines[0]
        );
        assert!(lines[2].get("spans").is_none(), "{}", lines[2]);
    }

    #[test]
    fn text_channels_render_request_metadata_lazily_without_enabling_request_spans() {
        let app = Application::configure()
            .replace_env(crate::config::Env::default())
            .create();
        let request = http::Request::builder().uri("/orders/7").body(()).unwrap();
        let request_context = request_context(&app, &request, Some("req-1"));
        request_context
            .request()
            .unwrap()
            .set_route(Arc::new(crate::context::RouteDetails {
                methods: vec!["GET".to_owned()],
                domain: None,
                uri: "/orders/{order}".to_owned(),
                handler: "orders::show".to_owned(),
                location: std::panic::Location::caller(),
            }));

        let output = write(
            &LogChannel::stderr().level("warn").format(LogFormat::Text),
            false,
            || {
                request_context.sync_scope(|| {
                    let span = tracing::info_span!(target: REQUEST_TARGET, "request", id = "req-1");
                    assert!(
                        span.is_disabled(),
                        "built-in text channels shouldn't activate the request span"
                    );
                    let _charge = tracing::warn_span!("charge", cents = 500).entered();
                    crate::context::add("tenant", "acme");
                    tracing::warn!("the card was declined");
                });
            },
        );

        assert!(
            output.contains(
                r#" request{id="req-1" method="GET" path="/orders/7" route="/orders/{order}"}:charge{cents=500}: "#
            ),
            "{output}"
        );
        assert!(output.contains("the card was declined"), "{output}");
        assert!(output.contains(r#"tenant="acme""#), "{output}");
    }
}

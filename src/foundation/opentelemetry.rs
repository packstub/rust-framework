use std::collections::HashMap;

use opentelemetry::KeyValue;
use opentelemetry::trace::TracerProvider;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::resource::TelemetryResourceDetector;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use tracing::Level;
use tracing_subscriber::filter::{FilterExt, filter_fn};
use tracing_subscriber::{EnvFilter, Layer};

use super::logging::{BoxedLayer, LoggingError};
use crate::config::{self, Config};
use crate::foundation::telemetry;

/// The provider for the exporter that the `OTEL_*` variables configure, if they
/// set an endpoint. Transport variables that the framework doesn't model itself,
/// such as `OTEL_EXPORTER_OTLP_TIMEOUT`, are read by the SDK from the process's
/// environment.
pub(super) fn exporter(config: &Config) -> Result<Option<SdkTracerProvider>, LoggingError> {
    let otel = &config.opentelemetry;
    let Some(endpoint) = &otel.endpoint else {
        return Ok(None);
    };

    // The config holds decoded values, and `with_headers` decodes them again, so a value's `%`...
    // stays literal only when it's encoded...
    let headers: HashMap<String, String> = otel
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.replace('%', "%25")))
        .collect();
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(headers)
        .build()
        .map_err(|error| LoggingError::OpenTelemetry(Box::new(error)))?;

    Ok(Some(
        SdkTracerProvider::builder()
            .with_batch_exporter(exporter)
            .with_resource(service_resource(config))
            .with_sampler(sampler(otel.sampler))
            .build(),
    ))
}

/// The service's resource, from the config alone, so the process's own `OTEL_*` variables can't
/// disagree with the application's environment.
fn service_resource(config: &Config) -> Resource {
    let otel = &config.opentelemetry;
    let service_name = otel
        .service_name
        .as_ref()
        .or_else(|| {
            otel.resource_attributes
                .get("service.name")
                .filter(|name| !name.is_empty())
        })
        .unwrap_or(&config.app.name)
        .clone();
    let attributes = otel
        .resource_attributes
        .iter()
        .map(|(key, value)| KeyValue::new(key.clone(), value.clone()));

    Resource::builder_empty()
        .with_detector(Box::new(TelemetryResourceDetector))
        .with_attributes(attributes)
        .with_service_name(service_name)
        .build()
}

fn sampler(sampler: config::opentelemetry::Sampler) -> Sampler {
    use config::opentelemetry::Sampler as Configured;

    match sampler {
        Configured::AlwaysOn => Sampler::AlwaysOn,
        Configured::AlwaysOff => Sampler::AlwaysOff,
        Configured::TraceIdRatio(ratio) => Sampler::TraceIdRatioBased(ratio),
        Configured::ParentBasedAlwaysOn => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
        Configured::ParentBasedAlwaysOff => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        Configured::ParentBasedTraceIdRatio(ratio) => Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio))),
    }
}

pub(super) fn layer(provider: &SdkTracerProvider, config: &Config) -> BoxedLayer {
    let spans = filter_fn(|metadata| metadata.is_span() && *metadata.level() <= Level::DEBUG);
    let events = EnvFilter::new(config.logging.level.as_str()).and(filter_fn(|metadata| {
        metadata.is_event() && exports_as_written(metadata)
    }));
    let framework_events = EnvFilter::new(config.logging.level.as_str()).and(filter_fn(|metadata| {
        metadata.is_event() && is_framework(metadata.target())
    }));
    // A filtered layer looks up only the spans its filter enables, so this one enables them too...
    let framework_spans = filter_fn(|metadata| metadata.is_span() && *metadata.level() <= Level::DEBUG);
    // The SDK logs its own failures with `tracing`, so exporting those would loop...
    let not_the_sdk = filter_fn(|metadata| !metadata.target().starts_with("opentelemetry"));

    tracing_opentelemetry::layer()
        .with_tracer(WithoutSentryFields(provider.tracer("laravel")))
        .with_threads(false)
        .with_tracked_inactivity(false)
        .with_filter(spans.or(events).and(not_the_sdk))
        .and_then(FrameworkEvents.with_filter(framework_spans.or(framework_events)))
        .boxed()
}

/// Whether a log line inside a span goes to OpenTelemetry's layer as it is: only the
/// application's own lines do, as it wrote them. [`FrameworkEvents`] exports Laravel's lines, and
/// other libraries' lines stay in the local log, since Laravel can't vouch for what they quote,
/// such as SQLx's statement lines, which quote the SQL with its literals.
fn exports_as_written(metadata: &tracing::Metadata<'_>) -> bool {
    !is_framework(metadata.target()) && !is_library(metadata)
}

/// Whether a line comes from a dependency: Cargo builds registry and git dependencies from its
/// own source directories, which `file!()` names by absolute path, and the `log` bridge's lines
/// all come from libraries that log with `log`.
fn is_library(metadata: &tracing::Metadata<'_>) -> bool {
    metadata.target() == "log"
        || metadata.file().is_some_and(|file| {
            let file = file.replace('\\', "/");
            file.contains("/registry/src/") || file.contains("/git/checkouts/") || file.starts_with("/rustc/")
        })
}

fn is_framework(target: &str) -> bool {
    target == "laravel" || target.starts_with("laravel::")
}

/// The only fields a framework log line exports as a span event, shared with Laravel for Go.
const EXPORTED_FIELDS: [&str; 34] = [
    "action",
    "asset",
    "attachments",
    "attempt",
    "batch",
    "callback",
    "channel",
    "channels",
    "dialect",
    "duration_ms",
    "error",
    "event",
    "exit_code",
    "id",
    "job",
    "key",
    "location",
    "mailable",
    "mailer",
    "method",
    "path",
    "program",
    "queue",
    "reason",
    "route",
    "sender",
    "socket",
    "socket_id",
    "spans",
    "sql",
    "stack",
    "status",
    "step",
    "store",
];

/// The fields of the lines whose purpose is to show a message's content, such as the `log`
/// mailer's preview of an email, which stay in the local log.
const CONTENT_FIELDS: [&str; 7] = ["to", "from", "cc", "bcc", "subject", "html", "text"];

/// Exports Laravel's own log lines as events of the span they're in, with only the
/// [`EXPORTED_FIELDS`]. A line about a failure, emitted within [`telemetry::logging`], exports
/// the failure's summary as its `error` and in place of the failure's text in its message.
struct FrameworkEvents;

impl<S> Layer<S> for FrameworkEvents
where
    S: tracing::Subscriber + for<'lookup> tracing_subscriber::registry::LookupSpan<'lookup>,
{
    fn on_event(&self, event: &tracing::Event<'_>, ctx: tracing_subscriber::layer::Context<'_, S>) {
        use opentelemetry::trace::TraceContextExt as _;

        let metadata = event.metadata();
        if metadata
            .fields()
            .iter()
            .any(|field| CONTENT_FIELDS.contains(&field.name()))
        {
            return;
        }
        let Some(span) = ctx.event_span(event) else {
            return;
        };

        let logged = telemetry::logged();
        let mut visitor = EventFields {
            message: String::new(),
            attributes: vec![
                KeyValue::new("level", metadata.level().as_str()),
                KeyValue::new("target", metadata.target()),
            ],
            logged: logged.as_ref(),
        };
        event.record(&mut visitor);
        let mut message = visitor.message;
        if let Some(logged) = &logged {
            for text in logged.texts.iter().filter(|text| !text.is_empty()) {
                message = message.replace(text.as_str(), &logged.summary.description);
            }
        }
        let name = if message.is_empty() {
            metadata.name().to_owned()
        } else {
            message
        };

        let id = span.id();
        let attributes = visitor.attributes;
        let context =
            tracing::dispatcher::get_default(|dispatch| tracing_opentelemetry::get_otel_context(&id, dispatch));
        if let Some(context) = context {
            context.span().add_event(name, attributes);
        }
    }
}

struct EventFields<'a> {
    message: String,
    attributes: Vec<KeyValue>,
    logged: Option<&'a telemetry::Logged>,
}

impl EventFields<'_> {
    fn push(&mut self, field: &tracing::field::Field, value: impl Into<opentelemetry::Value>) {
        if EXPORTED_FIELDS.contains(&field.name()) {
            self.attributes.push(KeyValue::new(field.name(), value));
        }
    }
}

impl tracing::field::Visit for EventFields<'_> {
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.push(field, value);
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.push(field, i64::try_from(value).unwrap_or(i64::MAX));
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        self.push(field, value);
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.push(field, value);
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.record_debug(field, &format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            // An error's text can quote anything, so only its summary leaves...
            "error" => {
                if let Some(logged) = self.logged {
                    let description = logged.summary.description.clone();
                    self.push(field, description);
                }
            }
            _ => self.push(field, format!("{value:?}")),
        }
    }
}

pub(super) fn shut_down(provider: &SdkTracerProvider) {
    if let Err(error) = provider.shutdown() {
        telemetry::logging(
            &error,
            || tracing::warn!(target: "laravel::opentelemetry", %error, "Spans couldn't be exported before exiting"),
        );
    }
}

/// The SDK's tracer, leaving out the `sentry.name` and `sentry.op` fields that Laravel's spans
/// carry for Sentry's `tracing` layer. They repeat the span's name, so exporting them would send
/// each value twice.
struct WithoutSentryFields(opentelemetry_sdk::trace::Tracer);

impl opentelemetry::trace::Tracer for WithoutSentryFields {
    type Span = SpanWithoutSentryFields;

    fn build_with_context(
        &self,
        mut builder: opentelemetry::trace::SpanBuilder,
        parent_cx: &opentelemetry::Context,
    ) -> Self::Span {
        if let Some(attributes) = &mut builder.attributes {
            attributes.retain(|attribute| !is_sentry_field(&attribute.key));
        }

        SpanWithoutSentryFields(self.0.build_with_context(builder, parent_cx))
    }
}

struct SpanWithoutSentryFields(opentelemetry_sdk::trace::Span);

impl opentelemetry::trace::Span for SpanWithoutSentryFields {
    fn add_event_with_timestamp<T>(&mut self, name: T, timestamp: std::time::SystemTime, attributes: Vec<KeyValue>)
    where
        T: Into<std::borrow::Cow<'static, str>>,
    {
        self.0.add_event_with_timestamp(name, timestamp, attributes);
    }

    fn span_context(&self) -> &opentelemetry::trace::SpanContext {
        self.0.span_context()
    }

    fn is_recording(&self) -> bool {
        self.0.is_recording()
    }

    fn set_attribute(&mut self, attribute: KeyValue) {
        if !is_sentry_field(&attribute.key) {
            self.0.set_attribute(attribute);
        }
    }

    fn set_status(&mut self, status: opentelemetry::trace::Status) {
        self.0.set_status(status);
    }

    fn update_name<T>(&mut self, new_name: T)
    where
        T: Into<std::borrow::Cow<'static, str>>,
    {
        self.0.update_name(new_name);
    }

    fn add_link(&mut self, span_context: opentelemetry::trace::SpanContext, attributes: Vec<KeyValue>) {
        self.0.add_link(span_context, attributes);
    }

    fn end_with_timestamp(&mut self, timestamp: std::time::SystemTime) {
        self.0.end_with_timestamp(timestamp);
    }
}

fn is_sentry_field(key: &opentelemetry::Key) -> bool {
    matches!(key.as_str(), "sentry.name" | "sentry.op")
}

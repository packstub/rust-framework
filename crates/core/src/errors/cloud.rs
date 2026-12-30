//! Sending reported errors to Laravel Cloud's error monitoring, which shows them on the
//! environment's Issues page.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::config::cloud::ErrorMonitoring;
use crate::context::{Context, Internals as _, RequestState};
use crate::error::{Error, Frame};
use crate::foundation::cloud::Socket;

/// How many events can wait for the socket before new ones are dropped.
const QUEUE: usize = 1024;

/// How long a dropped reporter waits for its queued events to reach the socket.
const FLUSH: Duration = Duration::from_secs(2);

/// What a context runs. Empty for a request, and for work that a command runs in a context of its own,
/// such as a job.
#[derive(Debug, Default)]
pub struct Running(pub OnceLock<Arc<Execution>>);

#[derive(Debug)]
pub enum Execution {
    Command {
        trace_id: String,
        started_at: Timestamp,
        name: String,
        /// The command line, already redacted.
        line: String,
    },
}

impl Execution {
    pub fn command(config: &Config, name: String, line: String) -> Self {
        let id = config.cloud.command_uuid.as_deref();
        let id = id.and_then(|id| id.strip_prefix("comm-").unwrap_or(id).parse().ok());

        Self::Command {
            trace_id: id.unwrap_or_else(crate::str::uuid7).to_string(),
            started_at: crate::clock::system_timestamp(),
            name,
            line,
        }
    }

    pub fn current() -> Option<Arc<Self>> {
        Context::current()?.local::<Running>().0.get().cloned()
    }
}

/// Sends reported errors to Laravel Cloud's socket as `error` events. A background thread writes
/// them, so a slow socket never holds up the work that reported the error. Dropping the reporter
/// flushes them, so a command's last error isn't lost when the process exits.
#[derive(Debug)]
pub struct CloudReporter {
    // Fields drop in order, so the queue closes before `_writer` waits for the thread to empty it...
    lines: SyncSender<String>,
    _writer: Writer,
    /// Whether the background thread's last write reached the socket.
    reachable: Arc<AtomicBool>,
    settings: ErrorMonitoring,
    base_path: PathBuf,
}

/// The background thread, which drops the channel's sender when it ends.
#[derive(Debug)]
struct Writer(Mutex<Receiver<()>>);

impl Drop for Writer {
    fn drop(&mut self) {
        let ended = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = ended.recv_timeout(FLUSH);
    }
}

impl CloudReporter {
    /// The reporter, when Laravel Cloud's error monitoring is on for the environment.
    ///
    /// # Panics
    ///
    /// Panics when the operating system can't start the thread that writes to the socket.
    pub fn new(config: &Config) -> Option<Self> {
        let settings = config.cloud.error_monitoring.clone()?;
        let base_path = std::path::absolute(&config.app.base_path).unwrap_or_else(|_| config.app.base_path.clone());

        let socket = Socket::new(&config.cloud.socket);
        let (lines, queued) = mpsc::sync_channel::<String>(QUEUE);
        let reachable = Arc::new(AtomicBool::new(true));
        let written = Arc::clone(&reachable);
        let (running, ended) = mpsc::channel();
        std::thread::Builder::new()
            .name("laravel-cloud-errors".to_owned())
            .spawn(move || {
                let _running: mpsc::Sender<()> = running;
                for line in queued {
                    written.store(socket.send(line.as_bytes()).is_ok(), Ordering::Relaxed);
                }
            })
            .expect("failed to start the thread that sends errors to Laravel Cloud");

        Some(Self {
            lines,
            _writer: Writer(Mutex::new(ended)),
            reachable,
            settings,
            base_path,
        })
    }

    /// Queues the error for Laravel Cloud, and returns whether to stop reporting it: the settings
    /// say so, the queue had room, and the last write reached the socket.
    pub fn report(&self, error: &Error) -> bool {
        let mut line = self.event(error).to_string();
        line.push('\n');

        self.lines.try_send(line).is_ok() && self.reachable.load(Ordering::Relaxed) && self.settings.stop
    }

    fn event(&self, error: &Error) -> Value {
        let context = Context::current();
        let request = context.as_ref().and_then(|context| context.request());

        // `_cloud_event` comes first: Laravel Cloud picks events out of the socket by that prefix...
        let mut event = json!({
            "_cloud_event": "error",
            "id": crate::str::uuid7().to_string(),
            "timestamp": timestamp(crate::clock::system_timestamp()),
            "laravel_context": context.as_ref().map(|context| context.values().logged.clone()).unwrap_or_default(),
        });
        if let Some(request) = request {
            event["trace_id"] = request.cloud_request_id().into();
            event["execution_type"] = "request".into();
            event["execution_context"] = self.request_context(request);
        } else if let Some(execution) = Execution::current() {
            match &*execution {
                Execution::Command {
                    trace_id,
                    started_at,
                    name,
                    line,
                } => {
                    event["trace_id"] = trace_id.as_str().into();
                    event["execution_type"] = "command".into();
                    event["execution_context"] = json!({
                        "timestamp": timestamp(*started_at),
                        "name": name,
                        "command": line,
                    });
                }
            }
        }
        event["user_id"] = Value::Null;
        event["handled"] = error.is_handled().into();
        event["type"] = error.type_name().into();
        // Only the error's own message, without the messages of its causes.
        event["message"] = error.chain().next().map(ToString::to_string).unwrap_or_default().into();
        event["trace"] = error.frames().iter().map(|frame| self.frame(frame)).collect();

        event
    }

    fn request_context(&self, request: &RequestState) -> Value {
        let mut context = json!({
            "method": request.method().as_str(),
            "url": request.full_url(),
            "ip": request.client_ip().map(|ip| ip.to_string()),
        });
        if let Some(parts) = request.boundary_snapshot() {
            context["headers"] = Value::Object(self.headers(&parts.headers));
        }
        if let Some(route) = request.route() {
            context["route"] = json!({
                "path": route.uri,
                "methods": route.methods,
                "domain": route.domain,
                "action": route.handler,
            });
        }

        context
    }

    fn headers(&self, headers: &http::HeaderMap) -> Map<String, Value> {
        let mut redacted = Map::new();
        for name in headers.keys() {
            let redacts = self
                .settings
                .redact_headers
                .iter()
                .any(|redact| redact.eq_ignore_ascii_case(name.as_str()));
            let values = headers
                .get_all(name)
                .iter()
                .map(|value| {
                    let value = String::from_utf8_lossy(value.as_bytes());
                    if !redacts {
                        return value.into_owned();
                    }

                    match name.as_str() {
                        "authorization" | "proxy-authorization" => redact_authorization(&value),
                        "cookie" => redact_cookies(&value),
                        _ => redact(&value),
                    }
                })
                .collect();
            redacted.insert(name.as_str().to_owned(), values);
        }

        redacted
    }

    fn frame(&self, frame: &Frame) -> Value {
        let mut value = json!({});
        if let Some(file) = &frame.file {
            // The compiler may record an application file as an absolute path under its root...
            let file = Path::new(file)
                .strip_prefix(&self.base_path)
                .map_or_else(|_| file.clone(), |path| path.to_string_lossy().into_owned());
            value["file"] = file.into();
        }
        if let Some(line) = frame.line {
            value["line"] = line.into();
        }
        if let Some(column) = frame.column {
            value["column"] = column.into();
        }
        if let Some(function) = &frame.function {
            value["function"] = function.as_str().into();
        }
        value["in_app"] = frame.in_app.into();

        value
    }
}

fn timestamp(at: Timestamp) -> String {
    at.strftime("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

pub fn redact(value: &str) -> String {
    match value.len() {
        1 => "[1 byte redacted]".to_owned(),
        length => format!("[{length} bytes redacted]"),
    }
}

fn redact_authorization(value: &str) -> String {
    // The IANA HTTP Authentication Scheme Registry. An unknown scheme may be part of the credentials...
    const SCHEMES: [&str; 14] = [
        "basic",
        "bearer",
        "concealed",
        "digest",
        "dpop",
        "gnap",
        "hoba",
        "mutual",
        "negotiate",
        "oauth",
        "privatetoken",
        "scram-sha-1",
        "scram-sha-256",
        "vapid",
    ];

    match value.split_once(' ') {
        Some((scheme, credentials)) if SCHEMES.iter().any(|known| known.eq_ignore_ascii_case(scheme)) => {
            format!("{scheme} {}", redact(credentials))
        }
        _ => redact(value),
    }
}

fn redact_cookies(value: &str) -> String {
    let cookies: Option<Vec<String>> = value
        .split(';')
        .map(|cookie| {
            let (name, value) = cookie.split_once('=')?;
            Some(format!("{}={}", name.trim(), redact(value)))
        })
        .collect();

    cookies.map_or_else(|| redact(value), |cookies| cookies.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacting_keeps_an_authorization_scheme_and_cookie_names() {
        assert_eq!(redact("x"), "[1 byte redacted]");
        assert_eq!(redact_authorization("Bearer abc.def"), "Bearer [7 bytes redacted]");
        assert_eq!(redact_authorization("Custom abc"), "[10 bytes redacted]");
        assert_eq!(
            redact_cookies("session=abcd; theme=dark"),
            "session=[4 bytes redacted]; theme=[4 bytes redacted]"
        );
        assert_eq!(redact_cookies("no-equals-sign"), "[14 bytes redacted]");
    }
}

//! A Reverb server for local development, which speaks the Pusher protocol that Laravel Echo
//! and `pusher-js` connect with.
//!
//! The server keeps its connections and channels in memory, in one process. Browsers connect to
//! `/app/{key}`, and applications publish events through the signed HTTP API under
//! `/apps/{id}`, as they do with any Reverb server.

mod api;
mod app;
mod channel;
mod commands;
mod connection;
mod frame;
mod message;
mod shards;
#[cfg(test)]
mod tests;
mod tls;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::routing::{get, post};
use axum::serve::ListenerExt as _;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

use self::app::App;
use self::channel::SocketId;
pub use self::commands::register;
use self::connection::Writers;
use self::frame::PusherError;
use crate::config::reverb::Reverb;

/// How long connections may take to close once the server stops.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// How many activity lines may wait to be printed before the server drops new ones.
const LOG_CAPACITY: usize = 1024;

/// What the application puts in front of the server's routes, as their outermost layer. The
/// `laravel` crate builds it from the middleware given to `with_reverb`.
#[doc(hidden)]
#[derive(Clone, Default)]
pub struct Front(Option<Arc<dyn Fn(Router) -> Router + Send + Sync>>);

impl std::fmt::Debug for Front {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Front").field(&self.0.is_some()).finish()
    }
}

impl Front {
    pub fn new(wrap: impl Fn(Router) -> Router + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(wrap)))
    }

    /// Wraps `router`, or returns it as it is when the application puts nothing in front of it.
    pub fn wrap(&self, router: Router) -> Router {
        match &self.0 {
            Some(wrap) => wrap(router),
            None => router,
        }
    }
}

/// The current application's [`Front`], as `reverb:start` reads it, or an empty one outside an
/// application.
#[doc(hidden)]
pub fn front() -> Front {
    use crate::context::{Context, Internals as _};

    Context::with_current(|context| context.part::<Front>().clone()).unwrap_or_default()
}

/// State that every request and connection shares.
struct Shared {
    apps: Vec<Arc<App>>,
    /// Becomes `true` when the server stops, which closes every connection.
    shutdown: watch::Sender<bool>,
    /// The turns connections take to write while a broadcast reaches many of them.
    writers: Arc<Writers>,
}

/// The server's [`Writers`]. Connections take turns once nearly every CPU is busy writing, which
/// leaves the CPUs that aren't writing to reading connections and publishing.
fn writers() -> Writers {
    let cpus = std::thread::available_parallelism().map_or(4, usize::from);

    Writers::new((cpus / 2).max(2), (cpus * 3 / 4).max(2))
}

impl Shared {
    fn app_by_key(&self, key: &str) -> Option<Arc<App>> {
        self.apps.iter().find(|app| app.settings.key == key).cloned()
    }

    fn app_by_id(&self, id: &str) -> Option<Arc<App>> {
        self.apps.iter().find(|app| app.settings.id == id).cloned()
    }
}

/// Serves `settings`' applications on `listener`, over TLS when `tls` is set, until `stop`
/// completes, then closes every connection.
async fn serve(
    listener: TcpListener,
    settings: &Reverb,
    front: &Front,
    tls: Option<Arc<rustls::ServerConfig>>,
    log: Log,
    stop: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let shared = Arc::new(Shared {
        apps: settings
            .apps
            .iter()
            .map(|app| Arc::new(App::new(app.clone(), log.clone())))
            .collect(),
        shutdown: watch::Sender::new(false),
        writers: Arc::new(writers()),
    });
    let closing = Arc::clone(&shared);
    let router = router(Arc::clone(&shared), settings, front).into_make_service_with_connect_info::<SocketAddr>();
    let stopped = async move {
        stop.await;
        closing.shutdown.send_replace(true);
    };

    match tls {
        None => {
            // Send each message as soon as it's written, rather than wait to fill a packet...
            let listener = listener.tap_io(|stream| {
                let _ = stream.set_nodelay(true);
            });
            axum::serve(listener, router).with_graceful_shutdown(stopped).await?;
        }
        Some(config) => {
            // Axum reads the client's address, for `request.ip()` in middleware, only through a tapped listener...
            let listener = tls::TlsListener::new(listener, config)?.tap_io(|_| {});
            axum::serve(listener, router).with_graceful_shutdown(stopped).await?;
        }
    }

    // Upgraded connections outlive the HTTP server, so wait for them to send their close frames...
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, shared.shutdown.closed()).await;

    Ok(())
}

/// The server's routes, behind whatever the application puts in front of them.
fn router(shared: Arc<Shared>, settings: &Reverb, front: &Front) -> Router {
    let routes = Router::new()
        .route("/app/{key}", get(connection::upgrade))
        .route("/apps/{app}/events", post(api::events))
        .route("/apps/{app}/batch_events", post(api::batch_events))
        .route("/apps/{app}/connections", get(api::connections))
        .route("/apps/{app}/channels", get(api::channels))
        .route("/apps/{app}/channels/{channel}", get(api::channel))
        .route("/apps/{app}/channels/{channel}/users", get(api::channel_users))
        .route(
            "/apps/{app}/users/{user}/terminate_connections",
            post(api::terminate_user),
        )
        .route("/up", get(api::health))
        .layer(DefaultBodyLimit::max(settings.max_request_size))
        .with_state(shared);

    let router = match settings.path.trim_matches('/') {
        "" => routes,
        path => Router::new().nest(&format!("/{path}"), routes),
    };

    front.wrap(router)
}

/// Where the server reports what happens on its connections, when `--debug` asks for it.
#[derive(Clone, Default)]
struct Log(Option<mpsc::Sender<Activity>>);

impl Log {
    fn new() -> (Self, mpsc::Receiver<Activity>) {
        let (sender, receiver) = mpsc::channel(LOG_CAPACITY);

        (Self(Some(sender)), receiver)
    }

    /// Records the activity `describe` returns, which runs only when the log is on.
    fn record(&self, describe: impl FnOnce() -> Activity) {
        if let Some(sender) = &self.0 {
            let _ = sender.try_send(describe());
        }
    }
}

/// Something that happened on the server.
#[derive(Debug)]
enum Activity {
    Opened {
        socket: SocketId,
    },
    Closed {
        socket: SocketId,
    },
    Subscribed {
        socket: SocketId,
        channel: String,
    },
    Unsubscribed {
        socket: SocketId,
        channel: String,
    },
    Whispered {
        socket: SocketId,
        event: String,
        channel: String,
        recipients: usize,
    },
    Published {
        event: String,
        channel: String,
        recipients: usize,
    },
    Failed {
        socket: SocketId,
        error: PusherError,
    },
}

impl Activity {
    fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

impl std::fmt::Display for Activity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let connections = |count: usize| match count {
            1 => "1 connection".to_owned(),
            count => format!("{count} connections"),
        };

        match self {
            Self::Opened { socket } => write!(f, "Connection `{socket}` opened."),
            Self::Closed { socket } => write!(f, "Connection `{socket}` closed."),
            Self::Subscribed { socket, channel } => write!(f, "Connection `{socket}` subscribed to `{channel}`."),
            Self::Unsubscribed { socket, channel } => {
                write!(f, "Connection `{socket}` unsubscribed from `{channel}`.")
            }
            Self::Whispered {
                socket,
                event,
                channel,
                recipients,
            } => write!(
                f,
                "Connection `{socket}` sent `{event}` on `{channel}` to {}.",
                connections(*recipients)
            ),
            Self::Published {
                event,
                channel,
                recipients,
            } => write!(
                f,
                "Event `{event}` published on `{channel}` to {}.",
                connections(*recipients)
            ),
            Self::Failed { socket, error } => write!(
                f,
                "Connection `{socket}` received error {}: {}",
                error.code(),
                error.message()
            ),
        }
    }
}

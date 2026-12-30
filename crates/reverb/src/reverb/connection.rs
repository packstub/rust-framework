//! A browser's WebSocket connection, from the upgrade until it closes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::Response;
use futures_util::{FutureExt as _, SinkExt as _};
use tokio::sync::{Notify, Semaphore, SemaphorePermit, mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};

use super::app::{App, Session};
use super::frame::{self, Frame, PusherError};
use super::message::Message;
use super::{Activity, Shared};
use crate::config::reverb::RateLimit;

/// How many messages may wait for a connection before the server closes it as too slow.
const OUTBOX_CAPACITY: usize = 1024;

/// How many waiting messages the server writes to a connection before flushing them.
const WRITE_BATCH: usize = 64;

/// How many bytes the server reads from a connection at a time, and buffers for it before
/// writing. Pusher messages are small, and every idle connection holds its read buffer.
const BUFFER_SIZE: usize = 4 * 1024;

/// How long one write to a connection may take before the server closes it.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// The largest message accepted from a connection whose application key is unknown, which only
/// waits to be told so.
const UNKNOWN_APP_MESSAGE_SIZE: usize = 1024;

/// `GET /app/{key}`: upgrades the request to a WebSocket for the application with that key.
pub(super) async fn upgrade(
    State(shared): State<Arc<Shared>>,
    Path(key): Path<String>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let app = shared.app_by_key(&key);
    let origin = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .map(str::to_owned);
    let size = app
        .as_ref()
        .map_or(UNKNOWN_APP_MESSAGE_SIZE, |app| app.settings.max_message_size);

    upgrade
        .read_buffer_size(BUFFER_SIZE)
        .write_buffer_size(BUFFER_SIZE)
        .max_message_size(size)
        .max_frame_size(size)
        .on_upgrade(move |socket| async move {
            match app {
                Some(app) => Connection::open(socket, app, origin.as_deref(), &shared).await,
                None => refuse(socket, PusherError::UnknownApplication).await,
            }
        })
}

/// Tells the browser why the server won't serve it, then closes the connection.
async fn refuse(mut socket: WebSocket, error: PusherError) {
    let _ = timeout(WRITE_TIMEOUT, socket.send(WsMessage::Text(error.frame()))).await;
    let _ = timeout(WRITE_TIMEOUT, socket.send(WsMessage::Close(None))).await;
}

/// Where the server queues messages for one connection, which writes them in order.
#[derive(Clone, Debug)]
pub(super) struct Outbox {
    sender: mpsc::Sender<Frame>,
    closer: Arc<Notify>,
}

impl Outbox {
    pub(super) fn new() -> (Self, mpsc::Receiver<Frame>) {
        let (sender, receiver) = mpsc::channel(OUTBOX_CAPACITY);
        let outbox = Self {
            sender,
            closer: Arc::new(Notify::new()),
        };

        (outbox, receiver)
    }

    /// Queues `frame`. A connection whose queue is full isn't reading its messages, so the
    /// server closes it rather than buffer without limit.
    pub(super) fn send(&self, frame: Frame) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.sender.try_send(frame) {
            self.close();
        }
    }

    /// Asks the connection to close, after writing the messages already queued.
    pub(super) fn close(&self) {
        self.closer.notify_one();
    }
}

/// The turns connections take to write while a broadcast reaches many of them at once.
///
/// Once more than `crowd` connections are writing, or waiting to, they take turns, `turns` at a
/// time. Meanwhile each waiting connection's messages queue behind each other and go out together
/// in one write, which costs about as much as writing one. Fewer connections write without waiting
/// for a turn, so everyday traffic, whose connections rarely have two messages waiting, never
/// waits.
pub(super) struct Writers {
    turns: Semaphore,
    /// How many connections are writing, or waiting for a turn to write.
    writing: AtomicUsize,
    /// How many connections may write at once before they take turns.
    crowd: usize,
}

impl Writers {
    pub(super) fn new(turns: usize, crowd: usize) -> Self {
        Self {
            turns: Semaphore::new(turns),
            writing: AtomicUsize::new(0),
            crowd,
        }
    }

    /// Starts a write, after waiting for a turn when too many connections are writing.
    async fn start(&self) -> Delivery<'_> {
        let crowded = self.writing.fetch_add(1, Ordering::Relaxed) >= self.crowd;
        let mut delivery = Delivery {
            writers: self,
            turn: None,
        };
        if crowded {
            delivery.turn = self.turns.acquire().await.ok();
        }

        delivery
    }
}

/// One connection's write, which holds its turn, if it took one, until it ends.
struct Delivery<'a> {
    writers: &'a Writers,
    turn: Option<SemaphorePermit<'a>>,
}

impl Drop for Delivery<'_> {
    fn drop(&mut self) {
        self.writers.writing.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Connection {
    socket: WebSocket,
    writers: Arc<Writers>,
    session: Session,
    liveness: Liveness,
    rate: Option<Window>,
}

/// Why a connection's loop ended.
enum Closing {
    /// The browser closed the connection, or it failed.
    Gone,
    /// The server is closing the connection.
    Server,
}

impl Connection {
    async fn open(socket: WebSocket, app: Arc<App>, origin: Option<&str>, shared: &Shared) {
        let shutdown = shared.shutdown.subscribe();
        if !allows(&app.settings.allowed_origins, origin) {
            refuse(socket, PusherError::OriginNotAllowed).await;
            return;
        }

        let (outbox, inbox) = Outbox::new();
        let closer = Arc::clone(&outbox.closer);
        let session = match app.open(outbox) {
            Ok(session) => session,
            Err(error) => {
                refuse(socket, error).await;
                return;
            }
        };
        let mut connection = Self {
            socket,
            writers: Arc::clone(&shared.writers),
            liveness: Liveness::new(*app.settings.ping_interval),
            rate: app.settings.rate_limit.clone().map(Window::new),
            session,
        };

        connection.run(inbox, &closer, shutdown).await;
    }

    async fn run(&mut self, mut inbox: mpsc::Receiver<Frame>, closer: &Notify, mut shutdown: watch::Receiver<bool>) {
        // Each wait outlives the loop's iterations, so a message doesn't register new ones...
        let stopped = async move {
            let _ = shutdown.wait_for(|stopped| *stopped).await;
        };
        let closed = closer.notified();
        let check = sleep_until(self.liveness.deadline);
        tokio::pin!(stopped, closed, check);

        let closing = loop {
            tokio::select! {
                () = &mut stopped => break Closing::Server,
                () = &mut closed => break Closing::Server,
                Some(frame) = inbox.recv() => {
                    if !self.deliver(frame, &mut inbox).await {
                        break Closing::Gone;
                    }
                }
                received = self.socket.recv() => match received {
                    Some(Ok(message)) => {
                        if let Some(closing) = self.receive(message) {
                            break closing;
                        }
                    }
                    Some(Err(_)) | None => break Closing::Gone,
                },
                () = &mut check => {
                    // Activity since the timer started moved the deadline...
                    if Instant::now() >= self.liveness.deadline
                        && let Some(closing) = self.check_liveness().await
                    {
                        break closing;
                    }
                    check.as_mut().reset(self.liveness.deadline);
                }
            }
        };

        if let Closing::Server = closing {
            // Send what's already queued, such as an error that explains the close...
            while let Ok(frame) = inbox.try_recv() {
                if !self.deliver(frame, &mut inbox).await {
                    return;
                }
            }
            self.write(WsMessage::Close(None)).await;
        }
    }

    /// Writes `frame` and the messages queued behind it, up to a batch, then flushes them
    /// together.
    ///
    /// While many connections write at once, they take turns, as [`Writers`] describes. A
    /// connection whose socket can't take the whole batch at once gives up its turn and finishes
    /// writing without it, so a slow connection never holds up the others.
    async fn deliver(&mut self, frame: Frame, inbox: &mut mpsc::Receiver<Frame>) -> bool {
        let delivery = self.writers.start().await;
        let socket = &mut self.socket;
        let write = async {
            socket.feed(WsMessage::Text(frame)).await?;
            for _ in 1..WRITE_BATCH {
                let Ok(frame) = inbox.try_recv() else {
                    break;
                };
                socket.feed(WsMessage::Text(frame)).await?;
            }

            socket.flush().await
        };
        let mut write = std::pin::pin!(timeout(WRITE_TIMEOUT, write));
        if let Some(written) = write.as_mut().now_or_never() {
            return matches!(written, Ok(Ok(())));
        }
        drop(delivery);

        matches!(write.await, Ok(Ok(())))
    }

    async fn write(&mut self, message: WsMessage) -> bool {
        matches!(timeout(WRITE_TIMEOUT, self.socket.send(message)).await, Ok(Ok(())))
    }

    /// Handles one message from the browser. Returns why the connection must close, if it must.
    fn receive(&mut self, message: WsMessage) -> Option<Closing> {
        let now = Instant::now();
        match message {
            WsMessage::Text(text) => self.receive_text(text.as_bytes(), now),
            WsMessage::Binary(bytes) => self.receive_text(&bytes, now),
            WsMessage::Ping(_) | WsMessage::Pong(_) => {
                self.liveness.touch(now, true);
                None
            }
            WsMessage::Close(_) => Some(Closing::Gone),
        }
    }

    fn receive_text(&mut self, text: &[u8], now: Instant) -> Option<Closing> {
        self.liveness.touch(now, false);
        if let Some(window) = &mut self.rate
            && !window.allows(now)
        {
            let terminate = window.limit.terminate;
            self.session.send(PusherError::RateLimited.frame());
            return terminate.then_some(Closing::Server);
        }
        if let Err(error) = Message::parse(text).and_then(|message| self.handle(message)) {
            self.session.app().log.record(|| Activity::Failed {
                socket: self.session.id().clone(),
                error,
            });
            self.session.send(error.frame());
        }

        None
    }

    fn handle(&mut self, message: Message) -> Result<(), PusherError> {
        match message {
            Message::Ping => self.session.send(frame::pong()),
            Message::Pong | Message::Ignored => {}
            Message::ConnectionEstablished => self.session.send(frame::connection_established(
                self.session.id().as_str(),
                self.session.app().settings.activity_timeout.as_secs(),
            )),
            Message::Subscribe(subscription) => self.session.subscribe(subscription)?,
            Message::Unsubscribe { channel } => self.session.unsubscribe(&channel),
            Message::ClientEvent(event) => self.session.whisper(event)?,
        }

        Ok(())
    }

    /// Pings a connection that has been silent for the ping interval, and closes one that stays
    /// silent for as long again.
    async fn check_liveness(&mut self) -> Option<Closing> {
        if self.liveness.pinged {
            self.session.send(PusherError::PongNotReceived.frame());
            return Some(Closing::Server);
        }

        self.liveness.pinged();
        if self.liveness.control_frames {
            return (!self.write(WsMessage::Ping(Default::default())).await).then_some(Closing::Gone);
        }
        self.session.send(frame::ping());

        None
    }
}

/// When the server next checks that a connection is alive.
struct Liveness {
    interval: Duration,
    deadline: Instant,
    pinged: bool,
    /// Whether the browser sends WebSocket pings, so the server pings it the same way.
    control_frames: bool,
}

impl Liveness {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            deadline: Instant::now() + interval,
            pinged: false,
            control_frames: false,
        }
    }

    fn touch(&mut self, now: Instant, control_frame: bool) {
        self.control_frames |= control_frame;
        self.pinged = false;
        self.deadline = now + self.interval;
    }

    fn pinged(&mut self) {
        self.pinged = true;
        self.deadline = Instant::now() + self.interval;
    }
}

/// A connection's messages in the current rate limit window.
struct Window {
    limit: RateLimit,
    started: Instant,
    attempts: u32,
}

impl Window {
    fn new(limit: RateLimit) -> Self {
        Self {
            limit,
            started: Instant::now(),
            attempts: 0,
        }
    }

    fn allows(&mut self, now: Instant) -> bool {
        if now >= self.started + *self.limit.decay {
            self.started = now;
            self.attempts = 0;
        }
        if self.attempts >= self.limit.max_attempts {
            return false;
        }
        self.attempts += 1;

        true
    }
}

/// Whether a connection from `origin` may connect. `*` in an allowed origin matches any run of
/// characters in the origin's host.
fn allows(allowed: &[String], origin: Option<&str>) -> bool {
    if allowed.iter().any(|allowed| allowed == "*") {
        return true;
    }
    let Some(host) = origin
        .and_then(|origin| url::Url::parse(origin).ok())
        .and_then(|origin| origin.host_str().map(str::to_owned))
    else {
        return false;
    };

    allowed.iter().any(|pattern| matches_pattern(pattern, &host))
}

fn matches_pattern(pattern: &str, value: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == value,
        Some((prefix, rest)) => {
            let Some(remaining) = value.strip_prefix(prefix) else {
                return false;
            };

            (0..=remaining.len())
                .filter(|start| remaining.is_char_boundary(*start))
                .any(|start| matches_pattern(rest, &remaining[start..]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_match_hosts_with_wildcards() {
        let allowed = ["laravel.test".to_owned(), "*.example.com".to_owned()];

        assert!(allows(&allowed, Some("https://laravel.test")));
        assert!(allows(&allowed, Some("http://app.example.com:5173")));
        assert!(!allows(&allowed, Some("https://example.com")));
        assert!(!allows(&allowed, Some("https://evil.test")));
        assert!(!allows(&allowed, None));
        assert!(allows(&["*".to_owned()], None));
    }

    #[test]
    fn the_rate_limit_window_resets_after_its_decay() {
        let limit = RateLimit {
            max_attempts: 2,
            decay: Duration::from_secs(60).into(),
            terminate: false,
        };
        let mut window = Window::new(limit);
        let start = window.started;

        assert!(window.allows(start));
        assert!(window.allows(start + Duration::from_secs(1)));
        assert!(!window.allows(start + Duration::from_secs(59)));
        assert!(window.allows(start + Duration::from_secs(60)));
    }
}

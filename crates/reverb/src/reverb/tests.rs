//! The server end to end: browsers on real WebSocket connections, and the application through
//! the signed HTTP API.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::{SinkExt, StreamExt};
use laravel_facade::http::{self, Middleware, MiddlewareGroup, Next};
use md5::{Digest, Md5};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;

use super::app::App;
use super::connection::Writers;
use super::{Front, Log, Shared, router};
use crate::config::reverb::{App as Settings, Reverb};
use crate::crypt::hmac;

const SECRET: &str = "secret";

/// The `auth_*` query of a signed API request, as the application's broadcaster sends it.
pub(super) fn signed_query(
    secret: &str,
    method: &str,
    path: &str,
    body: &[u8],
    timestamp: i64,
) -> BTreeMap<String, String> {
    let mut query = BTreeMap::from([
        ("auth_key".to_owned(), "key".to_owned()),
        ("auth_timestamp".to_owned(), timestamp.to_string()),
        ("auth_version".to_owned(), "1.0".to_owned()),
    ]);
    if !body.is_empty() {
        query.insert("body_md5".into(), hex::encode(Md5::digest(body)));
    }
    let canonical = query
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    query.insert(
        "auth_signature".into(),
        hmac::sign(secret.as_bytes(), [format!("{method}\n{path}\n{canonical}")]),
    );

    query
}

struct Server {
    address: std::net::SocketAddr,
    router: Router,
}

impl Server {
    async fn start(configure: impl FnOnce(&mut Settings)) -> Self {
        Self::behind(Front::default(), configure).await
    }

    /// A server with `front` in front of its routes.
    async fn behind(front: Front, configure: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = Settings::new("app", "key", SECRET);
        configure(&mut settings);
        let reverb = Reverb {
            apps: vec![settings.clone()],
            ..Reverb::default()
        };
        let shared = Arc::new(Shared {
            apps: vec![Arc::new(App::new(settings, Log::default()))],
            shutdown: tokio::sync::watch::Sender::new(false),
            writers: Arc::new(Writers::new(1, 0)),
        });
        let router = router(shared, &reverb, &front);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router.clone()).into_future());

        Self { address, router }
    }

    async fn connect(&self, key: &str) -> Browser {
        let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{}/app/{key}?protocol=7", self.address))
            .await
            .unwrap();

        Browser {
            socket,
            id: String::new(),
        }
    }

    /// A browser whose connection is established, with its socket ID.
    async fn browser(&self) -> Browser {
        let mut browser = self.connect("key").await;
        let established = browser.receive().await;
        assert_eq!(established["event"], "pusher:connection_established");
        browser.id = established["data"]["socket_id"].as_str().unwrap().to_owned();

        browser
    }

    async fn request(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map(|body| body.to_string().into_bytes()).unwrap_or_default();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let query = signed_query(SECRET, method, path, &body, now.try_into().unwrap());
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&query)
            .finish();
        let request = Request::builder()
            .method(method)
            .uri(format!("{path}?{query}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();

        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn publish(&self, event: Value) -> (StatusCode, Value) {
        self.request("POST", "/apps/app/events", Some(event)).await
    }
}

struct Browser {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    id: String,
}

impl Browser {
    /// The next message, with its `data` decoded when it's a JSON string, as `pusher-js` reads it.
    async fn receive(&mut self) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(5), self.socket.next())
            .await
            .expect("a message within five seconds")
            .expect("an open connection")
            .unwrap();
        let mut message: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        if let Some(Value::String(data)) = message.get("data")
            && let Ok(data) = serde_json::from_str::<Value>(data)
        {
            message["data"] = data;
        }

        message
    }

    async fn receives_nothing(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(200), self.socket.next()).await;

        assert!(next.is_err(), "expected no message, got {next:?}");
    }

    async fn send(&mut self, message: Value) {
        self.socket.send(WsMessage::text(message.to_string())).await.unwrap();
    }

    fn auth(&self, channel: &str, channel_data: Option<&str>) -> String {
        let mut message = format!("{}:{channel}", self.id);
        if let Some(data) = channel_data {
            message = format!("{message}:{data}");
        }

        format!("key:{}", hmac::sign(SECRET.as_bytes(), [message]))
    }

    async fn subscribe(&mut self, channel: &str, member: Option<Value>) -> Value {
        let channel_data = member.map(|member| member.to_string());
        let auth = (!channel.starts_with("cache") && channel.contains('-'))
            .then(|| self.auth(channel, channel_data.as_deref()));
        self.send(json!({
            "event": "pusher:subscribe",
            "data": { "channel": channel, "auth": auth, "channel_data": channel_data },
        }))
        .await;

        self.receive().await
    }
}

#[tokio::test]
async fn publishes_events_to_subscribers_except_the_sender() {
    let server = Server::start(|_| {}).await;
    let mut sender = server.browser().await;
    let mut other = server.browser().await;
    for browser in [&mut sender, &mut other] {
        let succeeded = browser.subscribe("orders", None).await;
        assert_eq!(succeeded["event"], "pusher_internal:subscription_succeeded");
        assert_eq!(succeeded["channel"], "orders");
    }

    let (status, body) = server
        .publish(json!({
            "name": "OrderShipped",
            "channels": ["orders", "nobody-listens"],
            "data": "{\"order_id\":42}",
            "socket_id": sender.id,
            "info": "subscription_count",
        }))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "channels": { "orders": { "subscription_count": 2 }, "nobody-listens": {} } })
    );
    assert_eq!(
        other.receive().await,
        json!({ "event": "OrderShipped", "channel": "orders", "data": { "order_id": 42 } })
    );
    sender.receives_nothing().await;

    let (status, body) = server.request("GET", "/apps/app/connections", None).await;
    assert_eq!((status, body), (StatusCode::OK, json!({ "connections": 2 })));
}

#[tokio::test]
async fn private_channels_need_a_signature_for_this_socket() {
    let server = Server::start(|_| {}).await;
    let mut browser = server.browser().await;
    let mut thief = server.browser().await;

    let stolen = browser.auth("private-orders.1", None);
    thief
        .send(json!({ "event": "pusher:subscribe", "data": { "channel": "private-orders.1", "auth": stolen } }))
        .await;
    let refused = thief.receive().await;
    assert_eq!(refused["event"], "pusher:error");
    assert_eq!(
        refused["data"],
        json!({ "code": 4009, "message": "Connection is unauthorized" })
    );

    let succeeded = browser.subscribe("private-orders.1", None).await;
    assert_eq!(succeeded["event"], "pusher_internal:subscription_succeeded");

    let (_, body) = server.request("GET", "/apps/app/channels", None).await;
    assert_eq!(body, json!({ "channels": { "private-orders.1": {} } }));
}

#[tokio::test]
async fn presence_channels_track_members_across_their_tabs() {
    let server = Server::start(|_| {}).await;
    let taylor = json!({ "user_id": 1, "user_info": { "name": "Taylor" } });
    let mut first = server.browser().await;
    let mut second_tab = server.browser().await;
    let mut jess = server.browser().await;

    first.subscribe("presence-team.1", Some(taylor.clone())).await;
    let here = second_tab.subscribe("presence-team.1", Some(taylor.clone())).await;
    assert_eq!(
        here["data"],
        json!({ "presence": { "count": 1, "ids": [1], "hash": { "1": { "name": "Taylor" } } } })
    );
    first.receives_nothing().await;

    let here = jess
        .subscribe(
            "presence-team.1",
            Some(json!({ "user_id": "2", "user_info": { "name": "Jess" } })),
        )
        .await;
    assert_eq!(here["data"]["presence"]["ids"], json!([1, "2"]));
    for browser in [&mut first, &mut second_tab] {
        let added = browser.receive().await;
        assert_eq!(added["event"], "pusher_internal:member_added");
        assert_eq!(
            added["data"],
            json!({ "user_id": "2", "user_info": { "name": "Jess" } })
        );
    }

    let (_, users) = server
        .request("GET", "/apps/app/channels/presence-team.1/users", None)
        .await;
    assert_eq!(users, json!({ "users": [{ "id": 1 }, { "id": "2" }] }));

    // Taylor's first tab leaving doesn't remove her while her second tab stays...
    first.socket.close(None).await.unwrap();
    jess.receives_nothing().await;
    second_tab.socket.close(None).await.unwrap();
    let removed = jess.receive().await;
    assert_eq!(removed["event"], "pusher_internal:member_removed");
    assert_eq!(removed["data"], json!({ "user_id": 1 }));
}

#[tokio::test]
async fn whispers_reach_other_members_with_the_senders_user_id() {
    let server = Server::start(|_| {}).await;
    let mut taylor = server.browser().await;
    let mut jess = server.browser().await;
    let mut outsider = server.browser().await;
    taylor.subscribe("presence-chat", Some(json!({ "user_id": 1 }))).await;
    jess.subscribe("presence-chat", Some(json!({ "user_id": 2 }))).await;
    taylor.receive().await;

    taylor
        .send(json!({
            "event": "client-typing",
            "channel": "presence-chat",
            "data": { "name": "Taylor" },
            "user_id": 2,
        }))
        .await;
    assert_eq!(
        jess.receive().await,
        json!({ "event": "client-typing", "channel": "presence-chat", "data": { "name": "Taylor" }, "user_id": 1 })
    );
    taylor.receives_nothing().await;

    outsider
        .send(json!({ "event": "client-typing", "channel": "presence-chat", "data": {} }))
        .await;
    assert_eq!(outsider.receive().await["data"]["code"], 4009);
    jess.receives_nothing().await;
}

#[tokio::test]
async fn cache_channels_replay_their_latest_event() {
    let server = Server::start(|_| {}).await;
    let mut early = server.browser().await;
    early.subscribe("cache-prices", None).await;
    assert_eq!(
        early.receive().await,
        json!({ "event": "pusher:cache_miss", "channel": "cache-prices" })
    );

    server
        .publish(json!({ "name": "PriceChanged", "channel": "cache-prices", "data": "{\"price\":10}" }))
        .await;
    early.receive().await;

    let mut late = server.browser().await;
    late.subscribe("cache-prices", None).await;
    assert_eq!(
        late.receive().await,
        json!({ "event": "PriceChanged", "channel": "cache-prices", "data": { "price": 10 } })
    );
}

#[tokio::test]
async fn refuses_unknown_keys_and_connections_over_the_limit() {
    let server = Server::start(|app| app.max_connections = Some(1)).await;

    let mut unknown = server.connect("wrong").await;
    assert_eq!(unknown.receive().await["data"]["code"], 4001);

    let _first = server.browser().await;
    let mut second = server.connect("key").await;
    assert_eq!(
        second.receive().await["data"],
        json!({ "code": 4004, "message": "Application is over connection quota" })
    );
}

#[tokio::test]
async fn the_api_rejects_bad_signatures_and_invalid_events() {
    let server = Server::start(|_| {}).await;

    let request = Request::post("/apps/app/events?auth_key=key&auth_timestamp=1&auth_signature=nope")
        .body(Body::from("{}"))
        .unwrap();
    let response = server.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let (status, errors) = server.publish(json!({ "name": "OrderShipped", "data": 5 })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        errors,
        json!({
            "data": ["The data field must be a string."],
            "channels": ["The channels field is required when channel is not present."],
            "channel": ["The channel field is required when channels is not present."],
        })
    );

    let (status, _) = server.request("GET", "/apps/other/connections", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn members_churning_on_a_channel_keep_one_consistent_member_list() {
    const MEMBERS: u64 = 8;
    const ROUNDS: usize = 200;
    let server = Server::start(|_| {}).await;
    let mut tasks = Vec::new();
    let barrier = Arc::new(tokio::sync::Barrier::new(usize::try_from(MEMBERS).unwrap()));
    for user in 0..MEMBERS {
        let mut browser = server.browser().await;
        let barrier = Arc::clone(&barrier);
        tasks.push(tokio::spawn(async move {
            let data = json!({ "user_id": user }).to_string();
            let subscribe = json!({
                "event": "pusher:subscribe",
                "data": {
                    "channel": "presence-churn",
                    "auth": browser.auth("presence-churn", Some(&data)),
                    "channel_data": data,
                },
            });
            // Empty and refill the channel while the other members do the same...
            for _ in 0..ROUNDS {
                browser.send(subscribe.clone()).await;
                browser
                    .send(json!({ "event": "pusher:unsubscribe", "data": { "channel": "presence-churn" } }))
                    .await;
            }
            browser.send(subscribe).await;

            // The member list this subscription received, then each join and leave after it, must...
            // add up without a member arriving twice or leaving without having arrived...
            let mut subscriptions = 0;
            let mut members: std::collections::BTreeSet<u64> = loop {
                let message = browser.receive().await;
                if message["event"] == "pusher_internal:subscription_succeeded" {
                    subscriptions += 1;
                    if subscriptions == ROUNDS + 1 {
                        break message["data"]["presence"]["ids"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|id| id.as_u64().unwrap())
                            .collect();
                    }
                }
            };
            barrier.wait().await;
            while let Ok(Some(Ok(message))) =
                tokio::time::timeout(Duration::from_millis(500), browser.socket.next()).await
            {
                let message: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                let data: Value = serde_json::from_str(message["data"].as_str().unwrap_or("null")).unwrap();
                match message["event"].as_str().unwrap() {
                    "pusher_internal:member_added" => {
                        assert!(members.insert(data["user_id"].as_u64().unwrap()), "{message}");
                    }
                    "pusher_internal:member_removed" => {
                        assert!(members.remove(&data["user_id"].as_u64().unwrap()), "{message}");
                    }
                    event => panic!("unexpected {event}"),
                }
            }
            assert_eq!(members, (0..MEMBERS).collect(), "user {user}'s member list");

            browser
        }));
    }
    let mut browsers = Vec::new();
    for task in tasks {
        browsers.push(task.await.unwrap());
    }

    let (_, users) = server
        .request("GET", "/apps/app/channels/presence-churn/users", None)
        .await;
    assert_eq!(users["users"].as_array().unwrap().len(), 8);

    // Every member is subscribed to the channel the application publishes to, rather than to one...
    // the server forgot as it emptied...
    let (status, _) = server
        .publish(json!({ "name": "Ping", "channel": "presence-churn", "data": "{}" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    for browser in &mut browsers {
        assert_eq!(browser.receive().await["event"], "Ping");
    }
}

#[tokio::test]
async fn a_connection_that_stops_reading_doesnt_hold_up_the_others() {
    let server = Server::start(|_| {}).await;
    // The stalled browser's socket takes only a few kilobytes, so the server's writes to it soon...
    // have to wait...
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let stream = socket.connect(server.address).await.unwrap();
    let url = format!("ws://{}/app/key?protocol=7", server.address);
    let (socket, _) = tokio_tungstenite::client_async(url, MaybeTlsStream::Plain(stream))
        .await
        .unwrap();
    let mut stalled = Browser {
        socket,
        id: String::new(),
    };
    stalled.receive().await;
    stalled.subscribe("orders", None).await;
    let mut reading = server.browser().await;
    reading.subscribe("orders", None).await;

    // Every write takes the server's one turn, which the stalled browser's write gives up...
    let data = "x".repeat(9000);
    for _ in 0..600 {
        let (status, _) = server
            .publish(json!({ "name": "Tick", "channel": "orders", "data": data }))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reading.receive().await["event"], "Tick");
    }
}

#[tokio::test]
async fn serves_secure_websockets_with_the_configured_certificate() {
    use rustls::pki_types::pem::PemObject as _;
    use rustls::pki_types::{CertificateDer, ServerName};

    let tls = crate::config::reverb::Tls {
        certificate: "src/reverb/testdata/localhost.pem".into(),
        key: Some("src/reverb/testdata/localhost-key.pem".into()),
    };
    let tls = super::tls::config(&tls, std::path::Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    let settings = Reverb {
        apps: vec![Settings::new("app", "key", SECRET)],
        ..Reverb::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // The middleware reads the client's address over TLS too...
    tokio::spawn(async move {
        super::serve(
            listener,
            &settings,
            &front(EnsureLocal),
            Some(tls),
            Log::default(),
            std::future::pending(),
        )
        .await
    });

    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_slice(include_bytes!("testdata/ca.pem")).unwrap())
        .unwrap();
    let client = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let stream = tokio_rustls::TlsConnector::from(Arc::new(client))
        .connect(
            ServerName::try_from("localhost").unwrap(),
            TcpStream::connect(address).await.unwrap(),
        )
        .await
        .unwrap();
    let url = format!("wss://localhost:{}/app/key?protocol=7", address.port());
    let (mut socket, _) = tokio_tungstenite::client_async(url, stream).await.unwrap();
    let established = socket.next().await.unwrap().unwrap();
    assert!(
        established
            .to_text()
            .unwrap()
            .starts_with(r#"{"event":"pusher:connection_established""#),
        "{established}"
    );

    // The port speaks only TLS...
    let url = format!("ws://localhost:{}/app/key?protocol=7", address.port());
    assert!(
        tokio_tungstenite::client_async(url, TcpStream::connect(address).await.unwrap())
            .await
            .is_err()
    );
}

/// What `reverb:start` puts in front of its routes for `middleware`, as the application builds it.
fn front(middleware: impl Middleware) -> Front {
    let group = MiddlewareGroup::new().with(middleware);

    Front::new(move |router| group.apply_to_router(router))
}

struct Refuse;

impl Middleware for Refuse {
    async fn handle(&self, _request: http::Request, _next: Next) -> crate::Result<http::Response> {
        Err(crate::abort(403))
    }
}

#[tokio::test]
async fn middleware_may_refuse_the_upgrade_and_the_api() {
    let server = Server::behind(front(Refuse), |_| {}).await;

    let refused = tokio_tungstenite::connect_async(format!("ws://{}/app/key?protocol=7", server.address)).await;
    let Err(tokio_tungstenite::tungstenite::Error::Http(response)) = refused else {
        panic!("expected the upgrade to be refused, got {refused:?}");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let (status, _) = server
        .publish(json!({ "name": "OrderShipped", "channel": "orders", "data": "{}" }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let response = server
        .router
        .clone()
        .oneshot(Request::get("/up").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// Counts the requests it passes on.
struct Count(Arc<AtomicUsize>);

impl Middleware for Count {
    async fn handle(&self, request: http::Request, next: Next) -> crate::Result<http::Response> {
        self.0.fetch_add(1, Ordering::Relaxed);

        Ok(next.run(request).await)
    }
}

#[tokio::test]
async fn middleware_that_passes_requests_on_lets_browsers_connect_and_receive_events() {
    let passed = Arc::new(AtomicUsize::new(0));
    let server = Server::behind(front(Count(Arc::clone(&passed))), |_| {}).await;
    let mut browser = server.browser().await;
    browser.subscribe("orders", None).await;

    let (status, _) = server
        .publish(json!({ "name": "OrderShipped", "channel": "orders", "data": "{\"id\":1}" }))
        .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        browser.receive().await,
        json!({ "event": "OrderShipped", "channel": "orders", "data": { "id": 1 } })
    );
    // The upgrade and the publish, but none of the messages on the open connection...
    assert_eq!(passed.load(Ordering::Relaxed), 2);
}

/// Refuses requests from other machines.
struct EnsureLocal;

impl Middleware for EnsureLocal {
    async fn handle(&self, request: http::Request, next: Next) -> crate::Result<http::Response> {
        crate::abort_unless(request.ip().is_loopback(), 403)?;

        Ok(next.run(request).await)
    }
}

#[tokio::test]
async fn middleware_reads_the_clients_address() {
    let settings = Reverb {
        apps: vec![Settings::new("app", "key", SECRET)],
        path: "reverb".into(),
        ..Reverb::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        super::serve(
            listener,
            &settings,
            &front(EnsureLocal),
            None,
            Log::default(),
            std::future::pending(),
        )
        .await
    });

    let url = format!("ws://{address}/reverb/app/key?protocol=7");
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let established = socket.next().await.unwrap().unwrap();

    assert!(
        established
            .to_text()
            .unwrap()
            .starts_with(r#"{"event":"pusher:connection_established""#),
        "{established}"
    );
}

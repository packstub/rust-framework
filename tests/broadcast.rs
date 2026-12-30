use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use laravel::Application;
use laravel::broadcast::{self, Broadcast, Channel, ChannelKind};
use laravel::config::Env;
use laravel::config::broadcasting::Reverb;
use laravel::event::{self, Event};
use laravel::http::client;
use laravel::testing::MakesHttpRequests;
use serde_json::{Value, json};
use tokio::sync::Notify;

struct NotSerializable;

#[derive(Event)]
#[event(broadcast(
    private = "orders.{order_id}",
    public = "shipping.{region}",
    private = "orders.{order_id}.updates",
    presence = "rooms.{room_id}",
    name = "order.shipped"
))]
struct Shipped {
    pub order_id: u64,
    #[event(rename = "status")]
    pub state: &'static str,
    region: &'static str,
    room_id: u64,
    _private: NotSerializable,
    pub(crate) _internal: NotSerializable,
    #[event(skip)]
    pub _secret: NotSerializable,
}

fn shipped() -> Shipped {
    Shipped {
        order_id: 42,
        state: "shipped",
        region: "west",
        room_id: 9,
        _private: NotSerializable,
        _internal: NotSerializable,
        _secret: NotSerializable,
    }
}

#[derive(Event)]
#[event(broadcast(public = "updates", immediately))]
struct Updated {
    pub id: u64,
}

#[derive(Event)]
#[event(broadcast)]
struct Manual {
    pub id: u64,
    _private: NotSerializable,
}

impl Broadcast for Manual {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![Channel::private(format!("manual.{}", self.id))?])
    }
}

#[derive(Event)]
#[event(broadcast(immediately))]
struct Custom {
    enabled: bool,
    destinations: bool,
    invalid_payload: bool,
}

impl Broadcast for Custom {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        if self.destinations {
            Ok(vec![Channel::presence("custom")?])
        } else {
            Ok(vec![])
        }
    }

    fn broadcast_as(&self) -> &str {
        "custom.changed"
    }

    fn broadcast_with(&self) -> laravel::Result<Value> {
        if self.invalid_payload {
            return Ok(json!(["not an object"]));
        }

        Ok(json!({"count": 17, "nested": {"ready": true}}))
    }

    fn broadcast_when(&self) -> bool {
        self.enabled
    }
}

fn configure() -> laravel::foundation::ApplicationBuilder {
    Application::configure().replace_env(Env::default())
}

fn publishing() -> laravel::foundation::ApplicationBuilder {
    configure().with_config(|config, _| {
        config.broadcasting.default = "reverb".into();
        config.broadcasting.queue_connection = Some("sync".into());
        config.broadcasting.add_connection(
            "reverb",
            Reverb::new("app", "key", "secret").endpoint("http://localhost:8080"),
        );
        config.broadcasting.add_connection(
            "secondary",
            Reverb::new("other-app", "other-key", "other-secret").endpoint("http://localhost:8081"),
        );
    })
}

#[tokio::test]
async fn one_off_channels_preserve_payloads_and_wire_names_without_a_local_event_identity() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = configure()
        .with_events({
            let calls = Arc::clone(&calls);
            move |events, _| {
                events.listen(move |_: Event<Updated>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        let payload = json!({"id": 73, "nested": {"ready": true}, "items": [1, null, "two"]});
        {
            let events = event::fake();
            broadcast::public("updates").send("Updated", &payload).await.unwrap();
            broadcast::private("orders.42")
                .send("order.shipped", json!({"status": "sent"}))
                .await
                .unwrap();
            broadcast::presence("rooms.9")
                .send_now(".room.changed", json!({"members": 2}))
                .await
                .unwrap();
            events.assert_dispatched_times::<Updated>(0);
            broadcasts.assert_not_broadcasted::<Updated>();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }

        let records = broadcasts.broadcast_named("Updated");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payload, payload);
        assert_eq!(records[0].channels, ["updates"]);
        assert_eq!(records[0].connection, "discard");
        assert_eq!(records[0].socket, None);
        assert!(records[0].queued);
        let records = broadcasts.broadcast_named("order.shipped");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].channels, ["private-orders.42"]);
        assert_eq!(records[0].payload, json!({"status": "sent"}));
        let records = broadcasts.broadcast_named(".room.changed");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].channels, ["presence-rooms.9"]);
        assert_eq!(records[0].payload, json!({"members": 2}));
        assert!(!records[0].queued);
        assert!(broadcasts.broadcast_named("room.changed").is_empty());
        assert!(broadcasts.broadcast_named("updated").is_empty());
        assert!(broadcasts.broadcast_named("order").is_empty());

        Updated { id: 8 }.dispatch().await.unwrap();
        broadcasts.assert_broadcasted_times::<Updated>(1);
        assert_eq!(broadcasts.broadcasted::<Updated>()[0].payload, json!({"id": 8}));
        let records = broadcasts.broadcast_named("Updated");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].payload, payload);
        assert_eq!(records[1].payload, json!({"id": 8}));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

struct OneOffPayload<'a> {
    label: &'a str,
    serializations: &'a AtomicUsize,
    fail: bool,
}

impl serde::Serialize for OneOffPayload<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.serializations.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(serde::ser::Error::custom("cannot serialize one-off payload"));
        }

        serde::Serialize::serialize(&json!({"label": self.label}), serializer)
    }
}

#[tokio::test]
async fn one_off_builders_are_lazy_and_invalid_messages_never_reach_delivery() {
    let app = publishing().create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        let http = client::fake().prevent_stray_requests();
        let serializations = AtomicUsize::new(0);
        let label = String::from("borrowed");
        let payload = || OneOffPayload {
            label: &label,
            serializations: &serializations,
            fail: false,
        };
        drop(broadcast::public("updates").send("changed", payload()));
        drop(broadcast::public("updates").send_now("changed", payload()));
        drop(
            broadcast::public("updates")
                .send("changed", payload())
                .to_others()
                .into_future(),
        );
        drop(
            broadcast::public("updates")
                .send_now("changed", payload())
                .into_future(),
        );
        assert_eq!(serializations.load(Ordering::SeqCst), 0);
        broadcasts.assert_nothing_broadcasted();

        assert!(
            broadcast::public("bad channel")
                .send("changed", payload())
                .await
                .is_err()
        );
        for name in ["", "pusher:reserved", "line\nbreak", &"x".repeat(201)] {
            assert!(broadcast::public("updates").send(name, payload()).await.is_err());
        }
        assert_eq!(serializations.load(Ordering::SeqCst), 0);
        assert!(
            broadcast::public("updates")
                .send("changed", payload())
                .except_socket("1.2.3")
                .await
                .is_err()
        );
        for value in [json!(null), json!(true), json!(42), json!("text"), json!([1])] {
            assert!(broadcast::public("updates").send("changed", value).await.is_err());
        }
        assert!(
            broadcast::public("updates")
                .send_now(
                    "changed",
                    OneOffPayload {
                        fail: true,
                        ..payload()
                    }
                )
                .await
                .is_err()
        );
        assert_eq!(serializations.load(Ordering::SeqCst), 1);
        broadcasts.assert_nothing_broadcasted();
        http.assert_nothing_sent();

        broadcast::public("updates")
            .send("changed", payload())
            .via("before")
            .except_socket("1.2")
            .via("secondary")
            .to_others()
            .await
            .unwrap();
        assert_eq!(serializations.load(Ordering::SeqCst), 2);
        let record = &broadcasts.broadcast_named("changed")[0];
        assert_eq!(record.connection, "secondary");
        assert_eq!(record.socket, None);
        assert_eq!(
            broadcasts.broadcast_named("changed")[0].payload,
            json!({"label": "borrowed"})
        );
    })
    .await;
}

async fn publish_one_off_from_request() -> laravel::Result<&'static str> {
    broadcast::private("orders.42")
        .send("order.progress", json!({"percent": 75}))
        .to_others()
        .via("secondary")
        .await?;
    Ok("published")
}

#[tokio::test]
async fn one_off_http_delivery_uses_connection_and_socket_metadata_and_rejects_malformed_request_sockets() {
    let app = publishing()
        .with_routing(|routing, _| {
            routing.routes(|routes| {
                routes.post("/one-off", publish_one_off_from_request);
            });
        })
        .create();
    app.scope(async || {
        let http = client::fake().with("*", 200).prevent_stray_requests();
        app.post("/one-off").header("X-Socket-ID", "123.456").await.assert_ok();
        app.post("/one-off").await.assert_ok();
        app.post("/one-off")
            .header("X-Socket-ID", "invalid")
            .await
            .assert_status(400);
        http.assert_sent_count(2);
        broadcast::presence("rooms.9")
            .send_now(".room.changed", json!({"members": 2}))
            .to_others()
            .except_socket("8.9")
            .via("secondary")
            .on_connection("nonexistent")
            .on_queue("unused")
            .await
            .unwrap();
        http.assert_sent_count(3);
        let requests = http.sent();
        for request in &requests {
            assert_eq!(request.method().as_str(), "POST");
            assert!(
                request
                    .url()
                    .starts_with("http://localhost:8081/apps/other-app/events?")
            );
        }
        let body: Value = serde_json::from_slice(requests[0].body()).unwrap();
        assert_eq!(body["name"], "order.progress");
        assert_eq!(body["channels"], json!(["private-orders.42"]));
        assert_eq!(body["socket_id"], "123.456");
        assert_eq!(
            serde_json::from_str::<Value>(body["data"].as_str().unwrap()).unwrap(),
            json!({"percent": 75})
        );
        let body: Value = serde_json::from_slice(requests[1].body()).unwrap();
        assert!(body.get("socket_id").is_none());
        let body: Value = serde_json::from_slice(requests[2].body()).unwrap();
        assert_eq!(body["name"], ".room.changed");
        assert_eq!(body["channels"], json!(["presence-rooms.9"]));
        assert_eq!(body["socket_id"], "8.9");
        assert_eq!(
            serde_json::from_str::<Value>(body["data"].as_str().unwrap()).unwrap(),
            json!({"members": 2})
        );
    })
    .await;
}

#[tokio::test]
async fn log_and_discard_deliver_without_reverb_and_preserve_local_listeners() {
    for driver in ["log", "discard"] {
        let (lines, _guard) = crate::support::Lines::capture();
        let calls = Arc::new(AtomicUsize::new(0));
        let listener_calls = Arc::clone(&calls);
        let app = Application::configure()
            .replace_env(Env::from_iter([("BROADCAST_CONNECTION", driver)]))
            .with_config(|config, _| {
                config.broadcasting.queue_connection = Some("sync".into());
            })
            .with_events(move |events, _| {
                events.listen(move |_: Event<Shipped>| {
                    let calls = Arc::clone(&listener_calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                });
            })
            .create();
        app.scope(async || {
            assert_eq!(laravel::config().broadcasting.default, driver);
            let http = client::fake();
            broadcast::event(shipped()).except_socket("17.93").await.unwrap();
            broadcast::event(Updated { id: 81 }).via(driver).await.unwrap();
            http.assert_nothing_sent();
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let records: Vec<_> = lines
            .json()
            .into_iter()
            .filter(|line| line["target"] == "laravel::broadcast")
            .collect();
        if driver == "discard" {
            assert!(records.is_empty());
            continue;
        }
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["level"], "INFO");
        let fields = &records[0]["fields"];
        assert_eq!(fields["event"], "order.shipped");
        assert_eq!(
            fields["channels"],
            "private-orders.42, shipping.west, private-orders.42.updates, presence-rooms.9"
        );
        assert_eq!(
            serde_json::from_str::<Value>(fields["payload"].as_str().unwrap()).unwrap(),
            json!({"order_id": 42, "status": "shipped"})
        );
        assert_eq!(fields["socket_id"], "17.93");
        assert_eq!(records[1]["fields"]["event"], "Updated");
        assert_eq!(
            serde_json::from_str::<Value>(records[1]["fields"]["payload"].as_str().unwrap()).unwrap(),
            json!({"id": 81})
        );
    }
}

#[tokio::test]
async fn shorthand_only_exposes_unrestricted_public_fields_and_interpolates_all_channels() {
    let app = configure().create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        shipped().dispatch().await.unwrap();
        Updated { id: 8 }.dispatch().await.unwrap();

        let records = broadcasts.broadcasted::<Shipped>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "order.shipped");
        assert_eq!(records[0].payload, json!({"order_id": 42, "status": "shipped"}));
        assert_eq!(
            records[0].channels,
            [
                "private-orders.42",
                "shipping.west",
                "private-orders.42.updates",
                "presence-rooms.9"
            ]
        );
        assert!(records[0].queued);
        assert_eq!(records[0].connection, "discard");
        assert_eq!(records[0].socket, None);
        let records = broadcasts.broadcasted::<Updated>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "Updated");
        assert_eq!(records[0].payload, json!({"id": 8}));
        assert_eq!(records[0].channels, ["updates"]);
        assert!(!records[0].queued);
    })
    .await;
}

#[tokio::test]
async fn manual_broadcast_defaults_and_custom_conditions_preserve_local_listeners() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = configure()
        .with_events({
            let calls = Arc::clone(&calls);
            move |events, _| {
                events.listen(move |_: Event<Custom>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        Manual {
            id: 6,
            _private: NotSerializable,
        }
        .dispatch()
        .await
        .unwrap();
        let records = broadcasts.broadcasted::<Manual>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "Manual");
        assert_eq!(records[0].payload, json!({"id": 6}));
        assert_eq!(records[0].channels, ["private-manual.6"]);

        for (enabled, destinations) in [(false, true), (true, false), (true, true)] {
            Custom {
                enabled,
                destinations,
                invalid_payload: false,
            }
            .dispatch()
            .await
            .unwrap();
        }
        let records = broadcasts.broadcasted::<Custom>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].name, "custom.changed");
        assert_eq!(records[0].payload, json!({"count": 17, "nested": {"ready": true}}));
        assert_eq!(records[0].channels, ["presence-custom"]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(
            Custom {
                enabled: true,
                destinations: true,
                invalid_payload: true
            }
            .dispatch()
            .await
            .is_err()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        broadcasts.assert_broadcasted_times::<Custom>(1);
    })
    .await;
}

#[tokio::test]
async fn nested_fakes_restore_the_enclosing_recording_and_do_not_cross_applications() {
    let app = configure().create();
    let other = configure().create();
    app.scope(async || {
        let outer = broadcast::fake();
        Updated { id: 1 }.dispatch().await.unwrap();
        {
            let inner = broadcast::fake();
            Updated { id: 2 }.dispatch().await.unwrap();
            inner.assert_broadcasted_times::<Updated>(1);
            assert_eq!(inner.broadcasted::<Updated>()[0].payload, json!({"id": 2}));
            outer.assert_broadcasted_times::<Updated>(1);
            other.scope(async || Updated { id: 30 }.dispatch().await).await.unwrap();
            inner.assert_broadcasted_times::<Updated>(1);
            other
                .scope(async || {
                    let isolated = broadcast::fake();
                    Updated { id: 3 }.dispatch().await.unwrap();
                    isolated.assert_broadcasted_times::<Updated>(1);
                })
                .await;
            inner.assert_broadcasted_times::<Updated>(1);
        }
        Updated { id: 4 }.dispatch().await.unwrap();
        assert_eq!(
            outer
                .broadcasted::<Updated>()
                .iter()
                .map(|record| record.payload.clone())
                .collect::<Vec<_>>(),
            [json!({"id": 1}), json!({"id": 4})]
        );
        drop(outer);
        let fresh = broadcast::fake();
        fresh.assert_nothing_broadcasted();
        Updated { id: 5 }.dispatch().await.unwrap();
        fresh.assert_broadcasted_times::<Updated>(1);
    })
    .await;
}

#[tokio::test]
async fn event_fake_suppresses_broadcasts_and_listeners_but_broadcast_fake_only_suppresses_delivery() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = configure()
        .with_events({
            let calls = Arc::clone(&calls);
            move |events, _| {
                events.listen(move |_: Event<Updated>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        {
            let events = event::fake();
            Updated { id: 1 }.dispatch().await.unwrap();
            events.assert_dispatched_times::<Updated>(1);
            broadcasts.assert_nothing_broadcasted();
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        Updated { id: 2 }.dispatch().await.unwrap();
        broadcasts.assert_broadcasted_times::<Updated>(1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    })
    .await;
}

#[tokio::test]
async fn dropping_the_last_broadcast_fake_restores_delivery() {
    let app = publishing().create();
    app.scope(async || {
        let http = client::fake().with("*", 200).prevent_stray_requests();
        {
            let broadcasts = broadcast::fake();
            Updated { id: 1 }.dispatch().await.unwrap();
            broadcasts.assert_broadcasted_times::<Updated>(1);
            http.assert_nothing_sent();
        }
        Updated { id: 2 }.dispatch().await.unwrap();
        http.assert_sent_count(1);
        let body: Value = serde_json::from_slice(http.sent()[0].body()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body["data"].as_str().unwrap()).unwrap(),
            json!({"id": 2})
        );
        assert!(body.get("socket_id").is_none());
    })
    .await;
}

#[tokio::test]
async fn the_fake_rejects_undefined_connections_as_publishing_does() {
    let app = publishing().create();
    app.scope(async || {
        let broadcasts = broadcast::fake();

        let event = broadcast::event(Updated { id: 1 }).via("pusher").await.unwrap_err();
        let message = broadcast::public("exports")
            .send("export.progress", json!({ "percent": 75 }))
            .via("pusher")
            .await
            .unwrap_err();
        let queue = broadcast::public("exports")
            .send("export.progress", json!({ "percent": 75 }))
            .on_connection("sqs-missing")
            .await
            .unwrap_err();

        assert_eq!((event.status().as_u16(), message.status().as_u16()), (500, 500));
        assert!(queue.to_string().contains("sqs-missing"), "{queue}");
        broadcasts.assert_nothing_broadcasted();
    })
    .await;
}

async fn publish_from_request() -> laravel::Result<&'static str> {
    broadcast::event(Updated { id: 73 })
        .to_others()
        .via("secondary")
        .await?;
    Ok("published")
}

#[tokio::test]
async fn request_socket_and_connection_override_are_metadata_not_payload_and_builders_are_lazy() {
    let app = publishing()
        .with_routing(|routing, _| {
            routing.routes(|routes| {
                routes.post("/broadcast", publish_from_request);
            });
        })
        .create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        drop(broadcast::event(Updated { id: 99 }).to_others().via("secondary"));
        broadcasts.assert_nothing_broadcasted();
        app.post("/broadcast")
            .header("X-Socket-ID", "123.456")
            .await
            .assert_ok();
        let records = broadcasts.broadcasted::<Updated>();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payload, json!({"id": 73}));
        assert_eq!(records[0].socket.as_deref(), Some("123.456"));
        assert_eq!(records[0].connection, "secondary");
        app.post("/broadcast").await.assert_ok();
        assert_eq!(broadcasts.broadcasted::<Updated>()[1].socket, None);
        app.post("/broadcast")
            .header("X-Socket-ID", "invalid")
            .await
            .assert_status(400);
        broadcasts.assert_broadcasted_times::<Updated>(2);
        broadcast::event(Updated { id: 74 }).except_socket("1.2").await.unwrap();
        assert_eq!(broadcasts.broadcasted::<Updated>()[2].socket.as_deref(), Some("1.2"));
        for invalid in ["", "1", ".2", "1.", "1.2.3", "one.2", "1.2\n"] {
            assert!(
                broadcast::event(Updated { id: 0 })
                    .except_socket(invalid)
                    .await
                    .is_err()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn publishes_signed_reverb_http_with_string_data_and_socket_outside_the_payload() {
    use hmac::{Hmac, KeyInit, Mac};
    use md5::{Digest, Md5};
    use sha2::Sha256;

    let app = publishing().create();
    app.scope(async || {
        let http = client::fake().with("*", 200).prevent_stray_requests();
        broadcast::event(shipped())
            .except_socket("1.2")
            .via("secondary")
            .await
            .unwrap();
        http.assert_sent_count(1);
        let requests = http.sent();
        let request = &requests[0];
        assert_eq!(request.method().as_str(), "POST");
        let url = url::Url::parse(request.url()).unwrap();
        assert_eq!(url.origin().ascii_serialization(), "http://localhost:8081");
        assert_eq!(url.path(), "/apps/other-app/events");
        let body: Value = serde_json::from_slice(request.body()).unwrap();
        assert_eq!(body["name"], "order.shipped");
        assert_eq!(
            body["channels"],
            json!([
                "private-orders.42",
                "shipping.west",
                "private-orders.42.updates",
                "presence-rooms.9"
            ])
        );
        assert_eq!(body["socket_id"], "1.2");
        let data: Value = serde_json::from_str(body["data"].as_str().expect("Reverb data is a JSON string")).unwrap();
        assert_eq!(data, json!({"order_id": 42, "status": "shipped"}));

        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["auth_key"], "other-key");
        assert_eq!(query["auth_version"], "1.0");
        assert!(query["auth_timestamp"].parse::<u64>().is_ok());
        assert_eq!(query["body_md5"], hex::encode(Md5::digest(request.body())));
        let canonical = query
            .iter()
            .filter(|(key, _)| key.as_str() != "auth_signature")
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("&");
        let mut signature = Hmac::<Sha256>::new_from_slice(b"other-secret").unwrap();
        signature.update(format!("POST\n/apps/other-app/events\n{canonical}").as_bytes());
        assert_eq!(query["auth_signature"], hex::encode(signature.finalize().into_bytes()));
    })
    .await;
}

#[tokio::test]
async fn provider_failure_prevents_listeners_but_listener_failure_does_not_retract_publishing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let app = publishing()
        .with_events({
            let calls = Arc::clone(&calls);
            move |events, _| {
                events.listen(move |_: Event<Updated>| {
                    let calls = Arc::clone(&calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Err::<(), _>(laravel::abort_with(500, "listener failed"))
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        let http = client::fake().with("*", client::sequence().push(503).push(401).push(200));
        assert!(Updated { id: 1 }.dispatch().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let refused = Updated { id: 1 }.dispatch().await.unwrap_err();
        assert_eq!(refused.to_string(), "Reverb refused the broadcast with HTTP 401");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(Updated { id: 2 }.dispatch().await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        http.assert_sent_count(3);
        let published: Value = serde_json::from_slice(http.sent()[2].body()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(published["data"].as_str().unwrap()).unwrap(),
            json!({"id": 2})
        );
    })
    .await;
}

#[tokio::test]
async fn background_dispatch_keeps_the_application_fake_and_finishes_without_blocking_the_caller() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(Notify::new());
    let app = configure()
        .with_events({
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let finished = Arc::clone(&finished);
            move |events, _| {
                events.listen(move |_: Event<Updated>| {
                    let entered = Arc::clone(&entered);
                    let release = Arc::clone(&release);
                    let finished = Arc::clone(&finished);
                    async move {
                        entered.notify_one();
                        release.notified().await;
                        finished.notify_one();
                    }
                });
            }
        })
        .create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        Updated { id: 12 }.dispatch_background().unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        broadcasts.assert_broadcasted_times::<Updated>(1);
        assert_eq!(broadcasts.broadcasted::<Updated>()[0].payload, json!({"id": 12}));
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(5), finished.notified())
            .await
            .unwrap();
    })
    .await;
}

#[test]
fn channels_validate_wire_names_including_the_private_prefix() {
    let channel = Channel::public("private-orders.1").unwrap();
    assert_eq!(
        (channel.kind(), channel.name()),
        (ChannelKind::Public, "private-orders.1")
    );
    let channel = Channel::presence("rooms.2").unwrap();
    assert_eq!((channel.kind(), channel.name()), (ChannelKind::Presence, "rooms.2"));
    for invalid in ["", "has space", "bad/path", "bad\nname", "café"] {
        assert!(Channel::public(invalid).is_err());
    }
    assert!(Channel::public("x".repeat(200)).is_ok());
    assert!(Channel::public("x".repeat(201)).is_err());
    assert!(Channel::private("x".repeat(192)).is_ok());
    assert!(Channel::private("x".repeat(193)).is_err());
    assert!(Channel::presence("x".repeat(191)).is_ok());
    assert!(Channel::presence("x".repeat(192)).is_err());
}

#[cfg(feature = "database-sqlite")]
mod transactions {
    use super::*;
    use laravel::config::database::ConnectionConfig;
    use laravel::db;
    use serde::{Serialize, Serializer};

    fn database(builder: laravel::foundation::ApplicationBuilder) -> laravel::foundation::ApplicationBuilder {
        builder.with_config(|config, _| {
            let mut connection = ConnectionConfig::new("sqlite::memory:");
            connection.max_connections = 1;
            connection.idle_timeout = None;
            connection.max_lifetime = None;
            config.database.default = "primary".into();
            config.database.connections.insert("primary".into(), connection);
        })
    }

    #[derive(Event)]
    #[event(broadcast(public = "queued"))]
    struct Queued {
        pub id: u64,
    }

    #[tokio::test]
    async fn one_off_queued_messages_follow_commit_and_savepoints_but_immediate_messages_survive_rollback()
    -> laravel::Result<()> {
        let app = database(configure()).create();
        app.scope(async || {
            let broadcasts = broadcast::fake();
            let connection = db::default_connection()?;
            let serializations = AtomicUsize::new(0);
            let mut label = String::from("at send");
            connection
                .transaction(async |tx| {
                    broadcast::private("orders.42")
                        .send(
                            "progress",
                            OneOffPayload {
                                label: &label,
                                serializations: &serializations,
                                fail: false,
                            },
                        )
                        .await?;
                    assert_eq!(serializations.load(Ordering::SeqCst), 1);
                    label.clear();
                    label.push_str("after send");
                    broadcasts.assert_nothing_broadcasted();

                    let mut committed = tx.begin().await?;
                    committed
                        .scope(async |_| broadcast::public("updates").send("progress", json!({"id": 2})).await)
                        .await?;
                    committed.commit().await?;
                    broadcasts.assert_nothing_broadcasted();
                    let mut rolled_back = tx.begin().await?;
                    rolled_back
                        .scope(async |_| broadcast::public("updates").send("progress", json!({"id": 3})).await)
                        .await?;
                    rolled_back.rollback().await?;
                    broadcasts.assert_nothing_broadcasted();
                    Ok(())
                })
                .await?;
            let records = broadcasts.broadcast_named("progress");
            assert_eq!(records.len(), 2);
            let private = records
                .iter()
                .find(|record| record.channels == ["private-orders.42"])
                .unwrap();
            assert_eq!(private.payload, json!({"label": "at send"}));
            let public = records.iter().find(|record| record.channels == ["updates"]).unwrap();
            assert_eq!(public.payload, json!({"id": 2}));
            assert!(records.iter().all(|record| record.queued));
            assert_eq!(serializations.load(Ordering::SeqCst), 1);

            let rollback: laravel::Result<()> = connection
                .transaction(async |_| {
                    broadcast::public("updates").send("progress", json!({"id": 4})).await?;
                    broadcast::public("updates")
                        .send_now("progress", json!({"id": 5}))
                        .await?;
                    let records = broadcasts.broadcast_named("progress");
                    assert_eq!(records.len(), 3);
                    assert_eq!(records[2].payload, json!({"id": 5}));
                    assert!(!records[2].queued);
                    Err(laravel::abort_with(409, "discard queued one-off"))
                })
                .await;
            assert!(rollback.is_err());
            let records = broadcasts.broadcast_named("progress");
            assert_eq!(records.len(), 3);
            assert_eq!(records[2].payload, json!({"id": 5}));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn queued_and_immediate_event_broadcasts_wait_for_commit_and_savepoints() -> laravel::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = database(configure())
            .with_events({
                let calls = Arc::clone(&calls);
                move |events, _| {
                    events.listen(move |_: Event<Queued>| {
                        let calls = Arc::clone(&calls);
                        async move {
                            calls.fetch_add(1, Ordering::SeqCst);
                        }
                    });
                }
            })
            .create();
        app.scope(async || {
            let broadcasts = broadcast::fake();
            let connection = db::default_connection()?;
            connection
                .transaction(async |tx| {
                    Queued { id: 1 }.dispatch().await?;
                    assert_eq!(calls.load(Ordering::SeqCst), 0);
                    broadcasts.assert_not_broadcasted::<Queued>();
                    Updated { id: 10 }.dispatch().await?;
                    broadcasts.assert_not_broadcasted::<Updated>();

                    let mut committed = tx.begin().await?;
                    committed.scope(async |_| Queued { id: 2 }.dispatch().await).await?;
                    committed.commit().await?;
                    broadcasts.assert_not_broadcasted::<Queued>();
                    let mut rolled_back = tx.begin().await?;
                    rolled_back.scope(async |_| Queued { id: 3 }.dispatch().await).await?;
                    rolled_back.rollback().await?;
                    Ok(())
                })
                .await?;
            let mut ids = broadcasts
                .broadcasted::<Queued>()
                .iter()
                .map(|record| record.payload["id"].as_u64().unwrap())
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, [1, 2]);
            broadcasts.assert_broadcasted_times::<Updated>(1);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            let rollback: laravel::Result<()> = connection
                .transaction(async |_| {
                    Queued { id: 4 }.dispatch().await?;
                    Updated { id: 11 }.dispatch().await?;
                    Err(laravel::abort_with(409, "roll back"))
                })
                .await;
            assert!(rollback.is_err());
            broadcasts
                .assert_broadcasted_times::<Queued>(2)
                .assert_broadcasted_times::<Updated>(1);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            Ok(())
        })
        .await
    }

    struct Observed {
        value: Arc<AtomicUsize>,
        serializations: Arc<AtomicUsize>,
    }

    impl Serialize for Observed {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            self.serializations.fetch_add(1, Ordering::SeqCst);
            serializer.serialize_u64(self.value.load(Ordering::SeqCst) as u64)
        }
    }

    #[derive(Event)]
    #[event(at_dispatch, broadcast(public = "snapshots"))]
    struct Snapshot {
        pub observed: Observed,
    }

    #[derive(Event)]
    #[event(broadcast(public = "snapshots"))]
    struct HeldSnapshot {
        pub observed: Observed,
    }

    #[tokio::test]
    async fn at_dispatch_events_snapshot_at_dispatch_but_held_events_snapshot_at_commit() -> laravel::Result<()> {
        let app = database(configure()).create();
        let value = Arc::new(AtomicUsize::new(7));
        let early_calls = Arc::new(AtomicUsize::new(0));
        let held_calls = Arc::new(AtomicUsize::new(0));
        app.scope(async || {
            let broadcasts = broadcast::fake();
            db::default_connection()?
                .transaction(async |_| {
                    Snapshot {
                        observed: Observed {
                            value: Arc::clone(&value),
                            serializations: Arc::clone(&early_calls),
                        },
                    }
                    .dispatch()
                    .await?;
                    HeldSnapshot {
                        observed: Observed {
                            value: Arc::clone(&value),
                            serializations: Arc::clone(&held_calls),
                        },
                    }
                    .dispatch()
                    .await?;
                    assert_eq!(early_calls.load(Ordering::SeqCst), 1);
                    assert_eq!(held_calls.load(Ordering::SeqCst), 0);
                    broadcasts.assert_nothing_broadcasted();
                    value.store(29, Ordering::SeqCst);
                    Ok(())
                })
                .await?;
            assert_eq!(early_calls.load(Ordering::SeqCst), 1);
            assert_eq!(held_calls.load(Ordering::SeqCst), 1);
            assert_eq!(broadcasts.broadcasted::<Snapshot>()[0].payload, json!({"observed": 7}));
            assert_eq!(
                broadcasts.broadcasted::<HeldSnapshot>()[0].payload,
                json!({"observed": 29})
            );

            let rollback: laravel::Result<()> = db::default_connection()?
                .transaction(async |_| {
                    HeldSnapshot {
                        observed: Observed {
                            value: Arc::clone(&value),
                            serializations: Arc::clone(&held_calls),
                        },
                    }
                    .dispatch()
                    .await?;
                    Err(laravel::abort_with(409, "discard event"))
                })
                .await;
            assert!(rollback.is_err());
            assert_eq!(held_calls.load(Ordering::SeqCst), 1);
            broadcasts.assert_broadcasted_times::<HeldSnapshot>(1);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn database_queue_overrides_select_delivery_queue_and_retries_keep_the_original_payload()
    -> laravel::Result<()> {
        use laravel::config::queue::DatabaseQueue;
        use laravel::testing::MakesConsoleRequests;
        use laravel::time::{Timestamp, ToSpan};

        let app = database(publishing())
            .with_config(|config, _| {
                config.queue.default = "sync".into();
                config
                    .queue
                    .add_connection("deliveries", DatabaseQueue::new().queue("wrong-default"));
                config.broadcasting.queue = Some("wrong-broadcast-default".into());
            })
            .create();
        app.travel_to(Timestamp::from_second(1_800_000_000).unwrap());
        let value = Arc::new(AtomicUsize::new(13));
        let calls = Arc::new(AtomicUsize::new(0));
        app.scope(async || {
            let connection = db::default_connection()?;
            connection
                .query(crate::support::queue::create_table(connection.driver()))
                .statement()
                .await?;
            let http = client::fake()
                .with("*", client::sequence().push(503).push(200).push(200))
                .prevent_stray_requests();
            broadcast::event(Snapshot {
                observed: Observed {
                    value: Arc::clone(&value),
                    serializations: Arc::clone(&calls),
                },
            })
            .via("secondary")
            .except_socket("8.9")
            .on_connection("deliveries")
            .on_queue("wire")
            .await?;
            http.assert_nothing_sent();
            let queue: Option<String> = connection.query("SELECT queue FROM jobs").scalar().await?;
            assert_eq!(queue.as_deref(), Some("wire"));
            let count: Option<i64> = connection.query("SELECT COUNT(*) FROM jobs").scalar().await?;
            assert_eq!(count, Some(1));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            value.store(97, Ordering::SeqCst);

            tokio::time::timeout(
                Duration::from_secs(15),
                app.command("queue:work deliveries --queue=wire --stop-when-empty"),
            )
            .await
            .unwrap()
            .assert_successful();
            http.assert_sent_count(1);
            app.travel(2.seconds());
            tokio::time::timeout(
                Duration::from_secs(15),
                app.command("queue:work deliveries --queue=wire --stop-when-empty"),
            )
            .await
            .unwrap()
            .assert_successful();
            http.assert_sent_count(2);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let requests = http.sent();
            assert_eq!(requests[0].body(), requests[1].body());
            let body: Value = serde_json::from_slice(requests[1].body()).unwrap();
            assert_eq!(body["name"], "Snapshot");
            assert_eq!(body["channels"], json!(["snapshots"]));
            assert_eq!(body["socket_id"], "8.9");
            assert_eq!(
                serde_json::from_str::<Value>(body["data"].as_str().unwrap()).unwrap(),
                json!({"observed": 13})
            );
            assert!(requests.iter().all(|request| {
                request
                    .url()
                    .starts_with("http://localhost:8081/apps/other-app/events?")
            }));
            let remaining: Option<i64> = connection.query("SELECT COUNT(*) FROM jobs").scalar().await?;
            assert_eq!(remaining, Some(0));

            broadcast::private("exports.42")
                .send("export.progress", json!({"percent": 75}))
                .via("secondary")
                .except_socket("9.10")
                .on_connection("deliveries")
                .on_queue("one-offs")
                .await?;
            http.assert_sent_count(2);
            let queue: Option<String> = connection.query("SELECT queue FROM jobs").scalar().await?;
            assert_eq!(queue.as_deref(), Some("one-offs"));
            tokio::time::timeout(
                Duration::from_secs(15),
                app.command("queue:work deliveries --queue=one-offs --stop-when-empty"),
            )
            .await
            .unwrap()
            .assert_successful();
            http.assert_sent_count(3);
            let requests = http.sent();
            assert!(
                requests[2]
                    .url()
                    .starts_with("http://localhost:8081/apps/other-app/events?")
            );
            let body: Value = serde_json::from_slice(requests[2].body()).unwrap();
            assert_eq!(body["name"], "export.progress");
            assert_eq!(body["channels"], json!(["private-exports.42"]));
            assert_eq!(body["socket_id"], "9.10");
            assert_eq!(
                serde_json::from_str::<Value>(body["data"].as_str().unwrap()).unwrap(),
                json!({"percent": 75})
            );
            let remaining: Option<i64> = connection.query("SELECT COUNT(*) FROM jobs").scalar().await?;
            assert_eq!(remaining, Some(0));
            Ok(())
        })
        .await
    }
}

mod shadowed_prelude {
    #[expect(dead_code, reason = "it only shadows the prelude's `Ok`")]
    struct Ok;

    #[derive(laravel::event::Event)]
    #[event(broadcast(public = "orders"))]
    pub struct Placed {
        pub id: u64,
    }
}

#[cfg(feature = "inertia")]
#[derive(Event)]
#[event(broadcast(immediately))]
struct OrderStatusChanged {
    pub order_id: u64,
    pub status: &'static str,
}

#[cfg(feature = "inertia")]
impl Broadcast for OrderStatusChanged {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(vec![Channel::private(format!("orders.{}", self.order_id))?])
    }

    fn broadcast_props(&self) -> laravel::Result<Value> {
        if self.status == "invalid" {
            return Ok(json!("not an object"));
        }

        Ok(json!({ "order": { "id": self.order_id, "status": self.status }, "order.total": "9.99" }))
    }
}

#[cfg(feature = "inertia")]
#[tokio::test]
async fn broadcast_props_are_sent_under_the_inertia_key_beside_the_payload() {
    let app = configure().create();
    app.scope(async || {
        let broadcasts = broadcast::fake();
        OrderStatusChanged {
            order_id: 42,
            status: "delivered",
        }
        .dispatch()
        .await
        .unwrap();

        let records = broadcasts.broadcasted::<OrderStatusChanged>();
        assert_eq!(
            records[0].payload,
            json!({
                "order_id": 42,
                "status": "delivered",
                "__inertia": { "props": { "order": { "id": 42, "status": "delivered" }, "order.total": "9.99" } },
            })
        );

        let error = OrderStatusChanged {
            order_id: 42,
            status: "invalid",
        }
        .dispatch()
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "broadcast props must serialize to a JSON object, not `\"not an object\"`"
        );
        assert_eq!(broadcasts.broadcasted::<OrderStatusChanged>().len(), 1);
    })
    .await;
}

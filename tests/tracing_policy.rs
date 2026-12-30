//! The tracing export policy: every traced path runs with planted values, and the exported spans
//! must hold none of them (the leak check) and must match one row per span type (the conformance
//! check). Installing the logger sets the process's subscriber, so this file is its own test
//! binary, with one test that exports spans. A second test reads the framework's source to check
//! that each log line about an error exports its summary.
//!
//! PostgreSQL and Redis paths run when `LARAVEL_TEST_POSTGRES_URL` and `LARAVEL_TEST_REDIS_URL`
//! are set.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::database::{ConnectionConfig, Database};
use laravel::config::mail::Resend;
use laravel::config::queue::FailedJobs;
use laravel::config::sms::Telnyx;
use laravel::db::{self, DatabaseManager};
use laravel::http::client;
use laravel::queue::{Job, Queueable};
use laravel::routing::Router;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use opentelemetry::Value;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SdkTracerProvider, SimpleSpanProcessor, SpanData, SpanExporter};
use serde_json::json;

const ADDRESS: &str = "planted-address@example.test";
const PHONE: &str = "+15555550142";
const SUBJECT: &str = "PlantedSubject";
const BODY: &str = "PlantedBody";
const BOUND: &str = "PlantedBound";
const LITERAL: &str = "PlantedLiteral";
const CAST: &str = "PlantedCast";
const REDIS_ARGUMENT: &str = "PlantedRedisArgument";
const RESPONSE_BODY: &str = "PlantedResponseBody";
const QUERY_VALUE: &str = "PlantedQueryValue";
const CACHED: &str = "PlantedCachedValue";
const SLACK_VALUE: &str = "PlantedSlackValue";
const CONTEXT_VALUE: &str = "PlantedContextValue";
const WEBHOOK_SECRET: &str = "PlantedWebhookSecret";
const RESPONSE_SECRET: &str = "PlantedResponseSecret";
const SLACK_SECRET: &str = "slack-signing-secret";

const MARKERS: [&str; 15] = [
    ADDRESS,
    PHONE,
    SUBJECT,
    BODY,
    BOUND,
    LITERAL,
    CAST,
    REDIS_ARGUMENT,
    RESPONSE_BODY,
    QUERY_VALUE,
    CACHED,
    SLACK_VALUE,
    CONTEXT_VALUE,
    WEBHOOK_SECRET,
    RESPONSE_SECRET,
];

/// The fields a framework log line may export.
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

#[derive(Debug, Clone, Default)]
struct Exported(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for Exported {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.0.lock().unwrap().extend(batch);
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Refund {
    invoice: u64,
}

#[laravel::slack::action(name = "tests.policy.refund")]
impl Refund {
    async fn handle(self, interaction: &laravel::slack::Interaction) -> laravel::Result<()> {
        let _ = interaction.reply("Refunded").await;

        Ok(())
    }
}

struct PolicySlackTeam(String);

impl laravel::notification::ReceivesSlack for PolicySlackTeam {
    fn slack_route(&self) -> Option<laravel::slack::Route> {
        Some(laravel::slack::Route::webhook(&self.0))
    }
}

struct PolicySlackNotice;

#[laravel::notification]
impl PolicySlackNotice {
    fn slack(&self, _: &PolicySlackTeam) -> laravel::slack::Message {
        laravel::slack::Message::new("Hi")
    }
}

/// A value whose serialization fails with an error that quotes it.
struct Unserializable;

impl serde::Serialize for Unserializable {
    fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom(format!(
            "{CONTEXT_VALUE} can't be serialized"
        )))
    }
}

/// A signed Slack `block_actions` request for `tests.policy.refund`: its body, timestamp, and
/// signature.
fn signed_slack_click(value: &serde_json::Value, response_url: Option<&str>) -> (String, String, String) {
    use hmac::{Hmac, KeyInit, Mac};

    let mut payload = json!({
        "type": "block_actions",
        "user": { "id": "U777", "team_id": "T1" },
        "container": { "type": "message", "channel_id": "C0123", "message_ts": "1.2" },
        "actions": [{
            "type": "button",
            "action_id": "tests.policy.refund#1",
            "value": value.to_string(),
        }],
    });
    if let Some(url) = response_url {
        payload["response_url"] = json!(url);
    }
    let body = serde_urlencoded::to_string([("payload", payload.to_string())]).unwrap();
    let timestamp = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs().to_string();
    let mut mac = <Hmac<sha2::Sha256> as KeyInit>::new_from_slice(SLACK_SECRET.as_bytes()).unwrap();
    mac.update(format!("v0:{timestamp}:{body}").as_bytes());

    (
        body,
        timestamp,
        format!("v0={}", hex::encode(mac.finalize().into_bytes())),
    )
}

fn stale_slack_click() -> (String, String, String) {
    signed_slack_click(&json!({ "invoice": SLACK_VALUE }), None)
}

#[derive(Queueable)]
struct Receipt;

#[laravel::queue::job(name = "receipts.send")]
impl Receipt {
    async fn handle(self) {}
}

/// Exit with code 3 without an error.
#[derive(clap::Parser)]
#[command(name = "exits")]
struct Exits;

#[laravel::console::command]
impl Exits {
    async fn handle(self) -> laravel::Result<u8> {
        Ok(3)
    }
}

fn sqlite() -> laravel::Result<db::Connection> {
    DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new("sqlite::memory:"))
}

/// Every traced path, with the planted values. Failures are the point, so they're ignored here and
/// checked in the exported spans.
async fn plant() -> laravel::Result<&'static str> {
    let _ = client::get("http://127.0.0.1:9/refused").await;
    let _http = client::fake()
        .with(
            "api.resend.com/emails",
            client::response().status(422).json(json!({
                "statusCode": 422,
                "name": "validation_error",
                "message": format!("{ADDRESS} can't receive {SUBJECT}"),
            })),
        )
        .with(
            "api.telnyx.com/v2/messages",
            client::response().status(422).json(json!({
                "errors": [{ "code": "40310", "title": "Invalid 'to' address", "detail": format!("{PHONE} is invalid") }]
            })),
        )
        .with("failing.test/*", client::response().status(500).body(RESPONSE_BODY))
        .with("flaky.test/*", client::sequence().push(503).push(200))
        .with("search.test/*", client::response().status(200))
        .with("discord.com/*", client::response().status(204))
        .with(
            "hooks.slack.com/services/*",
            client::sequence().push("ok").push(client::failed_connection()),
        );

    let message = || laravel::mail::Message::new().subject(SUBJECT).text(BODY);
    laravel::mail::to(ADDRESS).send(message()).await?;
    let _ = laravel::mail::mailer("resend").to(ADDRESS).send(message()).await;
    laravel::sms::to(PHONE).send(BODY).await?;
    let _ = laravel::sms::to(PHONE).sender("telnyx").send(BODY).await;
    let _ = client::post(format!("https://discord.com/api/webhooks/1/{WEBHOOK_SECRET}"))
        .redact_url()
        .await;
    let webhook = PolicySlackTeam(format!("https://hooks.slack.com/services/T0/B0/{WEBHOOK_SECRET}"));
    laravel::notification::to(&webhook).send(PolicySlackNotice).await?;
    let _ = laravel::notification::to(&webhook).send(PolicySlackNotice).await;

    let connection = sqlite()?;
    db::query!(
        connection,
        r#"create table "orders" ("id" integer primary key, "status" text)"#
    )
    .statement()
    .await?;
    db::query!(connection, r#"insert into "orders" ("status") values ({BOUND})"#)
        .insert()
        .await?;
    let literal = format!(r#"select "id" from "orders" where "status" = '{LITERAL}' and "id" > 41"#);
    connection.query(db::AssertSqlSafe(literal)).select().await?;
    let missing = format!(r#"select "id" from "missing" where "status" = '{LITERAL}'"#);
    let _ = connection.query(db::AssertSqlSafe(missing)).select().await;

    // Nested savepoints, and a commit that a deferred foreign key fails, which Laravel rolls back...
    db::query!(
        connection,
        r#"create table "refunds" ("order_id" integer references "orders" ("id") deferrable initially deferred)"#
    )
    .statement()
    .await?;
    let mut tx = connection.begin().await?;
    db::query!(tx, r#"insert into "refunds" ("order_id") values (404)"#)
        .insert()
        .await?;
    let mut outer = tx.begin().await?;
    outer.begin().await?.commit().await?;
    outer.rollback().await?;
    let _ = tx.commit().await;

    #[cfg(feature = "database-postgres")]
    if let Ok(url) = std::env::var("LARAVEL_TEST_POSTGRES_URL") {
        let postgres = DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new(url))?;
        let _ = db::query!(postgres, "select {CAST}::integer").select().await;
        let _ = postgres
            .query(db::AssertSqlSafe(format!("select '{CAST}'::integer")))
            .select()
            .await;
    }

    #[cfg(feature = "redis")]
    if let Ok(url) = std::env::var("LARAVEL_TEST_REDIS_URL") {
        use laravel::config::redis::{ConnectionConfig, Redis};
        use laravel::redis::{Commands, RedisManager};

        let mut config = Redis::default();
        config.add_connection("planted", ConnectionConfig::new(url));
        let mut redis = RedisManager::new(&config).connection("planted")?;
        let key = "laravel-test:tracing-policy";
        redis.set(key, REDIS_ARGUMENT).await?;
        let _ = redis.incr(key, 1).await;
        let _ = redis.lpush(key, REDIS_ARGUMENT).await;
        redis.del(key).await?;
    }

    laravel::cache::put("planted", CACHED, Duration::from_secs(60)).await?;
    let _ = laravel::cache::get::<i64>("planted").await;
    let _ = laravel::cache::many::<i64>(["planted", "absent"]).await;
    tracing::info!(order = 7, "the app logs its own line");
    laravel::context::add("planted", Unserializable);

    let _ = client::get("https://failing.test/charges").ensure_successful().await;
    client::get(format!("https://search.test/?q={QUERY_VALUE}&page=2")).await?;
    client::get("https://flaky.test/charge")
        .retry(2, Duration::from_millis(1))
        .await?;

    laravel::queue::dispatch(Receipt).on_connection("sync").await?;

    Ok("planted")
}

/// A handler that wraps a failing query's error in its own context.
async fn charge() -> laravel::Result<String> {
    let connection = sqlite()?;
    let missing = format!(r#"select "id" from "charges" where "card" = '{LITERAL}'"#);
    connection
        .query(db::AssertSqlSafe(missing))
        .select()
        .await
        .map_err(|error| error.context(format!("charging {ADDRESS}")))?;

    Ok("charged".into())
}

/// The exported fields of one span type.
struct Row {
    /// The span's name, and an attribute that tells it from other spans of the same name.
    name: &'static str,
    with: Option<(&'static str, Value)>,
    without: Option<&'static str>,
    kind: SpanKind,
    attributes: Vec<(&'static str, Value)>,
    status: Status,
}

impl Row {
    fn new(name: &'static str, kind: SpanKind) -> Self {
        Self {
            name,
            with: None,
            without: None,
            kind,
            attributes: Vec::new(),
            status: Status::Unset,
        }
    }

    fn with(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.with = Some((key, value.into()));
        self
    }

    fn without(mut self, key: &'static str) -> Self {
        self.without = Some(key);
        self
    }

    fn has(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.attributes.push((key, value.into()));
        self
    }

    fn fails(mut self, error_type: &'static str, description: &'static str) -> Self {
        self.attributes.push(("error.type", Value::from(error_type)));
        self.status = Status::error(description);
        self
    }
}

#[tokio::test]
async fn exported_spans_hold_no_planted_values_and_match_their_conventions() {
    let exported = Exported::default();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(SimpleSpanProcessor::new(exported.clone()))
        .build();
    let app = Application::configure()
        .replace_env(Env::from_iter([("LOG_LEVEL", "debug"), ("CACHE_STORE", "memory")]))
        .with_config(|config, _| {
            config.app.key = Some(laravel::crypt::Encrypter::generate_key(
                laravel::crypt::Cipher::Aes256Cbc,
            ));
            config.queue.default = "sync".into();
            config.mail.add_mailer("resend", Resend::new("re_test"));
            config
                .sms
                .add_sender("telnyx", Telnyx::new("KEY_TEST").from("+15555550100"));
            config.queue.failed = FailedJobs::Discard;
            config.slack.signing_secret = Some(SLACK_SECRET.into());
        })
        .with_routing(|routing, _| {
            routing.routes(|route: &mut Router| {
                route.get("/plant", plant);
                route.post("/charge", charge);
                route.post("/slack/interactions", laravel::slack::interactions);
                route.post("/refund", async || {
                    Err::<String, _>(laravel::Error::msg("the refund gateway timed out"))
                });
                route.get("/gateway", async || (laravel::http::StatusCode::BAD_GATEWAY, "down"));
                route.get("/unavailable", async || Err::<String, _>(laravel::abort(503)));
            });
        })
        .with_commands(|commands, _| {
            commands.add::<Exits>();
        })
        .with_logging(move |logging, _| {
            logging.tracer_provider(provider);
        })
        .create();
    let logs = app.init_logging().expect("the logger installs");

    app.get("/plant").await.assert_ok();
    app.post("/charge").await.assert_status(500);
    app.post("/refund").await.assert_status(500);
    app.get("/gateway").await.assert_status(502);
    app.get("/unavailable").await.assert_status(503);
    app.command("exits").await.assert_exit_code(3);
    let (body, timestamp, signature) = stale_slack_click();
    app.post("/slack/interactions")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("x-slack-request-timestamp", &timestamp)
        .header("x-slack-signature", &signature)
        .body(body)
        .await
        .assert_ok();
    app.scope(async || {
        let _http = client::fake().with("hooks.slack.com/actions/*", "ok");
        let response_url = format!("https://hooks.slack.com/actions/T1/1/{RESPONSE_SECRET}");
        let (body, timestamp, signature) = signed_slack_click(&json!({ "invoice": 42 }), Some(&response_url));
        app.post("/slack/interactions")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("x-slack-request-timestamp", &timestamp)
            .header("x-slack-signature", &signature)
            .body(body)
            .await
            .assert_ok();
    })
    .await;
    drop(logs);
    let spans = exported.0.lock().unwrap().clone();

    let mut leaks = Vec::new();
    for span in &spans {
        let exported = serialize(span);
        for marker in MARKERS {
            if exported.contains(marker) {
                leaks.push(format!("`{}` exports `{marker}`: {exported}", span.name));
            }
        }
    }

    let postgres = cfg!(feature = "database-postgres") && std::env::var("LARAVEL_TEST_POSTGRES_URL").is_ok();
    let redis = cfg!(feature = "redis") && std::env::var("LARAVEL_TEST_REDIS_URL").is_ok();
    let mut rows = vec![
        Row::new("GET /plant", SpanKind::Server)
            .has("http.request.method", "GET")
            .has("http.route", "/plant")
            .has("url.path", "/plant")
            .has("http.response.status_code", 200),
        Row::new("POST /charge", SpanKind::Server)
            .has("http.response.status_code", 500)
            .fails("1", "database error 1"),
        Row::new("POST /refund", SpanKind::Server)
            .has("http.response.status_code", 500)
            .fails("_OTHER", "the refund gateway timed out"),
        Row::new("GET /gateway", SpanKind::Server)
            .has("http.response.status_code", 502)
            .fails("502", "Bad Gateway"),
        Row::new("GET /unavailable", SpanKind::Server)
            .has("http.response.status_code", 503)
            .fails("503", "Service Unavailable"),
        Row::new("exits", SpanKind::Internal)
            .has("process.exit.code", 3)
            .fails("3", "exited with code 3"),
        Row::new("mail.send", SpanKind::Client)
            .with("mail.transport", "log")
            .has("mail.mailer", "log")
            .has("mail.recipients", 1),
        Row::new("mail.send", SpanKind::Client)
            .with("mail.transport", "resend")
            .has("mail.mailer", "resend")
            .fails("422", "Resend rejected the email with HTTP 422"),
        Row::new("sms.send", SpanKind::Client).with("sms.sender", "log"),
        Row::new("sms.send", SpanKind::Client)
            .with("sms.sender", "telnyx")
            .fails("422", "Telnyx rejected the SMS with HTTP 422"),
        Row::new("INSERT orders", SpanKind::Client)
            .has("db.system.name", "sqlite")
            .has("db.operation.name", "INSERT")
            .has("db.collection.name", "orders")
            .has("db.query.text", r#"insert into "orders" ("status") values (?)"#),
        Row::new("SELECT orders", SpanKind::Client).has(
            "db.query.text",
            r#"select "id" from "orders" where "status" = ? and "id" > ?"#,
        ),
        Row::new("SELECT missing", SpanKind::Client)
            .has("db.query.text", r#"select "id" from "missing" where "status" = ?"#)
            .has("db.response.status_code", "1")
            .fails("1", "database error 1"),
        Row::new("BEGIN", SpanKind::Client)
            .has("db.system.name", "sqlite")
            .has("db.operation.name", "BEGIN")
            .has("db.query.text", "BEGIN IMMEDIATE"),
        Row::new("SAVEPOINT", SpanKind::Client)
            .with("db.query.text", "SAVEPOINT laravel_savepoint_1")
            .has("db.system.name", "sqlite")
            .has("db.operation.name", "SAVEPOINT"),
        Row::new("SAVEPOINT", SpanKind::Client).with("db.query.text", "SAVEPOINT laravel_savepoint_2"),
        Row::new("RELEASE", SpanKind::Client)
            .has("db.operation.name", "RELEASE")
            .has("db.query.text", "RELEASE SAVEPOINT laravel_savepoint_2"),
        Row::new("ROLLBACK", SpanKind::Client)
            .with("db.query.text", "ROLLBACK TO SAVEPOINT laravel_savepoint_1")
            .has("db.operation.name", "ROLLBACK"),
        Row::new("COMMIT", SpanKind::Client)
            .has("db.system.name", "sqlite")
            .has("db.operation.name", "COMMIT")
            .has("db.query.text", "COMMIT")
            .has("db.response.status_code", "787")
            .fails("787", "database error 787"),
        Row::new("ROLLBACK", SpanKind::Client)
            .with("db.query.text", "ROLLBACK")
            .has("db.system.name", "sqlite"),
        Row::new("cache.get", SpanKind::Client)
            .with("cache.key", "planted")
            .fails("decode", "cache decode failed"),
        Row::new("cache.get", SpanKind::Client)
            .without("cache.key")
            .has("cache.store", "memory")
            .fails("decode", "cache decode failed"),
        Row::new("GET", SpanKind::Client)
            .with("server.address", "failing.test")
            .has("url.full", "https://failing.test/charges")
            .has("http.response.status_code", 500)
            .fails("500", "HTTP 500"),
        Row::new("GET", SpanKind::Client)
            .with("server.address", "search.test")
            .has("url.full", "https://search.test/?q=REDACTED&page=REDACTED"),
        Row::new("POST", SpanKind::Client)
            .with("server.address", "discord.com")
            .has("url", "https://discord.com")
            .has("url.full", "https://discord.com")
            .has("http.response.status_code", 204),
        Row::new("POST", SpanKind::Client)
            .with("server.address", "hooks.slack.com")
            .without("http.response.status_code")
            .has("url", "https://hooks.slack.com")
            .has("url.full", "https://hooks.slack.com")
            .fails("_OTHER", "_OTHER"),
        Row::new("GET", SpanKind::Client)
            .with("http.response.status_code", 503)
            .has("server.address", "flaky.test")
            .fails("503", "HTTP 503"),
        Row::new("GET", SpanKind::Client)
            .with("http.request.resend_count", 1)
            .has("server.address", "flaky.test")
            .has("http.response.status_code", 200),
        Row::new("GET", SpanKind::Client)
            .with("url.full", "http://127.0.0.1:9/refused")
            .fails("connection_refused", "connection_refused"),
        Row::new(<Receipt as Job>::NAME, SpanKind::Consumer)
            .has("messaging.system", "sync")
            .has("messaging.operation.name", "process")
            .has("messaging.operation.type", "process"),
    ];
    if postgres {
        rows.push(
            Row::new("SELECT", SpanKind::Client)
                .with("db.query.text", "select $1::integer")
                .has("db.system.name", "postgresql")
                .has("db.response.status_code", "22P02")
                .fails("22P02", "database error 22P02"),
        );
        rows.push(
            Row::new("SELECT", SpanKind::Client)
                .with("db.query.text", "select ?::integer")
                .fails("22P02", "database error 22P02"),
        );
    }
    if redis {
        rows.push(Row::new("SET", SpanKind::Client).has("db.system.name", "redis"));
        rows.push(
            Row::new("INCRBY", SpanKind::Client)
                .has("db.response.status_code", "ERR")
                .fails("ERR", "redis error ERR"),
        );
        rows.push(
            Row::new("LPUSH", SpanKind::Client)
                .has("db.response.status_code", "WRONGTYPE")
                .fails("WRONGTYPE", "redis error WRONGTYPE"),
        );
    }

    let mut mismatches = Vec::new();
    for row in &rows {
        let matching: Vec<_> = spans
            .iter()
            .filter(|span| span.name == row.name)
            .filter(|span| {
                row.with
                    .as_ref()
                    .is_none_or(|(key, value)| attribute(span, key) == Some(value))
                    && row.without.is_none_or(|key| attribute(span, key).is_none())
            })
            .collect();
        let [span] = matching[..] else {
            mismatches.push(format!(
                "{} {:?}: {} spans match, not 1",
                row.name,
                row.with,
                matching.len()
            ));
            continue;
        };
        if span.span_kind != row.kind {
            mismatches.push(format!("{}: kind {:?}, not {:?}", row.name, span.span_kind, row.kind));
        }
        for (key, value) in &row.attributes {
            if attribute(span, key) != Some(value) {
                mismatches.push(format!(
                    "{} {:?}: `{key}` is {:?}, not {value:?}",
                    row.name,
                    row.with,
                    attribute(span, key)
                ));
            }
        }
        if !row.attributes.iter().any(|(key, _)| *key == "error.type") && attribute(span, "error.type").is_some() {
            mismatches.push(format!("{} {:?}: has an `error.type`", row.name, row.with));
        }
        if span.status != row.status {
            mismatches.push(format!(
                "{} {:?}: status {:?}, not {:?}",
                row.name, row.with, span.status, row.status
            ));
        }
    }
    assert!(
        leaks.is_empty() && mismatches.is_empty(),
        "spans export planted values:\n{}\n\nspans don't match their rows:\n{}",
        leaks.join("\n"),
        mismatches.join("\n")
    );

    let slack_ok: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.name == "POST"
                && span.span_kind == SpanKind::Client
                && attribute(span, "server.address") == Some(&Value::from("hooks.slack.com"))
                && attribute(span, "http.response.status_code") == Some(&Value::from(200))
        })
        .collect();
    assert_eq!(
        slack_ok.len(),
        2,
        "expected 2 successful Slack POST spans (webhook and interaction reply)"
    );
    for span in slack_ok {
        assert_eq!(attribute(span, "url"), Some(&Value::from("https://hooks.slack.com")));
        assert_eq!(
            attribute(span, "url.full"),
            Some(&Value::from("https://hooks.slack.com"))
        );
    }

    assert!(
        spans
            .iter()
            .filter(|span| span.span_kind == SpanKind::Server)
            .all(|span| attribute(span, "db.response.status_code").is_none()),
        "only a query's own span records the database's code"
    );

    // Only the application's and the framework's own log lines become span events...
    let targets: std::collections::BTreeSet<String> = spans
        .iter()
        .flat_map(|span| span.events.iter())
        .flat_map(|event| event.attributes.iter())
        .filter(|attribute| attribute.key.as_str() == "target")
        .map(|attribute| attribute.value.to_string())
        .collect();
    let third_party: Vec<_> = targets
        .iter()
        .filter(|target| !target.starts_with("laravel") && !target.starts_with("tracing_policy"))
        .collect();
    assert!(
        third_party.is_empty(),
        "other libraries' lines are exported: {third_party:?}"
    );
    assert!(
        spans
            .iter()
            .flat_map(|span| span.events.iter())
            .any(|event| event.name == "the app logs its own line"
                && event
                    .attributes
                    .iter()
                    .any(|attribute| attribute.key.as_str() == "order")),
        "the application's own line is exported as written"
    );

    // Framework log lines export only the shared fields, and an error as its summary...
    let events: Vec<_> = spans
        .iter()
        .flat_map(|span| span.events.iter().map(move |event| (span, event)))
        .filter(|(_, event)| {
            event
                .attributes
                .iter()
                .any(|attribute| attribute.key.as_str() == "target" && attribute.value.as_str().starts_with("laravel"))
        })
        .collect();
    for (span, event) in &events {
        for attribute in &event.attributes {
            let key = attribute.key.as_str();
            assert!(
                EXPORTED_FIELDS.contains(&key) || key == "level" || key == "target",
                "the `{}` event `{}` exports `{key}`",
                span.name,
                event.name
            );
        }
    }
    let event_of = |span_name: &str, target: &str| {
        events
            .iter()
            .find(|(span, event)| {
                span.name == span_name
                    && event
                        .attributes
                        .iter()
                        .any(|attribute| attribute.key.as_str() == "target" && attribute.value.as_str() == target)
            })
            .map(|(_, event)| event)
            .unwrap_or_else(|| {
                let all: Vec<_> = events.iter().map(|(span, event)| (&span.name, &event.name)).collect();
                panic!("the `{span_name}` span has a `{target}` event: {all:?}")
            })
    };
    assert_eq!(
        event_of("POST /charge", "laravel::errors").name,
        "database error 1",
        "a reported framework error's line exports its summary"
    );
    assert_eq!(
        event_of("POST /refund", "laravel::errors").name,
        "the refund gateway timed out",
        "a reported application error's line keeps its message"
    );
    let error_of = |event: &opentelemetry::trace::Event| {
        event
            .attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == "error")
            .map(|attribute| attribute.value.to_string())
    };
    assert_eq!(
        error_of(event_of("POST /slack/interactions", "laravel::slack::interaction")).as_deref(),
        Some("JSON error"),
        "a stale Slack action's decode error exports its summary"
    );
    assert_eq!(
        error_of(event_of("GET /plant", "laravel::context::values")).as_deref(),
        Some("JSON error"),
        "a context value's encode error exports its summary"
    );
    let refused = spans
        .iter()
        .find(|span| attribute(span, "url.full") == Some(&Value::from("http://127.0.0.1:9/refused")))
        .expect("the refused request's span");
    assert!(
        refused.events.iter().any(|event| event
            .attributes
            .iter()
            .any(|attribute| attribute.key.as_str() == "error" && attribute.value.as_str() == "connection_refused")),
        "the refused request's log line exports its error's summary: {:?}",
        refused.events
    );

    let client_spans = spans
        .iter()
        .filter(|span| attribute(span, "server.address") == Some(&Value::from("flaky.test")))
        .count();
    assert_eq!(client_spans, 2, "each attempt of a retried request has its own span");
}

fn attribute<'a>(span: &'a SpanData, key: &str) -> Option<&'a Value> {
    span.attributes
        .iter()
        .find(|attribute| attribute.key.as_str() == key)
        .map(|attribute| &attribute.value)
}

/// Everything a span exports, as text.
fn serialize(span: &SpanData) -> String {
    let attributes = |attributes: &[opentelemetry::KeyValue]| {
        attributes
            .iter()
            .map(|attribute| format!("{}={}", attribute.key, attribute.value))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let events: Vec<_> = span
        .events
        .iter()
        .map(|event| format!("[{} {}]", event.name, attributes(&event.attributes)))
        .collect();

    format!(
        "{} {} {:?} {}",
        span.name,
        attributes(&span.attributes),
        span.status,
        events.join(" ")
    )
}

/// Every framework log line that carries an error, as a field such as `%error` or in its message
/// such as `"{error}"`, runs inside `telemetry::logging`, so its span event exports the error's
/// summary rather than dropping it or quoting it.
#[test]
fn framework_log_lines_about_errors_export_summaries() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = vec![root.join("src")];
    for entry in std::fs::read_dir(root.join("crates")).unwrap() {
        files.push(entry.unwrap().path().join("src"));
    }
    let mut unsummarized = Vec::new();
    while let Some(path) = files.pop() {
        if path.is_dir() {
            files.extend(std::fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        for (start, _) in source.match_indices("tracing::") {
            let line_start = source[..start].rfind('\n').map_or(0, |index| index + 1);
            let line = source[line_start..start].trim_start();
            if line.starts_with("//") || line.contains("#[cfg(test)]") {
                continue;
            }
            let rest = &source[start + "tracing::".len()..];
            let Some(level) = ["trace!(", "debug!(", "info!(", "warn!(", "error!("]
                .into_iter()
                .find(|level| rest.starts_with(level))
            else {
                continue;
            };
            let call = balanced(&rest[level.len() - 1..]);
            if !mentions_error(call) {
                continue;
            }
            // Inside a `telemetry::logging(..)` or `telemetry::logging_text(..)` call...
            let wrapped = source[..start].rfind("telemetry::logging").is_some_and(|call| {
                let open = call + source[call..].find('(').unwrap();
                open + balanced(&source[open..]).len() > start
            });
            if !wrapped {
                let number = source[..start].matches('\n').count() + 1;
                let relative = path.strip_prefix(root).unwrap().display();
                unsummarized.push(format!("{relative}:{number}"));
            }
        }
    }
    unsummarized.sort();
    assert!(
        unsummarized.is_empty(),
        "these framework log lines carry an error outside `telemetry::logging(&error, || ..)`, so their span \
         events can't export its summary:\n{}",
        unsummarized.join("\n")
    );
}

/// The parenthesized text at the start of `text`, through its closing parenthesis.
fn balanced(text: &str) -> &str {
    let mut depth = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        match character {
            _ if escaped => escaped = false,
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '(' if !in_string => depth += 1,
            ')' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return &text[..=index];
                }
            }
            _ => {}
        }
    }
    text
}

/// Whether a log macro's arguments carry an error: an `error` field, or `{error}` in its message.
fn mentions_error(call: &str) -> bool {
    let field = call.split([',', '(']).any(|argument| {
        let name = argument.trim().trim_start_matches(['%', '?']);
        name == "error" || name.starts_with("error =") || name.starts_with("error)")
    });

    field
        || call
            .split(|character: char| !(character.is_alphanumeric() || character == '_' || character == '{'))
            .any(|word| word.starts_with("{error"))
}

//! Installing the logger sets the process's subscriber, so this file is its own test binary, with
//! one test.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use laravel::Application;
use laravel::config::Env;
use laravel::config::queue::{ConnectionConfig, FailedJobs};
use laravel::console::Console;
use laravel::event::Event;
use laravel::http::client;
use laravel::queue::Queueable;
use laravel::queue::{Driver, Job, Reservation, ReservedJob};
use laravel::routing::Router;
use laravel::schedule::events::ScheduledTaskFinished;
use laravel::stream::StreamExt;
use laravel::testing::{MakesConsoleRequests, MakesHttpRequests};
use opentelemetry::trace::{SpanId, SpanKind, TraceId};
use opentelemetry::{Value, trace::Status};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider, SpanData, SpanExporter};

#[derive(Debug, Clone, Default)]
struct Exported(Arc<Mutex<Vec<SpanData>>>);

impl SpanExporter for Exported {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.0.lock().unwrap().extend(batch);
        Ok(())
    }
}

/// Generate the monthly report.
#[derive(clap::Parser)]
#[command(name = "report")]
struct Report;

#[laravel::console::command]
impl Report {
    async fn handle(self, console: &mut Console) -> laravel::Result<()> {
        console.info("Reported");
        Ok(())
    }
}

#[derive(Clone, Default)]
struct MemoryQueue(Arc<Mutex<VecDeque<String>>>);

struct MemoryJob(String);

impl Driver for MemoryQueue {
    type Job = MemoryJob;

    async fn push(&self, _queue: &str, payload: String, _delay: Duration) -> laravel::Result<()> {
        self.0.lock().unwrap().push_back(payload);
        Ok(())
    }

    async fn reserve(&self, _queues: &[String]) -> laravel::Result<Option<MemoryJob>> {
        Ok(self.0.lock().unwrap().pop_front().map(MemoryJob))
    }

    async fn clear(&self, _queue: &str) -> laravel::Result<u64> {
        Ok(0)
    }
}

impl ReservedJob for MemoryJob {
    fn queue(&self) -> &str {
        "receipts"
    }

    fn payload(&self) -> &str {
        &self.0
    }

    fn attempts(&self) -> u32 {
        1
    }

    async fn renew(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn delete(&self) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }

    async fn release(&self, _delay: Duration) -> laravel::Result<Reservation> {
        Ok(Reservation::Held)
    }
}

#[derive(Queueable)]
struct SendReceipt;

#[laravel::queue::job(queue = "receipts")]
impl SendReceipt {
    async fn handle(self) -> laravel::Result<()> {
        laravel::cache::put("receipt:7", "sending", Duration::from_secs(60)).await?;
        Err(laravel::abort_with(500, "The mail server is down"))
    }
}

#[derive(Queueable)]
struct RecordCharge;

#[laravel::queue::job]
impl RecordCharge {
    async fn handle(self) {}
}

#[derive(Queueable)]
struct Fulfil;

#[laravel::workflow::workflow(name = "orders.fulfil")]
impl Fulfil {
    async fn handle(self, run: &laravel::workflow::Run) -> laravel::Result<()> {
        run.step("reserve stock", async { Ok(()) }).await?;

        run.step("notify warehouse", async {
            Err(laravel::workflow::fatal(laravel::abort_with(
                503,
                "The warehouse is down",
            )))
        })
        .await
    }
}

async fn charge() -> laravel::Result<String> {
    Fulfil.start().on_connection("sync").await?;
    laravel::queue::dispatch(SendReceipt).await?;
    laravel::queue::dispatch(RecordCharge).on_connection("sync").await?;
    laravel::cache::put("order:7", "charging", Duration::from_secs(60)).await?;
    #[cfg(feature = "database-sqlite")]
    {
        use laravel::config::database::{ConnectionConfig, Database};
        use laravel::db::{self, DatabaseManager};

        let connection =
            DatabaseManager::new(&Database::default(), "/tmp").connect(ConnectionConfig::new("sqlite::memory:"))?;
        db::query!(connection, "select 1").select().await?;
        let id = 1i64;
        let pending = "pending";
        let paid = "paid";
        db::query!(
            connection,
            r#"create table "orders" ("id" integer primary key, "status" text)"#
        )
        .statement()
        .await?;
        db::query!(
            connection,
            r#"insert into "orders" ("id", "status") values ({id}, {pending})"#
        )
        .insert()
        .await?;
        db::query!(connection, r#"select "status" from "orders" where "id" = {id}"#)
            .select()
            .await?;
        let mut tx = connection.begin().await?;
        db::query!(tx, r#"update "orders" set "status" = {paid} where "id" = {id}"#)
            .update()
            .await?;
        let mut savepoint = tx.begin().await?;
        db::query!(savepoint, r#"delete from "orders" where "id" = {id}"#)
            .delete()
            .await?;
        savepoint.commit().await?;
        tx.commit().await?;
        let _ = db::query!(connection, "select * from missing_table").select().await;
    }
    laravel::mail::to("taylor@laravel.com")
        .send(laravel::mail::Message::new().subject("Receipt").text("Paid"))
        .await?;
    laravel::sms::to("+15555550199").send("Order paid").await?;
    let feed = slow_feed();
    let mut chunks = client::get(format!("http://{feed}/feed")).stream().await?.chunks();
    while let Some(chunk) = chunks.next().await {
        chunk?;
    }
    let http = client::fake().with("flaky.test/*", client::sequence().push(503).push(503).push(200));
    client::post("https://payments.test/charges?token=secret").await?;
    client::get("https://flaky.test/charge")
        .retry(3, Duration::from_millis(1))
        .await?;
    client::request(
        laravel::http::Method::from_bytes(b"PURGE").unwrap(),
        "https://cdn.test/orders/7",
    )
    .await?;
    laravel::task::background(async { Ok(()) })?;

    let sent = &http.sent()[0];
    Ok(format!(
        "{} {}",
        sent.header("traceparent").unwrap_or_default(),
        sent.header("tracestate").unwrap_or_default()
    ))
}

/// A server whose response body arrives `FEED_DELAY` after its headers, to read as a stream.
fn slow_feed() -> std::net::SocketAddr {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            request.push(byte[0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        std::thread::sleep(FEED_DELAY);
        stream.write_all(b"5\r\nhello\r\n0\r\n\r\n").unwrap();
    });

    address
}

const FEED_DELAY: Duration = Duration::from_millis(300);

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CALLER: &str = "00f067aa0ba902b7";

#[tokio::test]
async fn traces_continue_across_services_and_are_exported_as_the_logger_stops() {
    let exported = Exported::default();
    let batch = BatchConfigBuilder::default()
        .with_scheduled_delay(Duration::from_secs(3600))
        .build();
    let provider = SdkTracerProvider::builder()
        .with_span_processor(
            BatchSpanProcessor::builder(exported.clone())
                .with_batch_config(batch)
                .build(),
        )
        .build();

    let app = Application::configure()
        .replace_env(Env::from_iter([("LOG_LEVEL", "warn"), ("WORKFLOW_STORE", "memory")]))
        .with_config(|config, _| {
            config
                .queue
                .add_connection("memory", ConnectionConfig::custom("memory").queue("receipts"));
            config.queue.default = "memory".to_owned();
            config.queue.failed = FailedJobs::Discard;
        })
        .with_services(|app| {
            let jobs = MemoryQueue::default();
            app.queue().extend("memory", move |_, _| {
                let jobs = jobs.clone();
                async move { Ok(jobs) }
            });
        })
        .with_routing(|routing, _| {
            routing.health("/up").routes(|route: &mut Router| {
                route.post("/orders/{order}/charge", charge);
                route.post("/orders/{order}/refund", async || {
                    Err::<String, _>(laravel::Error::msg("the refund gateway timed out"))
                });
            });
        })
        .with_commands(|commands, _| {
            commands.add::<Report>();
        })
        .with_schedule(|schedule, _| {
            schedule
                .call(|| async { Err::<(), _>(laravel::Error::msg("cleanup failed")) })
                .name("cleanup");
            schedule
                .call(|| async { Ok(()) })
                .name("skipped-task")
                .when(|| async { false });
            schedule
                .call(|| async { Ok(()) })
                .name("flagged")
                .without_overlapping()
                .on_one_runner()
                .when(|| async {
                    client::get("http://127.0.0.1:9/flags").await?;
                    Ok(true)
                });
            schedule
                .call(|| async { Ok(()) })
                .name("locked")
                .without_overlapping()
                .on_one_runner();
            schedule.call(|| async { Ok(()) }).name("audited");
        })
        .with_events(|events, _| {
            events.listen(|event: Event<ScheduledTaskFinished>| async move {
                if event.result.task.name == "audited" {
                    return Err(laravel::Error::msg("the audit log is full"));
                }
                Ok(())
            });
        })
        .with_ticks(|ticks, _| {
            ticks
                .every(Duration::from_secs(60), || async {
                    Err(laravel::Error::msg("metrics store unavailable"))
                })
                .name("flush-metrics");
        })
        .with_logging(move |logging, _| {
            logging.tracer_provider(provider);
        })
        .create();
    let logs = app.init_logging().expect("the logger installs");

    let response = app
        .post("/orders/7/charge")
        .header("traceparent", format!("00-{TRACE}-{CALLER}-01"))
        .header("tracestate", "vendor=value")
        .await;
    response.assert_ok();

    let isolated = Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_logging(|logging, _| {
            logging.continue_incoming_traces(false);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/public/ping", || async {
                    let http = client::fake();
                    client::get("https://downstream.test/ping").await?;
                    let sent = &http.sent()[0];
                    Ok::<_, laravel::Error>(format!(
                        "{}|{}",
                        sent.header("traceparent").unwrap_or_default(),
                        sent.header("tracestate").unwrap_or_default()
                    ))
                });
            });
        })
        .create();
    let isolated_response = isolated
        .get("/public/ping")
        .header("traceparent", format!("00-{TRACE}-{CALLER}-01"))
        .header("tracestate", "vendor=value")
        .await;
    isolated_response.assert_ok();
    app.get("/up").await.assert_ok();
    app.post("/orders/7/refund").await.assert_status(500);
    app.request(laravel::http::Method::from_bytes(b"PURGE").unwrap(), "/orders/7/charge")
        .await
        .assert_status(405);
    let _ = app.tick("flush-metrics").await;
    app.command("report").await.assert_successful();
    app.command("schedule:run").await.assert_exit_code(1);
    app.command("queue:work --stop-when-empty").await.assert_successful();

    assert!(exported.0.lock().unwrap().is_empty(), "the batch isn't due yet");
    drop(logs);
    let spans = exported.0.lock().unwrap().clone();

    let request = find(&spans, "POST /orders/{order}/charge");
    assert_eq!(request.span_kind, SpanKind::Server);
    assert_eq!(request.span_context.trace_id(), TraceId::from_hex(TRACE).unwrap());
    assert_eq!(request.parent_span_id, SpanId::from_hex(CALLER).unwrap());
    assert!(request.parent_span_is_remote);
    let attributes = attributes_of(request);
    assert_eq!(attributes["http.request.method"], Value::from("POST"));
    assert_eq!(attributes["http.route"], Value::from("/orders/{order}/charge"));
    assert_eq!(attributes["url.path"], Value::from("/orders/7/charge"));
    assert_eq!(attributes["url.scheme"], Value::from("http"));
    assert_eq!(attributes["http.response.status_code"], Value::from(200));
    assert_eq!(request.status, Status::Unset);

    let isolated_span = find(&spans, "GET /public/ping");
    assert_eq!(isolated_span.span_kind, SpanKind::Server);
    assert_ne!(
        isolated_span.span_context.trace_id(),
        TraceId::from_hex(TRACE).unwrap(),
        "ignoring incoming trace headers starts a fresh trace"
    );
    assert_eq!(isolated_span.parent_span_id, SpanId::INVALID);
    assert!(!isolated_span.parent_span_is_remote);
    let isolated_body = isolated_response.text();
    let (downstream_traceparent, downstream_tracestate) = isolated_body
        .split_once('|')
        .expect("outgoing traceparent and tracestate");
    assert!(
        downstream_traceparent.starts_with(&format!("00-{}-", isolated_span.span_context.trace_id())),
        "outgoing requests propagate the fresh trace, not the caller's: {downstream_traceparent}"
    );
    assert!(
        downstream_tracestate.is_empty(),
        "caller tracestate is not propagated downstream: {downstream_tracestate}"
    );

    let cache = find(&spans, "cache.put");
    assert_eq!(cache.span_kind, SpanKind::Client);
    assert_eq!(cache.parent_span_id, request.span_context.span_id());
    assert_eq!(attributes_of(cache)["cache.key"], Value::from("order:7"));

    let render = find(&spans, "mail.render");
    let send = find(&spans, "mail.send");
    assert_eq!(send.span_kind, SpanKind::Client);
    assert_eq!(render.parent_span_id, request.span_context.span_id());
    assert_eq!(send.parent_span_id, request.span_context.span_id());
    let (rendered, sent) = (attributes_of(render), attributes_of(send));
    assert_eq!(rendered["mail.message.id"], sent["mail.message.id"]);
    assert_eq!(sent["mail.mailer"], Value::from("log"));
    assert_eq!(sent["mail.transport"], Value::from("log"));
    assert_eq!(sent["mail.recipients"], Value::I64(1));
    assert_eq!(send.status, Status::Unset);

    let sms = find(&spans, "sms.send");
    assert_eq!(sms.span_kind, SpanKind::Client);
    assert_eq!(sms.parent_span_id, request.span_context.span_id());
    assert_eq!(sms.status, Status::Unset);

    let background = find(&spans, "background");
    assert_eq!(background.parent_span_id, request.span_context.span_id());

    assert!(
        !spans
            .iter()
            .any(|span| attributes_of(span).get("url.path") == Some(&Value::from("/up"))),
        "health checks aren't traced"
    );

    let refund = find(&spans, "POST /orders/{order}/refund");
    assert_eq!(attributes_of(refund)["http.response.status_code"], Value::from(500));
    assert_eq!(
        refund.status,
        Status::error("the refund gateway timed out"),
        "a failed request's span says why it failed"
    );

    let in_process = find(&spans, <RecordCharge as Job>::NAME);
    assert_eq!(in_process.parent_span_id, request.span_context.span_id());
    assert!(
        !in_process.parent_span_is_remote,
        "a sync job runs inside the request that dispatched it"
    );
    assert_eq!(attributes_of(in_process)["messaging.system"], Value::from("sync"));

    let advance = find(&spans, "laravel.workflow.advance.v1");
    assert_eq!(advance.parent_span_id, request.span_context.span_id());
    let workflow = find(&spans, "workflow orders.fulfil");
    assert_eq!(workflow.parent_span_id, advance.span_context.span_id());
    assert_eq!(attributes_of(workflow)["workflow.name"], Value::from("orders.fulfil"));
    assert_eq!(
        keys_of(workflow),
        ["error.type", "workflow.name", "workflow.run"],
        "a run's span exports each value once"
    );
    assert_eq!(
        workflow.status,
        Status::error("the step `notify warehouse` failed: The warehouse is down"),
        "the failed run's span says why it failed"
    );
    let reserved = find(&spans, "step reserve stock");
    assert_eq!(reserved.parent_span_id, workflow.span_context.span_id());
    assert_eq!(reserved.status, Status::Unset);
    let attributes = attributes_of(reserved);
    assert_eq!(attributes["workflow.step"], Value::from("reserve stock"));
    assert_eq!(attributes["workflow.attempt"], Value::I64(1));
    assert_eq!(attributes["workflow.run"], attributes_of(workflow)["workflow.run"]);
    assert_eq!(attributes["workflow.name"], Value::from("orders.fulfil"));
    assert_eq!(
        keys_of(reserved),
        ["workflow.attempt", "workflow.name", "workflow.run", "workflow.step"],
        "a step's span exports each value once"
    );
    assert_eq!(
        find(&spans, "step notify warehouse").status,
        Status::error("The warehouse is down")
    );

    #[cfg(feature = "database-sqlite")]
    {
        let query = spans
            .iter()
            .find(|span| {
                span.name == "SELECT" && attributes_of(span).get("db.query.text") == Some(&Value::from("select ?"))
            })
            .expect("the succeeding SELECT span");
        assert_eq!(query.span_kind, SpanKind::Client);
        assert_eq!(query.parent_span_id, request.span_context.span_id());
        assert_eq!(query.status, Status::Unset);
        let attributes = attributes_of(query);
        assert_eq!(attributes["db.system.name"], Value::from("sqlite"));
        assert_eq!(attributes["db.operation.name"], Value::from("SELECT"));
        assert!(!attributes.contains_key("db.collection.name"));
        assert_eq!(
            attributes["db.query.text"],
            Value::from("select ?"),
            "literals are replaced"
        );

        for (span_name, operation, table) in [
            ("CREATE orders", "CREATE", "orders"),
            ("INSERT orders", "INSERT", "orders"),
            ("SELECT orders", "SELECT", "orders"),
            ("UPDATE orders", "UPDATE", "orders"),
            ("DELETE orders", "DELETE", "orders"),
        ] {
            let span = find(&spans, span_name);
            assert_eq!(span.span_kind, SpanKind::Client);
            assert_eq!(span.parent_span_id, request.span_context.span_id());
            let attributes = attributes_of(span);
            assert_eq!(attributes["db.operation.name"], Value::from(operation));
            assert_eq!(attributes["db.collection.name"], Value::from(table));
        }

        // A transaction's steps are spans of their own, in order, under the request...
        let mut steps: Vec<_> = spans
            .iter()
            .filter(|span| {
                [
                    "BEGIN",
                    "UPDATE orders",
                    "SAVEPOINT",
                    "DELETE orders",
                    "RELEASE",
                    "COMMIT",
                ]
                .contains(&&*span.name)
            })
            .collect();
        steps.sort_by_key(|span| span.start_time);
        assert_eq!(
            steps
                .iter()
                .map(|span| (span.name.to_string(), attributes_of(span)["db.query.text"].to_string()))
                .collect::<Vec<_>>(),
            [
                ("BEGIN", "BEGIN IMMEDIATE"),
                ("UPDATE orders", r#"update "orders" set "status" = ? where "id" = ?"#),
                ("SAVEPOINT", "SAVEPOINT laravel_savepoint_1"),
                ("DELETE orders", r#"delete from "orders" where "id" = ?"#),
                ("RELEASE", "RELEASE SAVEPOINT laravel_savepoint_1"),
                ("COMMIT", "COMMIT"),
            ]
            .map(|(name, text)| (name.to_owned(), text.to_owned()))
        );
        for step in steps {
            assert_eq!(step.span_kind, SpanKind::Client, "{}", step.name);
            assert_eq!(step.parent_span_id, request.span_context.span_id(), "{}", step.name);
            assert_eq!(step.status, Status::Unset, "{}", step.name);
            let attributes = attributes_of(step);
            assert_eq!(attributes["db.system.name"], Value::from("sqlite"));
            assert_eq!(
                attributes["db.operation.name"],
                Value::from(step.name.split(' ').next().unwrap().to_owned())
            );
            assert!(!attributes.contains_key("db.collection.name") || step.name.contains(' '));
        }

        let failed_query = spans
            .iter()
            .find(|span| {
                span.name == "SELECT missing_table"
                    && attributes_of(span).get("db.query.text") == Some(&Value::from("select * from missing_table"))
            })
            .expect("the failing SELECT span");
        assert_eq!(
            attributes_of(failed_query).get("db.collection.name"),
            Some(&Value::from("missing_table"))
        );
        assert!(
            matches!(failed_query.status, Status::Error { .. }),
            "the failed query's span failed: {:?}",
            failed_query.status
        );
    }

    let streamed = spans
        .iter()
        .find(|span| {
            attributes_of(span)
                .get("url.full")
                .is_some_and(|url| url.as_str().ends_with("/feed"))
        })
        .expect("the streamed request's span");
    let open = streamed.end_time.duration_since(streamed.start_time).unwrap();
    assert!(
        open >= FEED_DELAY,
        "a streamed request's span lasts until its body is read, not {open:?}"
    );

    let attempts: Vec<_> = spans
        .iter()
        .filter(|span| attributes_of(span).get("url.full") == Some(&Value::from("https://flaky.test/charge")))
        .map(|span| {
            let attributes = attributes_of(span);
            (
                attributes["http.response.status_code"].clone(),
                attributes.get("http.request.resend_count").cloned(),
                span.parent_span_id,
            )
        })
        .collect();
    assert_eq!(
        attempts,
        [
            (Value::I64(503), None, request.span_context.span_id()),
            (Value::I64(503), Some(Value::I64(1)), request.span_context.span_id()),
            (Value::I64(200), Some(Value::I64(2)), request.span_context.span_id()),
        ],
        "each attempt of a retried request is a span of its own under the caller"
    );

    let purge = find(&spans, "HTTP");
    assert_eq!(purge.span_kind, SpanKind::Client);
    assert_eq!(attributes_of(purge)["http.request.method"], Value::from("_OTHER"));
    assert_eq!(
        attributes_of(purge)["http.request.method_original"],
        Value::from("PURGE")
    );
    let unknown = spans
        .iter()
        .find(|span| span.name == "HTTP" && span.span_kind == SpanKind::Server)
        .expect("the PURGE request's span is named `HTTP`");
    assert_eq!(
        attributes_of(unknown)["http.request.method_original"],
        Value::from("PURGE")
    );

    let outgoing = find(&spans, "POST");
    assert_eq!(outgoing.span_kind, SpanKind::Client);
    assert_eq!(outgoing.parent_span_id, request.span_context.span_id());
    let attributes = attributes_of(outgoing);
    assert_eq!(
        attributes["url.full"],
        Value::from("https://payments.test/charges?token=REDACTED")
    );
    assert_eq!(attributes["server.address"], Value::from("payments.test"));
    assert_eq!(attributes["server.port"], Value::from(443));
    assert_eq!(attributes["http.response.status_code"], Value::from(200));
    assert_eq!(
        response.text(),
        format!("00-{TRACE}-{}-01 vendor=value", outgoing.span_context.span_id()),
        "the payment service continues the trace from the outgoing request's span",
    );

    let job = find(&spans, <SendReceipt as Job>::NAME);
    assert_eq!(job.span_kind, SpanKind::Consumer);
    assert_eq!(job.span_context.trace_id(), TraceId::from_hex(TRACE).unwrap());
    assert_eq!(job.parent_span_id, request.span_context.span_id());
    assert!(
        job.parent_span_is_remote,
        "the job continues the trace from its payload"
    );
    assert_eq!(
        job.status,
        Status::error("The mail server is down"),
        "the failed job's span says why it failed"
    );
    let attributes = attributes_of(job);
    assert_eq!(attributes["messaging.system"], Value::from("memory"));
    assert_eq!(attributes["messaging.operation.type"], Value::from("process"));
    assert_eq!(attributes["messaging.destination.name"], Value::from("receipts"));
    let receipt = spans
        .iter()
        .find(|span| span.name == "cache.put" && span.parent_span_id == job.span_context.span_id())
        .expect("the job's cache write is its child");
    assert_eq!(attributes_of(receipt)["cache.key"], Value::from("receipt:7"));
    let outside: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.span_context.trace_id() != request.span_context.trace_id()
                && span.span_context.trace_id() != isolated_span.span_context.trace_id()
                && !matches!(
                    span.name.as_ref(),
                    "report"
                        | "schedule:run"
                        | "cleanup"
                        | "flagged"
                        | "locked"
                        | "audited"
                        | "POST /orders/{order}/refund"
                        | "flush-metrics"
                        | "HTTP"
                )
                && attributes_of(span).get("url.full") != Some(&Value::from("http://127.0.0.1:9/flags"))
        })
        .map(|span| &span.name)
        .collect();
    assert!(
        outside.is_empty(),
        "the worker has no span of its own, and its polling isn't traced: {outside:?}",
    );

    let schedule_run = find(&spans, "schedule:run");
    let flags = spans
        .iter()
        .find(|span| attributes_of(span).get("url.full") == Some(&Value::from("http://127.0.0.1:9/flags")))
        .expect("a filter's request is traced");
    assert_eq!(flags.parent_span_id, schedule_run.span_context.span_id());
    assert!(matches!(flags.status, Status::Error { .. }), "{:?}", flags.status);
    assert!(
        flags.end_time > flags.start_time,
        "the filter's request has a real duration"
    );
    assert!(matches!(find(&spans, "flagged").status, Status::Error { .. }));
    assert_eq!(find(&spans, "locked").status, Status::Unset);

    let scheduled = find(&spans, "cleanup");
    assert_eq!(
        scheduled.status,
        Status::error("cleanup failed"),
        "the failed scheduled task's span says why it failed"
    );
    assert_eq!(
        find(&spans, "audited").status,
        Status::error("a listener of the task failed"),
        "a task that only a listener failed has no reason of its own"
    );
    assert!(
        !spans.iter().any(|span| span.name == "skipped-task"),
        "skipped scheduled tasks must not emit spans"
    );

    let tick = find(&spans, "flush-metrics");
    assert_eq!(
        tick.status,
        Status::error("metrics store unavailable"),
        "the failed tick's span says why it failed"
    );

    let command = find(&spans, "report");
    assert_eq!(command.parent_span_id, SpanId::INVALID);
    assert_ne!(command.span_context.trace_id(), request.span_context.trace_id());
    assert_eq!(attributes_of(command)["process.exit.code"], Value::from(0));
}

fn find<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
    spans.iter().find(|span| span.name == name).unwrap_or_else(|| {
        let names: Vec<_> = spans.iter().map(|span| &span.name).collect();
        panic!("no span is named `{name}`: {names:?}")
    })
}

/// The span's attribute names, without the code location every span carries.
fn keys_of(span: &SpanData) -> Vec<String> {
    let mut keys: Vec<_> = span
        .attributes
        .iter()
        .map(|attribute| attribute.key.to_string())
        .filter(|key| !key.starts_with("code.") && key != "target" && !key.starts_with("thread."))
        .collect();
    keys.sort();
    keys
}

fn attributes_of(span: &SpanData) -> HashMap<String, Value> {
    span.attributes
        .iter()
        .map(|attribute| (attribute.key.to_string(), attribute.value.clone()))
        .collect()
}

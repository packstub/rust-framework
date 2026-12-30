use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::Instant;

use super::driver::{ReserveUntil, is_stopped, stopped};
use super::sqs::{Opened, Reserved, Sqs, SqsDriver, SqsJob, released_for};
use super::{Driver, Failed, QueueSizes, Reservation, ReservedJob};
use crate::config::queue::CloudQueue;
use crate::{Error, Result};

#[cfg(feature = "database")]
pub(crate) mod dashboard;

pub(crate) struct CloudDriver {
    sqs: SqsDriver,
    agent: Option<Arc<Agent>>,
    events: Arc<Events>,
}

impl Driver for CloudDriver {
    type Job = CloudJob;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> Result<()> {
        self.sqs.push(queue, payload, delay).await?;
        self.queued(queue).await;

        Ok(())
    }

    async fn bulk(&self, queue: &str, payloads: Vec<String>) -> Result<()> {
        let count = payloads.len();
        self.sqs.bulk(queue, payloads).await?;
        for _ in 0..count {
            self.queued(queue).await;
        }

        Ok(())
    }

    async fn sizes(&self, queue: &str) -> Result<Option<QueueSizes>> {
        self.sqs.sizes(queue).await
    }

    async fn reserve(&self, queues: &[String]) -> Result<Option<CloudJob>> {
        self.reserve_first(queues, None).await
    }

    async fn clear(&self, queue: &str) -> Result<u64> {
        self.sqs.clear(queue).await
    }
}

impl ReserveUntil for CloudDriver {
    async fn reserve_until(&self, queues: &[String], stop: &mut watch::Receiver<bool>) -> Result<Option<CloudJob>> {
        self.reserve_first(queues, Some(stop)).await
    }
}

impl CloudDriver {
    pub(crate) async fn connect(config: &CloudQueue) -> Result<Self> {
        Ok(Self {
            sqs: SqsDriver(Arc::new(Sqs::connect_to_cloud(&config.connection).await)),
            agent: config.agent.as_deref().map(Agent::new).transpose()?.map(Arc::new),
            events: Arc::new(Events::new(&config.events)),
        })
    }

    /// The agent serves one queue, so a worker for several queues receives from SQS itself.
    async fn reserve_first(
        &self,
        queues: &[String],
        stop: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<CloudJob>> {
        let source = match (&self.agent, queues) {
            (Some(agent), [queue]) => self.next_until(agent, queue, stop).await?.map(Source::Agent),
            _ => self.sqs.reserve_first(queues, stop).await?.map(Source::Sqs),
        };
        let Some(source) = source else {
            return Ok(None);
        };

        Ok(Some(self.start(source).await))
    }

    async fn queued(&self, queue: &str) {
        self.events.queue("queued", queue, timestamp(), None).await;
    }

    async fn start(&self, source: Source) -> CloudJob {
        let job = CloudJob {
            source,
            events: Arc::clone(&self.events),
            started: Instant::now(),
            started_at: timestamp(),
        };
        self.events
            .queue("started", job.queue(), job.started_at.clone(), None)
            .await;

        job
    }

    async fn next_until(
        &self,
        agent: &Arc<Agent>,
        queue: &str,
        mut stop: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<AgentJob>> {
        let sqs = &self.sqs.0;
        loop {
            if is_stopped(stop.as_deref()) {
                return Ok(None);
            }
            let Some(message) = agent.next_until(sqs, queue, stop.as_deref_mut()).await? else {
                return Ok(None);
            };
            match sqs.open(message.body, message.received).await? {
                Opened::Due(reserved) => {
                    return Ok(Some(AgentJob {
                        agent: Arc::clone(agent),
                        message_id: message.id,
                        receipt: message.receipt,
                        queue: queue.to_owned(),
                        reserved,
                    }));
                }
                Opened::Early { envelope, wait } => {
                    // A spawned hop finishes if this future is dropped, so it can't send a copy and keep the message...
                    let (sqs, agent) = (Arc::clone(sqs), Arc::clone(agent));
                    crate::task::spawn(async move {
                        sqs.send(&message.url, envelope, wait, None).await?;
                        agent
                            .report(&message.id, message.receipt.as_deref(), "processed", None)
                            .await
                    })
                    .await??;
                }
            }
        }
    }
}

pub(crate) struct CloudJob {
    source: Source,
    events: Arc<Events>,
    started: Instant,
    started_at: String,
}

enum Source {
    Sqs(SqsJob),
    Agent(AgentJob),
}

impl CloudJob {
    fn reserved(&self) -> &Reserved {
        match &self.source {
            Source::Sqs(job) => job.reserved(),
            Source::Agent(job) => &job.reserved,
        }
    }

    async fn delete_message(&self) -> Result<Reservation> {
        match &self.source {
            Source::Sqs(job) => job.delete().await,
            Source::Agent(job) => {
                job.agent.processed(job).await?;
                Ok(Reservation::Held)
            }
        }
    }

    async fn finished(&self, kind: &str, timestamp: String) {
        let duration = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);

        self.events.queue(kind, self.queue(), timestamp, Some(duration)).await;
    }
}

impl ReservedJob for CloudJob {
    fn queue(&self) -> &str {
        match &self.source {
            Source::Sqs(job) => job.queue(),
            Source::Agent(job) => &job.queue,
        }
    }

    fn payload(&self) -> &str {
        &self.reserved().payload
    }

    fn attempts(&self) -> u32 {
        self.reserved().attempts
    }

    /// The agent keeps the reservations of the jobs it hands out.
    async fn renew(&self) -> Result<Reservation> {
        match &self.source {
            Source::Sqs(job) => job.renew().await,
            Source::Agent(_) => Ok(Reservation::Held),
        }
    }

    async fn delete(&self) -> Result<Reservation> {
        let deleted = self.delete_message().await?;
        if deleted == Reservation::Held {
            self.finished("processed", timestamp()).await;
        }

        Ok(deleted)
    }

    async fn release(&self, delay: Duration) -> Result<Reservation> {
        let released = match &self.source {
            Source::Sqs(job) => job.release(delay).await?,
            Source::Agent(job) => {
                job.agent
                    .report(
                        &job.message_id,
                        job.receipt.as_deref(),
                        "released",
                        Some(released_for(delay, job.reserved.received.elapsed())),
                    )
                    .await?;
                Reservation::Held
            }
        };
        if released == Reservation::Held {
            self.finished("released", timestamp()).await;
        }

        Ok(released)
    }

    async fn fail(&self, error: &Error) -> Result<Failed> {
        if self.delete_message().await? == Reservation::Lost {
            return Ok(Failed::Lost);
        }

        let failed_at = timestamp();
        let payload = self.payload();
        let job_name = serde_json::from_str::<Value>(payload)
            .ok()
            .and_then(|payload| Some(payload.get("job")?.as_str()?.to_owned()))
            .unwrap_or_default();
        self.events
            .emit(json!({
                "_cloud_event": "failed_job",
                "id": crate::str::uuid7().to_string(),
                "queue": self.queue(),
                "started_at": self.started_at,
                "attempts": self.attempts(),
                "payload": payload,
                "exception_preview": preview(error).chars().take(1001).collect::<String>(),
                "job_name": job_name,
                "exception": describe(error),
            }))
            .await;
        self.finished("failed", failed_at).await;

        Ok(Failed::Kept)
    }
}

pub(crate) struct AgentJob {
    agent: Arc<Agent>,
    message_id: String,
    receipt: Option<String>,
    queue: String,
    reserved: Reserved,
}

struct AgentMessage {
    id: String,
    receipt: Option<String>,
    url: String,
    body: String,
    received: u32,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct AgentUnreachable(String);

fn unreachable(message: impl Into<String>) -> Error {
    Error::new(500, AgentUnreachable(message.into()))
}

fn socket_unreachable(error: &reqwest::Error) -> Error {
    unreachable(format!(
        "the Laravel Cloud agent runtime socket is unreachable: {error}"
    ))
}

struct Agent {
    client: reqwest::Client,
}

impl Agent {
    const NEXT_TIMEOUT: Duration = Duration::from_secs(65);

    const RESULT_TIMEOUT: Duration = Duration::from_secs(10);

    #[cfg(unix)]
    fn new(socket: &Path) -> Result<Self> {
        let client = reqwest::Client::builder()
            .unix_socket(socket)
            .build()
            .map_err(|error| {
                crate::error::fail(format!("the Laravel Cloud agent's client couldn't be built: {error}"))
            })?;

        Ok(Self { client })
    }

    #[cfg(not(unix))]
    fn new(_socket: &Path) -> Result<Self> {
        Err(crate::error::fail("the Laravel Cloud agent needs a Unix socket"))
    }

    async fn next_until(
        &self,
        sqs: &Sqs,
        queue: &str,
        mut stop: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<AgentMessage>> {
        let mut waits = [Duration::ZERO, Duration::from_millis(500)].into_iter();
        let response = loop {
            if is_stopped(stop.as_deref()) {
                return Ok(None);
            }
            let request = self
                .client
                .get("http://localhost/next")
                .timeout(Self::NEXT_TIMEOUT)
                .send();
            let sent = match stop.as_deref_mut() {
                Some(stop) => tokio::select! {
                    biased;
                    sent = request => sent,
                    () = stopped(stop) => return Ok(None),
                },
                None => request.await,
            };
            let retry = match &sent {
                Ok(response) => !response.status().is_success(),
                Err(_) => true,
            };
            match waits.next() {
                Some(wait) if retry => match stop.as_deref_mut() {
                    Some(stop) if *stop.borrow() => return Ok(None),
                    Some(stop) => tokio::select! {
                        biased;
                        () = stopped(stop) => return Ok(None),
                        () = tokio::time::sleep(wait) => {}
                    },
                    None => tokio::time::sleep(wait).await,
                },
                _ => break sent,
            }
        };
        let response = response.map_err(|error| socket_unreachable(&error))?;
        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if status != reqwest::StatusCode::OK {
            return Err(unreachable(format!(
                "the Laravel Cloud agent returned HTTP {} from `GET /next`",
                status.as_u16()
            )));
        }

        let body = response.bytes().await.map_err(|error| socket_unreachable(&error))?;
        let message = match serde_json::from_slice::<Value>(&body) {
            Ok(message @ Value::Object(_)) => message,
            _ => {
                return Err(unreachable(
                    "the Laravel Cloud agent returned a non-object body from `GET /next`",
                ));
            }
        };
        let Some(message_id) = message["messageId"].as_str().filter(|id| !id.is_empty()) else {
            return Ok(None);
        };
        let received = match &message["attributes"]["ApproximateReceiveCount"] {
            Value::Number(count) => count.as_u64(),
            Value::String(count) => count.parse().ok(),
            _ => None,
        };
        let url = match message["queueUrl"].as_str() {
            Some(url) => url.to_owned(),
            None => sqs.url(queue).await?,
        };

        Ok(Some(AgentMessage {
            id: message_id.to_owned(),
            receipt: message["receiptHandle"].as_str().map(str::to_owned),
            url,
            body: message["body"].as_str().unwrap_or_default().to_owned(),
            received: received.and_then(|count| u32::try_from(count).ok()).unwrap_or(1),
        }))
    }

    async fn processed(&self, job: &AgentJob) -> Result<()> {
        self.report(&job.message_id, job.receipt.as_deref(), "processed", None)
            .await
    }

    async fn report(&self, id: &str, receipt: Option<&str>, status: &str, delay: Option<i32>) -> Result<()> {
        let mut outcome = json!({ "messageId": id });
        if let Some(receipt) = receipt {
            outcome["receiptHandle"] = receipt.into();
        }
        outcome["status"] = status.into();
        if let Some(delay) = delay {
            outcome["delay"] = delay.into();
        }
        let body = outcome.to_string();

        let mut attempt = 1;
        let response = loop {
            let sent = self
                .client
                .post("http://localhost/result")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone())
                .timeout(Self::RESULT_TIMEOUT)
                .send()
                .await;
            match sent {
                Err(_) if attempt < 3 => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                sent => break sent.map_err(|error| socket_unreachable(&error))?,
            }
        };

        let status = response.status();
        if status.is_server_error() {
            return Err(unreachable(format!(
                "the Laravel Cloud agent returned HTTP {} from `POST /result`",
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(crate::error::fail(format!(
                "the Laravel Cloud agent returned HTTP {} from `POST /result`",
                status.as_u16()
            )));
        }

        Ok(())
    }
}

/// Laravel Cloud's event socket, which takes one JSON event per line.
///
/// An event that can't be written is dropped, so Laravel Cloud being unreachable never fails a job.
pub(crate) struct Events {
    address: String,
    socket: tokio::sync::Mutex<Option<Box<dyn AsyncWrite + Send + Unpin>>>,
}

impl Events {
    const TIMEOUT: Duration = Duration::from_secs(2);

    pub(crate) fn new(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            socket: tokio::sync::Mutex::new(None),
        }
    }

    async fn queue(&self, kind: &str, queue: &str, timestamp: String, duration_ms: Option<u64>) {
        let mut event = json!({
            "_cloud_event": "queue",
            "timestamp": timestamp,
            "type": kind,
            "queue": queue,
        });
        if let Some(duration_ms) = duration_ms {
            event["duration_ms"] = duration_ms.into();
        }

        self.emit(event).await;
    }

    async fn emit(&self, event: Value) {
        let mut line = event.to_string();
        line.push('\n');

        if let Err(error) = self.write_line(line.as_bytes()).await {
            self.dropped(&event, &error);
        }
    }

    async fn write_line(&self, line: &[u8]) -> std::io::Result<()> {
        let mut socket = self.socket.lock().await;
        let stream = match socket.as_mut() {
            Some(stream) => stream,
            None => {
                let connected = tokio::time::timeout(Self::TIMEOUT, self.connect())
                    .await
                    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "connecting timed out"))??;
                socket.insert(connected)
            }
        };
        let written = tokio::time::timeout(Self::TIMEOUT, stream.write_all(line))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "writing timed out"))
            .and_then(|result| result);
        if written.is_err() {
            *socket = None;
        }

        written
    }

    async fn connect(&self) -> std::io::Result<Box<dyn AsyncWrite + Send + Unpin>> {
        if let Some(address) = self.address.strip_prefix("tcp://") {
            return Ok(Box::new(tokio::net::TcpStream::connect(address).await?));
        }
        let path = self.address.strip_prefix("unix://").unwrap_or(&self.address);

        #[cfg(unix)]
        return Ok(Box::new(tokio::net::UnixStream::connect(path).await?));
        #[cfg(not(unix))]
        Err(std::io::Error::other(format!("`{path}` is a Unix socket")))
    }

    /// Log a dropped event. A failed job's event is an error, since Laravel Cloud's dashboard
    /// then never shows the failure.
    fn dropped(&self, event: &Value, error: &std::io::Error) {
        if event["_cloud_event"] != "failed_job" {
            crate::foundation::telemetry::logging(error, || {
                tracing::debug!(
                    target: "laravel::queue",
                    socket = %self.address,
                    %error,
                    "A Laravel Cloud queue event couldn't be sent"
                )
            });
            return;
        }

        let job = event
            .get("job_name")
            .or_else(|| event.get("id"))
            .and_then(Value::as_str);
        crate::foundation::telemetry::logging(error, || {
            tracing::error!(
                target: "laravel::queue",
                socket = %self.address,
                %error,
                job,
                queue = event["queue"].as_str(),
                "A Laravel Cloud queue event couldn't be sent"
            )
        });
    }
}

fn timestamp() -> String {
    crate::clock::system_timestamp()
        .strftime("%Y-%m-%d %H:%M:%S%.6f")
        .to_string()
}

fn preview(error: &Error) -> String {
    match error.location() {
        Some(location) => format!(
            "{}: {error} in {}:{}",
            error.type_name(),
            crate::error::source_path(location.file()),
            location.line()
        ),
        None => format!("{}: {error}", error.type_name()),
    }
}

fn describe(error: &Error) -> String {
    let mut described = preview(error);
    for cause in error.chain().skip(1) {
        let _ = write!(described, "\nCaused by: {cause}");
    }
    if let Some(backtrace) = error.backtrace() {
        let _ = write!(described, "\nStack trace:\n{backtrace}");
    }

    described
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_times_are_utc_with_microseconds() {
        let time = timestamp();

        assert_eq!(time.len(), "2026-10-21 13:31:20.123456".len(), "{time}");
        assert_eq!(&time[10..11], " ");
        assert_eq!(&time[19..20], ".");
    }

    #[tokio::test]
    async fn a_failed_job_event_that_cant_be_sent_is_an_error_naming_the_job() {
        #[derive(Clone, Default)]
        struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);

        impl std::io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let lines = Lines::default();
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let events = Events::new("unix:///nonexistent/cloud-events.sock");

        events
            .emit(json!({ "_cloud_event": "queue", "type": "processed", "queue": "emails" }))
            .await;
        events
            .emit(json!({ "_cloud_event": "failed_job", "queue": "emails", "job_name": "App\\Jobs\\SendInvoice" }))
            .await;

        let bytes = lines.0.lock().unwrap();
        let logged: Vec<Value> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let levels: Vec<_> = logged.iter().map(|line| line["level"].as_str().unwrap()).collect();
        assert_eq!(levels, ["DEBUG", "ERROR"], "{logged:?}");
        assert_eq!(
            logged[1]["fields"]["message"],
            "A Laravel Cloud queue event couldn't be sent"
        );
        assert_eq!(logged[1]["fields"]["job"], "App\\Jobs\\SendInvoice");
        assert_eq!(logged[1]["fields"]["queue"], "emails");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agent_next_finishes_a_claimed_response_on_stop_and_cancels_a_long_poll() {
        use tokio::io::AsyncReadExt;
        use tokio::net::UnixListener;
        use tokio::sync::oneshot;

        crate::tls::install_crypto_provider();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("agent.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let (headers_sent_tx, headers_sent_rx) = oneshot::channel();
        let (send_body_tx, send_body_rx) = oneshot::channel();
        let (second_connected_tx, second_connected_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            // The first request gets its 200 OK headers, then waits for its body...
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf).await.unwrap();
            let body = r#"{"messageId":"m1","queueUrl":"https://sqs.test/q","body":"{\"job\":\"ok\"}"}"#;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
            let _ = headers_sent_tx.send(());
            let _ = send_body_rx.await;
            stream.write_all(&body.as_bytes()[1..]).await.unwrap();
            stream.flush().await.unwrap();

            // The second request stays open, like an idle long poll...
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut buf).await.unwrap();
            let _ = second_connected_tx.send(());
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let sqs = Arc::new(
            Sqs::connect(
                &crate::config::queue::SqsQueue::new()
                    .region("us-east-1")
                    .credentials("k", "s"),
            )
            .await,
        );
        let agent = Agent::new(&socket).unwrap();

        // Stopping after the headers but before the body still returns the claimed job...
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let claimed = tokio::spawn({
            let socket = socket.clone();
            let sqs_ref = Arc::clone(&sqs);
            async move {
                let agent = Agent::new(&socket).unwrap();
                agent.next_until(&sqs_ref, "default", Some(&mut stop_rx)).await
            }
        });
        headers_sent_rx.await.unwrap();
        // Let reqwest read the headers and start reading the body...
        tokio::time::sleep(Duration::from_millis(25)).await;
        stop_tx.send_replace(true);
        let _ = send_body_tx.send(());
        let message = claimed
            .await
            .unwrap()
            .unwrap()
            .expect("a 200 OK response from the Cloud agent must not be dropped on stop");
        assert_eq!(message.id, "m1");
        assert_eq!(message.body, r#"{"job":"ok"}"#);

        // Stopping an idle long poll cancels it at once...
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let poll = tokio::spawn(async move { agent.next_until(&sqs, "default", Some(&mut stop_rx)).await });
        second_connected_rx.await.unwrap();
        stop_tx.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(2), poll)
            .await
            .expect("canceling an idle Cloud agent long poll shouldn't wait for NEXT_TIMEOUT")
            .unwrap()
            .unwrap();
        assert!(result.is_none());

        server.abort();
    }
}

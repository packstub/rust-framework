//! The `sqs` driver: jobs in Amazon SQS queues.
//!
//! A job's attempt count is its message's receive count, which SQS keeps only approximately. A
//! release hides the message for its delay, at most until 12 hours after the message was
//! received, so the job keeps its place and its count.
//!
//! Each message wraps its payload in an envelope that carries the job's message group. SQS
//! delays a message by at most 15 minutes, so the driver sends a longer delay in hops of up to
//! 15 minutes, and the envelope carries the time the dispatch delay ends.
//!
//! A FIFO queue, whose name ends in `.fifo`, runs each message group's jobs one at a time, in
//! order. SQS can't delay a new message on a FIFO queue, and a delayed job would hold up its
//! whole group, so dispatching a delayed job to a FIFO queue fails.
//!
//! An SQS message holds at most 1 MiB. With overflow enabled, the driver stores a larger payload
//! in a cache store, and the message carries the payload's cache key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_config::SdkConfig;
use aws_config::ecs::EcsCredentialsProvider;
use aws_config::imds::credentials::ImdsCredentialsProvider;
use aws_config::meta::credentials::CredentialsProviderChain;
use aws_config::provider_config::ProviderConfig;
use aws_config::web_identity_token::WebIdentityTokenCredentialsProvider;
use aws_sdk_sqs::Client;
use aws_sdk_sqs::config::{BehaviorVersion, Credentials, Region};
use aws_sdk_sqs::error::{DisplayErrorContext, ProvideErrorMetadata};
use aws_sdk_sqs::types::{MessageSystemAttributeName, QueueAttributeName, SendMessageBatchRequestEntry};
use aws_smithy_http_client::tls::{Provider, rustls_provider::CryptoMode};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::driver::{ReserveUntil, is_stopped, stopped};
use super::{Driver, LEASE, QueueSizes, Reservation, ReservedJob};
use crate::cache::Repository;
use crate::config::queue::{SqsOverflow, SqsQueue};
use crate::{Error, Result};

/// The longest SQS delays a message, in seconds.
const MAX_DELAY: i64 = 15 * 60;

/// The longest SQS hides a received message, in seconds, counted from when it was received.
const MAX_VISIBILITY: i64 = 12 * 60 * 60;

/// The largest message body SQS accepts, in bytes.
const MAX_MESSAGE: usize = 1024 * 1024;

/// The most messages SQS takes in one batch.
const MAX_BATCH: usize = 10;

const OVERFLOW_PREFIX: &str = "laravel:sqs-payloads:";

const OVERFLOW_TTL: Duration = Duration::from_secs(14 * 24 * 60 * 60);

const VISIBILITY: i32 = LEASE.as_secs() as i32;

pub(crate) struct Sqs {
    client: Client,
    prefix: String,
    suffix: String,
    overflow: Option<SqsOverflow>,
    urls: Mutex<HashMap<String, String>>,
}

impl Sqs {
    pub(crate) async fn connect(config: &SqsQueue) -> Self {
        Self::connect_with(config, Ambient::Any).await
    }

    /// Connects to Laravel Cloud's managed queues, which live in Laravel Cloud's AWS account. An
    /// application's own `AWS_*` keys and endpoints, such as its S3 disk's, belong to another
    /// account or service, so without credentials from Laravel Cloud only the role Laravel Cloud
    /// gives the application signs.
    pub(crate) async fn connect_to_cloud(config: &SqsQueue) -> Self {
        Self::connect_with(config, Ambient::Platform).await
    }

    async fn connect_with(config: &SqsQueue, ambient: Ambient) -> Self {
        let aws = aws_config(config, ambient).await;

        Self {
            client: Client::from_conf(sqs_config(config, &aws, ambient)),
            prefix: config.prefix.trim_end_matches('/').to_owned(),
            suffix: config.suffix.clone(),
            overflow: config.overflow.clone(),
            urls: Mutex::default(),
        }
    }

    pub(crate) async fn url(&self, queue: &str) -> Result<String> {
        if queue.starts_with("https://") || queue.starts_with("http://") {
            return Ok(queue.to_owned());
        }
        let name = match queue.strip_suffix(".fifo") {
            Some(name) => format!("{name}{}.fifo", self.suffix),
            None => format!("{queue}{}", self.suffix),
        };
        if !self.prefix.is_empty() {
            return Ok(format!("{}/{name}", self.prefix));
        }
        if let Some(url) = self.urls.lock().unwrap_or_else(PoisonError::into_inner).get(&name) {
            return Ok(url.clone());
        }

        let output = self
            .client
            .get_queue_url()
            .queue_name(&name)
            .send()
            .await
            .map_err(|error| failure("find the URL of", &name, &error))?;
        let url = output
            .queue_url
            .ok_or_else(|| crate::error::fail(format!("SQS has no URL for the queue `{name}`")))?;
        self.urls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, url.clone());

        Ok(url)
    }

    /// Send a job's envelope to a queue, available after `delay`, in hops of at most 15 minutes.
    /// A FIFO queue's message gets `deduplication_id` or a unique one, and can't be delayed.
    pub(crate) async fn send(
        &self,
        url: &str,
        envelope: Envelope,
        delay: Duration,
        deduplication_id: Option<&str>,
    ) -> Result<()> {
        let message = self.message(url, envelope, delay, deduplication_id).await?;

        self.client
            .send_message()
            .queue_url(url)
            .message_body(message.body)
            .set_delay_seconds(message.delay_seconds)
            .set_message_group_id(message.group)
            .set_message_deduplication_id(message.deduplication_id)
            .send()
            .await
            .map_err(|error| failure("send a job to", url, &error))?;

        Ok(())
    }

    /// Send jobs' envelopes to a queue in order, in batches of up to 10 messages and 1 MiB.
    /// Sending stops at the first batch SQS doesn't take in full, so no job arrives ahead of one
    /// that wasn't sent.
    async fn send_batches(&self, url: &str, messages: Vec<Message>) -> Result<()> {
        let mut messages = messages.into_iter().peekable();
        while messages.peek().is_some() {
            let mut entries = Vec::new();
            let mut size = 0;
            while let Some(message) = messages.next_if(|message| {
                entries.len() < MAX_BATCH && (entries.is_empty() || size + message.body.len() <= MAX_MESSAGE)
            }) {
                size += message.body.len();
                entries.push(
                    SendMessageBatchRequestEntry::builder()
                        .id(entries.len().to_string())
                        .message_body(message.body)
                        .set_delay_seconds(message.delay_seconds)
                        .set_message_group_id(message.group)
                        .set_message_deduplication_id(message.deduplication_id)
                        .build()
                        .map_err(|error| crate::error::fail(format!("a job couldn't be sent to SQS: {error}")))?,
                );
            }

            let output = self
                .client
                .send_message_batch()
                .queue_url(url)
                .set_entries(Some(entries))
                .send()
                .await
                .map_err(|error| failure("send jobs to", url, &error))?;
            if let Some(failed) = output.failed.first() {
                return Err(crate::error::fail(format!(
                    "SQS refused {} of the jobs sent to the queue `{url}`: {} {}",
                    output.failed.len(),
                    failed.code,
                    failed.message.as_deref().unwrap_or_default()
                )));
            }
        }

        Ok(())
    }

    async fn message(
        &self,
        url: &str,
        mut envelope: Envelope,
        delay: Duration,
        deduplication_id: Option<&str>,
    ) -> Result<Message> {
        let fifo = is_fifo(url);
        let seconds = seconds(delay);
        if fifo && seconds > 0 {
            return Err(crate::error::fail(format!(
                "the SQS FIFO queue `{url}` can't delay jobs, since a delayed job would hold up every job behind it in its group; dispatch delayed jobs to a standard queue"
            )));
        }
        if seconds > MAX_DELAY && envelope.available_at == 0 {
            envelope.available_at = available_at(crate::clock::system_now(), delay);
        }
        let group = match &envelope.group {
            Some(group) => Some(group.clone()),
            None => fifo.then(|| url.rsplit('/').next().unwrap_or(url).to_owned()),
        };
        let mut body = encode(&envelope)?;
        if body.len() > MAX_MESSAGE || self.overflow.as_ref().is_some_and(|overflow| overflow.always) {
            body = self.overflow(envelope, delay, body.len()).await?;
        }
        let deduplication_id = fifo.then(|| match deduplication_id {
            Some(id) => id.to_owned(),
            None => crate::str::uuid7().to_string(),
        });

        Ok(Message {
            body,
            // Without a delay, the queue's own delay applies...
            delay_seconds: (seconds > 0).then(|| i32::try_from(seconds.min(MAX_DELAY)).unwrap_or(0)),
            group,
            deduplication_id,
        })
    }

    async fn sizes(&self, queue: &str) -> Result<QueueSizes> {
        let url = self.url(queue).await?;
        let attributes = self
            .client
            .get_queue_attributes()
            .queue_url(&url)
            .attribute_names(QueueAttributeName::ApproximateNumberOfMessages)
            .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesDelayed)
            .attribute_names(QueueAttributeName::ApproximateNumberOfMessagesNotVisible)
            .send()
            .await
            .map_err(|error| failure("count the jobs on", &url, &error))?
            .attributes
            .unwrap_or_default();
        let count = |name: QueueAttributeName| {
            attributes
                .get(&name)
                .and_then(|count| count.parse::<u64>().ok())
                .unwrap_or_default()
        };

        Ok(QueueSizes {
            pending: count(QueueAttributeName::ApproximateNumberOfMessages),
            delayed: count(QueueAttributeName::ApproximateNumberOfMessagesDelayed),
            reserved: count(QueueAttributeName::ApproximateNumberOfMessagesNotVisible),
            oldest_pending: None,
            approximate: true,
        })
    }

    async fn overflow(&self, mut envelope: Envelope, delay: Duration, size: usize) -> Result<String> {
        if envelope.cached {
            return encode(&envelope);
        }
        if self.overflow.is_none() {
            return Err(crate::error::fail(format!(
                "the job is {size} bytes, more than an SQS message holds; enable the connection's overflow to keep large payloads in the cache"
            )));
        }

        let key = format!("{OVERFLOW_PREFIX}{}", crate::str::uuid7());
        self.cache()?
            .put(&key, &envelope.payload, delay.saturating_add(OVERFLOW_TTL))
            .await?;
        envelope.payload = key;
        envelope.cached = true;

        encode(&envelope)
    }

    fn cache(&self) -> Result<Repository> {
        let manager = crate::cache::manager();
        match self.overflow.as_ref().and_then(|overflow| overflow.store.as_deref()) {
            Some(store) => manager.store(store),
            None => manager.default_store(),
        }
    }

    pub(crate) async fn open(&self, body: String, received: u32) -> Result<Opened> {
        let envelope = Envelope::read(body);
        if let Some(wait) = remaining_wait(crate::clock::system_now(), envelope.available_at) {
            return Ok(Opened::Early { envelope, wait });
        }

        let payload = if envelope.cached {
            let key = envelope.payload;
            self.cache()?.get::<String>(&key).await?.unwrap_or_else(|| {
                tracing::warn!(target: "laravel::queue", key, "A queued job's payload is missing from the cache");
                String::new()
            })
        } else {
            envelope.payload
        };

        Ok(Opened::Due(Reserved {
            payload,
            attempts: received.max(1),
            received: Instant::now(),
        }))
    }

    async fn receive_until(
        self: &Arc<Self>,
        queue: &str,
        mut stop: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<SqsJob>> {
        let url = self.url(queue).await?;
        loop {
            if is_stopped(stop.as_deref()) {
                return Ok(None);
            }
            let request = self
                .client
                .receive_message()
                .queue_url(&url)
                .max_number_of_messages(1)
                .visibility_timeout(VISIBILITY)
                .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
                .send();
            let output = match stop.as_deref_mut() {
                Some(stop) => tokio::select! {
                    biased;
                    output = request => output,
                    () = stopped(stop) => return Ok(None),
                },
                None => request.await,
            }
            .map_err(|error| failure("receive a job from", &url, &error))?;
            let Some(message) = output.messages.and_then(|messages| messages.into_iter().next()) else {
                return Ok(None);
            };
            let receipt = message.receipt_handle.unwrap_or_default();
            let received = message
                .attributes
                .as_ref()
                .and_then(|attributes| attributes.get(&MessageSystemAttributeName::ApproximateReceiveCount))
                .and_then(|count| count.parse().ok())
                .unwrap_or(1);

            match self.open(message.body.unwrap_or_default(), received).await? {
                Opened::Due(reserved) => {
                    return Ok(Some(SqsJob {
                        sqs: Arc::clone(self),
                        url,
                        receipt,
                        queue: queue.to_owned(),
                        reserved,
                    }));
                }
                Opened::Early { envelope, wait } => {
                    // A spawned hop finishes if this future is dropped, so it can't send a copy and keep the message...
                    let (sqs, url) = (Arc::clone(self), url.clone());
                    crate::task::spawn(async move {
                        sqs.send(&url, envelope, wait, None).await?;
                        sqs.delete(&url, &receipt).await
                    })
                    .await??;
                }
            }
        }
    }

    async fn hide(&self, url: &str, receipt: &str, seconds: i32) -> Result<bool> {
        match self
            .client
            .change_message_visibility()
            .queue_url(url)
            .receipt_handle(receipt)
            .visibility_timeout(seconds)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if is_lost(&error) => Ok(false),
            Err(error) => Err(failure("change a job's visibility on", url, &error)),
        }
    }

    async fn delete(&self, url: &str, receipt: &str) -> Result<bool> {
        match self
            .client
            .delete_message()
            .queue_url(url)
            .receipt_handle(receipt)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if is_lost(&error) => Ok(false),
            Err(error) => Err(failure("delete a job from", url, &error)),
        }
    }
}

pub(crate) struct SqsDriver(pub(crate) Arc<Sqs>);

impl Driver for SqsDriver {
    type Job = SqsJob;

    async fn push(&self, queue: &str, payload: String, delay: Duration) -> Result<()> {
        let url = self.0.url(queue).await?;
        let (envelope, deduplication_id) = Envelope::grouped(payload);

        self.0.send(&url, envelope, delay, deduplication_id.as_deref()).await
    }

    async fn bulk(&self, queue: &str, payloads: Vec<String>) -> Result<()> {
        let url = self.0.url(queue).await?;
        let mut messages = Vec::with_capacity(payloads.len());
        for payload in payloads {
            let (envelope, deduplication_id) = Envelope::grouped(payload);
            messages.push(
                self.0
                    .message(&url, envelope, Duration::ZERO, deduplication_id.as_deref())
                    .await?,
            );
        }

        self.0.send_batches(&url, messages).await
    }

    async fn sizes(&self, queue: &str) -> Result<Option<QueueSizes>> {
        self.0.sizes(queue).await.map(Some)
    }

    async fn reserve(&self, queues: &[String]) -> Result<Option<SqsJob>> {
        self.reserve_first(queues, None).await
    }

    async fn clear(&self, queue: &str) -> Result<u64> {
        let count = self.0.sizes(queue).await?.total();
        let url = self.0.url(queue).await?;
        self.0
            .client
            .purge_queue()
            .queue_url(&url)
            .send()
            .await
            .map_err(|error| failure("purge", &url, &error))?;

        Ok(count)
    }
}

impl ReserveUntil for SqsDriver {
    async fn reserve_until(&self, queues: &[String], stop: &mut watch::Receiver<bool>) -> Result<Option<SqsJob>> {
        self.reserve_first(queues, Some(stop)).await
    }
}

impl SqsDriver {
    pub(crate) async fn reserve_first(
        &self,
        queues: &[String],
        mut stop: Option<&mut watch::Receiver<bool>>,
    ) -> Result<Option<SqsJob>> {
        for queue in queues {
            if is_stopped(stop.as_deref()) {
                return Ok(None);
            }
            if let Some(job) = self.0.receive_until(queue, stop.as_deref_mut()).await? {
                return Ok(Some(job));
            }
        }

        Ok(None)
    }
}

#[derive(Deserialize, Default)]
struct Grouping {
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    deduplication_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Envelope {
    pub(crate) payload: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) group: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) available_at: i64,
}

impl Envelope {
    pub(crate) const fn new(payload: String) -> Self {
        Self {
            payload,
            cached: false,
            group: None,
            available_at: 0,
        }
    }

    fn grouped(payload: String) -> (Self, Option<String>) {
        let grouping = serde_json::from_str::<Grouping>(&payload).unwrap_or_default();
        let envelope = Self {
            group: grouping.group,
            ..Self::new(payload)
        };

        (envelope, grouping.deduplication_id)
    }

    pub(crate) fn read(body: String) -> Self {
        serde_json::from_str(&body).unwrap_or_else(|_| Self::new(body))
    }
}

fn is_zero<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

struct Message {
    body: String,
    delay_seconds: Option<i32>,
    group: Option<String>,
    deduplication_id: Option<String>,
}

pub(crate) enum Opened {
    Due(Reserved),
    Early { envelope: Envelope, wait: Duration },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reserved {
    pub(crate) payload: String,
    pub(crate) attempts: u32,
    pub(crate) received: Instant,
}

pub(crate) struct SqsJob {
    sqs: Arc<Sqs>,
    url: String,
    receipt: String,
    queue: String,
    reserved: Reserved,
}

impl SqsJob {
    pub(crate) const fn reserved(&self) -> &Reserved {
        &self.reserved
    }
}

impl ReservedJob for SqsJob {
    fn queue(&self) -> &str {
        &self.queue
    }

    fn payload(&self) -> &str {
        &self.reserved.payload
    }

    fn attempts(&self) -> u32 {
        self.reserved.attempts
    }

    async fn renew(&self) -> Result<Reservation> {
        self.sqs
            .hide(&self.url, &self.receipt, VISIBILITY)
            .await
            .map(Reservation::held_if)
    }

    async fn delete(&self) -> Result<Reservation> {
        self.sqs
            .delete(&self.url, &self.receipt)
            .await
            .map(Reservation::held_if)
    }

    /// Hide the message for the delay, so the job keeps its place, and a FIFO queue's group
    /// waits for it.
    async fn release(&self, delay: Duration) -> Result<Reservation> {
        self.sqs
            .hide(
                &self.url,
                &self.receipt,
                released_for(delay, self.reserved.received.elapsed()),
            )
            .await
            .map(Reservation::held_if)
    }
}

pub(crate) fn is_fifo(url: &str) -> bool {
    url.ends_with(".fifo")
}

/// How long to hide a released message, in whole seconds: its delay, up to the end of the 12
/// hours SQS lets a message stay hidden after it was received, `held` ago.
pub(crate) fn released_for(delay: Duration, held: Duration) -> i32 {
    // A second more than `held` covers the time the receipt took to reach the worker...
    let left = (MAX_VISIBILITY - seconds(held) - 1).max(0);
    let seconds = seconds(delay);
    if seconds > left {
        tracing::warn!(
            target: "laravel::queue",
            seconds,
            "SQS hides a released job for at most 12 hours after it was received, so it's available sooner than its delay"
        );
    }

    i32::try_from(seconds.min(left)).unwrap_or(0)
}

fn encode(envelope: &Envelope) -> Result<String> {
    serde_json::to_string(envelope)
        .map_err(|error| crate::error::fail(format!("a job couldn't be encoded for SQS: {error}")))
}

/// Whether SQS rejected a receipt because the message's reservation lapsed or it was deleted.
fn is_lost<E: ProvideErrorMetadata>(error: &E) -> bool {
    match error.code() {
        Some("ReceiptHandleIsInvalid" | "MessageNotInflight" | "AWS.SimpleQueueService.MessageNotInflight") => true,
        Some("InvalidParameterValue") => error.message().is_some_and(|message| message.contains("ReceiptHandle")),
        _ => false,
    }
}

fn failure<E>(action: &str, queue: &str, error: &E) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + 'static,
{
    if matches!(
        error.code(),
        Some("AWS.SimpleQueueService.NonExistentQueue" | "QueueDoesNotExist")
    ) {
        return crate::error::fail(format!("the SQS queue `{queue}` doesn't exist"));
    }

    crate::error::fail(format!(
        "couldn't {action} the SQS queue `{queue}`: {}",
        DisplayErrorContext(error)
    ))
}

fn seconds(delay: Duration) -> i64 {
    let seconds = delay.as_secs().saturating_add(u64::from(delay.subsec_nanos() > 0));

    i64::try_from(seconds).unwrap_or(i64::MAX)
}

fn available_at(now: SystemTime, delay: Duration) -> i64 {
    let Some(due) = now.checked_add(delay) else {
        return i64::MAX;
    };

    seconds(due.duration_since(UNIX_EPOCH).unwrap_or_default())
}

fn remaining_wait(now: SystemTime, available: i64) -> Option<Duration> {
    if available <= 0 {
        return None;
    }
    let due = UNIX_EPOCH.checked_add(Duration::from_secs(available.cast_unsigned()))?;
    let wait = due.duration_since(now).ok()?;

    (!wait.is_zero()).then_some(wait)
}

/// Where a connection without a key of its own finds its credentials.
#[derive(Clone, Copy)]
enum Ambient {
    /// Everywhere the AWS SDK looks, starting with the `AWS_*` environment variables.
    Any,
    /// Only the role the platform gives the application: a web identity token, the container's
    /// credentials, or the instance's.
    Platform,
}

async fn aws_config(config: &SqsQueue, ambient: Ambient) -> SdkConfig {
    let http = aws_smithy_http_client::Builder::new()
        .tls_provider(Provider::Rustls(CryptoMode::AwsLc))
        .build_https();
    let region = config.region.clone().map(Region::new);
    let mut loader = aws_config::defaults(BehaviorVersion::latest()).http_client(http.clone());
    if let Some(region) = &region {
        loader = loader.region(region.clone());
    }
    if let Some(endpoint) = &config.endpoint {
        loader = loader.endpoint_url(endpoint);
    }
    match (&config.credentials, ambient) {
        (Some(credentials), _) => {
            loader = loader.credentials_provider(Credentials::new(
                &credentials.key,
                &credentials.secret,
                credentials.token.clone(),
                None,
                "laravel",
            ));
        }
        (None, Ambient::Platform) => {
            let platform = ProviderConfig::default()
                .with_behavior_version(Some(BehaviorVersion::latest()))
                .with_http_client(http)
                .with_region(region);
            loader = loader.credentials_provider(
                CredentialsProviderChain::first_try(
                    "WebIdentityToken",
                    WebIdentityTokenCredentialsProvider::builder()
                        .configure(&platform)
                        .build(),
                )
                .or_else(
                    "EcsContainer",
                    EcsCredentialsProvider::builder().configure(&platform).build(),
                )
                .or_else(
                    "Ec2InstanceMetadata",
                    ImdsCredentialsProvider::builder().configure(&platform).build(),
                ),
            );
        }
        (None, Ambient::Any) => {}
    }

    loader.load().await
}

fn sqs_config(config: &SqsQueue, aws: &SdkConfig, ambient: Ambient) -> aws_sdk_sqs::Config {
    let mut sqs = aws_sdk_sqs::config::Builder::from(aws);
    if matches!(ambient, Ambient::Platform) && config.endpoint.is_none() {
        sqs.set_endpoint_url(None);
    }

    sqs.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cloud_connections_ignore_ambient_endpoint_urls_unless_configured() {
        use aws_sdk_sqs::config::interceptors::BeforeTransmitInterceptorContextRef;
        use aws_sdk_sqs::config::{ConfigBag, Intercept, RuntimeComponents};
        use aws_sdk_sqs::error::BoxError;

        #[derive(Debug, Default)]
        struct CaptureUri(Arc<Mutex<Option<String>>>);

        impl Intercept for CaptureUri {
            fn name(&self) -> &'static str {
                "capture-uri"
            }

            fn read_before_transmit(
                &self,
                context: &BeforeTransmitInterceptorContextRef<'_>,
                _runtime_components: &RuntimeComponents,
                _cfg: &mut ConfigBag,
            ) -> std::result::Result<(), BoxError> {
                *self.0.lock().unwrap() = Some(context.request().uri().to_owned());
                Err("captured".into())
            }
        }

        async fn resolved_uri(config: &SqsQueue, aws: &SdkConfig, ambient: Ambient) -> String {
            let captured = Arc::new(Mutex::new(None));
            let client = Client::from_conf(
                sqs_config(config, aws, ambient)
                    .to_builder()
                    .credentials_provider(Credentials::new("k", "s", None, None, "test"))
                    .interceptor(CaptureUri(Arc::clone(&captured)))
                    .build(),
            );
            let _ = client
                .send_message()
                .queue_url("https://sqs.us-east-1.amazonaws.com/123456789012/default")
                .message_body("{}")
                .send()
                .await;

            captured.lock().unwrap().clone().expect("request URI was resolved")
        }

        let aws = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url("https://r2.example.test")
            .build();
        let without_endpoint = crate::config::queue::SqsQueue::new().region("us-east-1");
        let with_endpoint = without_endpoint.clone().endpoint("http://127.0.0.1:9324");
        let aws_with_endpoint = SdkConfig::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url("http://127.0.0.1:9324")
            .build();

        assert_eq!(
            resolved_uri(&without_endpoint, &aws, Ambient::Any).await,
            "https://r2.example.test/"
        );
        assert_eq!(
            resolved_uri(&without_endpoint, &aws, Ambient::Platform).await,
            "https://sqs.us-east-1.amazonaws.com/"
        );
        assert_eq!(
            resolved_uri(&with_endpoint, &aws_with_endpoint, Ambient::Platform).await,
            "http://127.0.0.1:9324/"
        );
    }

    #[test]
    fn releases_wait_at_most_until_twelve_hours_after_the_receipt() {
        let held = Duration::from_millis(9500);

        assert_eq!(released_for(Duration::ZERO, held), 0);
        assert_eq!(released_for(Duration::from_millis(1500), held), 2);
        assert_eq!(released_for(Duration::from_secs(13 * 60 * 60), held), 12 * 60 * 60 - 11);
        assert_eq!(
            released_for(Duration::from_secs(60), Duration::from_secs(13 * 60 * 60)),
            0
        );
    }

    #[test]
    fn bodies_that_arent_envelopes_are_payloads() {
        let envelope = Envelope::new(r#"{"job":"app::Job"}"#.into());
        let body = serde_json::to_string(&envelope).unwrap();

        assert_eq!(body, r#"{"payload":"{\"job\":\"app::Job\"}"}"#);
        assert_eq!(Envelope::read(body), envelope);
        assert_eq!(Envelope::read(r#"{"job":"app::Job"}"#.into()), envelope);
    }

    #[tokio::test]
    async fn multi_hop_delays_round_up_and_preserve_available_at() {
        let base = 1_796_644_800u64;
        assert_eq!(
            available_at(
                UNIX_EPOCH + Duration::new(base, 805_000_000),
                Duration::from_millis(15 * 60 * 1000 + 59_995)
            ),
            (base + 961).cast_signed()
        );
        assert_eq!(
            available_at(
                UNIX_EPOCH + Duration::new(base, 200_000_000),
                Duration::from_millis(15 * 60 * 1000 + 59_800)
            ),
            (base + 960).cast_signed()
        );

        let target = (base + 961).cast_signed();
        for (now, available, want, want_secs) in [
            (
                UNIX_EPOCH + Duration::new(base + 902, 150_000_000),
                target,
                Some(Duration::from_millis(58_850)),
                59,
            ),
            (
                UNIX_EPOCH + Duration::new(base + 960, 900_000_000),
                target,
                Some(Duration::from_millis(100)),
                1,
            ),
            (UNIX_EPOCH + Duration::new(base + 961, 0), target, None, 0),
            (UNIX_EPOCH + Duration::new(base + 960, 0), 0, None, 0),
        ] {
            let got = remaining_wait(now, available);
            assert_eq!(got, want);
            assert_eq!(seconds(got.unwrap_or_default()), want_secs);
        }

        crate::tls::install_crypto_provider();
        let sqs = Sqs::connect(
            &crate::config::queue::SqsQueue::new()
                .region("us-east-1")
                .credentials("k", "s"),
        )
        .await;
        for (delay, want_secs) in [(Duration::from_secs(25 * 60), 900), (Duration::from_millis(58_850), 59)] {
            let mut envelope = Envelope::new("{}".into());
            envelope.available_at = target;
            let message = sqs
                .message("https://sqs.test/1/emails", envelope, delay, None)
                .await
                .unwrap();

            assert_eq!(message.delay_seconds, Some(want_secs));
            assert_eq!(Envelope::read(message.body).available_at, target);
        }
    }
}

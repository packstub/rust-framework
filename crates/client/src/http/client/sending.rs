use crate::wasm::Instant;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use bytes::BytesMut;
use http::StatusCode;
use tracing::Instrument as _;

use super::body::Outgoing;
use super::error::{display_url, span_url};
use super::fake::{Answer, Fakes, Recording};
use super::retry::{Retry, RetryWhen, retry_after};
use super::service::ConfigureTransport;
use super::stream::{Body, StreamedResponse, within};
use super::{Client, Error, InvalidRequest, Request, Response};

const ERROR_BODY_LIMIT: usize = 8 * 1024;

/// A request with its client's defaults applied, ready to send as many times as its retries allow.
pub(super) struct Prepared {
    pub(super) head: Request,
    pub(super) body: Outgoing,
    pub(super) timeout: Duration,
    pub(super) total_timeout: Duration,
    pub(super) streaming: bool,
    pub(super) ensure_successful: bool,
    pub(super) redact_url: bool,
    pub(super) retry: Option<Retry>,
    pub(super) retry_when: Option<RetryWhen>,
    pub(super) configure_transport: Vec<ConfigureTransport>,
    pub(super) transport: OnceLock<Result<reqwest::Client, InvalidRequest>>,
}

impl Prepared {
    /// Send the request with `client`, attempting it again while it fails and its retries allow.
    pub(super) async fn send(&self, client: &Client, fakes: &Fakes) -> Result<StreamedResponse, Error> {
        let mut deadline = Some(self.total_timeout)
            .filter(|total| !total.is_zero())
            .and_then(|total| Instant::now().checked_add(total));
        let mut attempt = 1;
        loop {
            let limit = self.attempt_timeout(deadline);
            let (outcome, faked) = self.attempt(client, limit, fakes.active().as_deref(), attempt).await;
            let Some(wait) = outcome
                .as_ref()
                .err()
                .and_then(|error| self.retry_wait(error, attempt, deadline))
            else {
                return outcome;
            };

            if faked {
                // A fake answers at once, so a test doesn't wait for its retries, but the skipped...
                // wait still counts toward the total timeout, as a real one would...
                deadline = deadline.and_then(|deadline| deadline.checked_sub(wait));
            } else {
                tokio::time::sleep(wait).await;
            }
            attempt += 1;
        }
    }

    /// How long an attempt starting now may take: its timeout, cut to what's left before `deadline`.
    fn attempt_timeout(&self, deadline: Option<Instant>) -> Duration {
        let Some(deadline) = deadline else {
            return self.timeout;
        };
        // Zero means no limit, so an attempt that starts with no time left still gets the shortest one...
        let left = deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_nanos(1));

        if self.timeout.is_zero() {
            left
        } else {
            left.min(self.timeout)
        }
    }

    /// How long to wait before the next attempt after `error`, or `None` when the request
    /// shouldn't be attempted again. A `Retry-After` header can lengthen the backoff's wait.
    fn retry_wait(&self, error: &Error, attempt: u32, deadline: Option<Instant>) -> Option<Duration> {
        let retry = self.retry?;
        let retryable = matches!(error, Error::Connection(_) | Error::Status(_))
            && attempt < retry.times
            && self.retry_when.as_ref().is_none_or(|when| when(error, attempt));
        if !retryable {
            return None;
        }

        let backoff = retry.backoff.delay(attempt);
        let asked = error.response().and_then(retry_after);
        let wait = asked.map_or(backoff, |asked| asked.max(backoff));
        let fits = match deadline {
            Some(deadline) => Instant::now().checked_add(wait).is_some_and(|resume| resume < deadline),
            // A server mustn't hold the request longer than a response may take, or, without a...
            // timeout, longer than the backoff would...
            None => asked.is_none_or(|asked| asked <= backoff || (!self.timeout.is_zero() && asked <= self.timeout)),
        };

        fits.then_some(wait)
    }

    /// Send one attempt in a span of its own, which sends its own `traceparent`, and say whether a
    /// fake answered it rather than the network.
    async fn attempt(
        &self,
        client: &Client,
        limit: Duration,
        fake: Option<&Recording>,
        attempt: u32,
    ) -> (Result<StreamedResponse, Error>, bool) {
        let (method, url) = (&self.head.method, &self.head.url);
        let otel_method = crate::foundation::telemetry::http_method(method.as_str());
        let span = tracing::info_span!(
            target: "laravel::http::client",
            "http_client",
            method = %method,
            url = %display_url(url, self.redact_url),
            status = tracing::field::Empty,
            otel.name = otel_method.name,
            otel.kind = "client",
            sentry.name = otel_method.name,
            sentry.op = "http.client",
            otel.status_code = tracing::field::Empty,
            http.request.method = otel_method.attribute,
            http.request.method_original = otel_method.original,
            http.response.status_code = tracing::field::Empty,
            http.request.resend_count = (attempt > 1).then(|| i64::from(attempt - 1)),
            url.full = %span_url(url, self.redact_url),
            server.address = url.host_str(),
            server.port = url.port_or_known_default().map(i64::from),
        );
        #[cfg_attr(
            not(feature = "opentelemetry"),
            expect(unused_mut, reason = "only propagating traces changes it")
        )]
        let mut head = self.head.clone();
        #[cfg(feature = "opentelemetry")]
        crate::foundation::telemetry::propagate(&span, &mut head.headers);

        let (mut outcome, faked) = self
            .send_once(client, &head, limit, fake)
            .instrument(span.clone())
            .await;
        let status = match &outcome {
            Ok(response) => Some(response.status),
            Err(error) => error.response().map(Response::status),
        };
        if let Some(status) = status.map(|status| status.as_u16()) {
            span.record("status", status);
            span.record("http.response.status_code", i64::from(status));
        }
        match &mut outcome {
            Err(error) => crate::foundation::telemetry::fail(&span, &*error),
            Ok(response) => {
                if response.failed() {
                    let summary = crate::foundation::telemetry::Summary::status(response.status.as_u16());
                    crate::foundation::telemetry::fail(&span, &summary);
                }
                if self.streaming {
                    response.attach_span(span);
                }
            }
        }

        (outcome, faked)
    }

    async fn send_once(
        &self,
        client: &Client,
        head: &Request,
        limit: Duration,
        fake: Option<&Recording>,
    ) -> (Result<StreamedResponse, Error>, bool) {
        let started = Instant::now();
        let (outcome, faked, sent) = match fake {
            None => (self.dispatch(client, head, limit).await, false, None),
            Some(recording) => {
                let sent = match self.body.snapshot(head.clone()).await {
                    Ok(sent) => sent,
                    Err(error) => return (Err(error), true),
                };
                let (outcome, faked) = match recording.answer(&sent, self.redact_url) {
                    Answer::Faked(outcome) => (outcome.map(StreamedResponse::from), true),
                    Answer::Allowed => (self.dispatch(client, head, limit).await, false),
                    Answer::Stray(error) => return (Err(error), true),
                };
                (outcome, faked, Some((recording, sent)))
            }
        };
        let outcome = match outcome {
            Ok(response) if self.streaming && self.rejects(&response) => Ok(diagnostic(response).await),
            outcome => outcome,
        };
        if let Some((recording, sent)) = sent {
            recording.record(sent, outcome.as_ref().ok().map(StreamedResponse::so_far));
        }
        log(
            head,
            self.redact_url,
            outcome.as_ref().map(|response| response.status),
            started,
        );

        if let Ok(response) = &outcome
            && !client.after_response.is_empty()
        {
            let response = response.so_far();
            for hook in &client.after_response {
                hook(&response);
            }
        }

        let outcome = match outcome {
            Ok(response) if self.rejects(&response) => Err(Error::Status(Box::new(response.so_far()))),
            outcome => outcome,
        };

        (outcome, faked)
    }

    /// Send the request over the network, waiting up to `limit` for the response, or for a streamed one to begin.
    fn dispatch<'a>(
        &'a self,
        client: &'a Client,
        head: &'a Request,
        limit: Duration,
    ) -> impl Future<Output = Result<StreamedResponse, Error>> + Send + 'a {
        crate::wasm::assert_send(async move {
            let (url, timeout) = (&head.url, self.timeout);
            let transport = client
                .transport(self)
                .map_err(|invalid| Error::Invalid(invalid.clone()))?;

            let builder = transport
                .request(head.method.clone(), url.clone())
                .headers(head.headers.clone());
            let builder = self.body.apply(head, builder).await?;

            // A stream's body is handed over unread, and its timeout limits each wait for more...
            within(limit, url, self.redact_url, async {
                let response = builder.send().await?;
                let (status, headers, url) = (response.status(), response.headers().clone(), response.url().clone());
                // On wasm32 the network body wraps the response, so `into` converts there.
                #[allow(clippy::useless_conversion)]
                let body = if self.streaming {
                    Body::Network(response.into(), timeout, tracing::Span::none())
                } else {
                    Body::Read(response.bytes().await?)
                };

                Ok(StreamedResponse {
                    status,
                    headers,
                    url,
                    redact_url: self.redact_url,
                    body,
                })
            })
            .await
        })
    }

    fn rejects(&self, response: &StreamedResponse) -> bool {
        self.ensure_successful && !response.successful()
    }
}

/// Read enough of a rejected streamed response's body to explain the failure.
async fn diagnostic(mut response: StreamedResponse) -> StreamedResponse {
    response.body = match response.body {
        Body::Read(mut body) => {
            body.truncate(ERROR_BODY_LIMIT);
            Body::Read(body)
        }
        Body::Network(mut network, idle, _span) => {
            let mut body = BytesMut::new();
            // A diagnostic body mustn't hide a known status, or grow without a bound...
            let _ = within(idle, &response.url, response.redact_url, async {
                while body.len() < ERROR_BODY_LIMIT {
                    let Some(chunk) = network.chunk().await? else {
                        break;
                    };
                    let length = chunk.len().min(ERROR_BODY_LIMIT - body.len());
                    body.extend_from_slice(&chunk[..length]);
                }
                Ok(())
            })
            .await;
            Body::Read(body.freeze())
        }
    };

    response
}

fn log(request: &Request, redact_url: bool, outcome: Result<StatusCode, &Error>, started: Instant) {
    let elapsed = started.elapsed();
    let duration_ms = crate::foundation::telemetry::duration_ms(elapsed);
    let (method, url) = (&request.method, display_url(&request.url, redact_url));

    match outcome {
        Ok(status) => {
            let status = status.as_u16();
            tracing::debug!(target: "laravel::http::client", status, duration_ms, "{method} {url} {status} {elapsed:.1?}");
        }
        Err(error) => {
            crate::foundation::telemetry::logging(
                error,
                || tracing::debug!(target: "laravel::http::client", %error, duration_ms, "{method} {url} failed {elapsed:.1?}"),
            );
        }
    }
}

use std::fmt;
use std::future::{self, Future};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::stream::{self, Stream, StreamExt};
use http::{HeaderMap, StatusCode};
use serde::de::DeserializeOwned;
use tracing::Instrument;
use url::Url;

use super::error::display_url;
use super::{ConnectionError, Error, Response};

/// A response whose body you read as it arrives, from
/// [`PendingRequest::stream`](super::PendingRequest::stream).
///
/// Use it for large downloads, and for APIs that send their answer in parts, such as server-sent
/// events. The status and headers are available as soon as the response begins. Read the body
/// once, with [`chunks`](Self::chunks), [`events`](Self::events), or
/// [`into_response`](Self::into_response).
///
/// The request's [timeout](super::PendingRequest::timeout) limits each wait for more of the body,
/// rather than the whole body, so a long stream that keeps sending data isn't cut off.
///
/// ```no_run
/// use laravel::http::client;
/// use laravel::stream::StreamExt;
///
/// # async fn example() -> laravel::Result<()> {
/// let mut events = client::get("https://example.com/updates")
///     .ensure_successful()
///     .stream()
///     .await?
///     .events();
///
/// while let Some(event) = events.next().await {
///     println!("{}", event?.data());
/// }
/// # Ok(()) }
/// ```
pub struct StreamedResponse {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) url: Url,
    pub(super) redact_url: bool,
    pub(super) body: Body,
}

pub(super) enum Body {
    Read(Bytes),
    /// The response, its idle timeout, and the request's span, which each read of the body
    /// enters so the span ends when the body does.
    Network(NetworkBody, Duration, tracing::Span),
}

/// The network response whose body is still unread.
#[cfg(not(target_arch = "wasm32"))]
pub(super) type NetworkBody = reqwest::Response;

/// The network response whose body is still unread: on wasm32 reqwest goes through `fetch`, whose
/// body is a JavaScript stream, read here as a stream of chunks.
#[cfg(target_arch = "wasm32")]
pub(super) struct NetworkBody(crate::wasm::AssertSend<std::pin::Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>>>>>);

#[cfg(target_arch = "wasm32")]
impl From<reqwest::Response> for NetworkBody {
    fn from(response: reqwest::Response) -> Self {
        Self(crate::wasm::AssertSend(Box::pin(response.bytes_stream())))
    }
}

#[cfg(target_arch = "wasm32")]
impl NetworkBody {
    pub(super) fn chunk(&mut self) -> impl Future<Output = reqwest::Result<Option<Bytes>>> + Send + '_ {
        crate::wasm::assert_send(async move { self.0.0.next().await.transpose() })
    }
}

impl StreamedResponse {
    pub(super) fn attach_span(&mut self, span: tracing::Span) {
        if let Body::Network(_, _, slot) = &mut self.body {
            *slot = span;
        }
    }

    /// The response's status, which compares with numbers, as in `response.status() == 404`.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Whether the status is `2xx`.
    pub fn successful(&self) -> bool {
        self.status.is_success()
    }

    /// Whether the status is `3xx`.
    ///
    /// The client follows redirects, so a response rarely has a `3xx` status.
    pub fn redirect(&self) -> bool {
        self.status.is_redirection()
    }

    /// Whether the status is `4xx` or `5xx`.
    pub fn failed(&self) -> bool {
        self.client_error() || self.server_error()
    }

    /// Whether the status is `4xx`.
    pub fn client_error(&self) -> bool {
        self.status.is_client_error()
    }

    /// Whether the status is `5xx`.
    pub fn server_error(&self) -> bool {
        self.status.is_server_error()
    }

    /// A header's value, if the response has the header and its value is text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// Every header of the response.
    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    /// The URL that responded, after any redirects.
    pub fn url(&self) -> &str {
        self.url.as_str()
    }

    /// The body as a stream of byte chunks, in the order they arrive.
    ///
    /// A faked body arrives one line per chunk. The stream ends when the body ends, or after an
    /// error, such as an [`Error::Connection`] when no more of the body arrives in time.
    pub fn chunks(self) -> impl Stream<Item = Result<Bytes, Error>> + Send + Unpin + 'static {
        match self.body {
            Body::Read(body) => stream::iter(lines(&body).into_iter().map(Ok)).boxed(),
            Body::Network(response, idle, span) => {
                let redact_url = self.redact_url;
                stream::try_unfold(
                    (response, span, self.url),
                    move |(mut response, span, url)| async move {
                        let chunk = next_chunk(&mut response, idle, &span, &url, redact_url).await?;
                        Ok(chunk.map(|chunk| (chunk, (response, span, url))))
                    },
                )
                .boxed()
            }
        }
    }

    /// The body as a stream of
    /// [server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html), each
    /// one yielded once it's complete.
    ///
    /// The stream skips comments, and it skips an event that the body ends before finishing.
    ///
    /// ```no_run
    /// use laravel::http::client;
    /// use laravel::stream::StreamExt;
    /// use serde_json::{Value, json};
    ///
    /// # async fn example(api_key: &str) -> laravel::Result<()> {
    /// let mut events = client::post("https://api.openai.com/v1/chat/completions")
    ///     .token(api_key)
    ///     .json(json!({ "model": "gpt", "stream": true, "messages": [] }))
    ///     .ensure_successful()
    ///     .stream()
    ///     .await?
    ///     .events();
    ///
    /// while let Some(event) = events.next().await {
    ///     let event = event?;
    ///
    ///     if event.data() == "[DONE]" {
    ///         break;
    ///     }
    ///
    ///     let delta: Value = event.json()?;
    ///     print!("{}", delta["choices"][0]["delta"]["content"].as_str().unwrap_or_default());
    /// }
    /// # Ok(()) }
    /// ```
    pub fn events(self) -> impl Stream<Item = Result<ServerSentEvent, Error>> + Send + Unpin + 'static {
        self.chunks()
            .scan(EventParser::default(), |parser, chunk| {
                let events: Vec<_> = match chunk {
                    Ok(chunk) => parser.feed(&chunk).into_iter().map(Ok).collect(),
                    Err(error) => vec![Err(error)],
                };
                future::ready(Some(stream::iter(events)))
            })
            .flatten()
            .boxed()
    }

    /// Read the rest of the body into an ordinary [`Response`].
    ///
    /// # Errors
    ///
    /// Fails when the connection breaks before the body ends, or when no more of the body arrives
    /// in time.
    pub async fn into_response(self) -> Result<Response, Error> {
        let body = match self.body {
            Body::Read(body) => body,
            Body::Network(mut response, idle, span) => {
                let mut body = BytesMut::new();
                while let Some(chunk) = next_chunk(&mut response, idle, &span, &self.url, self.redact_url).await? {
                    body.extend_from_slice(&chunk);
                }
                body.freeze()
            }
        };

        Ok(Response::new(
            self.status,
            self.headers,
            body,
            self.url,
            self.redact_url,
        ))
    }

    /// The response as far as it's been read: without its body while that's still on the network.
    pub(super) fn so_far(&self) -> Response {
        let body = match &self.body {
            Body::Read(body) => body.clone(),
            Body::Network(..) => Bytes::new(),
        };

        Response::new(
            self.status,
            self.headers.clone(),
            body,
            self.url.clone(),
            self.redact_url,
        )
    }
}

impl From<Response> for StreamedResponse {
    fn from(response: Response) -> Self {
        Self {
            status: response.status,
            headers: response.headers,
            url: response.url,
            redact_url: response.redact_url,
            body: Body::Read(response.body),
        }
    }
}

impl fmt::Debug for StreamedResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamedResponse")
            .field("status", &self.status)
            .field("url", &display_url(&self.url, self.redact_url))
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

pub(super) async fn within<T>(
    limit: Duration,
    url: &Url,
    redact_url: bool,
    operation: impl Future<Output = reqwest::Result<T>>,
) -> Result<T, Error> {
    // A Worker has no Tokio timer (its clock panics), so requests have no time limit of their own there.
    let outcome = if limit.is_zero() || cfg!(target_arch = "wasm32") {
        operation.await
    } else {
        tokio::time::timeout(limit, operation)
            .await
            .map_err(|_| Error::Connection(ConnectionError::timed_out(url, redact_url)))?
    };

    outcome.map_err(|error| Error::Connection(ConnectionError::new(url, redact_url, error)))
}

/// Read the next chunk of a network body, waiting up to `idle` for it, in the request's span, which
/// records a failure.
async fn next_chunk(
    response: &mut NetworkBody,
    idle: Duration,
    span: &tracing::Span,
    url: &Url,
    redact_url: bool,
) -> Result<Option<Bytes>, Error> {
    let chunk = within(idle, url, redact_url, response.chunk())
        .instrument(span.clone())
        .await;
    if let Err(error) = &chunk {
        crate::foundation::telemetry::fail(span, error);
    }

    chunk
}

fn lines(body: &Bytes) -> Vec<Bytes> {
    body.split_inclusive(|&byte| byte == b'\n')
        .map(|line| body.slice_ref(line))
        .collect()
}

/// One server-sent event, with its data, and with its name and ID when the server sent them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSentEvent {
    name: Option<String>,
    data: String,
    id: Option<String>,
}

impl ServerSentEvent {
    /// The event's name, from its `event:` field.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The event's data, from its `data:` fields, joined with line breaks.
    pub fn data(&self) -> &str {
        &self.data
    }

    /// The last event ID that the server sent, from an `id:` field.
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The event's data decoded as JSON.
    ///
    /// # Errors
    ///
    /// Fails when the data isn't JSON of this type.
    pub fn json<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_str(&self.data)
    }
}

#[derive(Default)]
struct EventParser {
    line: Vec<u8>,
    after_carriage_return: bool,
    name: Option<String>,
    data: String,
    id: Option<String>,
}

impl EventParser {
    fn feed(&mut self, chunk: &[u8]) -> Vec<ServerSentEvent> {
        let mut events = Vec::new();
        for &byte in chunk {
            match byte {
                b'\n' if self.after_carriage_return => self.after_carriage_return = false,
                b'\n' | b'\r' => {
                    self.after_carriage_return = byte == b'\r';
                    let line = std::mem::take(&mut self.line);
                    events.extend(self.process(&line));
                }
                _ => {
                    self.after_carriage_return = false;
                    self.line.push(byte);
                }
            }
        }

        events
    }

    fn process(&mut self, line: &[u8]) -> Option<ServerSentEvent> {
        if line.is_empty() {
            return self.dispatch();
        }

        let line = String::from_utf8_lossy(line);
        let (field, value) = match line.split_once(':') {
            Some(("", _)) => return None,
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            None => (&*line, ""),
        };
        match field {
            "event" => self.name = Some(value.to_owned()),
            "data" => {
                self.data.push_str(value);
                self.data.push('\n');
            }
            "id" if !value.contains('\0') => self.id = Some(value.to_owned()),
            _ => {}
        }

        None
    }

    fn dispatch(&mut self) -> Option<ServerSentEvent> {
        let name = self.name.take();
        if self.data.is_empty() {
            return None;
        }

        let mut data = std::mem::take(&mut self.data);
        data.pop();
        Some(ServerSentEvent {
            name,
            data,
            id: self.id.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(chunks: &[&str]) -> Vec<ServerSentEvent> {
        let mut parser = EventParser::default();
        chunks.iter().flat_map(|chunk| parser.feed(chunk.as_bytes())).collect()
    }

    fn event(name: Option<&str>, data: &str, id: Option<&str>) -> ServerSentEvent {
        ServerSentEvent {
            name: name.map(str::to_owned),
            data: data.to_owned(),
            id: id.map(str::to_owned),
        }
    }

    #[test]
    fn events_are_parsed_across_chunk_boundaries() {
        let events = parse(&["data: {\"a\"", ":1}\n", "\ndata: [DONE]\n\n"]);

        assert_eq!(events, [event(None, "{\"a\":1}", None), event(None, "[DONE]", None)]);
    }

    #[test]
    fn fields_comments_and_line_endings_follow_the_specification() {
        let events = parse(&[
            ": a comment\r\n",
            "event: added\r",
            "\nid: 7\r\ndata: first\r\ndata:second\r\n\r\n",
            "data\n\n",
            "event: ignored\n\n",
            "data: unfinished",
        ]);

        assert_eq!(
            events,
            [
                event(Some("added"), "first\nsecond", Some("7")),
                event(None, "", Some("7")),
            ]
        );
    }
}

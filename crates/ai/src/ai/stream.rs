//! Typed streaming events, `ai::Stream<T>`, HTTP SSE / Vercel / AG-UI protocol adapters, and
//! channel broadcasting.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::future::BoxFuture;
use futures_util::stream::{BoxStream, Stream as FuturesStream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::agent::Response;
use super::message::{Citation, FinishReason, Usage};
use super::step::Step;
use super::tool::{PendingApproval, ToolCall, ToolResult};
use crate::http::sse::{Event as SseEvent, EventStream};
use crate::http::{IntoResponse, Response as HttpResponse};
use crate::{Error, Result};

/// A typed event emitted by [`Stream<T>`].
///
/// Exhaustive by design so `match` covers every event variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event<T = String> {
    /// The stream began for an invocation.
    StreamStart {
        /// Unique invocation ID.
        invocation_id: String,
        /// Conversation ID when the run used [`Agent::for_user`](super::Agent::for_user).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation_id: Option<String>,
        /// Provider name.
        provider: String,
        /// Model ID.
        model: String,
    },
    /// A generation step started.
    StepStart {
        /// Zero-based step index.
        step: usize,
        /// Provider name.
        provider: String,
        /// Model ID.
        model: String,
    },
    /// A text block started.
    TextStart {
        /// Block ID.
        id: String,
    },
    /// Incremental text delta.
    TextDelta {
        /// Block ID.
        id: String,
        /// Text fragment.
        delta: String,
    },
    /// A text block ended.
    TextEnd {
        /// Block ID.
        id: String,
    },
    /// A reasoning block started.
    ReasoningStart {
        /// Block ID.
        id: String,
    },
    /// Incremental reasoning delta.
    ReasoningDelta {
        /// Block ID.
        id: String,
        /// Reasoning fragment.
        delta: String,
    },
    /// A reasoning block ended.
    ReasoningEnd {
        /// Block ID.
        id: String,
    },
    /// Tool call JSON input started streaming.
    ToolInputStart {
        /// Tool call ID.
        id: String,
        /// Tool name.
        tool_name: String,
    },
    /// Incremental tool input JSON fragment.
    ToolInputDelta {
        /// Tool call ID.
        id: String,
        /// JSON delta.
        delta: String,
    },
    /// A tool call's input stream ended before completing (e.g. cut off by token limit).
    ToolInputError {
        /// Tool call ID.
        id: String,
        /// Tool name.
        tool_name: String,
        /// Partial input accumulated before failure.
        input: String,
        /// Error explanation.
        error: String,
    },
    /// A complete tool call requested by the model.
    ToolCall(ToolCall),
    /// A tool result (either a `preliminary` progress update or the final result).
    ToolResult {
        /// The tool result.
        result: ToolResult,
        /// True when emitted while a long-running tool is still producing output.
        #[serde(default)]
        preliminary: bool,
    },
    /// The run paused because one or more tool calls require human approval.
    ToolApprovalRequest {
        /// Pending approvals awaiting a human decision.
        pending_approvals: Vec<PendingApproval>,
    },
    /// A provider-native tool event.
    ProviderTool {
        /// Provider name.
        provider: String,
        /// Item ID.
        item_id: String,
        /// Event kind.
        kind: String,
        /// Raw event payload.
        data: Value,
    },
    /// A citation reported by the provider.
    Citation(Citation),
    /// A generation step completed.
    StepFinish(Step),
    /// Stream finished with the complete typed [`Response<T>`].
    Finished(Response<T>),
}

impl<T> Event<T> {
    /// Laravel SSE / broadcast event name for this event.
    #[must_use]
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::StreamStart { .. } => "stream_start",
            Self::StepStart { .. } => "step_start",
            Self::TextStart { .. } => "text_start",
            Self::TextDelta { .. } => "text_delta",
            Self::TextEnd { .. } => "text_end",
            Self::ReasoningStart { .. } => "reasoning_start",
            Self::ReasoningDelta { .. } => "reasoning_delta",
            Self::ReasoningEnd { .. } => "reasoning_end",
            Self::ToolInputStart { .. } => "tool_input_start",
            Self::ToolInputDelta { .. } => "tool_input_delta",
            Self::ToolInputError { .. } => "tool_input_error",
            Self::ToolCall(_) => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::ToolApprovalRequest { .. } => "tool_approval_request",
            Self::ProviderTool { .. } => "provider_tool",
            Self::Citation(_) => "citation",
            Self::StepFinish(_) => "step_finish",
            Self::Finished(_) => "stream_end",
        }
    }
}

type OnFinishHook<T> = Box<dyn FnOnce(Response<T>) -> BoxFuture<'static, Result<()>> + Send>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Protocol {
    #[default]
    Laravel,
    Vercel,
    AgUi,
}

/// A live stream of [`Event<T>`]s produced by [`PendingPrompt::stream`](super::PendingPrompt::stream).
///
/// Implements [`futures_util::Stream`] for reading events in Rust and [`IntoResponse`] for
/// returning directly from a route handler as server-sent events. Dropping the stream cancels the
/// underlying provider request and stops further tool calls.
pub struct Stream<T = String> {
    inner: BoxStream<'static, Result<Event<T>>>,
    on_finish: Option<OnFinishHook<T>>,
    on_abort: Option<Box<dyn FnOnce() + Send>>,
    protocol: Protocol,
    thread_id: Option<String>,
    run_id: Option<String>,
    finished: bool,
}

impl<T> fmt::Debug for Stream<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Stream")
            .field("protocol", &self.protocol)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl<T> Drop for Stream<T> {
    fn drop(&mut self) {
        if !self.finished
            && let Some(on_abort) = self.on_abort.take()
        {
            on_abort();
        }
    }
}

impl<T: Send + 'static> Stream<T> {
    pub(crate) fn new(inner: BoxStream<'static, Result<Event<T>>>) -> Self {
        Self {
            inner,
            on_finish: None,
            on_abort: None,
            protocol: Protocol::Laravel,
            thread_id: None,
            run_id: None,
            finished: false,
        }
    }

    /// Run an async callback once the stream completes with the final [`Response<T>`].
    ///
    /// Doesn't run if the client disconnects and drops the stream early.
    #[must_use]
    pub fn on_finish<F, Fut>(mut self, callback: F) -> Self
    where
        F: FnOnce(Response<T>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.on_finish = Some(Box::new(move |response| Box::pin(callback(response))));
        self
    }

    /// Run an async callback with the error if the stream fails, such as when the provider is overloaded
    /// partway through a response.
    ///
    /// The callback runs before the stream yields the error. Laravel reports an error the callback
    /// returns, and the stream still fails with its own error.
    #[must_use]
    pub fn on_error<F, Fut>(mut self, callback: F) -> Self
    where
        F: FnOnce(Error) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let mut callback = Some(callback);
        let inner = std::mem::replace(&mut self.inner, futures_util::stream::empty().boxed());

        self.inner = inner
            .then(move |event| {
                let handling = match &event {
                    Err(error) => callback.take().map(|callback| callback(error.clone())),
                    Ok(_) => None,
                };

                async move {
                    if let Some(handling) = handling
                        && let Err(error) = handling.await
                    {
                        crate::error::report_from_framework(error);
                    }

                    event
                }
            })
            .boxed();
        self
    }

    /// Run a callback if the stream is dropped before it finishes or fails.
    #[must_use]
    pub fn on_abort<F>(mut self, callback: F) -> Self
    where
        F: FnOnce() + Send + 'static,
    {
        self.on_abort = Some(Box::new(callback));
        self
    }

    /// Format the HTTP response using the Vercel AI SDK UI message stream protocol (`v1`), for
    /// frontends using `useChat`.
    #[must_use]
    pub fn vercel(mut self) -> Self {
        self.protocol = Protocol::Vercel;
        self
    }

    /// Format the HTTP response using the Agent User Interaction (AG-UI) protocol.
    #[must_use]
    pub fn ag_ui(mut self) -> Self {
        self.protocol = Protocol::AgUi;
        self
    }

    /// Set the `threadId` an [`ag_ui`](Self::ag_ui) response reports, usually the one the client sent.
    ///
    /// Defaults to the conversation ID, or a random ID when the run has no stored conversation.
    #[must_use]
    pub fn thread_id(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = Some(thread_id.into());
        self
    }

    /// Set the `runId` an [`ag_ui`](Self::ag_ui) response reports, usually the one the client sent.
    ///
    /// Defaults to the invocation ID.
    #[must_use]
    pub fn run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    /// Consume the stream, returning the final [`Response<T>`] and running any `on_finish` hook.
    ///
    /// # Errors
    ///
    /// Returns any error emitted by the stream or the `on_finish` callback.
    pub async fn finish(mut self) -> Result<Response<T>>
    where
        T: Clone,
    {
        let mut final_response = None;
        while let Some(event) = self.next().await {
            if let Event::Finished(response) = event? {
                final_response = Some(response);
            }
        }
        let response = final_response.ok_or_else(|| Error::msg("AI stream ended without a finished event"))?;
        if let Some(hook) = self.on_finish.take() {
            hook(response.clone()).await?;
        }
        Ok(response)
    }

    /// Consume the stream while broadcasting each event to `channel`.
    ///
    /// # Errors
    ///
    /// Fails when generation fails or broadcasting fails.
    pub async fn broadcast(self, channel: crate::broadcast::Channel) -> Result<Response<T>>
    where
        T: Serialize + Clone,
    {
        self.broadcast_except(channel, &[]).await
    }

    /// Consume the stream while broadcasting each event except those whose names appear in `except`.
    ///
    /// # Errors
    ///
    /// Fails when generation fails or broadcasting fails.
    pub async fn broadcast_except(mut self, channel: crate::broadcast::Channel, except: &[&str]) -> Result<Response<T>>
    where
        T: Serialize + Clone,
    {
        let mut final_response = None;
        while let Some(event) = self.next().await {
            let event = event?;
            let name = event.event_name();
            if !except.contains(&name) {
                let payload = serde_json::to_value(&event)?;
                pending_broadcast_channel(&channel).send_now(name, payload).await?;
            }
            if let Event::Finished(response) = event {
                final_response = Some(response);
            }
        }
        let response = final_response.ok_or_else(|| Error::msg("AI stream ended without a finished event"))?;
        if let Some(hook) = self.on_finish.take() {
            hook(response.clone()).await?;
        }
        Ok(response)
    }
}

fn pending_broadcast_channel(channel: &crate::broadcast::Channel) -> crate::broadcast::PendingChannel {
    match channel.kind() {
        crate::broadcast::ChannelKind::Public => crate::broadcast::public(channel.name()),
        crate::broadcast::ChannelKind::Private => crate::broadcast::private(channel.name()),
        crate::broadcast::ChannelKind::Presence => crate::broadcast::presence(channel.name()),
    }
}

impl<T: Send + 'static> FuturesStream for Stream<T> {
    type Item = Result<Event<T>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(Event::Finished(resp)))) => {
                self.finished = true;
                Poll::Ready(Some(Ok(Event::Finished(resp))))
            }
            ended @ Poll::Ready(None | Some(Err(_))) => {
                self.finished = true;
                ended
            }
            other => other,
        }
    }
}

impl<T> IntoResponse for Stream<T>
where
    T: Serialize + Clone + Send + 'static,
{
    fn into_response(self) -> HttpResponse {
        let protocol = self.protocol;
        match protocol {
            Protocol::Laravel => into_laravel_sse(self).into_response(),
            Protocol::Vercel => into_vercel_sse(self).into_response(),
            Protocol::AgUi => into_ag_ui_sse(self).into_response(),
        }
    }
}

fn into_laravel_sse<T: Serialize + Clone + Send + 'static>(mut stream: Stream<T>) -> EventStream {
    let on_finish = stream.on_finish.take();
    EventStream::channel(async move |sse| {
        let mut final_response = None;
        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => {
                    let name = event.event_name();
                    let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_owned());
                    if let Event::Finished(ref resp) = event {
                        final_response = Some(resp.clone());
                    }
                    sse.send(SseEvent::new(name, data)).await?;
                }
                Err(error) => {
                    let payload = json!({ "type": "error", "message": "An error occurred." });
                    let _ = sse.send(SseEvent::new("error", payload.to_string())).await;
                    return Err(error);
                }
            }
        }
        if let (Some(hook), Some(response)) = (on_finish, final_response) {
            hook(response).await?;
        }
        Ok(())
    })
    .without_end_event()
}

fn into_vercel_sse<T: Serialize + Clone + Send + 'static>(mut stream: Stream<T>) -> EventStream {
    let on_finish = stream.on_finish.take();
    EventStream::channel(async move |sse| {
        let mut started = false;
        let mut final_response = None;
        let mut usage = Usage::default();
        let mut reason = FinishReason::Stop;

        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => match event {
                    Event::StreamStart { invocation_id, .. } => {
                        if !started {
                            started = true;
                            sse.send(vercel_part(&json!({ "type": "start", "messageId": invocation_id })))
                                .await?;
                        }
                    }
                    Event::StepStart { step, .. } => {
                        if !started {
                            started = true;
                            sse.send(vercel_part(&json!({ "type": "start" }))).await?;
                        }
                        if step > 0 {
                            sse.send(vercel_part(&json!({ "type": "finish-step" }))).await?;
                        }
                        sse.send(vercel_part(&json!({ "type": "start-step" }))).await?;
                    }
                    Event::TextStart { id } => {
                        sse.send(vercel_part(&json!({ "type": "text-start", "id": id })))
                            .await?;
                    }
                    Event::TextDelta { id, delta } => {
                        sse.send(vercel_part(&json!({ "type": "text-delta", "id": id, "delta": delta })))
                            .await?;
                    }
                    Event::TextEnd { id } => {
                        sse.send(vercel_part(&json!({ "type": "text-end", "id": id }))).await?;
                    }
                    Event::ReasoningStart { id } => {
                        sse.send(vercel_part(&json!({ "type": "reasoning-start", "id": id })))
                            .await?;
                    }
                    Event::ReasoningDelta { id, delta } => {
                        sse.send(vercel_part(
                            &json!({ "type": "reasoning-delta", "id": id, "delta": delta }),
                        ))
                        .await?;
                    }
                    Event::ReasoningEnd { id } => {
                        sse.send(vercel_part(&json!({ "type": "reasoning-end", "id": id })))
                            .await?;
                    }
                    Event::ToolInputStart { id, tool_name } => {
                        sse.send(vercel_part(&json!({
                            "type": "tool-input-start",
                            "toolCallId": id,
                            "toolName": tool_name,
                        })))
                        .await?;
                    }
                    Event::ToolInputDelta { id, delta } => {
                        sse.send(vercel_part(&json!({
                            "type": "tool-input-delta",
                            "toolCallId": id,
                            "inputTextDelta": delta,
                        })))
                        .await?;
                    }
                    Event::ToolInputError {
                        id,
                        tool_name,
                        input,
                        error,
                    } => {
                        sse.send(vercel_part(&json!({
                            "type": "tool-input-error",
                            "toolCallId": id,
                            "toolName": tool_name,
                            "input": input,
                            "errorText": error,
                        })))
                        .await?;
                    }
                    Event::ToolCall(call) => {
                        sse.send(vercel_part(&json!({
                            "type": "tool-input-available",
                            "toolCallId": call.id,
                            "toolName": call.name,
                            "input": call.arguments,
                        })))
                        .await?;
                    }
                    Event::ToolResult { result, preliminary } => {
                        let part = if result.denied {
                            json!({ "type": "tool-output-denied", "toolCallId": result.id })
                        } else if result.failed {
                            json!({
                                "type": "tool-output-error",
                                "toolCallId": result.id,
                                "errorText": result.output.as_text(),
                            })
                        } else if preliminary {
                            json!({
                                "type": "tool-output-available",
                                "toolCallId": result.id,
                                "output": result.output,
                                "preliminary": true,
                            })
                        } else {
                            json!({
                                "type": "tool-output-available",
                                "toolCallId": result.id,
                                "output": result.output,
                            })
                        };
                        sse.send(vercel_part(&part)).await?;
                    }
                    Event::ToolApprovalRequest { pending_approvals } => {
                        for approval in pending_approvals {
                            sse.send(vercel_part(&json!({
                                "type": "tool-approval-request",
                                "toolCallId": approval.id,
                                "approvalId": approval.id,
                                "reason": approval.reason,
                            })))
                            .await?;
                        }
                    }
                    Event::Citation(citation) => {
                        sse.send(vercel_part(&json!({
                            "type": "source-url",
                            "sourceId": citation.url,
                            "url": citation.url,
                            "title": citation.title,
                        })))
                        .await?;
                    }
                    Event::ProviderTool {
                        provider,
                        item_id,
                        kind,
                        data,
                    } => {
                        sse.send(vercel_part(&json!({
                            "type": "custom",
                            "kind": format!("{provider}.{kind}"),
                            "providerMetadata": { provider: { "itemId": item_id, "data": data } },
                        })))
                        .await?;
                    }
                    Event::StepFinish(_) => {}
                    Event::Finished(response) => {
                        usage = response.usage.clone();
                        reason = response.finish_reason;
                        final_response = Some(response);
                    }
                },
                Err(error) => {
                    let _ = sse
                        .send(vercel_part(
                            &json!({ "type": "error", "errorText": "An error occurred." }),
                        ))
                        .await;
                    return Err(error);
                }
            }
        }

        if started {
            sse.send(vercel_part(&json!({ "type": "finish-step" }))).await?;
            sse.send(vercel_part(&json!({
                "type": "finish",
                "finishReason": vercel_finish_reason(reason),
                "messageMetadata": {
                    "usage": {
                        "inputTokens": usage.input_tokens,
                        "outputTokens": usage.output_tokens,
                        "totalTokens": usage.total_tokens(),
                        "reasoningTokens": usage.reasoning_tokens,
                        "cachedInputTokens": usage.cache_read_input_tokens,
                    }
                }
            })))
            .await?;
        }
        sse.send(SseEvent::message("[DONE]")).await?;

        if let (Some(hook), Some(response)) = (on_finish, final_response) {
            hook(response).await?;
        }
        Ok(())
    })
    .without_end_event()
    .with_header("x-vercel-ai-ui-message-stream", "v1")
}

fn vercel_part(value: &Value) -> SseEvent {
    SseEvent::message(value.to_string())
}

fn vercel_finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::ToolCalls => "tool-calls",
        FinishReason::Length => "length",
        FinishReason::ContentFilter => "content-filter",
        FinishReason::Error => "error",
        FinishReason::Continue | FinishReason::Cancelled | FinishReason::Unknown => "other",
    }
}

fn into_ag_ui_sse<T: Serialize + Clone + Send + 'static>(mut stream: Stream<T>) -> EventStream {
    let on_finish = stream.on_finish.take();
    EventStream::channel(async move |sse| {
        let mut started = false;
        let mut finished = false;
        let mut thread_id = String::new();
        let mut run_id = String::new();
        let mut step_num = 0usize;
        let mut streamed_tool_calls: HashSet<String> = HashSet::new();
        let mut final_response = None;

        while let Some(item) = stream.next().await {
            match item {
                Ok(event) => {
                    if finished {
                        continue;
                    }
                    match event {
                        Event::StreamStart {
                            invocation_id,
                            conversation_id,
                            ..
                        } => {
                            if !started {
                                started = true;
                                thread_id = stream
                                    .thread_id
                                    .take()
                                    .or(conversation_id)
                                    .unwrap_or_else(|| ulid::Ulid::generate().to_string().to_ascii_lowercase());
                                run_id = stream.run_id.take().unwrap_or(invocation_id);
                                sse.send(SseEvent::message(
                                    json!({ "type": "RUN_STARTED", "threadId": thread_id, "runId": run_id })
                                        .to_string(),
                                ))
                                .await?;
                            }
                        }
                        Event::StepStart { .. } => {
                            if step_num > 0 {
                                sse.send(SseEvent::message(
                                    json!({ "type": "STEP_FINISHED", "stepName": step_num.to_string() }).to_string(),
                                ))
                                .await?;
                            }
                            step_num += 1;
                            sse.send(SseEvent::message(
                                json!({ "type": "STEP_STARTED", "stepName": step_num.to_string() }).to_string(),
                            ))
                            .await?;
                        }
                        Event::TextStart { id } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "TEXT_MESSAGE_START", "messageId": id, "role": "assistant" })
                                    .to_string(),
                            ))
                            .await?;
                        }
                        Event::TextDelta { id, delta } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "TEXT_MESSAGE_CONTENT", "messageId": id, "delta": delta }).to_string(),
                            ))
                            .await?;
                        }
                        Event::TextEnd { id } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "TEXT_MESSAGE_END", "messageId": id }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ReasoningStart { id } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "REASONING_START", "messageId": id }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ReasoningDelta { id, delta } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "REASONING_MESSAGE_CONTENT", "messageId": id, "delta": delta })
                                    .to_string(),
                            ))
                            .await?;
                        }
                        Event::ReasoningEnd { id } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "REASONING_END", "messageId": id }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ToolInputStart { id, tool_name } => {
                            streamed_tool_calls.insert(id.clone());
                            sse.send(SseEvent::message(
                                json!({ "type": "TOOL_CALL_START", "toolCallId": id, "toolCallName": tool_name })
                                    .to_string(),
                            ))
                            .await?;
                        }
                        Event::ToolInputDelta { id, delta } => {
                            sse.send(SseEvent::message(
                                json!({ "type": "TOOL_CALL_ARGS", "toolCallId": id, "delta": delta }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ToolInputError { id, error, .. } => {
                            if streamed_tool_calls.remove(&id) {
                                sse.send(SseEvent::message(
                                    json!({ "type": "TOOL_CALL_END", "toolCallId": id }).to_string(),
                                ))
                                .await?;
                            }
                            sse.send(SseEvent::message(
                                json!({
                                    "type": "TOOL_CALL_RESULT",
                                    "toolCallId": id,
                                    "role": "tool",
                                    "content": error,
                                })
                                .to_string(),
                            ))
                            .await?;
                        }
                        Event::ToolCall(call) => {
                            if !streamed_tool_calls.remove(&call.id) {
                                sse.send(SseEvent::message(
                                    json!({
                                        "type": "TOOL_CALL_START",
                                        "toolCallId": call.id,
                                        "toolCallName": call.name,
                                    })
                                    .to_string(),
                                ))
                                .await?;
                                sse.send(SseEvent::message(
                                    json!({
                                        "type": "TOOL_CALL_ARGS",
                                        "toolCallId": call.id,
                                        "delta": call.arguments.to_string(),
                                    })
                                    .to_string(),
                                ))
                                .await?;
                            }
                            sse.send(SseEvent::message(
                                json!({ "type": "TOOL_CALL_END", "toolCallId": call.id }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ToolResult { result, preliminary } => {
                            let part = if preliminary {
                                json!({
                                    "type": "ACTIVITY_SNAPSHOT",
                                    "messageId": result.id,
                                    "activityType": "TOOL_OUTPUT",
                                    "content": { "toolName": result.name, "output": result.output },
                                })
                            } else {
                                json!({
                                    "type": "TOOL_CALL_RESULT",
                                    "toolCallId": result.id,
                                    "role": "tool",
                                    "content": result.output.as_text(),
                                })
                            };
                            sse.send(SseEvent::message(part.to_string())).await?;
                        }
                        Event::ToolApprovalRequest { pending_approvals } => {
                            if step_num > 0 {
                                sse.send(SseEvent::message(
                                    json!({ "type": "STEP_FINISHED", "stepName": step_num.to_string() }).to_string(),
                                ))
                                .await?;
                            }
                            sse.send(SseEvent::message(
                                json!({
                                    "type": "RUN_FINISHED",
                                    "threadId": thread_id,
                                    "runId": run_id,
                                    "outcome": { "type": "interrupt", "interrupts": pending_approvals },
                                })
                                .to_string(),
                            ))
                            .await?;
                            finished = true;
                        }
                        Event::Citation(citation) => {
                            sse.send(SseEvent::message(
                                json!({ "type": "CUSTOM", "name": "citation", "value": citation }).to_string(),
                            ))
                            .await?;
                        }
                        Event::ProviderTool {
                            provider,
                            item_id,
                            kind,
                            data,
                        } => {
                            sse.send(SseEvent::message(
                                json!({
                                    "type": "CUSTOM",
                                    "name": "provider-tool",
                                    "value": { "provider": provider, "itemId": item_id, "type": kind, "data": data },
                                })
                                .to_string(),
                            ))
                            .await?;
                        }
                        Event::StepFinish(_) => {}
                        Event::Finished(response) => final_response = Some(response),
                    }
                }
                Err(error) => {
                    let _ = sse
                        .send(SseEvent::message(
                            json!({ "type": "RUN_ERROR", "message": "An error occurred." }).to_string(),
                        ))
                        .await;
                    return Err(error);
                }
            }
        }

        if started && !finished {
            if step_num > 0 {
                sse.send(SseEvent::message(
                    json!({ "type": "STEP_FINISHED", "stepName": step_num.to_string() }).to_string(),
                ))
                .await?;
            }
            let mut run_finished = serde_json::Map::new();
            run_finished.insert("type".into(), json!("RUN_FINISHED"));
            run_finished.insert("threadId".into(), json!(thread_id));
            run_finished.insert("runId".into(), json!(run_id));
            if let Some(response) = &final_response {
                let mut usage_entry = serde_json::Map::new();
                if !response.provider.is_empty() {
                    usage_entry.insert("provider".into(), json!(response.provider));
                }
                if !response.model.is_empty() {
                    usage_entry.insert("model".into(), json!(response.model));
                }
                usage_entry.insert("inputTokens".into(), json!(response.usage.input_tokens));
                usage_entry.insert("outputTokens".into(), json!(response.usage.output_tokens));
                usage_entry.insert("totalTokens".into(), json!(response.usage.total_tokens()));
                if let Some(reasoning) = response.usage.reasoning_tokens {
                    usage_entry.insert("reasoningTokens".into(), json!(reasoning));
                }
                if let Some(cached) = response.usage.cache_read_input_tokens {
                    usage_entry.insert("cachedInputTokens".into(), json!(cached));
                }
                run_finished.insert("usage".into(), Value::Array(vec![Value::Object(usage_entry)]));
                run_finished.insert(
                    "metadata".into(),
                    json!({ "finishReason": ag_ui_finish_reason(response.finish_reason) }),
                );
            }
            sse.send(SseEvent::message(Value::Object(run_finished).to_string()))
                .await?;
        }

        if let (Some(hook), Some(response)) = (on_finish, final_response) {
            hook(response).await?;
        }
        Ok(())
    })
    .without_end_event()
}

fn ag_ui_finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::Length => "length",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Continue => "continue",
        FinishReason::Cancelled => "cancelled",
        FinishReason::Error => "error",
        FinishReason::Unknown => "unknown",
    }
}

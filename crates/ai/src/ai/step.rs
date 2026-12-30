//! Per-step request/response types, `PendingStep`, `StepMiddleware`, and `Stop` conditions.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::message::{Citation, FinishReason, Message, ReasoningEffort, ReplayBlock, Usage};
use super::tool::{ToolCall, ToolChoice, ToolDefinition, ToolResult};
use crate::Result;
use crate::time::ExactDuration;

/// Expected response format requested from a provider on a step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseFormat {
    /// Free-form text output.
    #[default]
    Text,
    /// Structured JSON conforming to `schema`.
    JsonSchema {
        /// Schema name (used by OpenAI and Anthropic).
        name: String,
        /// Optional description.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// JSON Schema object.
        schema: Value,
        /// Request strict schema enforcement where supported.
        #[serde(default = "default_true")]
        strict: bool,
    },
}

fn default_true() -> bool {
    true
}

/// Provider-specific options passed through to the active provider driver.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderOptions {
    /// Provider-keyed option maps, such as `{"anthropic": {"thinking_budget": 4096}}`.
    pub entries: BTreeMap<String, Map<String, Value>>,
}

impl ProviderOptions {
    /// Create an empty options container.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert one key/value pair under `provider`.
    #[must_use]
    pub fn set(mut self, provider: impl Into<String>, key: impl Into<String>, value: Value) -> Self {
        self.entries
            .entry(provider.into())
            .or_default()
            .insert(key.into(), value);
        self
    }

    /// Read the options map for `provider`, if any.
    #[must_use]
    pub fn for_provider(&self, provider: &str) -> Option<&Map<String, Value>> {
        self.entries.get(provider)
    }

    /// Merge `other` into `self` (`other` wins on conflicting keys).
    pub fn merge(&mut self, other: Self) {
        for (provider, values) in other.entries {
            self.entries.entry(provider).or_default().extend(values);
        }
    }
}

/// Single-step request handed to a [`TextProvider`](super::TextProvider).
#[derive(Debug, Clone)]
pub struct StepRequest {
    /// Provider name (config key).
    pub provider: String,
    /// Resolved model ID.
    pub model: String,
    /// System instructions.
    pub instructions: Option<String>,
    /// Conversation messages for this step.
    pub messages: Vec<Message>,
    /// Active tool definitions in wire order.
    pub tools: Vec<ToolDefinition>,
    /// Tool choice for this step.
    pub tool_choice: Option<ToolChoice>,
    /// Desired output format (text or JSON schema).
    pub response_format: ResponseFormat,
    /// Maximum output tokens.
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Nucleus sampling `top_p`.
    pub top_p: Option<f32>,
    /// Stop sequences.
    pub stop_sequences: Vec<String>,
    /// Unified reasoning effort level.
    pub reasoning: ReasoningEffort,
    /// Cache system instructions where supported (e.g. Anthropic prompt caching).
    pub cache_instructions: bool,
    /// Cache tool definitions where supported.
    pub cache_tool_definitions: bool,
    /// Provider continuation handle from the previous step (e.g. OpenAI `previous_response_id`),
    /// cleared automatically when `prepare_step` or middleware mutates history, model, or instructions.
    pub continuation_token: Option<String>,
    /// Remaining timeout budget for the run.
    pub timeout: Option<Duration>,
    /// Provider-specific options.
    pub provider_options: ProviderOptions,
}

/// Normalized result of one model step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StepResponse {
    /// Concatenated text produced in this step.
    pub text: String,
    /// Concatenated reasoning text produced in this step.
    #[serde(default)]
    pub reasoning: String,
    /// Tool calls requested by the model in this step.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// Unified finish reason.
    pub finish_reason: FinishReason,
    /// Raw provider finish reason string, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_finish_reason: Option<String>,
    /// Token usage for this step.
    pub usage: Usage,
    /// The provider's own `usage` object, including details [`Usage`] has no field for, or `null` if
    /// it reported none.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub raw_usage: Value,
    /// Provider name that answered.
    pub provider: String,
    /// Model ID that answered.
    pub model: String,
    /// Provider response ID, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// Continuation handle for the next step (e.g. OpenAI `previous_response_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_token: Option<String>,
    /// Provider replay blocks (Anthropic content blocks, OpenAI reasoning items).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replay_blocks: Vec<ReplayBlock>,
    /// Citations returned in this step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
}

impl StepResponse {
    /// Construct a plain-text [`StepResponse`] with [`FinishReason::Stop`].
    #[must_use]
    pub fn text(text: impl Into<String>, provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            finish_reason: FinishReason::Stop,
            raw_finish_reason: None,
            usage: Usage::default(),
            raw_usage: Value::Null,
            provider: provider.into(),
            model: model.into(),
            response_id: None,
            continuation_token: None,
            citations: Vec::new(),
            replay_blocks: Vec::new(),
        }
    }

    /// Drop the tool calls of a reply that hit the output token limit, since their arguments may be incomplete.
    pub(crate) fn drop_cut_off_tool_calls(&mut self) {
        if self.finish_reason != FinishReason::Length || self.tool_calls.is_empty() {
            return;
        }
        self.tool_calls.clear();

        // Both can carry the dropped calls into the next request, where providers reject calls without results...
        self.replay_blocks.clear();
        self.continuation_token = None;
    }
}

/// A single streamed chunk emitted by a [`TextProvider`](super::TextProvider) during a step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[expect(
    clippy::large_enum_variant,
    reason = "a step finishes once, and boxing its response would complicate every custom provider"
)]
pub enum StepEvent {
    /// A text block started.
    TextStart {
        /// Provider block or message ID.
        id: String,
    },
    /// Incremental text fragment.
    TextDelta {
        /// Provider block or message ID.
        id: String,
        /// Text delta.
        delta: String,
    },
    /// A text block ended.
    TextEnd {
        /// Provider block or message ID.
        id: String,
    },
    /// A reasoning block started.
    ReasoningStart {
        /// Reasoning block ID.
        id: String,
    },
    /// Incremental reasoning fragment.
    ReasoningDelta {
        /// Reasoning block ID.
        id: String,
        /// Reasoning delta.
        delta: String,
    },
    /// A reasoning block ended.
    ReasoningEnd {
        /// Reasoning block ID.
        id: String,
    },
    /// A tool call's input started streaming.
    ToolInputStart {
        /// Tool call ID.
        id: String,
        /// Tool name.
        tool_name: String,
    },
    /// Incremental JSON fragment for a tool call's input.
    ToolInputDelta {
        /// Tool call ID.
        id: String,
        /// Raw JSON fragment.
        delta: String,
    },
    /// A complete tool call parsed from the provider stream.
    ToolCall(ToolCall),
    /// A citation reported by the provider.
    Citation(Citation),
    /// A provider-native tool event (e.g. web search status/results).
    ProviderTool {
        /// Provider name.
        provider: String,
        /// Provider item ID.
        item_id: String,
        /// Event kind.
        kind: String,
        /// Event payload.
        data: Value,
    },
    /// Cumulative token usage reported by the provider so far during this step.
    ///
    /// Preserved on [`StepFailed`](super::events::StepFailed) if the stream fails before
    /// [`StepEvent::Finish`].
    Usage(Usage),
    /// Terminal summary of the step once the provider finishes streaming.
    Finish(StepResponse),
}

/// Stream of [`StepEvent`]s returned by [`TextProvider::stream_step`](super::TextProvider::stream_step).
pub type StepStream = BoxStream<'static, Result<StepEvent>>;

/// One completed step recorded on a [`Response`](super::Response) and exposed to `prepare_step`,
/// `stop_when`, and [`Middleware`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// Zero-based step index.
    pub number: usize,
    /// Provider name that answered.
    pub provider: String,
    /// Model ID that answered.
    pub model: String,
    /// Text produced in this step.
    pub text: String,
    /// Reasoning produced in this step.
    #[serde(default)]
    pub reasoning: String,
    /// Tool calls requested in this step.
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    /// Tool results produced after this step.
    #[serde(default)]
    pub tool_results: Vec<ToolResult>,
    /// Unified finish reason.
    pub finish_reason: FinishReason,
    /// Raw finish reason from the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_finish_reason: Option<String>,
    /// Token usage for this step.
    pub usage: Usage,
    /// The provider's own `usage` object, including details [`Usage`] has no field for, or `null` if
    /// it reported none.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub raw_usage: Value,
    /// Citations reported in this step.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
    /// Provider replay blocks preserved for history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replay_blocks: Vec<ReplayBlock>,
}

/// A step handed to `prepare_step` and [`Middleware`] right before the provider is called.
///
/// Per-step mutation methods (`with_model`, `with_instructions`, `with_messages`, `only_tools`,
/// `without_tools`, `with_tool_order`, `with_tool_choice`, `with_max_tokens`, `with_temperature`,
/// `with_top_p`, `with_reasoning`, `with_provider_options`) affect this step only. Call
/// [`replace_history`](Self::replace_history) to compact or prune the loop's working history for
/// this step and all later steps.
#[derive(Debug, Clone)]
pub struct PendingStep {
    /// Zero-based step number.
    pub number: usize,
    /// Maximum step budget for the run.
    pub max_steps: usize,
    /// Provider name.
    pub provider: String,
    /// Model ID.
    pub model: String,
    /// Instructions sent on this step.
    pub instructions: Option<String>,
    /// Messages sent on this step.
    pub messages: Vec<Message>,
    /// Initial messages before the loop began.
    pub initial_messages: Vec<Message>,
    /// Messages accumulated by prior steps in this run.
    pub response_messages: Vec<Message>,
    /// Active tool definitions for this step.
    pub tools: Vec<ToolDefinition>,
    /// Tool choice for this step.
    pub tool_choice: Option<ToolChoice>,
    /// Expected response format.
    pub response_format: ResponseFormat,
    /// Max output tokens.
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Sampling `top_p`.
    pub top_p: Option<f32>,
    /// Stop sequences.
    pub stop_sequences: Vec<String>,
    /// Unified reasoning effort.
    pub reasoning: ReasoningEffort,
    /// Prompt cache flag for instructions.
    pub cache_instructions: bool,
    /// Prompt cache flag for tool definitions.
    pub cache_tool_definitions: bool,
    /// Provider-specific options.
    pub provider_options: ProviderOptions,
    /// Completed steps so far in this run.
    pub steps: Vec<Step>,
    /// Accumulated token usage across completed steps.
    pub usage: Usage,
    /// Remaining timeout budget, if any.
    pub remaining_timeout: Option<Duration>,
    /// Unique identifier for the current run.
    pub invocation_id: String,
    pub(crate) history_replaced: Option<Vec<Message>>,
    pub(crate) history_mutated_for_step: bool,
}

impl PendingStep {
    /// Whether this is step `0`.
    #[must_use]
    pub fn is_first(&self) -> bool {
        self.number == 0
    }

    /// Whether this is the last allowed step under `max_steps`.
    #[must_use]
    pub fn is_final(&self) -> bool {
        self.number + 1 >= self.max_steps
    }

    /// The provider name for this step.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The model ID for this step.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The messages that will be sent on this step.
    #[must_use]
    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// The messages that existed before the loop started.
    #[must_use]
    pub fn initial_messages(&self) -> &[Message] {
        &self.initial_messages
    }

    /// The messages appended by completed steps in this run.
    #[must_use]
    pub fn response_messages(&self) -> &[Message] {
        &self.response_messages
    }

    /// The active tool definitions for this step.
    #[must_use]
    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    /// The completed steps so far.
    #[must_use]
    pub fn steps(&self) -> &[Step] {
        &self.steps
    }

    /// Accumulated token usage across completed steps.
    #[must_use]
    pub fn usage(&self) -> &Usage {
        &self.usage
    }

    /// Remaining run timeout budget, if one was configured.
    #[must_use]
    pub fn remaining_timeout(&self) -> Option<ExactDuration> {
        self.remaining_timeout.map(Into::into)
    }

    /// Switch the provider for this step.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// Switch the model for this step.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Override instructions for this step.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<Option<String>>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// Replace the messages sent on this step only; the run's history still grows from the original.
    #[must_use]
    pub fn with_messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self.history_mutated_for_step = true;
        self
    }

    /// Replace the loop's working history for this step and all subsequent steps (e.g. after [`prune_messages`](super::prune_messages)).
    #[must_use]
    pub fn replace_history(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages.clone();
        self.history_replaced = Some(messages);
        self.history_mutated_for_step = true;
        self
    }

    /// Replace the active tool definitions sent on this step.
    #[must_use]
    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    /// Keep only the named tools active for this step.
    #[must_use]
    pub fn only_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let keep: Vec<String> = names.into_iter().map(|s| s.as_ref().to_owned()).collect();
        self.tools.retain(|tool| keep.iter().any(|name| name == tool.name()));
        self
    }

    /// Exclude the named tools from this step.
    #[must_use]
    pub fn without_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let drop: Vec<String> = names.into_iter().map(|s| s.as_ref().to_owned()).collect();
        self.tools.retain(|tool| !drop.iter().any(|name| name == tool.name()));
        self
    }

    /// Remove all tools from this step so the model produces a final reply with no tool calls.
    #[must_use]
    pub fn without_any_tools(mut self) -> Self {
        self.tools.clear();
        self
    }

    /// Order the active tools with `names` first, followed by remaining tools sorted alphabetically,
    /// keeping prompt cache prefixes stable across steps.
    #[must_use]
    pub fn with_tool_order<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let order: Vec<String> = names.into_iter().map(|s| s.as_ref().to_owned()).collect();
        self.tools.sort_by(|a, b| {
            let pos_a = order.iter().position(|name| name == a.name());
            let pos_b = order.iter().position(|name| name == b.name());
            match (pos_a, pos_b) {
                (Some(i), Some(j)) => i.cmp(&j),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.name().cmp(b.name()),
            }
        });
        self
    }

    /// Override [`ToolChoice`] for this step.
    #[must_use]
    pub fn with_tool_choice(mut self, choice: impl Into<Option<ToolChoice>>) -> Self {
        self.tool_choice = choice.into();
        self
    }

    /// Override `max_tokens` for this step.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Override `temperature` for this step.
    #[must_use]
    pub fn with_temperature(mut self, temperature: Option<f32>) -> Self {
        self.temperature = temperature;
        self
    }

    /// Override `top_p` for this step.
    #[must_use]
    pub fn with_top_p(mut self, top_p: Option<f32>) -> Self {
        self.top_p = top_p;
        self
    }

    /// Override [`ReasoningEffort`] for this step.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: ReasoningEffort) -> Self {
        self.reasoning = reasoning;
        self
    }

    /// Merge provider-specific options for this step.
    #[must_use]
    pub fn with_provider_options(mut self, options: ProviderOptions) -> Self {
        self.provider_options.merge(options);
        self
    }

    pub(crate) fn into_request(self, continuation_token: Option<String>) -> StepRequest {
        StepRequest {
            provider: self.provider,
            model: self.model,
            instructions: self.instructions,
            messages: self.messages,
            tools: self.tools,
            tool_choice: self.tool_choice,
            response_format: self.response_format,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            top_p: self.top_p,
            stop_sequences: self.stop_sequences,
            reasoning: self.reasoning,
            cache_instructions: self.cache_instructions,
            cache_tool_definitions: self.cache_tool_definitions,
            continuation_token,
            timeout: self.remaining_timeout,
            provider_options: self.provider_options,
        }
    }
}

type OnCompleteCallback = Box<dyn FnOnce(&StepResponse) + Send>;

/// The outcome of a step passing through [`Middleware`]: either a live stream from the provider,
/// a synthetic/cached [`StepResponse`], or a clean [`stop`](Self::stop).
pub struct StepResult {
    pub(crate) kind: StepResultKind,
    pub(crate) on_complete: Vec<OnCompleteCallback>,
}

pub(crate) enum StepResultKind {
    Stop,
    Response(Box<StepResponse>),
    Stream(StepStream),
}

impl fmt::Debug for StepResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = match &self.kind {
            StepResultKind::Stop => "Stop",
            StepResultKind::Response(_) => "Response",
            StepResultKind::Stream(_) => "Stream",
        };
        formatter.debug_struct("StepResult").field("kind", &state).finish()
    }
}

impl StepResult {
    /// End the generation loop cleanly before calling the provider for this step.
    #[must_use]
    pub fn stop() -> Self {
        Self {
            kind: StepResultKind::Stop,
            on_complete: Vec::new(),
        }
    }

    /// Short-circuit the provider call with a synthetic or cached [`StepResponse`].
    #[must_use]
    pub fn respond(response: StepResponse) -> Self {
        Self {
            kind: StepResultKind::Response(Box::new(response)),
            on_complete: Vec::new(),
        }
    }

    /// Wrap a provider [`StepStream`].
    #[must_use]
    pub fn stream(stream: StepStream) -> Self {
        Self {
            kind: StepResultKind::Stream(stream),
            on_complete: Vec::new(),
        }
    }

    /// Register a callback that runs once this step's [`StepResponse`] is available, whether the
    /// step was awaited or streamed.
    #[must_use]
    pub fn on_complete<F>(mut self, callback: F) -> Self
    where
        F: FnOnce(&StepResponse) + Send + 'static,
    {
        self.on_complete.push(Box::new(callback));
        self
    }

    /// Whether middleware requested stopping the loop.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        matches!(self.kind, StepResultKind::Stop)
    }
}

/// The next step middleware in the chain, or the provider call itself.
pub struct Next {
    inner: Box<dyn FnOnce(PendingStep) -> BoxFuture<'static, Result<StepResult>> + Send>,
}

impl fmt::Debug for Next {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Next").finish_non_exhaustive()
    }
}

impl Next {
    pub(crate) fn new<F>(f: F) -> Self
    where
        F: FnOnce(PendingStep) -> BoxFuture<'static, Result<StepResult>> + Send + 'static,
    {
        Self { inner: Box::new(f) }
    }

    /// Pass `step` to the next middleware or the provider.
    ///
    /// # Errors
    ///
    /// Propagates any error returned by downstream middleware or the provider.
    pub async fn run(self, step: PendingStep) -> Result<StepResult> {
        (self.inner)(step).await
    }
}

/// Middleware wrapping each generation step of an agent or prompt.
///
/// Mirrors [`laravel::queue::Middleware`](crate::queue::Middleware) and
/// [`laravel::http::Middleware`](crate::http::Middleware): mutate [`PendingStep`] before calling
/// [`Next::run`], short-circuit with [`StepResult::stop`] or [`StepResult::respond`], or observe
/// the completed step via [`StepResult::on_complete`].
pub trait Middleware: Send + Sync + 'static {
    /// Wrap one generation step.
    fn handle(&self, step: PendingStep, next: Next) -> impl Future<Output = Result<StepResult>> + Send;
}

trait ErasedMiddleware: Send + Sync {
    fn handle<'a>(&'a self, step: PendingStep, next: Next) -> BoxFuture<'a, Result<StepResult>>;
}

impl<M: Middleware> ErasedMiddleware for M {
    fn handle<'a>(&'a self, step: PendingStep, next: Next) -> BoxFuture<'a, Result<StepResult>> {
        Box::pin(Middleware::handle(self, step, next))
    }
}

/// Type-erased [`Middleware`] stored in an agent's or prompt's middleware list.
#[derive(Clone)]
pub struct BoxedMiddleware(Arc<dyn ErasedMiddleware>);

impl fmt::Debug for BoxedMiddleware {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("BoxedMiddleware").finish_non_exhaustive()
    }
}

impl BoxedMiddleware {
    /// Box a [`Middleware`] implementation.
    pub fn new<M: Middleware>(middleware: M) -> Self {
        Self(Arc::new(middleware))
    }

    pub(crate) async fn handle(&self, step: PendingStep, next: Next) -> Result<StepResult> {
        self.0.handle(step, next).await
    }
}

impl<M: Middleware> From<M> for BoxedMiddleware {
    fn from(middleware: M) -> Self {
        Self::new(middleware)
    }
}

/// Wrap an async closure `async |step: PendingStep, next: Next| -> laravel::Result<StepResult>` as
/// a [`Middleware`].
pub fn middleware_fn<F, Fut>(f: F) -> BoxedMiddleware
where
    F: Fn(PendingStep, Next) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<StepResult>> + Send + 'static,
{
    struct FnMiddleware<F>(F);

    impl<F, Fut> Middleware for FnMiddleware<F>
    where
        F: Fn(PendingStep, Next) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<StepResult>> + Send + 'static,
    {
        fn handle(&self, step: PendingStep, next: Next) -> impl Future<Output = Result<StepResult>> + Send {
            (self.0)(step, next)
        }
    }

    BoxedMiddleware::new(FnMiddleware(f))
}

/// Build a `Vec<BoxedMiddleware>` from one or more [`Middleware`] values.
#[macro_export]
macro_rules! __ai_middleware {
    () => {
        ::std::vec::Vec::new()
    };
    ($($mw:expr),+ $(,)?) => {
        ::std::vec![$($crate::ai::BoxedMiddleware::from($mw)),+]
    };
}

/// Read-only view of completed steps passed to [`Stop::when`].
#[derive(Debug)]
pub struct StopContext<'a> {
    /// All completed steps so far.
    pub steps: &'a [Step],
    /// Accumulated token usage across all completed steps.
    pub usage: &'a Usage,
}

impl<'a> StopContext<'a> {
    /// The most recently completed step, if any.
    #[must_use]
    pub fn last_step(&self) -> Option<&'a Step> {
        self.steps.last()
    }
}

type StopPredicate = Arc<dyn Fn(&StopContext<'_>) -> bool + Send + Sync>;

/// Declarative stop condition evaluated after each step's tool calls finish.
///
/// The loop stops as soon as any configured `Stop` condition triggers.
#[derive(Clone)]
pub struct Stop {
    kind: StopKind,
}

#[derive(Clone)]
enum StopKind {
    AfterSteps(usize),
    OnToolCall(Vec<String>),
    OnTokenBudget(u64),
    Predicate(StopPredicate),
}

impl fmt::Debug for Stop {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            StopKind::AfterSteps(n) => formatter.debug_tuple("Stop::after_steps").field(n).finish(),
            StopKind::OnToolCall(names) => formatter.debug_tuple("Stop::on_tool_call").field(names).finish(),
            StopKind::OnTokenBudget(max) => formatter.debug_tuple("Stop::on_token_budget").field(max).finish(),
            StopKind::Predicate(_) => formatter.debug_tuple("Stop::when").field(&"<fn>").finish(),
        }
    }
}

impl Stop {
    /// Stop once `count` steps have completed.
    #[must_use]
    pub fn after_steps(count: usize) -> Self {
        Self {
            kind: StopKind::AfterSteps(count.max(1)),
        }
    }

    /// Stop when the latest step invoked a tool named `tool_name`.
    #[must_use]
    pub fn on_tool_call(tool_name: impl Into<String>) -> Self {
        Self {
            kind: StopKind::OnToolCall(vec![tool_name.into()]),
        }
    }

    /// Stop when the latest step invoked any of `tool_names`.
    #[must_use]
    pub fn on_any_tool_call<I, S>(tool_names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            kind: StopKind::OnToolCall(tool_names.into_iter().map(Into::into).collect()),
        }
    }

    /// Stop once accumulated total tokens reach or exceed `max_tokens`.
    #[must_use]
    pub fn on_token_budget(max_tokens: u64) -> Self {
        Self {
            kind: StopKind::OnTokenBudget(max_tokens),
        }
    }

    /// Stop when `predicate` returns `true` for the completed steps so far.
    pub fn when<F>(predicate: F) -> Self
    where
        F: Fn(&StopContext<'_>) -> bool + Send + Sync + 'static,
    {
        Self {
            kind: StopKind::Predicate(Arc::new(predicate)),
        }
    }

    /// Evaluate whether this stop condition has been met.
    #[must_use]
    pub fn is_met(&self, ctx: &StopContext<'_>) -> bool {
        match &self.kind {
            StopKind::AfterSteps(n) => ctx.steps.len() >= *n,
            StopKind::OnToolCall(names) => ctx.last_step().is_some_and(|step| {
                step.tool_calls
                    .iter()
                    .any(|call| names.iter().any(|name| name == &call.name))
            }),
            StopKind::OnTokenBudget(max) => ctx.usage.total_tokens() >= *max,
            StopKind::Predicate(pred) => pred(ctx),
        }
    }

    pub(crate) fn is_step_limit(&self) -> bool {
        matches!(self.kind, StopKind::AfterSteps(_))
    }
}

/// One or more [`Stop`] conditions accepted by [`PendingPrompt::stop_when`](super::PendingPrompt::stop_when).
///
/// Accepts a single [`Stop`], a fixed-size array `[Stop; N]`, or a `Vec<Stop>`.
pub trait IntoStops {
    /// Convert into a list of stop conditions.
    fn into_stops(self) -> Vec<Stop>;
}

impl IntoStops for Stop {
    fn into_stops(self) -> Vec<Stop> {
        vec![self]
    }
}

impl IntoStops for Vec<Stop> {
    fn into_stops(self) -> Vec<Stop> {
        self
    }
}

impl<const N: usize> IntoStops for [Stop; N] {
    fn into_stops(self) -> Vec<Stop> {
        self.into_iter().collect()
    }
}

/// One or more step middleware items accepted by [`PendingPrompt::middleware`](super::PendingPrompt::middleware).
///
/// Accepts a single [`Middleware`], a single [`BoxedMiddleware`], a fixed-size array, or a
/// `Vec<BoxedMiddleware>` (such as from `ai::middleware![..]`).
pub trait IntoMiddlewareList {
    /// Convert into boxed middleware entries.
    fn into_middleware_list(self) -> Vec<BoxedMiddleware>;
}

impl<M: Middleware> IntoMiddlewareList for M {
    fn into_middleware_list(self) -> Vec<BoxedMiddleware> {
        vec![BoxedMiddleware::new(self)]
    }
}

impl IntoMiddlewareList for BoxedMiddleware {
    fn into_middleware_list(self) -> Vec<BoxedMiddleware> {
        vec![self]
    }
}

impl<M: Into<BoxedMiddleware>> IntoMiddlewareList for Vec<M> {
    fn into_middleware_list(self) -> Vec<BoxedMiddleware> {
        self.into_iter().map(Into::into).collect()
    }
}

impl<M: Into<BoxedMiddleware>, const N: usize> IntoMiddlewareList for [M; N] {
    fn into_middleware_list(self) -> Vec<BoxedMiddleware> {
        self.into_iter().map(Into::into).collect()
    }
}

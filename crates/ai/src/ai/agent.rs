//! `Agent` trait, `AgentOptions`, `PendingPrompt` builder, `Response<T>`, and live `Steering`.

use std::fmt;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

use super::config::Model;
use super::conversation::{ConversationTarget, ForUser, Participant};
use super::fake::{AgentFake, fake_agent};
use super::loop_runner::{run_prompt, start_stream};
use super::message::{Attachment, Citation, FinishReason, Message, ReasoningEffort, StoppedBy, Usage};
use super::provider::{IntoProvider, ProviderTarget};
use super::schema::Schema;
use super::step::{BoxedMiddleware, IntoMiddlewareList, IntoStops, PendingStep, ProviderOptions, Step, Stop};
use super::stream::Stream;
use super::tool::{
    Decisions, FailedToolCall, IntoTool, PendingApproval, Tool, ToolCall, ToolChoice, ToolResult, Tools,
};
use crate::Result;
use crate::clock::exact_duration;

/// Default agent options generated from `#[agent(..)]` or returned by [`Agent::options`].
#[derive(Debug, Clone, Default)]
pub struct AgentOptions {
    /// Configured provider name or runtime provider override.
    pub provider: Option<ProviderTarget>,
    /// Fallback providers tried in order if the primary provider fails with a retryable error.
    pub fallbacks: Vec<ProviderTarget>,
    /// Model name or tier override.
    pub model: Option<Model>,
    /// Maximum generation steps.
    pub max_steps: Option<usize>,
    /// Maximum output tokens per step.
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    pub temperature: Option<f32>,
    /// Nucleus sampling `top_p`.
    pub top_p: Option<f32>,
    /// Stop sequences.
    pub stop_sequences: Vec<String>,
    /// Overall run timeout.
    pub timeout: Option<Duration>,
    /// Unified reasoning effort.
    pub reasoning: ReasoningEffort,
    /// Initial tool choice.
    pub tool_choice: Option<ToolChoice>,
    /// Maximum concurrent tool calls per step (`None` = unlimited, `Some(1)` = sequential).
    pub tool_call_concurrency: Option<usize>,
    /// Maximum number of prior messages loaded when resuming a stored conversation (defaults to 100).
    pub max_conversation_messages: Option<usize>,
    /// When enabled, calling an unknown tool returns the list of available tools to the model
    /// instead of failing the run and adds 1 to the default step budget.
    pub repair_unknown_tools: bool,
    /// Cache system instructions where supported.
    pub cache_instructions: bool,
    /// Cache tool definitions where supported.
    pub cache_tool_definitions: bool,
}

impl AgentOptions {
    /// Set the provider name or runtime provider target (such as `Anthropic::with_api_key(..)`).
    #[must_use]
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.provider = Some(provider.into_provider());
        self
    }

    /// Append a fallback provider to try if the primary provider fails with a retryable error.
    #[must_use]
    pub fn fallback(mut self, provider: impl IntoProvider) -> Self {
        self.fallbacks.push(provider.into_provider());
        self
    }

    /// Set the model ID or tier.
    #[must_use]
    pub fn model(mut self, model: impl Into<Model>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set the maximum step budget.
    #[must_use]
    pub fn max_steps(mut self, steps: usize) -> Self {
        self.max_steps = Some(steps.max(1));
        self
    }

    /// Set the maximum output tokens per step.
    #[must_use]
    pub fn max_tokens(mut self, tokens: u32) -> Self {
        self.max_tokens = Some(tokens);
        self
    }

    /// Set the sampling temperature.
    #[must_use]
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Set nucleus sampling `top_p`.
    #[must_use]
    pub fn top_p(mut self, top_p: f32) -> Self {
        self.top_p = Some(top_p);
        self
    }

    /// Set the overall run timeout, such as `2.minutes()`.
    #[must_use]
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(exact_duration(timeout));
        self
    }

    /// Set the unified reasoning effort.
    #[must_use]
    pub fn reasoning(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning = effort;
        self
    }

    /// Set the initial tool choice.
    #[must_use]
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = Some(choice);
        self
    }

    /// Limit how many tool calls execute concurrently per step.
    #[must_use]
    pub fn tool_call_concurrency(mut self, concurrency: usize) -> Self {
        self.tool_call_concurrency = Some(concurrency.max(1));
        self
    }

    /// Limit how many prior messages are loaded when resuming a stored conversation.
    #[must_use]
    pub fn max_conversation_messages(mut self, limit: usize) -> Self {
        self.max_conversation_messages = Some(limit.max(1));
        self
    }

    /// Enable or disable unknown tool call repair.
    #[must_use]
    pub fn repair_unknown_tools(mut self, repair: bool) -> Self {
        self.repair_unknown_tools = repair;
        self
    }

    /// Enable or disable system instruction prompt caching.
    #[must_use]
    pub fn cache_instructions(mut self, cache: bool) -> Self {
        self.cache_instructions = cache;
        self
    }

    /// Enable or disable tool definition prompt caching.
    #[must_use]
    pub fn cache_tool_definitions(mut self, cache: bool) -> Self {
        self.cache_tool_definitions = cache;
        self
    }
}

/// An AI agent with instructions, optional tools, structured output, and loop customization.
///
/// Apply `#[laravel::ai::agent(..)]` to `impl Agent for MyAgent` to declare model options and get
/// `type Output = String` by default.
pub trait Agent: Send + Sync + Sized + 'static {
    /// Output type returned on [`Response::output`]. Use `String` for plain text, or a type
    /// deriving `Serialize`, `Deserialize`, and `Schema` for structured output.
    type Output: Schema + Serialize + DeserializeOwned + Send + Sync + 'static;

    /// System instructions given to the model.
    fn instructions(&self) -> String;

    /// The agent's name, used in spans, events, and test failure messages.
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Default provider, model, token, and loop options.
    fn options(&self) -> AgentOptions {
        AgentOptions::default()
    }

    /// Tools available to this agent.
    fn tools(&self) -> Tools<Self> {
        Tools::new()
    }

    /// Prior conversation messages loaded before the new prompt.
    fn messages(&self) -> impl Future<Output = Result<Vec<Message>>> + Send {
        std::future::ready(Ok(Vec::new()))
    }

    /// Declarative stop conditions evaluated after each step's tool calls finish.
    fn stop_when(&self) -> Vec<Stop> {
        Vec::new()
    }

    /// Per-step hook called right before the middleware chain and provider call.
    fn prepare_step(&self, step: PendingStep) -> impl Future<Output = Result<PendingStep>> + Send {
        std::future::ready(Ok(step))
    }

    /// Middleware wrapping each generation step of this agent.
    fn middleware(&self) -> Vec<BoxedMiddleware> {
        Vec::new()
    }

    /// Optional provider-specific options for `provider`.
    fn provider_options(&self, _provider: &str) -> Option<ProviderOptions> {
        None
    }

    /// Optional hook to repair a failed tool call (unknown tool or invalid input) before returning
    /// the error to the model.
    fn repair_tool_call(&self, _failed: FailedToolCall) -> impl Future<Output = Result<Option<ToolCall>>> + Send {
        std::future::ready(Ok(None))
    }

    /// Start a prompt run with a user message.
    fn prompt(self, prompt: impl Into<String>) -> PendingPrompt<Self> {
        PendingPrompt::new(self).prompt(prompt)
    }

    /// Start a run from an explicit message history (without appending another user message).
    fn with_messages(self, messages: Vec<Message>) -> PendingPrompt<Self> {
        PendingPrompt::new(self).messages(messages)
    }

    /// Resume a run that paused for human tool approval, supplying the previous run's `messages`
    /// and the user's [`Decisions`].
    fn resume_approvals(self, messages: Vec<Message>, decisions: impl Into<Decisions>) -> PendingPrompt<Self> {
        PendingPrompt::new(self).messages(messages).approvals(decisions)
    }

    /// Scope this agent to a participant (any `&Model` or `(type, id)` tuple) so its turns are
    /// stored and ownership-checked in a conversation.
    fn for_user(self, participant: impl Participant) -> ForUser<Self> {
        let (participant_type, participant_id) = participant.participant_identity();
        ForUser::new(self, participant_type, participant_id)
    }

    /// Intercept prompts and streams for this agent type until the returned handle drops.
    ///
    /// Multiple typed fakes can be active in the same test — each intercepts only its own agent.
    ///
    /// # Panics
    ///
    /// Panics outside an application context.
    #[track_caller]
    fn fake() -> AgentFake<Self> {
        fake_agent::<Self>()
    }
}

/// Anonymous agent backing [`ai::prompt`](super::prompt) and [`ai::agent`](super::agent).
pub struct AnonymousAgent<O = String> {
    instructions: String,
    output: PhantomData<fn() -> O>,
}

impl<O> fmt::Debug for AnonymousAgent<O> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnonymousAgent")
            .field("instructions", &self.instructions)
            .finish()
    }
}

impl<O> AnonymousAgent<O> {
    pub(crate) fn new(instructions: impl Into<String>) -> Self {
        Self {
            instructions: instructions.into(),
            output: PhantomData,
        }
    }
}

impl<O> Agent for AnonymousAgent<O>
where
    O: Schema + Serialize + DeserializeOwned + Send + Sync + 'static,
{
    type Output = O;

    fn instructions(&self) -> String {
        self.instructions.clone()
    }

    fn name(&self) -> &'static str {
        "AnonymousAgent"
    }
}

pub(crate) type PrepareStepFn = Arc<dyn Fn(PendingStep) -> BoxFuture<'static, Result<PendingStep>> + Send + Sync>;
pub(crate) type RepairToolCallFn =
    Arc<dyn Fn(FailedToolCall) -> BoxFuture<'static, Result<Option<ToolCall>>> + Send + Sync>;
pub(crate) type OnStartFn = Arc<dyn Fn(&str, &str, &str) -> BoxFuture<'static, ()> + Send + Sync>;
pub(crate) type OnStepStartFn = Arc<dyn Fn(&PendingStep) -> BoxFuture<'static, ()> + Send + Sync>;
pub(crate) type OnStepFinishFn = Arc<dyn Fn(&Step) -> BoxFuture<'static, ()> + Send + Sync>;
pub(crate) type OnToolStartFn = Arc<dyn Fn(&ToolCall) -> BoxFuture<'static, ()> + Send + Sync>;
pub(crate) type OnToolFinishFn = Arc<dyn Fn(&ToolResult) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Default)]
pub(crate) struct LifecycleHooks {
    pub(crate) on_start: Vec<OnStartFn>,
    pub(crate) on_step_start: Vec<OnStepStartFn>,
    pub(crate) on_step_finish: Vec<OnStepFinishFn>,
    pub(crate) on_tool_start: Vec<OnToolStartFn>,
    pub(crate) on_tool_finish: Vec<OnToolFinishFn>,
}

/// Builder for configuring and running a prompt or stream against an [`Agent`].
#[must_use = "a pending prompt does nothing unless it's awaited or turned into a stream"]
pub struct PendingPrompt<A: Agent> {
    pub(crate) agent: A,
    pub(crate) prompt_text: Option<String>,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) ad_hoc_messages: Vec<Message>,
    pub(crate) approval_decisions: Option<Decisions>,
    pub(crate) provider: Option<ProviderTarget>,
    pub(crate) fallbacks: Vec<ProviderTarget>,
    pub(crate) model: Option<Model>,
    pub(crate) max_steps: Option<usize>,
    pub(crate) max_tokens: Option<u32>,
    pub(crate) temperature: Option<f32>,
    pub(crate) top_p: Option<f32>,
    pub(crate) stop_sequences: Vec<String>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) reasoning: Option<ReasoningEffort>,
    pub(crate) tool_choice: Option<ToolChoice>,
    pub(crate) tool_call_concurrency: Option<usize>,
    pub(crate) max_conversation_messages: Option<usize>,
    pub(crate) conversation_meta: Option<serde_json::Value>,
    pub(crate) repair_unknown_tools: Option<bool>,
    pub(crate) cache_instructions: Option<bool>,
    pub(crate) cache_tool_definitions: Option<bool>,
    pub(crate) provider_options: ProviderOptions,
    pub(crate) override_tools: Option<Tools<A>>,
    pub(crate) extra_tools: Vec<Tool<A>>,
    pub(crate) stop_conditions: Vec<Stop>,
    pub(crate) prepare_step: Option<PrepareStepFn>,
    pub(crate) middleware: Vec<BoxedMiddleware>,
    pub(crate) repair_tool_call: Option<RepairToolCallFn>,
    pub(crate) steering: Option<Steering>,
    pub(crate) hooks: LifecycleHooks,
    pub(crate) conversation: Option<ConversationTarget>,
}

impl<A: Agent> fmt::Debug for PendingPrompt<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingPrompt")
            .field("agent", &self.agent.name())
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("max_steps", &self.max_steps)
            .finish_non_exhaustive()
    }
}

impl<A: Agent> PendingPrompt<A> {
    pub(crate) fn new(agent: A) -> Self {
        Self {
            agent,
            prompt_text: None,
            attachments: Vec::new(),
            ad_hoc_messages: Vec::new(),
            approval_decisions: None,
            provider: None,
            fallbacks: Vec::new(),
            model: None,
            max_steps: None,
            max_tokens: None,
            temperature: None,
            top_p: None,
            stop_sequences: Vec::new(),
            timeout: None,
            reasoning: None,
            tool_choice: None,
            tool_call_concurrency: None,
            max_conversation_messages: None,
            conversation_meta: None,
            repair_unknown_tools: None,
            cache_instructions: None,
            cache_tool_definitions: None,
            provider_options: ProviderOptions::new(),
            override_tools: None,
            extra_tools: Vec::new(),
            stop_conditions: Vec::new(),
            prepare_step: None,
            middleware: Vec::new(),
            repair_tool_call: None,
            steering: None,
            hooks: LifecycleHooks::default(),
            conversation: None,
        }
    }

    /// Set the user prompt text.
    pub fn prompt(mut self, text: impl Into<String>) -> Self {
        self.prompt_text = Some(text.into());
        self
    }

    /// Attach an image, PDF, or uploaded file to the user prompt.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.attachments.push(attachment.into());
        self
    }

    /// Supply prior message history ahead of the prompt.
    pub fn messages(mut self, messages: Vec<Message>) -> Self {
        self.ad_hoc_messages = messages;
        self
    }

    /// Supply human tool approval [`Decisions`] to resume a paused run.
    pub fn approvals(mut self, decisions: impl Into<Decisions>) -> Self {
        self.approval_decisions = Some(decisions.into());
        self
    }

    /// Override the provider for this call with a configured name (e.g. `"gemini"`), a runtime
    /// provider config (e.g. `Anthropic::with_api_key(..)`), a runtime [`failover`](super::failover)
    /// list, or a [`custom_provider`](super::custom_provider).
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.provider = Some(provider.into_provider());
        self
    }

    /// Append a fallback provider to try if the primary provider fails with a retryable error.
    ///
    /// Chain multiple `.fallback(..)` calls to build a heterogeneous failover list without needing
    /// matching types in an array:
    ///
    /// ```no_run
    /// use laravel::ai;
    /// use laravel::config::ai::{Anthropic, Gemini};
    ///
    /// # async fn example(anthropic_key: &str, gemini_key: &str) -> laravel::Result<()> {
    /// let reply = ai::prompt("Summarize this.")
    ///     .provider(Anthropic::with_api_key(anthropic_key))
    ///     .fallback(Gemini::with_api_key(gemini_key))
    ///     .fallback("openai")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn fallback(mut self, provider: impl IntoProvider) -> Self {
        self.fallbacks.push(provider.into_provider());
        self
    }

    /// Override the model ID or tier for this call.
    pub fn model(mut self, model: impl Into<Model>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Override the maximum step budget for this call.
    pub fn max_steps(mut self, steps: usize) -> Self {
        self.max_steps = Some(steps.max(1));
        self
    }

    /// Override `max_tokens` for this call.
    pub fn max_tokens(mut self, tokens: u32) -> Self {
        self.max_tokens = Some(tokens);
        self
    }

    /// Override `temperature` for this call.
    pub fn temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Override `top_p` for this call.
    pub fn top_p(mut self, top_p: f32) -> Self {
        self.top_p = Some(top_p);
        self
    }

    /// Set stop sequences for this call.
    pub fn stop_sequences<I, S>(mut self, sequences: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.stop_sequences = sequences.into_iter().map(Into::into).collect();
        self
    }

    /// Override the run timeout, such as `30.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(exact_duration(timeout));
        self
    }

    /// Override [`ReasoningEffort`] for this call.
    pub fn reasoning(mut self, effort: ReasoningEffort) -> Self {
        self.reasoning = Some(effort);
        self
    }

    /// Override [`ToolChoice`] for this call.
    pub fn tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = Some(choice);
        self
    }

    /// Limit concurrent tool calls per step (`1` for sequential).
    pub fn tool_call_concurrency(mut self, concurrency: usize) -> Self {
        self.tool_call_concurrency = Some(concurrency.max(1));
        self
    }

    /// Limit how many prior messages are loaded when resuming a stored conversation.
    pub fn max_conversation_messages(mut self, limit: usize) -> Self {
        self.max_conversation_messages = Some(limit.max(1));
        self
    }

    /// Attach custom JSON metadata to persist on the conversation and its messages.
    pub fn meta(mut self, meta: serde_json::Value) -> Self {
        self.conversation_meta = Some(meta);
        self
    }

    /// Enable or disable unknown tool call repair.
    pub fn repair_unknown_tools(mut self, repair: bool) -> Self {
        self.repair_unknown_tools = Some(repair);
        self
    }

    /// Enable or disable system instruction prompt caching.
    pub fn cache_instructions(mut self, cache: bool) -> Self {
        self.cache_instructions = Some(cache);
        self
    }

    /// Enable or disable tool definition prompt caching.
    pub fn cache_tool_definitions(mut self, cache: bool) -> Self {
        self.cache_tool_definitions = Some(cache);
        self
    }

    /// Merge provider-specific options for this call.
    pub fn provider_options(mut self, options: ProviderOptions) -> Self {
        self.provider_options.merge(options);
        self
    }

    /// Replace the agent's tools for this call.
    pub fn tools(mut self, tools: Tools<A>) -> Self {
        self.override_tools = Some(tools);
        self
    }

    /// Add one tool (such as `lookup_order::tool()`, `tools::web_search()`, or `Tool::dynamic(..)`)
    /// to this call without replacing the agent's existing tools.
    pub fn tool(mut self, tool: impl IntoTool<A>) -> Self {
        self.extra_tools.push(tool.into_tool());
        self
    }

    /// Add one or more declarative [`Stop`] conditions (a single `Stop`, `[Stop; N]`, or `Vec<Stop>`).
    pub fn stop_when(mut self, conditions: impl IntoStops) -> Self {
        self.stop_conditions.extend(conditions.into_stops());
        self
    }

    /// Attach a per-step `prepare_step` hook for this call.
    pub fn prepare_step<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(PendingStep) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<PendingStep>> + Send + 'static,
    {
        self.prepare_step = Some(Arc::new(move |step| Box::pin(hook(step))));
        self
    }

    /// Append one or more step middleware items (a single [`Middleware`](super::Middleware),
    /// [`BoxedMiddleware`], array, or `ai::middleware![..]`) to this call's step pipeline.
    pub fn middleware(mut self, middleware: impl IntoMiddlewareList) -> Self {
        self.middleware.extend(middleware.into_middleware_list());
        self
    }

    /// Attach a custom `repair_tool_call` hook for this call.
    pub fn repair_tool_call<F, Fut>(mut self, hook: F) -> Self
    where
        F: Fn(FailedToolCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<ToolCall>>> + Send + 'static,
    {
        self.repair_tool_call = Some(Arc::new(move |failed| Box::pin(hook(failed))));
        self
    }

    /// Attach a live [`Steering`] channel created by [`ai::steering()`](super::steering).
    pub fn steering(mut self, steering: Steering) -> Self {
        self.steering = Some(steering);
        self
    }

    /// Run a callback when the generation starts.
    pub fn on_start<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(&str, &str, &str) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.hooks.on_start.push(Arc::new(move |id, provider, model| {
            Box::pin(callback(id, provider, model))
        }));
        self
    }

    /// Run a callback right before each model step starts.
    pub fn on_step_start<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(&PendingStep) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.hooks
            .on_step_start
            .push(Arc::new(move |step| Box::pin(callback(step))));
        self
    }

    /// Run a callback after each model step finishes (including its tool results).
    pub fn on_step_finish<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(&Step) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.hooks
            .on_step_finish
            .push(Arc::new(move |step| Box::pin(callback(step))));
        self
    }

    /// Run a callback before each tool call executes.
    pub fn on_tool_start<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(&ToolCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.hooks
            .on_tool_start
            .push(Arc::new(move |call| Box::pin(callback(call))));
        self
    }

    /// Run a callback after each tool call finishes.
    pub fn on_tool_finish<F, Fut>(mut self, callback: F) -> Self
    where
        F: Fn(&ToolResult) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.hooks
            .on_tool_finish
            .push(Arc::new(move |result| Box::pin(callback(result))));
        self
    }

    /// Scope this prompt to a stored conversation owned by `participant` (any `&Model` or `(type, id)` tuple).
    pub fn for_user(mut self, participant: impl Participant) -> Self {
        let (participant_type, participant_id) = participant.participant_identity();
        let existing_id = self.conversation.and_then(|c| c.conversation_id);
        self.conversation = Some(ConversationTarget {
            participant_type,
            participant_id,
            conversation_id: existing_id,
        });
        self
    }

    /// Continue an existing stored conversation ID (ownership-checked against [`for_user`](Self::for_user)).
    pub fn continue_conversation(mut self, conversation_id: impl Into<super::conversation::ConversationId>) -> Self {
        if let Some(target) = self.conversation.as_mut() {
            target.conversation_id = Some(conversation_id.into());
        }
        self
    }

    /// Start a new conversation for `participant` when `conversation_id` is `None`, or resume
    /// that existing conversation (ownership-checked against `participant`) when `Some`.
    pub fn conversation(
        mut self,
        conversation_id: Option<impl Into<super::conversation::ConversationId>>,
        participant: impl Participant,
    ) -> Self {
        let (participant_type, participant_id) = participant.participant_identity();
        self.conversation = Some(ConversationTarget {
            participant_type,
            participant_id,
            conversation_id: conversation_id.map(Into::into),
        });
        self
    }

    /// Turn this prompt into a live [`Stream<A::Output>`] of typed events (which is also an HTTP
    /// server-sent events response).
    pub fn stream(self) -> Stream<A::Output> {
        start_stream(self)
    }

    /// Stream this prompt and broadcast each event to `channel` (e.g. `Channel::private("calls.42")?`).
    ///
    /// # Errors
    ///
    /// Fails when generation fails or broadcasting an event fails.
    pub async fn broadcast(self, channel: crate::broadcast::Channel) -> Result<Response<A::Output>>
    where
        A::Output: Serialize + Clone,
    {
        self.stream().broadcast(channel).await
    }
}

impl PendingPrompt<AnonymousAgent<String>> {
    /// Request structured output of type `T` on an ad-hoc `ai::agent(..)` call.
    pub fn output<T>(self) -> PendingPrompt<AnonymousAgent<T>>
    where
        T: Schema + Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        let agent = AnonymousAgent::<T>::new(self.agent.instructions);
        let to_string_agent = |agent: &AnonymousAgent<T>| AnonymousAgent::<String>::new(agent.instructions.clone());
        PendingPrompt {
            agent,
            prompt_text: self.prompt_text,
            attachments: self.attachments,
            ad_hoc_messages: self.ad_hoc_messages,
            approval_decisions: self.approval_decisions,
            provider: self.provider,
            fallbacks: self.fallbacks,
            model: self.model,
            max_steps: self.max_steps,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            top_p: self.top_p,
            stop_sequences: self.stop_sequences,
            timeout: self.timeout,
            reasoning: self.reasoning,
            tool_choice: self.tool_choice,
            tool_call_concurrency: self.tool_call_concurrency,
            max_conversation_messages: self.max_conversation_messages,
            conversation_meta: self.conversation_meta,
            repair_unknown_tools: self.repair_unknown_tools,
            cache_instructions: self.cache_instructions,
            cache_tool_definitions: self.cache_tool_definitions,
            provider_options: self.provider_options,
            override_tools: self.override_tools.map(|tools| tools.map_agent(to_string_agent)),
            extra_tools: self
                .extra_tools
                .into_iter()
                .map(|tool| tool.map_agent(to_string_agent))
                .collect(),
            stop_conditions: self.stop_conditions,
            prepare_step: self.prepare_step,
            middleware: self.middleware,
            repair_tool_call: self.repair_tool_call,
            steering: self.steering,
            hooks: self.hooks,
            conversation: self.conversation,
        }
    }
}

impl<A: Agent> IntoFuture for PendingPrompt<A> {
    type Output = Result<Response<A::Output>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(run_prompt(self))
    }
}

/// Completed result of prompting or streaming an agent.
///
/// Serializes and deserializes whenever `T` does, so a `Response<T>` can be returned directly
/// from a `laravel::workflow` step or stored in a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response<T = String> {
    /// Parsed structured output (`String` for plain-text agents).
    pub output: T,
    /// Raw reply text from the final step before structured parsing.
    pub text: String,
    /// Combined reasoning text across all steps.
    #[serde(default)]
    pub reasoning: String,
    /// Aggregated token usage across all steps.
    pub usage: Usage,
    /// Every completed step in order.
    pub steps: Vec<Step>,
    /// Full conversation messages produced by the run (including history), suitable for passing
    /// to subsequent turns or [`Agent::resume_approvals`].
    pub messages: Vec<Message>,
    /// Citations collected across all steps.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citations: Vec<Citation>,
    /// Tool calls paused awaiting human approval when `stopped_by == StoppedBy::Approval`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<PendingApproval>,
    /// Provider name that produced the final step.
    pub provider: String,
    /// Model ID that produced the final step.
    pub model: String,
    /// Finish reason of the final step.
    pub finish_reason: FinishReason,
    /// Why the multi-step generation loop terminated.
    pub stopped_by: StoppedBy,
    /// Unique identifier for this invocation.
    pub invocation_id: String,
    /// Conversation ID when the run used [`Agent::for_user`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

impl<T> Response<T> {
    /// Whether this run paused awaiting one or more human tool approvals.
    #[must_use]
    pub fn is_awaiting_approval(&self) -> bool {
        self.stopped_by == StoppedBy::Approval && !self.pending_approvals.is_empty()
    }
}

impl fmt::Display for Response<String> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.output)
    }
}

impl AsRef<str> for Response<String> {
    fn as_ref(&self) -> &str {
        self.output.as_str()
    }
}

impl<T: Serialize + 'static> crate::http::IntoResponse for Response<T> {
    fn into_response(self) -> crate::http::Response {
        if self.is_awaiting_approval() {
            let body = serde_json::json!({
                "status": "awaiting_approval",
                "invocation_id": self.invocation_id,
                "conversation_id": self.conversation_id,
                "pending_approvals": self.pending_approvals,
            });
            return crate::http::Json(body)
                .into_response()
                .with_status(http::StatusCode::ACCEPTED);
        }

        if let Some(text) = (&self.output as &dyn std::any::Any).downcast_ref::<String>() {
            return text.clone().into_response();
        }

        crate::http::Json(self.output).into_response()
    }
}

/// Outcome of sending a live steering message via [`SteeringHandle`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteeringOutcome {
    /// The message was injected into the run before step `step_number`.
    Delivered {
        /// Zero-based step that received the message.
        step_number: usize,
    },
    /// The run ended before the message could be delivered.
    NotDelivered,
}

pub(crate) struct SteeringMessage {
    pub(crate) message: Message,
    pub(crate) queued: bool,
    pub(crate) reply: oneshot::Sender<SteeringOutcome>,
}

/// Run-side steering receiver attached to a prompt via `.steering(..)`.
pub struct Steering {
    pub(crate) rx: mpsc::UnboundedReceiver<SteeringMessage>,
    pub(crate) queued: Vec<SteeringMessage>,
}

impl fmt::Debug for Steering {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Steering")
            .field("queued", &self.queued.len())
            .finish_non_exhaustive()
    }
}

impl Steering {
    pub(crate) fn drain_immediate(&mut self, step_number: usize) -> Vec<Message> {
        let mut injected = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            if item.queued {
                self.queued.push(item);
            } else {
                let _ = item.reply.send(SteeringOutcome::Delivered { step_number });
                injected.push(item.message);
            }
        }
        injected
    }

    pub(crate) fn promote_next_queued(&mut self, step_number: usize) -> Option<Message> {
        while let Ok(item) = self.rx.try_recv() {
            self.queued.push(item);
        }
        if self.queued.is_empty() {
            return None;
        }
        let item = self.queued.remove(0);
        let _ = item.reply.send(SteeringOutcome::Delivered { step_number });
        Some(item.message)
    }

    pub(crate) fn close_undelivered(&mut self) {
        self.rx.close();
        while let Ok(item) = self.rx.try_recv() {
            let _ = item.reply.send(SteeringOutcome::NotDelivered);
        }
        for item in self.queued.drain(..) {
            let _ = item.reply.send(SteeringOutcome::NotDelivered);
        }
    }
}

/// Caller-side handle for injecting live user messages into a running generation loop.
#[derive(Debug, Clone)]
pub struct SteeringHandle {
    tx: mpsc::UnboundedSender<SteeringMessage>,
}

impl SteeringHandle {
    /// Inject a user message at the next step boundary (after the current step's tools finish).
    ///
    /// Enqueues immediately; awaiting the returned future resolves once the message is delivered
    /// or the run ends.
    pub fn steer(&self, message: impl Into<String>) -> impl Future<Output = SteeringOutcome> + Send + 'static {
        self.send(Message::user(message), false)
    }

    /// Queue a user message to run once the model finishes its current task.
    ///
    /// Enqueues immediately; awaiting the returned future resolves once the message is delivered
    /// or the run ends.
    pub fn queue(&self, message: impl Into<String>) -> impl Future<Output = SteeringOutcome> + Send + 'static {
        self.send(Message::user(message), true)
    }

    fn send(&self, message: Message, queued: bool) -> impl Future<Output = SteeringOutcome> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        let sent = self.tx.send(SteeringMessage { message, queued, reply }).is_ok();
        async move {
            if !sent {
                return SteeringOutcome::NotDelivered;
            }
            rx.await.unwrap_or(SteeringOutcome::NotDelivered)
        }
    }
}

/// Create a `(Steering, SteeringHandle)` pair for injecting messages into a live agent run.
#[must_use]
pub fn steering() -> (Steering, SteeringHandle) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Steering { rx, queued: Vec::new() }, SteeringHandle { tx })
}

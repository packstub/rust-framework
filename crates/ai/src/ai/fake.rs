//! Scoped AI test fake: typed agent replies, scripted multi-step tool runs, and prompt assertions.

use std::any::{TypeId, type_name};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use serde_json::Value;

use super::agent::Agent;
use super::message::{Attachment, FinishReason, Message, Usage};
use super::provider::Registry;
use super::schema::{Schema, example_from_schema};
use super::step::StepResponse;
use super::tool::ToolCall;
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

/// One scripted step response returned by [`AiFake::script`].
#[derive(Debug, Clone)]
pub struct Reply {
    pub(crate) text: String,
    pub(crate) reasoning: String,
    pub(crate) tool_calls: Vec<ToolCall>,
    pub(crate) usage: Usage,
}

impl Reply {
    /// Reply with plain text (finishing the loop).
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Usage::default()
            },
        }
    }

    /// Reply with a typed structured output (serialized as JSON).
    ///
    /// # Panics
    ///
    /// Panics if `value` fails to serialize to JSON.
    #[must_use]
    pub fn output<T: Serialize>(value: T) -> Self {
        let text = match serde_json::to_value(&value).expect("fake output serializes") {
            Value::String(s) => s,
            other => serde_json::to_string(&other).expect("fake output serializes"),
        };
        Self::text(text)
    }

    /// Reply with a tool call so the loop executes the agent's real tool and continues to the next
    /// scripted reply.
    #[must_use]
    pub fn call(tool_name: impl Into<String>, arguments: Value) -> Self {
        let id = format!("call_{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());
        Self {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: vec![ToolCall {
                id,
                name: tool_name.into(),
                arguments,
                result_id: None,
            }],
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Usage::default()
            },
        }
    }

    /// Reply with multiple concurrent tool calls in one step.
    #[must_use]
    pub fn calls(calls: Vec<(String, Value)>) -> Self {
        let tool_calls = calls
            .into_iter()
            .enumerate()
            .map(|(i, (name, arguments))| ToolCall {
                id: format!("call_{i}_{}", ulid::Ulid::generate().to_string().to_ascii_lowercase()),
                name,
                arguments,
                result_id: None,
            })
            .collect();
        Self {
            text: String::new(),
            reasoning: String::new(),
            tool_calls,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 10,
                ..Usage::default()
            },
        }
    }

    /// Attach reasoning text to this scripted step.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = reasoning.into();
        self
    }

    /// Attach custom token usage to this scripted step.
    #[must_use]
    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = usage;
        self
    }

    pub(crate) fn into_step_response(self, provider: &str, model: &str) -> StepResponse {
        let finish_reason = if self.tool_calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        StepResponse {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            finish_reason,
            raw_finish_reason: None,
            usage: self.usage,
            raw_usage: Value::Null,
            provider: provider.to_owned(),
            model: model.to_owned(),
            response_id: Some(format!(
                "fake_{}",
                ulid::Ulid::generate().to_string().to_ascii_lowercase()
            )),
            continuation_token: None,
            replay_blocks: Vec::new(),
            citations: Vec::new(),
        }
    }
}

/// Snapshot of one recorded prompt passed to [`AiFake::assert_prompted`].
#[derive(Debug, Clone)]
pub struct RecordedPrompt {
    pub(crate) agent_type: TypeId,
    /// Agent name.
    pub agent: String,
    /// User prompt text.
    pub text: String,
    /// Attachments sent with the prompt.
    pub attachments: Vec<Attachment>,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Messages sent on the run.
    pub messages: Vec<Message>,
    /// Names of tools called during the run.
    pub tools_called: Vec<String>,
}

impl RecordedPrompt {
    /// The user prompt text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }
}

type DynamicReplyFn = Arc<dyn Fn(&RecordedPrompt) -> Reply + Send + Sync>;

enum ScriptEntry {
    Static(VecDeque<Reply>),
    Dynamic(DynamicReplyFn),
}

#[derive(Default)]
pub(crate) struct Recording {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    scoped_agent: Option<TypeId>,
    scripts: HashMap<TypeId, VecDeque<ScriptEntry>>,
    recorded: Vec<RecordedPrompt>,
    prevent_stray: bool,
}

impl Recording {
    pub(crate) fn scope_to<A: Agent>(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.scoped_agent = Some(TypeId::of::<A>());
    }

    pub(crate) fn matches<A: Agent>(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.scoped_agent.is_none() || state.scoped_agent == Some(TypeId::of::<A>())
    }

    pub(crate) fn record_start(&self, prompt: RecordedPrompt) -> usize {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let index = state.recorded.len();
        state.recorded.push(prompt);
        index
    }

    pub(crate) fn record_tool_call(&self, prompt_index: usize, tool_name: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prompt) = state.recorded.get_mut(prompt_index) {
            prompt.tools_called.push(tool_name.to_owned());
        }
    }

    pub(crate) fn take_script_for<A: Agent>(&self, prompt: &RecordedPrompt) -> Result<VecDeque<Reply>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let type_id = TypeId::of::<A>();
        if let Some(queue) = state.scripts.get_mut(&type_id)
            && let Some(entry) = queue.pop_front()
        {
            return match entry {
                ScriptEntry::Static(replies) => Ok(replies),
                ScriptEntry::Dynamic(f) => {
                    let reply = f(prompt);
                    // Keep dynamic handler active for subsequent prompts unless another entry follows...
                    if queue.is_empty() {
                        queue.push_back(ScriptEntry::Dynamic(f));
                    }
                    Ok(VecDeque::from([reply]))
                }
            };
        }

        if state.prevent_stray {
            return Err(Error::msg(format!(
                "unexpected AI prompt for `{}` while `prevent_stray_prompts()` is active",
                prompt.agent
            )));
        }

        let reply = if TypeId::of::<A::Output>() == TypeId::of::<String>() {
            Reply::text("Fake response.")
        } else {
            let generated = example_from_schema(&A::Output::schema());
            Reply::text(serde_json::to_string(&generated).unwrap_or_else(|_| "{}".to_owned()))
        };
        Ok(VecDeque::from([reply]))
    }
}

/// Intercept every AI prompt and stream in this application until the returned handle drops.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake() -> AiFake {
    let registry = Registry::expect("laravel::ai::fake()");
    AiFake {
        recording: registry.fakes().push(),
    }
}

/// An active AI test fake with typed reply scripts and prompt assertions.
#[must_use = "bind the AI fake to a name, as in `let ai = ai::fake();`, because dropping it restores live providers"]
pub struct AiFake {
    recording: FakeGuard<Recording>,
}

impl fmt::Debug for AiFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .len();
        formatter
            .debug_struct("AiFake")
            .field("recorded_prompts", &count)
            .finish()
    }
}

impl AiFake {
    /// Queue a typed reply for agent `A`. Multiple calls answer prompts to `A` in order.
    ///
    /// # Panics
    ///
    /// Panics if serializing a structured output to JSON fails.
    pub fn reply<A: Agent>(self, output: impl Into<A::Output>) -> Self {
        self.script::<A>([Reply::output(output.into())])
    }

    /// Compute a typed reply dynamically from the recorded prompt for agent `A`.
    ///
    /// # Panics
    ///
    /// Panics if serializing a structured output to JSON fails.
    pub fn reply_with<A, F>(self, f: F) -> Self
    where
        A: Agent,
        F: Fn(&RecordedPrompt) -> A::Output + Send + Sync + 'static,
    {
        let wrapped: DynamicReplyFn = Arc::new(move |prompt| Reply::output(f(prompt)));
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scripts
            .entry(TypeId::of::<A>())
            .or_default()
            .push_back(ScriptEntry::Dynamic(wrapped));
        self
    }

    /// Script a multi-step sequence of [`Reply`] steps for one prompt to agent `A` (such as tool
    /// calls followed by a final reply).
    pub fn script<A: Agent>(self, replies: impl IntoIterator<Item = Reply>) -> Self {
        let steps: VecDeque<Reply> = replies.into_iter().collect();
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scripts
            .entry(TypeId::of::<A>())
            .or_default()
            .push_back(ScriptEntry::Static(steps));
        self
    }

    /// Fail any prompt for an agent that has no explicit reply or script configured.
    pub fn prevent_stray_prompts(self) -> Self {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prevent_stray = true;
        self
    }

    /// Assert that agent `A` was prompted at least once with a prompt matching `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded prompt for `A` satisfies `predicate`.
    #[track_caller]
    pub fn assert_prompted<A: Agent>(&self, predicate: impl Fn(&RecordedPrompt) -> bool) {
        let state = self.recording.state.lock().unwrap_or_else(PoisonError::into_inner);
        let matched = state
            .recorded
            .iter()
            .any(|p| p.agent_type == TypeId::of::<A>() && predicate(p));
        assert!(
            matched,
            "expected `{}` to be prompted with a matching prompt",
            type_name::<A>()
        );
    }

    /// Assert that agent `A` was prompted exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics if the recorded count differs from `times`.
    #[track_caller]
    pub fn assert_prompted_times<A: Agent>(&self, times: usize) {
        let state = self.recording.state.lock().unwrap_or_else(PoisonError::into_inner);
        let count = state
            .recorded
            .iter()
            .filter(|p| p.agent_type == TypeId::of::<A>())
            .count();
        assert_eq!(
            count,
            times,
            "expected `{}` to be prompted {times} time(s), got {count}",
            type_name::<A>()
        );
    }

    /// Assert that agent `A` was never prompted.
    ///
    /// # Panics
    ///
    /// Panics if any prompt was recorded for `A`.
    #[track_caller]
    pub fn assert_not_prompted<A: Agent>(&self) {
        self.assert_prompted_times::<A>(0);
    }

    /// Assert that no agent was prompted at all.
    ///
    /// # Panics
    ///
    /// Panics if any prompt was recorded.
    #[track_caller]
    pub fn assert_nothing_prompted(&self) {
        let state = self.recording.state.lock().unwrap_or_else(PoisonError::into_inner);
        assert!(
            state.recorded.is_empty(),
            "expected no AI prompts, but {} were recorded",
            state.recorded.len()
        );
    }

    /// Assert that a run of agent `A` invoked the tool named `tool_name`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded run of `A` called `tool_name`.
    #[track_caller]
    pub fn assert_tool_called<A: Agent>(&self, tool_name: &str) {
        let state = self.recording.state.lock().unwrap_or_else(PoisonError::into_inner);
        let called = state
            .recorded
            .iter()
            .filter(|p| p.agent_type == TypeId::of::<A>())
            .any(|p| p.tools_called.iter().any(|name| name == tool_name));
        assert!(called, "expected `{}` to call tool `{tool_name}`", type_name::<A>());
    }

    /// Snapshot of every recorded prompt so far.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedPrompt> {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

/// Intercept prompts and streams for a single [`Agent`] type until the returned handle drops.
///
/// Multiple typed fakes can be active at once in the same test — each one intercepts only its own
/// agent type.
#[track_caller]
pub(crate) fn fake_agent<A: Agent>() -> AgentFake<A> {
    let registry = Registry::expect("Agent::fake()");
    let recording = registry.fakes().push();
    recording.scope_to::<A>();
    AgentFake {
        inner: AiFake { recording },
        _agent: std::marker::PhantomData,
    }
}

/// An active test fake scoped to one [`Agent`] type, returned by [`Agent::fake`].
#[must_use = "bind the agent fake to a name, as in `let coach = SalesCoach::fake();`, because dropping it restores live providers"]
pub struct AgentFake<A: Agent> {
    inner: AiFake,
    _agent: std::marker::PhantomData<fn() -> A>,
}

impl<A: Agent> fmt::Debug for AgentFake<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentFake")
            .field("agent", &type_name::<A>())
            .field("recorded_prompts", &self.recorded().len())
            .finish()
    }
}

impl<A: Agent> AgentFake<A> {
    /// Queue a typed reply for this agent. Multiple calls answer prompts in order.
    ///
    /// # Panics
    ///
    /// Panics if serializing a structured output to JSON fails.
    pub fn reply(self, output: impl Into<A::Output>) -> Self {
        Self {
            inner: self.inner.reply::<A>(output),
            _agent: std::marker::PhantomData,
        }
    }

    /// Compute a typed reply dynamically from each recorded prompt.
    ///
    /// # Panics
    ///
    /// Panics if serializing a structured output to JSON fails.
    pub fn reply_with<F>(self, f: F) -> Self
    where
        F: Fn(&RecordedPrompt) -> A::Output + Send + Sync + 'static,
    {
        Self {
            inner: self.inner.reply_with::<A, F>(f),
            _agent: std::marker::PhantomData,
        }
    }

    /// Queue a multi-step sequence of raw [`Reply`] items (such as tool calls followed by text).
    pub fn script(self, replies: impl IntoIterator<Item = Reply>) -> Self {
        Self {
            inner: self.inner.script::<A>(replies),
            _agent: std::marker::PhantomData,
        }
    }

    /// Fail any prompt to this agent that isn't covered by a queued reply or script.
    pub fn prevent_stray_prompts(self) -> Self {
        Self {
            inner: self.inner.prevent_stray_prompts(),
            _agent: std::marker::PhantomData,
        }
    }

    /// Assert that this agent was prompted at least once matching `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded prompt matches `predicate`.
    #[track_caller]
    pub fn assert_prompted(&self, predicate: impl Fn(&RecordedPrompt) -> bool) {
        self.inner.assert_prompted::<A>(predicate);
    }

    /// Assert that this agent was prompted exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics if the recorded count differs from `times`.
    #[track_caller]
    pub fn assert_prompted_times(&self, times: usize) {
        self.inner.assert_prompted_times::<A>(times);
    }

    /// Assert that this agent was never prompted.
    ///
    /// # Panics
    ///
    /// Panics if this agent was prompted at least once.
    #[track_caller]
    pub fn assert_not_prompted(&self) {
        self.inner.assert_not_prompted::<A>();
    }

    /// Assert that a run of this agent invoked the tool named `tool_name`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded run invoked `tool_name`.
    #[track_caller]
    pub fn assert_tool_called(&self, tool_name: &str) {
        self.inner.assert_tool_called::<A>(tool_name);
    }

    /// Snapshot of every prompt recorded for this agent so far.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedPrompt> {
        self.inner.recorded()
    }
}

//! Tools, tool collections, provider-native tools, tool choices, and human-in-the-loop approvals.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::InvalidToolInput;
use super::message::ContentPart;
use crate::{Error, Result};

/// A tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned call ID.
    pub id: String,
    /// Tool name.
    pub name: String,
    /// Parsed JSON arguments (usually a JSON object).
    pub arguments: Value,
    /// Optional provider result ID (e.g. OpenAI Responses `call_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
}

/// The result of executing (or rejecting) one [`ToolCall`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// The tool call ID this result answers.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The arguments that were passed to the tool.
    pub arguments: Value,
    /// The output returned to the model.
    pub output: ToolOutput,
    /// Optional provider result ID carried from [`ToolCall::result_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_id: Option<String>,
    /// Whether execution failed.
    #[serde(default)]
    pub failed: bool,
    /// Whether execution was denied by a human approval decision.
    #[serde(default)]
    pub denied: bool,
}

impl ToolResult {
    /// Whether the tool executed successfully without error or denial.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        !self.failed && !self.denied
    }
}

/// Output produced by a tool and serialized back to the model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ToolOutput {
    /// Plain text output.
    Text(String),
    /// Structured JSON output.
    Json(Value),
    /// Multimodal content parts (such as text plus an image).
    Content(Vec<ContentPart>),
}

impl ToolOutput {
    /// Create a plain text tool output.
    #[must_use]
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// Create a JSON tool output.
    #[must_use]
    pub fn json(value: Value) -> Self {
        Self::Json(value)
    }

    /// Create a multimodal tool output.
    #[must_use]
    pub fn content(parts: Vec<ContentPart>) -> Self {
        Self::Content(parts)
    }

    /// Render the output as a string for providers whose tool result payload is text-only.
    #[must_use]
    pub fn as_text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Json(Value::String(text)) => text.clone(),
            Self::Json(value) => serde_json::to_string(value).unwrap_or_default(),
            Self::Content(parts) => parts
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    pub(crate) fn has_attachments(&self) -> bool {
        matches!(
            self,
            Self::Content(parts) if parts.iter().any(|part| matches!(part, ContentPart::Attachment(_)))
        )
    }
}

impl From<String> for ToolOutput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for ToolOutput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<Value> for ToolOutput {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

/// Runtime context optionally taken as a parameter by a `#[tool]` function.
#[derive(Debug, Clone, Default)]
pub struct ToolContext {
    /// Unique identifier for the current agent invocation.
    pub invocation_id: String,
    /// Provider-assigned ID of this tool call.
    pub tool_call_id: String,
    /// Zero-based step number in the generation loop.
    pub step_number: usize,
    preliminary: Option<tokio::sync::mpsc::UnboundedSender<ToolOutput>>,
}

impl ToolContext {
    pub(crate) fn new(
        invocation_id: String,
        tool_call_id: String,
        step_number: usize,
        preliminary: Option<tokio::sync::mpsc::UnboundedSender<ToolOutput>>,
    ) -> Self {
        Self {
            invocation_id,
            tool_call_id,
            step_number,
            preliminary,
        }
    }

    /// Emit an intermediate progress update while the tool is still running.
    ///
    /// When streaming an agent response, the update is forwarded immediately to the client.
    /// On non-streaming calls, this is a no-op.
    pub fn progress(&self, output: impl Into<ToolOutput>) {
        if let Some(tx) = &self.preliminary {
            let _ = tx.send(output.into());
        }
    }
}

/// Controls whether and which tool the model should call on a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "name", rename_all = "snake_case")]
pub enum ToolChoice {
    /// Model decides whether to call a tool or reply directly.
    Auto,
    /// Disable tool calls for this step.
    None,
    /// Require the model to call at least one tool.
    Required,
    /// Require the model to call the named tool.
    Tool(String),
}

impl ToolChoice {
    /// Require the model to call any available tool.
    #[must_use]
    pub fn required() -> Self {
        Self::Required
    }

    /// Require the model to call the tool named `name`.
    #[must_use]
    pub fn tool(name: impl Into<String>) -> Self {
        Self::Tool(name.into())
    }

    /// Whether this choice forces a tool call (`Required` or `Tool`).
    #[must_use]
    pub fn is_forced(&self) -> bool {
        matches!(self, Self::Required | Self::Tool(_))
    }
}

/// Provider-native server-executed tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderTool {
    /// Web search executed by the provider.
    WebSearch {
        /// Optional maximum number of searches per turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        /// Optional allow-list of domains.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_domains: Vec<String>,
        /// Optional deny-list of domains.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocked_domains: Vec<String>,
    },
    /// Web page fetching executed by the provider.
    WebFetch {
        /// Optional maximum number of fetches per turn.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_uses: Option<u32>,
        /// Optional allow-list of domains.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        allowed_domains: Vec<String>,
    },
    /// Sandboxed code execution provided by the provider.
    CodeExecution,
    /// Provider-managed file / vector store search.
    FileSearch {
        /// Provider vector store IDs to search.
        store_ids: Vec<String>,
    },
}

impl ProviderTool {
    /// Create a provider-native web search tool.
    #[must_use]
    pub fn web_search() -> Self {
        Self::WebSearch {
            max_uses: None,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
        }
    }

    /// Create a provider-native web fetch tool.
    #[must_use]
    pub fn web_fetch() -> Self {
        Self::WebFetch {
            max_uses: None,
            allowed_domains: Vec::new(),
        }
    }

    /// Create a provider-native code execution tool.
    #[must_use]
    pub fn code_execution() -> Self {
        Self::CodeExecution
    }

    /// Create a provider-native file search tool over `store_ids`.
    #[must_use]
    pub fn file_search<I, S>(store_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::FileSearch {
            store_ids: store_ids.into_iter().map(Into::into).collect(),
        }
    }

    /// Limit maximum uses on `WebSearch` or `WebFetch`.
    #[must_use]
    pub fn max_uses(mut self, max: u32) -> Self {
        match &mut self {
            Self::WebSearch { max_uses, .. } | Self::WebFetch { max_uses, .. } => {
                *max_uses = Some(max);
            }
            Self::CodeExecution | Self::FileSearch { .. } => {}
        }
        self
    }

    /// Restrict `WebSearch` or `WebFetch` to `domains`.
    #[must_use]
    pub fn allow_domains<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        match &mut self {
            Self::WebSearch { allowed_domains, .. } | Self::WebFetch { allowed_domains, .. } => {
                *allowed_domains = domains.into_iter().map(Into::into).collect();
            }
            Self::CodeExecution | Self::FileSearch { .. } => {}
        }
        self
    }

    /// The logical name used when filtering tools by name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::WebSearch { .. } => "web_search",
            Self::WebFetch { .. } => "web_fetch",
            Self::CodeExecution => "code_execution",
            Self::FileSearch { .. } => "file_search",
        }
    }
}

/// Wire-level tool definition sent to a [`TextProvider`](super::TextProvider).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolDefinition {
    /// A JSON-schema function tool.
    Function {
        /// Tool name.
        name: String,
        /// Description shown to the model.
        description: String,
        /// JSON Schema for the tool's input object.
        parameters: Value,
        /// Request strict schema adherence where supported by the provider.
        #[serde(default)]
        strict: bool,
    },
    /// A provider-native server tool.
    Provider(ProviderTool),
}

impl ToolDefinition {
    /// The tool's name.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Function { name, .. } => name,
            Self::Provider(tool) => tool.name(),
        }
    }
}

/// Indication that a tool call requires human approval before execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    /// Optional human-readable reason explaining why approval is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Approval {
    /// Require approval, optionally stating why.
    #[must_use]
    pub fn required(reason: impl Into<Option<String>>) -> Self {
        Self { reason: reason.into() }
    }
}

impl From<&str> for Approval {
    fn from(reason: &str) -> Self {
        Self::required(Some(reason.to_owned()))
    }
}

impl From<String> for Approval {
    fn from(reason: String) -> Self {
        Self::required(Some(reason))
    }
}

impl From<Option<String>> for Approval {
    fn from(reason: Option<String>) -> Self {
        Self::required(reason)
    }
}

/// A tool call paused awaiting a human approval decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    /// The tool call ID.
    pub id: String,
    /// The tool name.
    pub tool: String,
    /// The JSON arguments proposed by the model.
    pub arguments: Value,
    /// Optional reason why approval was requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A human decision for one [`PendingApproval`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Decision {
    /// Run the tool with the model's original arguments.
    Approve,
    /// Run the tool with edited JSON arguments.
    Edit {
        /// Replacement JSON arguments.
        arguments: Value,
    },
    /// Reject the tool call and return an optional explanation to the model.
    Reject {
        /// Optional rejection message sent back as the tool result.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl Decision {
    /// Approve the pending tool call.
    #[must_use]
    pub fn approve() -> Self {
        Self::Approve
    }

    /// Approve the pending tool call with modified arguments.
    #[must_use]
    pub fn edit(arguments: Value) -> Self {
        Self::Edit { arguments }
    }

    /// Reject the pending tool call with a reason sent back to the model. Pass `""` for a bare
    /// rejection that stops the loop without calling the model again.
    #[must_use]
    pub fn reject(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self::Reject {
            reason: (!reason.trim().is_empty()).then_some(reason),
        }
    }
}

/// A set of human approval decisions keyed by tool call ID (with optional wildcard fallback).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Decisions {
    /// Explicit per-tool-call decisions.
    pub by_id: BTreeMap<String, Decision>,
    /// Optional fallback decision for any pending call not listed in `by_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<Decision>,
}

impl Decisions {
    /// Create an empty decision set to populate with [`with`](Self::with).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Approve a single tool call by ID.
    #[must_use]
    pub fn approve(tool_call_id: impl Into<String>) -> Self {
        Self::new().with(tool_call_id, Decision::Approve)
    }

    /// Reject a single tool call by ID.
    #[must_use]
    pub fn reject(tool_call_id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::new().with(tool_call_id, Decision::reject(reason))
    }

    /// Approve a single tool call with edited arguments.
    #[must_use]
    pub fn edit(tool_call_id: impl Into<String>, arguments: Value) -> Self {
        Self::new().with(tool_call_id, Decision::edit(arguments))
    }

    /// Approve every pending tool call.
    #[must_use]
    pub fn approve_all() -> Self {
        Self {
            by_id: BTreeMap::new(),
            fallback: Some(Decision::Approve),
        }
    }

    /// Reject every pending tool call.
    #[must_use]
    pub fn reject_all(reason: impl Into<String>) -> Self {
        Self {
            by_id: BTreeMap::new(),
            fallback: Some(Decision::reject(reason)),
        }
    }

    /// Add a decision for `tool_call_id`.
    #[must_use]
    pub fn with(mut self, tool_call_id: impl Into<String>, decision: Decision) -> Self {
        self.by_id.insert(tool_call_id.into(), decision);
        self
    }

    /// Approve any remaining pending calls not explicitly listed.
    #[must_use]
    pub fn approve_remaining(mut self) -> Self {
        self.fallback = Some(Decision::Approve);
        self
    }

    /// Reject any remaining pending calls not explicitly listed.
    #[must_use]
    pub fn reject_remaining(mut self, reason: impl Into<String>) -> Self {
        self.fallback = Some(Decision::reject(reason));
        self
    }

    /// Look up the decision for `tool_call_id`.
    #[must_use]
    pub fn decision_for(&self, tool_call_id: &str) -> Option<&Decision> {
        self.by_id.get(tool_call_id).or(self.fallback.as_ref())
    }
}

impl From<std::collections::HashMap<String, Decision>> for Decisions {
    fn from(by_id: std::collections::HashMap<String, Decision>) -> Self {
        Self {
            by_id: by_id.into_iter().collect(),
            fallback: None,
        }
    }
}

impl From<BTreeMap<String, Decision>> for Decisions {
    fn from(by_id: BTreeMap<String, Decision>) -> Self {
        Self { by_id, fallback: None }
    }
}

impl<K: Into<String>> FromIterator<(K, Decision)> for Decisions {
    fn from_iter<T: IntoIterator<Item = (K, Decision)>>(iter: T) -> Self {
        Self {
            by_id: iter.into_iter().map(|(k, v)| (k.into(), v)).collect(),
            fallback: None,
        }
    }
}

/// Information passed to a custom `repair_tool_call` hook when a model emits an unknown tool name
/// or invalid tool arguments.
#[derive(Debug, Clone)]
pub struct FailedToolCall {
    /// The tool call produced by the model.
    pub tool_call: ToolCall,
    /// Why the call failed (`NoSuchTool` or `InvalidInput`).
    pub kind: FailedToolCallKind,
    /// Human-readable description of the failure.
    pub error: String,
    /// Available tool definitions for the current step.
    pub available_tools: Vec<ToolDefinition>,
}

/// Classification of a [`FailedToolCall`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedToolCallKind {
    /// The model called a tool name not in the active tool set.
    NoSuchTool,
    /// The tool's arguments failed deserialization or validation.
    InvalidInput,
}

type ToolHandler<A> = Arc<dyn for<'a> Fn(&'a A, ToolContext, Value) -> BoxFuture<'a, Result<ToolOutput>> + Send + Sync>;
type InputValidator = Arc<dyn Fn(&Value) -> Result<()> + Send + Sync>;
type ApprovalChecker<A> = Arc<dyn Fn(&A, &Value) -> Option<Approval> + Send + Sync>;

/// One tool usable by an agent `A`: a `#[tool]` function, a dynamic runtime tool, a client-only
/// tool without an execute handler, or a provider-native tool.
pub struct Tool<A: ?Sized> {
    pub(crate) kind: ToolKind<A>,
}

pub(crate) enum ToolKind<A: ?Sized> {
    Function {
        name: String,
        description: String,
        parameters: Value,
        strict: bool,
        sequential: bool,
        handler: Option<ToolHandler<A>>,
        input_validator: Option<InputValidator>,
        approval: Option<ApprovalChecker<A>>,
    },
    Provider(ProviderTool),
}

impl<A: ?Sized> Clone for Tool<A> {
    fn clone(&self) -> Self {
        match &self.kind {
            ToolKind::Function {
                name,
                description,
                parameters,
                strict,
                sequential,
                handler,
                input_validator,
                approval,
            } => Self {
                kind: ToolKind::Function {
                    name: name.clone(),
                    description: description.clone(),
                    parameters: parameters.clone(),
                    strict: *strict,
                    sequential: *sequential,
                    handler: handler.clone(),
                    input_validator: input_validator.clone(),
                    approval: approval.clone(),
                },
            },
            ToolKind::Provider(provider) => Self {
                kind: ToolKind::Provider(provider.clone()),
            },
        }
    }
}

impl<A: ?Sized> fmt::Debug for Tool<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ToolKind::Function {
                name,
                strict,
                sequential,
                handler,
                ..
            } => formatter
                .debug_struct("Tool")
                .field("name", name)
                .field("strict", strict)
                .field("sequential", sequential)
                .field("has_execute", &handler.is_some())
                .finish_non_exhaustive(),
            ToolKind::Provider(tool) => formatter.debug_tuple("ProviderTool").field(tool).finish(),
        }
    }
}

impl<A: ?Sized> Tool<A> {
    /// Construct a tool backed by an async function (used by `#[tool]`).
    #[doc(hidden)]
    pub fn __from_fn<F>(name: impl Into<String>, description: impl Into<String>, parameters: Value, handler: F) -> Self
    where
        F: for<'a> Fn(&'a A, ToolContext, Value) -> BoxFuture<'a, Result<ToolOutput>> + Send + Sync + 'static,
    {
        Self {
            kind: ToolKind::Function {
                name: name.into(),
                description: description.into(),
                parameters,
                strict: false,
                sequential: false,
                handler: Some(Arc::new(handler)),
                input_validator: None,
                approval: None,
            },
        }
    }

    /// Check a call's input before it is approved or executed (used by `#[tool]`).
    #[doc(hidden)]
    #[must_use]
    pub fn __validate_input_with<F>(mut self, validator: F) -> Self
    where
        F: Fn(&Value) -> Result<()> + Send + Sync + 'static,
    {
        if let ToolKind::Function { input_validator, .. } = &mut self.kind {
            *input_validator = Some(Arc::new(validator));
        }
        self
    }

    /// Create a dynamic tool defined at runtime (such as an MCP tool or user-configured webhook).
    pub fn dynamic<F, Fut>(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
        handler: F,
    ) -> Self
    where
        F: Fn(ToolContext, Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<ToolOutput>> + Send + 'static,
    {
        let handler = Arc::new(handler);
        Self::__from_fn(name, description, parameters, move |_agent, ctx, input| {
            let handler = Arc::clone(&handler);
            Box::pin(async move { handler(ctx, input).await })
        })
    }

    /// Create a client-side tool with no server execute handler. Calling it pauses the loop with
    /// [`StoppedBy::ToolWithoutExecute`](super::StoppedBy::ToolWithoutExecute).
    #[must_use]
    pub fn client(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            kind: ToolKind::Function {
                name: name.into(),
                description: description.into(),
                parameters,
                strict: false,
                sequential: false,
                handler: None,
                input_validator: None,
                approval: None,
            },
        }
    }

    /// Wrap a [`ProviderTool`] so it can be added to [`Tools<A>`].
    #[must_use]
    pub fn provider(tool: ProviderTool) -> Self {
        Self {
            kind: ToolKind::Provider(tool),
        }
    }

    /// Mark whether this tool must run sequentially instead of concurrently with sibling calls.
    #[must_use]
    pub fn sequential(mut self, sequential: bool) -> Self {
        if let ToolKind::Function { sequential: slot, .. } = &mut self.kind {
            *slot = sequential;
        }
        self
    }

    /// Mark whether this tool requests strict JSON Schema adherence from the provider.
    #[must_use]
    pub fn strict(mut self, strict: bool) -> Self {
        if let ToolKind::Function { strict: slot, .. } = &mut self.kind {
            *slot = strict;
        }
        self
    }

    /// Require human approval before executing this tool.
    #[must_use]
    pub fn require_approval(mut self, reason: impl Into<Approval>) -> Self {
        let approval_req = reason.into();
        if let ToolKind::Function { approval, .. } = &mut self.kind {
            *approval = Some(Arc::new(move |_, _| Some(approval_req.clone())));
        }
        self
    }

    /// Require human approval dynamically when `predicate` returns `Some(Approval)`.
    #[must_use]
    pub fn require_approval_when<F>(mut self, predicate: F) -> Self
    where
        F: Fn(&A, &Value) -> Option<Approval> + Send + Sync + 'static,
    {
        if let ToolKind::Function { approval, .. } = &mut self.kind {
            *approval = Some(Arc::new(predicate));
        }
        self
    }

    /// Disable approval gating on this tool.
    #[must_use]
    pub fn without_approval(mut self) -> Self {
        if let ToolKind::Function { approval, .. } = &mut self.kind {
            *approval = None;
        }
        self
    }

    /// The tool's name.
    #[must_use]
    pub fn name(&self) -> &str {
        match &self.kind {
            ToolKind::Function { name, .. } => name,
            ToolKind::Provider(tool) => tool.name(),
        }
    }

    /// The wire [`ToolDefinition`] sent to the provider.
    #[must_use]
    pub fn definition(&self) -> ToolDefinition {
        match &self.kind {
            ToolKind::Function {
                name,
                description,
                parameters,
                strict,
                ..
            } => ToolDefinition::Function {
                name: name.clone(),
                description: description.clone(),
                parameters: parameters.clone(),
                strict: *strict,
            },
            ToolKind::Provider(tool) => ToolDefinition::Provider(tool.clone()),
        }
    }

    pub(crate) fn is_sequential(&self) -> bool {
        matches!(self.kind, ToolKind::Function { sequential: true, .. })
    }

    pub(crate) fn has_execute(&self) -> bool {
        matches!(self.kind, ToolKind::Function { handler: Some(_), .. })
    }

    pub(crate) fn validate_input(&self, input: &Value) -> Result<()> {
        match &self.kind {
            ToolKind::Function {
                name,
                handler: Some(_),
                input_validator,
                ..
            } => {
                reject_unparsed_input(name, input)?;
                input_validator.as_ref().map_or(Ok(()), |validate| validate(input))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn check_approval(&self, agent: &A, arguments: &Value) -> Option<Approval> {
        match &self.kind {
            ToolKind::Function {
                approval: Some(check), ..
            } => check(agent, arguments),
            _ => None,
        }
    }

    pub(crate) async fn execute(&self, agent: &A, ctx: ToolContext, input: Value) -> Result<ToolOutput> {
        match &self.kind {
            ToolKind::Function {
                name,
                handler: Some(handler),
                ..
            } => {
                reject_unparsed_input(name, &input)?;
                handler(agent, ctx, input).await
            }
            ToolKind::Function {
                name, handler: None, ..
            } => Err(Error::msg(format!("tool `{name}` has no server execute handler"))),
            ToolKind::Provider(tool) => Err(Error::msg(format!(
                "provider tool `{}` is executed by the provider, not locally",
                tool.name()
            ))),
        }
    }
}

impl<A: Send + Sync + 'static> Tool<A> {
    pub(crate) fn map_agent<B: ?Sized + 'static>(self, convert: impl Fn(&B) -> A + Send + Sync + 'static) -> Tool<B> {
        let convert = Arc::new(convert);
        match self.kind {
            ToolKind::Function {
                name,
                description,
                parameters,
                strict,
                sequential,
                handler,
                input_validator,
                approval,
            } => {
                let handler = handler.map(|handler| -> ToolHandler<B> {
                    let convert = Arc::clone(&convert);
                    Arc::new(move |agent: &B, ctx, input| {
                        let mapped = convert(agent);
                        let handler = Arc::clone(&handler);
                        Box::pin(async move { handler(&mapped, ctx, input).await })
                    })
                });
                let approval = approval.map(|check| -> ApprovalChecker<B> {
                    let convert = Arc::clone(&convert);
                    Arc::new(move |agent: &B, args| {
                        let mapped = convert(agent);
                        check(&mapped, args)
                    })
                });
                Tool {
                    kind: ToolKind::Function {
                        name,
                        description,
                        parameters,
                        strict,
                        sequential,
                        handler,
                        input_validator,
                        approval,
                    },
                }
            }
            ToolKind::Provider(provider) => Tool {
                kind: ToolKind::Provider(provider),
            },
        }
    }
}

/// Reject arguments that aren't valid JSON, which providers pass through as the raw string.
fn reject_unparsed_input(tool: &str, input: &Value) -> Result<()> {
    if input.as_str().is_some_and(|raw| !raw.trim().is_empty()) {
        return Err(__invalid_tool_validation(
            tool,
            &["the arguments must be a JSON object".to_owned()],
        ));
    }

    Ok(())
}

/// An ordered set of [`Tool<A>`] bound to agent `A`.
pub struct Tools<A: ?Sized> {
    items: Vec<Tool<A>>,
}

impl<A: ?Sized> Default for Tools<A> {
    fn default() -> Self {
        Self { items: Vec::new() }
    }
}

impl<A: ?Sized> Clone for Tools<A> {
    fn clone(&self) -> Self {
        Self {
            items: self.items.clone(),
        }
    }
}

impl<A: ?Sized> fmt::Debug for Tools<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_list().entries(&self.items).finish()
    }
}

impl<A: ?Sized> Tools<A> {
    /// An empty tool set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one tool (a [`Tool<A>`], a [`ProviderTool`], or anything implementing [`IntoTool<A>`])
    /// to the set, returning the updated set.
    #[must_use]
    pub fn with(mut self, tool: impl IntoTool<A>) -> Self {
        self.items.push(tool.into_tool());
        self
    }

    /// Push one tool in place.
    pub fn push(&mut self, tool: impl IntoTool<A>) -> &mut Self {
        self.items.push(tool.into_tool());
        self
    }

    /// Add a `#[tool]` descriptor to the set.
    #[must_use]
    pub fn add_fn<T: __ToolFactory<A>>(self) -> Self {
        self.with(T::build())
    }

    /// Whether the set has no tools.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// How many tools are in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Find a tool by name.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&Tool<A>> {
        self.items.iter().find(|tool| tool.name() == name)
    }

    /// All tools in order.
    #[must_use]
    pub fn as_slice(&self) -> &[Tool<A>] {
        &self.items
    }

    /// The wire definitions for all tools in this set.
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.items.iter().map(Tool::definition).collect()
    }
}

impl<A: Send + Sync + 'static> Tools<A> {
    pub(crate) fn map_agent<B: ?Sized + 'static>(
        self,
        convert: impl Fn(&B) -> A + Clone + Send + Sync + 'static,
    ) -> Tools<B> {
        Tools {
            items: self
                .items
                .into_iter()
                .map(|tool| tool.map_agent(convert.clone()))
                .collect(),
        }
    }
}

impl<A: ?Sized> From<ProviderTool> for Tool<A> {
    fn from(tool: ProviderTool) -> Self {
        Self::provider(tool)
    }
}

#[cfg(feature = "database")]
type SimilarityQueryHook<M> = Arc<dyn Fn(crate::db::Builder<M>) -> crate::db::Builder<M> + Send + Sync>;

/// Builder for a typed model similarity search tool created by [`tools::similarity_search`].
#[cfg(feature = "database")]
pub struct SimilaritySearch<M: crate::model::Model, T: crate::model::__Vector> {
    column: crate::model::Column<M, T>,
    name: String,
    description: String,
    min_similarity: f64,
    limit: u64,
    query_hook: Option<SimilarityQueryHook<M>>,
}

#[cfg(feature = "database")]
impl<M: crate::model::Model, T: crate::model::__Vector> fmt::Debug for SimilaritySearch<M, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SimilaritySearch")
            .field("name", &self.name)
            .field("min_similarity", &self.min_similarity)
            .field("limit", &self.limit)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "database")]
impl<M: crate::model::Model, T: crate::model::__Vector> SimilaritySearch<M, T> {
    /// Override the tool's name exposed to the model (defaults to `"similarity_search"`).
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Override the tool description shown to the model.
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    /// Set the minimum cosine similarity threshold (between `0.0` and `1.0`, defaults to `0.6`).
    #[must_use]
    pub fn min_similarity(mut self, min_similarity: f64) -> Self {
        self.min_similarity = min_similarity;
        self
    }

    /// Set the maximum number of matching records returned (defaults to `10`).
    #[must_use]
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }

    /// Customize the underlying model query (for example, to scope results to a tenant or
    /// published records).
    #[must_use]
    pub fn query<F>(mut self, customize: F) -> Self
    where
        F: Fn(crate::db::Builder<M>) -> crate::db::Builder<M> + Send + Sync + 'static,
    {
        self.query_hook = Some(Arc::new(customize));
        self
    }
}

#[cfg(feature = "database")]
impl<A: ?Sized, M, T> From<SimilaritySearch<M, T>> for Tool<A>
where
    M: crate::model::Model + Serialize + Send + Sync + 'static,
    T: crate::model::__Vector + Default + Send + Sync + 'static,
{
    fn from(search: SimilaritySearch<M, T>) -> Self {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query to match against stored embeddings."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        let column = search.column;
        let min_similarity = search.min_similarity;
        let limit = search.limit;
        let query_hook = search.query_hook;

        Tool::dynamic(search.name, search.description, schema, move |_ctx, input| {
            let query_hook = query_hook.clone();
            async move {
                let query = input
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let mut builder = crate::model::__query::<M>()
                    .similar_to(column, query, min_similarity)
                    .limit(limit);
                if let Some(hook) = &query_hook {
                    builder = hook(builder);
                }
                let mut results = Vec::new();
                for mut row in builder.get().await? {
                    // Clear the vector before serialization, even if Serde renames the field.
                    *column.__get_mut(&mut row) = T::default();
                    let mut result = serde_json::to_value(row)?;
                    if let Some(fields) = result.as_object_mut() {
                        fields.remove(column.name());
                    }
                    results.push(result);
                }
                Ok(ToolOutput::Json(serde_json::Value::Array(results)))
            }
        })
    }
}

/// Helper constructors for provider-native tools, sub-agent tools, and similarity search tools.
pub mod tools_helpers {
    use std::future::Future;

    use serde::Serialize;
    use serde_json::json;

    #[cfg(feature = "database")]
    use super::SimilaritySearch;
    use super::{ProviderTool, Tool, ToolOutput};
    use crate::Result;
    use crate::ai::agent::Agent;

    /// A provider-native web search tool.
    #[must_use]
    pub fn web_search() -> ProviderTool {
        ProviderTool::web_search()
    }

    /// A provider-native web fetch tool.
    #[must_use]
    pub fn web_fetch() -> ProviderTool {
        ProviderTool::web_fetch()
    }

    /// A provider-native code execution tool.
    #[must_use]
    pub fn code_execution() -> ProviderTool {
        ProviderTool::code_execution()
    }

    /// A provider-native file search tool.
    #[must_use]
    pub fn file_search<I, S>(store_ids: I) -> ProviderTool
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        ProviderTool::file_search(store_ids)
    }

    /// Wrap another [`Agent`] as a callable tool.
    pub fn agent<Parent, Child, F>(name: impl Into<String>, description: impl Into<String>, build: F) -> Tool<Parent>
    where
        Parent: ?Sized,
        Child: Agent + 'static,
        Child::Output: serde::Serialize,
        F: Fn() -> Child + Send + Sync + 'static,
    {
        let schema = json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The prompt or task to hand to the sub-agent."
                }
            },
            "required": ["prompt"],
            "additionalProperties": false
        });

        Tool::dynamic(name, description, schema, move |_ctx, input| {
            let child = build();
            async move {
                let prompt = input
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let response = child.prompt(prompt).await?;
                let value = serde_json::to_value(&response.output)?;
                Ok(match value {
                    serde_json::Value::String(text) => ToolOutput::Text(text),
                    other => ToolOutput::Json(other),
                })
            }
        })
    }

    /// Search a model's vector column, such as `Document::embedding`. The tool omits that
    /// column from the records it sends to the agent.
    #[cfg(feature = "database")]
    #[must_use]
    pub fn similarity_search<M, T>(column: crate::model::Column<M, T>) -> SimilaritySearch<M, T>
    where
        M: crate::model::Model + Serialize + Send + Sync + 'static,
        T: crate::model::__Vector + Send + Sync + 'static,
    {
        SimilaritySearch {
            column,
            name: "similarity_search".to_owned(),
            description: "Search for records similar to the given query.".to_owned(),
            min_similarity: 0.6,
            limit: 10,
            query_hook: None,
        }
    }

    /// Build a similarity search tool backed by a custom async search closure.
    pub fn similarity_search_using<A, F, Fut, R>(
        name: impl Into<String>,
        description: impl Into<String>,
        search: F,
    ) -> Tool<A>
    where
        A: ?Sized,
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R>> + Send + 'static,
        R: Serialize,
    {
        let schema = json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "The search query to match against stored embeddings."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        });
        let search = std::sync::Arc::new(search);

        Tool::dynamic(name, description, schema, move |_ctx, input| {
            let search = std::sync::Arc::clone(&search);
            async move {
                let query = input
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let results = search(query).await?;
                let value = serde_json::to_value(&results)?;
                Ok(match value {
                    serde_json::Value::String(text) => ToolOutput::Text(text),
                    other => ToolOutput::Json(other),
                })
            }
        })
    }
}

/// Value that can be turned into a [`Tool<A>`] for [`Tools::with`], [`PendingPrompt::tool`](super::PendingPrompt::tool),
/// or `ai::tools![..]`.
///
/// Implemented for [`Tool<A>`], [`ProviderTool`], and any type implementing `Into<Tool<A>>`.
pub trait IntoTool<A: ?Sized> {
    /// Convert this value into a [`Tool<A>`].
    fn into_tool(self) -> Tool<A>;
}

impl<A: ?Sized, T: Into<Tool<A>>> IntoTool<A> for T {
    fn into_tool(self) -> Tool<A> {
        self.into()
    }
}

/// Internal bridge generated by `#[tool]`.
#[doc(hidden)]
pub trait __ToolFactory<A: ?Sized> {
    /// The tool's wire name.
    const NAME: &'static str;
    /// Construct the tool descriptor.
    fn build() -> Tool<A>;
}

fn serialize_tool_value<T: Serialize>(value: &T) -> Result<ToolOutput> {
    let json = serde_json::to_value(value)?;
    Ok(match json {
        Value::String(text) => ToolOutput::Text(text),
        other => ToolOutput::Json(other),
    })
}

/// Internal autoref bridge: `Result<ToolOutput, E>` converts directly without re-serializing.
#[doc(hidden)]
pub trait __IntoToolOutputResultDirect {
    fn __into_tool_output(self) -> Result<ToolOutput>;
}

impl<E: Into<Error>> __IntoToolOutputResultDirect for &&&&std::cell::Cell<Option<std::result::Result<ToolOutput, E>>> {
    fn __into_tool_output(self) -> Result<ToolOutput> {
        self.take().expect("tool output slot populated").map_err(Into::into)
    }
}

/// Internal autoref bridge: `Result<T, E>` where `T: Serialize` serializes into [`ToolOutput`].
#[doc(hidden)]
pub trait __IntoToolOutputResultSerialize {
    fn __into_tool_output(self) -> Result<ToolOutput>;
}

impl<T: Serialize, E: Into<Error>> __IntoToolOutputResultSerialize
    for &&&std::cell::Cell<Option<std::result::Result<T, E>>>
{
    fn __into_tool_output(self) -> Result<ToolOutput> {
        let value = self.take().expect("tool output slot populated").map_err(Into::into)?;
        serialize_tool_value(&value)
    }
}

/// Internal autoref bridge: infallible `ToolOutput` converts directly without re-serializing.
#[doc(hidden)]
pub trait __IntoToolOutputValueDirect {
    fn __into_tool_output(self) -> Result<ToolOutput>;
}

impl __IntoToolOutputValueDirect for &&std::cell::Cell<Option<ToolOutput>> {
    fn __into_tool_output(self) -> Result<ToolOutput> {
        Ok(self.take().expect("tool output slot populated"))
    }
}

/// Internal autoref bridge: infallible `T: Serialize` converts into [`ToolOutput::Text`] or [`ToolOutput::Json`].
#[doc(hidden)]
pub trait __IntoToolOutputValueSerialize {
    fn __into_tool_output(self) -> Result<ToolOutput>;
}

impl<T: Serialize> __IntoToolOutputValueSerialize for &std::cell::Cell<Option<T>> {
    fn __into_tool_output(self) -> Result<ToolOutput> {
        let value = self.take().expect("tool output slot populated");
        serialize_tool_value(&value)
    }
}

/// Internal helper for `#[tool(approve = predicate)]` accepting `bool`, `Option<Approval>`, or `Option<String>`.
#[doc(hidden)]
pub trait __IntoApproval {
    fn into_approval(self) -> Option<Approval>;
}

impl __IntoApproval for bool {
    fn into_approval(self) -> Option<Approval> {
        self.then(|| Approval::required(None))
    }
}

impl __IntoApproval for Option<Approval> {
    fn into_approval(self) -> Option<Approval> {
        self
    }
}

impl __IntoApproval for Option<String> {
    fn into_approval(self) -> Option<Approval> {
        self.map(|reason| Approval::required(Some(reason)))
    }
}

impl __IntoApproval for Option<&'static str> {
    fn into_approval(self) -> Option<Approval> {
        self.map(|reason| Approval::required(Some(reason.to_owned())))
    }
}

#[doc(hidden)]
pub fn __invalid_tool_input(tool: &str, field: &str, error: &serde_json::Error) -> Error {
    Error::new(
        422,
        InvalidToolInput {
            tool: tool.to_owned(),
            message: format!("invalid argument `{field}` for tool `{tool}`: {error}"),
        },
    )
}

#[doc(hidden)]
pub fn __missing_tool_input(tool: &str, field: &str) -> Error {
    Error::new(
        422,
        InvalidToolInput {
            tool: tool.to_owned(),
            message: format!("missing required argument `{field}` for tool `{tool}`"),
        },
    )
}

#[doc(hidden)]
pub fn __invalid_tool_validation(tool: &str, errors: &[String]) -> Error {
    Error::new(
        422,
        InvalidToolInput {
            tool: tool.to_owned(),
            message: format!("invalid arguments for tool `{tool}`: {}", errors.join("; ")),
        },
    )
}

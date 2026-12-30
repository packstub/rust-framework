//! Messages, multimodal content parts, attachments, token usage, finish reasons, and citations.

use std::ops::Add;
use std::path::Path;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::media::{extension_for_mime, mime_essence};
use super::tool::{ToolCall, ToolOutput, ToolResult};
use crate::error::ErrorContext as _;
use crate::{Error, Result};

/// The speaker role of a [`Message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A system or developer instruction message.
    System,
    /// A user message.
    User,
    /// A model (assistant) reply.
    Assistant,
    /// Tool results or tool approval responses returned to the model.
    Tool,
}

/// A message in a conversation sent to or returned by a model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Who produced this message.
    pub role: Role,
    /// Ordered content parts (text, reasoning, attachments, tool calls, tool results, approvals).
    pub content: Vec<ContentPart>,
    /// Opaque provider replay blocks (such as Anthropic content blocks or OpenAI reasoning items)
    /// carried across multi-step tool loops.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replay_blocks: Vec<ReplayBlock>,
    /// Which provider produced `replay_blocks`, so blocks aren't replayed to an incompatible provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_provider: Option<String>,
}

impl Message {
    /// Create a system message.
    #[must_use]
    pub fn system(text: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: vec![ContentPart::Text { text: text.into() }],
            replay_blocks: Vec::new(),
            replay_provider: None,
        }
    }

    /// Create a user message from text.
    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: vec![ContentPart::Text { text: text.into() }],
            replay_blocks: Vec::new(),
            replay_provider: None,
        }
    }

    /// Create a user message with text and attachments.
    #[must_use]
    pub fn user_with_attachments(text: impl Into<String>, attachments: Vec<Attachment>) -> Self {
        let mut content = Vec::with_capacity(attachments.len() + 1);
        let text = text.into();
        if !text.is_empty() {
            content.push(ContentPart::Text { text });
        }
        for attachment in attachments {
            content.push(ContentPart::Attachment(attachment));
        }
        Self {
            role: Role::User,
            content,
            replay_blocks: Vec::new(),
            replay_provider: None,
        }
    }

    /// Create an assistant text message.
    #[must_use]
    pub fn assistant(text: impl Into<String>) -> Self {
        Self {
            role: Role::Assistant,
            content: vec![ContentPart::Text { text: text.into() }],
            replay_blocks: Vec::new(),
            replay_provider: None,
        }
    }

    /// Create an assistant message with text, reasoning, tool calls, and optional replay blocks.
    #[must_use]
    pub fn assistant_step(
        text: String,
        reasoning: String,
        tool_calls: Vec<ToolCall>,
        replay_blocks: Vec<ReplayBlock>,
        replay_provider: Option<String>,
    ) -> Self {
        let mut content = Vec::new();
        if !reasoning.is_empty() {
            content.push(ContentPart::Reasoning {
                text: reasoning,
                signature: None,
            });
        }
        if !text.is_empty() {
            content.push(ContentPart::Text { text });
        }
        for call in tool_calls {
            content.push(ContentPart::ToolCall(call));
        }
        Self {
            role: Role::Assistant,
            content,
            replay_blocks,
            replay_provider,
        }
    }

    /// Create a tool-result message carrying one or more tool results.
    #[must_use]
    pub fn tool_results(results: Vec<ToolResult>) -> Self {
        Self {
            role: Role::Tool,
            content: results.into_iter().map(ContentPart::ToolResult).collect(),
            replay_blocks: Vec::new(),
            replay_provider: None,
        }
    }

    /// Concatenate all text parts of this message.
    #[must_use]
    pub fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.content {
            if let ContentPart::Text { text } = part {
                out.push_str(text);
            }
        }
        out
    }

    /// All tool calls contained in this message.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|part| match part {
            ContentPart::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    /// All tool results contained in this message.
    pub fn tool_results_iter(&self) -> impl Iterator<Item = &ToolResult> {
        self.content.iter().filter_map(|part| match part {
            ContentPart::ToolResult(result) => Some(result),
            _ => None,
        })
    }

    /// All attachments contained in this message.
    pub fn attachments(&self) -> impl Iterator<Item = &Attachment> {
        self.content.iter().filter_map(|part| match part {
            ContentPart::Attachment(attachment) => Some(attachment),
            _ => None,
        })
    }

    /// Make attachments safe to store with a conversation. Uploads are read now because they don't
    /// outlive the request, and files on the default disk record its name so that changing the
    /// default later doesn't change which file they refer to.
    pub(crate) async fn prepare_attachments_for_storage(&mut self) -> Result<()> {
        for part in self.attachment_parts_mut() {
            let ContentPart::Attachment(attachment) = part else {
                continue;
            };

            match &mut attachment.source {
                AttachmentSource::Upload { .. } => attachment.resolve().await?,
                AttachmentSource::Storage { disk: disk @ None, .. } => {
                    *disk = Some(crate::config().filesystems.default.clone());
                }
                _ => {}
            }
        }

        Ok(())
    }

    pub(crate) async fn resolve_attachments(&mut self) -> Result<()> {
        for part in self.attachment_parts_mut() {
            if let ContentPart::Attachment(attachment) = part {
                attachment.resolve().await?;
            }
        }

        Ok(())
    }

    /// Resolve the attachments of a message loaded from a stored conversation, replacing each file
    /// that no longer exists with a note so one deleted file doesn't fail every later turn.
    pub(crate) async fn resolve_stored_attachments(&mut self) -> Result<()> {
        for part in self.attachment_parts_mut() {
            let ContentPart::Attachment(attachment) = &mut *part else {
                continue;
            };

            if let Err(error) = attachment.resolve().await {
                if !is_missing_file(&error) {
                    return Err(error);
                }

                let name = attachment.filename.as_deref().unwrap_or("file");
                crate::foundation::telemetry::logging(&error, || {
                    tracing::warn!(attachment = name, %error, "a stored conversation's attachment no longer exists");
                });
                let text = format!("[The attachment `{name}` is no longer available.]");
                *part = ContentPart::Text { text };
            }
        }

        Ok(())
    }

    /// The attachment parts of this message, including those inside tool results.
    fn attachment_parts_mut(&mut self) -> Vec<&mut ContentPart> {
        let mut attachments = Vec::new();
        for part in &mut self.content {
            match part {
                ContentPart::Attachment(_) => attachments.push(part),
                ContentPart::ToolResult(ToolResult {
                    output: ToolOutput::Content(parts),
                    ..
                }) => attachments.extend(
                    parts
                        .iter_mut()
                        .filter(|part| matches!(part, ContentPart::Attachment(_))),
                ),
                _ => {}
            }
        }

        attachments
    }
}

fn is_missing_file(error: &Error) -> bool {
    error.is::<crate::storage::NotFound>()
        || error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// One typed part inside a [`Message`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text content.
    Text {
        /// The text value.
        text: String,
    },
    /// Model reasoning / thinking content.
    Reasoning {
        /// The reasoning text.
        text: String,
        /// Optional provider signature for replaying reasoning blocks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// An image or document attachment.
    Attachment(Attachment),
    /// A tool call requested by the model.
    ToolCall(ToolCall),
    /// A tool result returned to the model.
    ToolResult(ToolResult),
    /// A tool call waiting for human approval.
    ToolApprovalRequest {
        /// Tool call ID awaiting approval.
        tool_call_id: String,
        /// Tool name.
        tool_name: String,
        /// Tool arguments.
        arguments: Value,
        /// Optional human-readable reason.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A human approval decision recorded for a pending tool call.
    ToolApprovalResponse {
        /// Tool call ID this decision answers.
        tool_call_id: String,
        /// Whether the call was approved.
        approved: bool,
        /// Optional reason when denied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// An opaque provider block preserved verbatim across steps (e.g. Anthropic `thinking` blocks or
/// OpenAI Responses reasoning items).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayBlock {
    /// Provider-specific JSON block.
    pub data: Value,
}

impl ReplayBlock {
    /// Wrap a raw provider JSON block.
    #[must_use]
    pub fn new(data: Value) -> Self {
        Self { data }
    }
}

/// An image or document attached to a user message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// MIME media type, such as `image/png` or `application/pdf`.
    pub media_type: String,
    /// Optional file name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Where the attachment's content comes from.
    pub source: AttachmentSource,
}

/// Source data for an [`Attachment`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttachmentSource {
    /// Base64-encoded bytes.
    Base64 {
        /// Standard base64 payload.
        data: String,
    },
    /// Remote HTTPS URL.
    Url {
        /// Publicly fetchable URL.
        url: String,
    },
    /// Local file path resolved relative to the application's base path when the request runs.
    Path {
        /// Relative or absolute file path.
        path: std::path::PathBuf,
    },
    /// File on a Laravel storage disk, read when the request runs.
    Storage {
        /// Optional named disk (`None` uses the default storage disk).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        disk: Option<String>,
        /// Path within the disk.
        path: String,
    },
    /// File uploaded in an HTTP request, read lazily when the AI call runs.
    #[serde(skip)]
    Upload {
        /// The uploaded temporary file.
        file: crate::http::UploadedFile,
    },
}

impl PartialEq for AttachmentSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Base64 { data: a }, Self::Base64 { data: b }) => a == b,
            (Self::Url { url: a }, Self::Url { url: b }) => a == b,
            (Self::Path { path: a }, Self::Path { path: b }) => a == b,
            (Self::Storage { disk: da, path: pa }, Self::Storage { disk: db, path: pb }) => da == db && pa == pb,
            (Self::Upload { file: a }, Self::Upload { file: b }) => a.path() == b.path(),
            _ => false,
        }
    }
}

impl Eq for AttachmentSource {}

impl Attachment {
    /// Attach raw bytes with an explicit MIME type.
    #[must_use]
    pub fn from_bytes(bytes: impl AsRef<[u8]>, media_type: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            filename: None,
            source: AttachmentSource::Base64 {
                data: base64::engine::general_purpose::STANDARD.encode(bytes.as_ref()),
            },
        }
    }

    /// Attach a remote URL with an explicit MIME type.
    #[must_use]
    pub fn from_url(url: impl Into<String>, media_type: impl Into<String>) -> Self {
        Self {
            media_type: media_type.into(),
            filename: None,
            source: AttachmentSource::Url { url: url.into() },
        }
    }

    /// Attach a file from disk relative to the application's base path, guessing its MIME type
    /// from its extension. The file is read when the prompt runs.
    #[must_use]
    pub fn from_path(path: impl Into<std::path::PathBuf>) -> Self {
        let path = path.into();
        let media_type = mime_guess::from_path(&path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned();
        let filename = path.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        Self {
            media_type,
            filename,
            source: AttachmentSource::Path { path },
        }
    }

    /// Attach a file from Laravel's default storage disk. The file is read when the prompt runs.
    #[must_use]
    pub fn from_storage(path: impl Into<String>) -> Self {
        Self::storage_attachment(None, path.into())
    }

    /// Attach a file from a named storage disk. The file is read when the prompt runs.
    #[must_use]
    pub fn from_storage_disk(disk: impl Into<String>, path: impl Into<String>) -> Self {
        Self::storage_attachment(Some(disk.into()), path.into())
    }

    fn storage_attachment(disk: Option<String>, path: String) -> Self {
        let media_type = mime_guess::from_path(&path)
            .first_or_octet_stream()
            .essence_str()
            .to_owned();
        let filename = Path::new(&path).file_name().and_then(|n| n.to_str()).map(str::to_owned);
        Self {
            media_type,
            filename,
            source: AttachmentSource::Storage { disk, path },
        }
    }

    /// Resolve a lazy `Path`, `Storage`, or `Upload` attachment into base64 bytes before sending it
    /// to a provider.
    pub(crate) async fn resolve(&mut self) -> Result<()> {
        let bytes = match &self.source {
            AttachmentSource::Base64 { .. } | AttachmentSource::Url { .. } => return Ok(()),
            AttachmentSource::Path { path } => {
                let resolved = crate::config().app.base_path.join(path);
                tokio::fs::read(&resolved)
                    .await
                    .with_context(|| format!("failed to read attachment `{}`", resolved.display()))?
            }
            AttachmentSource::Storage { disk: None, path } => crate::storage::get(path).await?.to_vec(),
            AttachmentSource::Storage { disk: Some(disk), path } => {
                crate::storage::disk(disk)?.get(path).await?.to_vec()
            }
            AttachmentSource::Upload { file } => file.bytes().await.map_err(|error| {
                Error::msg(format!(
                    "failed to read uploaded file `{}`: {error}",
                    file.client_name()
                ))
            })?,
        };

        self.source = AttachmentSource::Base64 {
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        };

        Ok(())
    }

    /// Decode raw bytes from an already-resolved `Base64` attachment.
    pub(crate) fn raw_bytes(&self) -> Result<Vec<u8>> {
        match &self.source {
            AttachmentSource::Base64 { data } => base64::engine::general_purpose::STANDARD
                .decode(data)
                .map_err(|error| Error::msg(format!("invalid base64 attachment payload: {error}"))),
            AttachmentSource::Url { .. } => Err(Error::msg(
                "remote URL attachments can't be sent directly as file bytes",
            )),
            AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
                Err(Error::msg("attachment was not resolved before reading bytes"))
            }
        }
    }

    /// Build a multipart upload part with a resolved filename and parameter-free MIME type.
    pub(crate) fn multipart_part(&self, fallback_stem: &str) -> Result<crate::http::client::Attachment> {
        let bytes = self.raw_bytes()?;
        let mime = mime_essence(&self.media_type);
        let filename = match self.filename.as_deref() {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => format!("{fallback_stem}.{}", extension_for_mime(&mime)),
        };
        let mut part = crate::http::client::Attachment::from_data(bytes, filename);
        if !mime.is_empty() {
            part = part.mime(mime);
        }
        Ok(part)
    }

    /// Attach a file uploaded in an HTTP request. The file is read lazily when the AI call runs.
    #[must_use]
    pub fn from_upload(upload: &crate::http::UploadedFile) -> Self {
        let filename = Some(upload.client_name().to_owned());
        let media_type = upload
            .content_type()
            .or_else(|| upload.client_content_type())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                mime_guess::from_path(upload.client_name())
                    .first_or_octet_stream()
                    .essence_str()
                    .to_owned()
            });
        Self {
            media_type,
            filename,
            source: AttachmentSource::Upload { file: upload.clone() },
        }
    }

    /// Set the display filename for this attachment.
    #[must_use]
    pub fn name(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// Override the MIME type for this attachment.
    #[must_use]
    pub fn content_type(mut self, media_type: impl Into<String>) -> Self {
        self.media_type = media_type.into();
        self
    }

    /// Whether this attachment's MIME type is an image (`image/*`).
    #[must_use]
    pub fn is_image(&self) -> bool {
        mime_essence(&self.media_type).starts_with("image/")
    }
}

impl From<crate::http::UploadedFile> for Attachment {
    fn from(upload: crate::http::UploadedFile) -> Self {
        Self::from_upload(&upload)
    }
}

impl From<&crate::http::UploadedFile> for Attachment {
    fn from(upload: &crate::http::UploadedFile) -> Self {
        Self::from_upload(upload)
    }
}

/// Token usage reported for a step or summed across an entire run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Total input (prompt) tokens, including cached tokens.
    pub input_tokens: u64,
    /// Total output (completion) tokens, including reasoning tokens.
    pub output_tokens: u64,
    /// Input tokens served from a prompt cache, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    /// Input tokens written to a prompt cache, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_input_tokens: Option<u64>,
    /// Output tokens spent on reasoning, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

impl Usage {
    /// Sum of input and output tokens.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Input tokens that were neither read from nor written to a prompt cache.
    #[must_use]
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_sub(self.cache_read_input_tokens.unwrap_or(0))
            .saturating_sub(self.cache_write_input_tokens.unwrap_or(0))
    }

    /// Add another [`Usage`] to this one, preserving `None` when neither reported an optional count.
    #[must_use]
    pub fn merge(&self, other: &Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_input_tokens: sum_opt(self.cache_read_input_tokens, other.cache_read_input_tokens),
            cache_write_input_tokens: sum_opt(self.cache_write_input_tokens, other.cache_write_input_tokens),
            reasoning_tokens: sum_opt(self.reasoning_tokens, other.reasoning_tokens),
        }
    }
}

impl Add for Usage {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        self.merge(&rhs)
    }
}

fn sum_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

/// Unified reason a provider step stopped generating.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Model completed its reply naturally or hit a stop sequence.
    #[default]
    Stop,
    /// Model requested one or more tool calls.
    ToolCalls,
    /// Model hit the output token limit.
    Length,
    /// Output was stopped by a content filter.
    ContentFilter,
    /// Provider indicated the step should continue (e.g. server-side tool loop pause).
    Continue,
    /// Provider reported an error.
    Error,
    /// Generation was cancelled or interrupted.
    Cancelled,
    /// Any other provider-specific reason.
    Unknown,
}

/// Why the multi-step generation loop terminated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedBy {
    /// The model finished without further tool calls.
    #[default]
    Model,
    /// A custom `stop_when` predicate returned `true`.
    StopCondition,
    /// The run reached its `max_steps` budget.
    MaxSteps,
    /// One or more tool calls require human approval before executing.
    Approval,
    /// A client-side tool without a server execute handler was called.
    ToolWithoutExecute,
    /// A step middleware returned `StepResult::stop()`.
    Middleware,
}

/// A source citation reported by a model or web search tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Citation {
    /// Cited URL.
    pub url: String,
    /// Optional source title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Optional quoted excerpt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_text: Option<String>,
}

/// Unified reasoning effort knob mapped to each provider's native setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    /// Leave reasoning at the provider's default for the chosen model.
    #[default]
    ProviderDefault,
    /// Disable extended reasoning where supported.
    None,
    /// Minimal reasoning budget.
    Minimal,
    /// Low reasoning budget.
    Low,
    /// Medium reasoning budget.
    Medium,
    /// High reasoning budget.
    High,
    /// Maximum reasoning budget.
    Max,
}

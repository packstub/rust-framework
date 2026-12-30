//! Typed AI errors matched via `error.is::<T>()` or `error.downcast_ref::<T>()`.

use std::time::Duration;

use super::message::Usage;
use crate::Error;
use crate::time::ExactDuration;

/// The provider rejected the request with a rate limit (`429`).
#[derive(Debug, Clone, thiserror::Error)]
#[error("AI provider `{provider}` rate limited the request: {message}")]
pub struct RateLimited {
    /// The provider name.
    pub provider: String,
    /// The provider's message.
    pub message: String,
    retry_after: Option<Duration>,
}

impl RateLimited {
    /// Create a rate-limit error.
    #[must_use]
    pub fn new(provider: impl Into<String>, message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            provider: provider.into(),
            message: message.into(),
            retry_after,
        }
    }

    /// How long the provider asked to wait before retrying, if it sent `Retry-After`.
    #[must_use]
    pub fn retry_after(&self) -> Option<ExactDuration> {
        self.retry_after.map(Into::into)
    }
}

/// The provider is temporarily overloaded (`503` / `529`).
#[derive(Debug, Clone, thiserror::Error)]
#[error("AI provider `{provider}` is overloaded: {message}")]
pub struct Overloaded {
    /// The provider name.
    pub provider: String,
    /// The provider's message.
    pub message: String,
    retry_after: Option<Duration>,
}

impl Overloaded {
    /// Create an overloaded error.
    #[must_use]
    pub fn new(provider: impl Into<String>, message: impl Into<String>, retry_after: Option<Duration>) -> Self {
        Self {
            provider: provider.into(),
            message: message.into(),
            retry_after,
        }
    }

    /// How long the provider asked to wait before retrying, if it sent `Retry-After`.
    #[must_use]
    pub fn retry_after(&self) -> Option<ExactDuration> {
        self.retry_after.map(Into::into)
    }
}

/// The provider rejected the request because account credits or quota are exhausted.
#[derive(Debug, Clone, thiserror::Error)]
#[error("AI provider `{provider}` has insufficient credits: {message}")]
pub struct InsufficientCredits {
    /// The provider name.
    pub provider: String,
    /// The provider's message.
    pub message: String,
}

impl InsufficientCredits {
    /// Create an insufficient-credits error.
    #[must_use]
    pub fn new(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            message: message.into(),
        }
    }
}

/// A provider returned an HTTP error or could not be reached.
#[derive(Debug, Clone, thiserror::Error)]
#[error("AI provider `{provider}` returned an error: {message}")]
pub struct ProviderError {
    /// The provider name.
    pub provider: String,
    /// HTTP status code, when the provider sent an HTTP response or a stream error maps to one.
    pub status: Option<u16>,
    /// Provider-reported error type or code (such as `invalid_request_error` or `api_error`), when present.
    pub code: Option<String>,
    /// Error message from the provider or transport.
    pub message: String,
    /// Whether this error is safe to fail over to another provider.
    pub failoverable: bool,
    /// Token usage reported with an unusable classification response.
    pub usage: Option<Usage>,
}

impl ProviderError {
    /// Create a provider error.
    #[must_use]
    pub fn new(
        provider: impl Into<String>,
        status: Option<u16>,
        message: impl Into<String>,
        failoverable: bool,
    ) -> Self {
        Self {
            provider: provider.into(),
            status,
            code: None,
            message: message.into(),
            failoverable,
            usage: None,
        }
    }

    /// Attach a provider-reported error type or code to this error.
    #[must_use]
    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        let code = code.into();
        if !code.is_empty() {
            self.code = Some(code);
        }
        self
    }
}

/// The model refused the request or returned structured output that failed parsing or validation.
#[derive(Debug, Clone, thiserror::Error)]
#[error("structured output failed validation: {reason}")]
pub struct InvalidOutput {
    /// The refusal message or the reason parsing or validation failed.
    pub reason: String,
    /// Raw text returned by the model.
    pub raw_text: String,
}

/// The loop reached its configured step limit without finishing.
#[derive(Debug, Clone, thiserror::Error)]
#[error("agent reached its limit of {max_steps} steps")]
pub struct TooManySteps {
    /// The step limit that was reached.
    pub max_steps: usize,
}

/// The model called a tool that isn't registered on the agent.
#[derive(Debug, Clone, thiserror::Error)]
#[error("unknown tool `{name}`")]
pub struct NoSuchTool {
    /// The tool name requested by the model.
    pub name: String,
}

/// Tool approval decisions didn't match the pending tool calls.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ApprovalMismatch {
    /// Description of the mismatch.
    pub message: String,
}

impl ApprovalMismatch {
    /// Wrap as a `409 Conflict` Laravel error.
    pub(crate) fn conflict(message: impl Into<String>) -> Error {
        Error::new(
            409,
            Self {
                message: message.into(),
            },
        )
    }
}

/// The selected provider does not support one of the supplied attachments (for example, remote URLs
/// on the Laravel Cloud AI gateway).
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct UnsupportedAttachment {
    /// The provider name.
    pub provider: String,
    /// Explanation of why the attachment is unsupported.
    pub message: String,
}

impl UnsupportedAttachment {
    /// Wrap as a `422 Unprocessable Entity` Laravel error.
    pub(crate) fn unprocessable(provider: impl Into<String>, message: impl Into<String>) -> Error {
        Error::new(
            422,
            Self {
                provider: provider.into(),
                message: message.into(),
            },
        )
    }
}

/// The run was cancelled before completing.
#[derive(Debug, Clone, thiserror::Error)]
#[error("AI run was cancelled")]
pub struct Cancelled;

/// Tool input failed deserialization or validation.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub(crate) struct InvalidToolInput {
    pub(crate) tool: String,
    pub(crate) message: String,
}

/// Whether an error should trigger provider failover.
pub(crate) fn is_failoverable(error: &Error) -> bool {
    if error.is::<RateLimited>() || error.is::<Overloaded>() || error.is::<InsufficientCredits>() {
        return true;
    }
    if let Some(provider) = error.downcast_ref::<ProviderError>() {
        return provider.failoverable;
    }
    matches!(
        error.downcast_ref::<crate::http::client::Error>(),
        Some(crate::http::client::Error::Connection(_))
    ) || error.is::<crate::http::client::ConnectionError>()
}

/// What a tool failure is allowed to tell the model, matching Laravel's JSON error response rule:
/// client errors (`4xx`) show their message; server failures (`5xx`) report and show a fixed message.
pub(crate) fn tool_error_for_model(error: &Error) -> (String, bool) {
    if let Some(invalid) = error.downcast_ref::<InvalidToolInput>() {
        return (invalid.message.clone(), false);
    }

    let status = error.status();
    if status.is_client_error() {
        return (error.to_string(), false);
    }

    ("The tool call failed.".to_owned(), true)
}

/// Parse an HTTP `Retry-After` header (seconds) into a [`Duration`].
pub(crate) fn parse_retry_after(header: Option<&str>) -> Option<Duration> {
    let raw = header?.trim();
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    if let Ok(seconds) = raw.parse::<f64>()
        && seconds.is_finite()
        && seconds >= 0.0
    {
        return Some(Duration::from_secs_f64(seconds));
    }
    None
}

//! Application-wide AI events dispatched through [`laravel::event`](crate::event).

use super::message::{FinishReason, StoppedBy, Usage};
use super::tool::PendingApproval;

/// Dispatched once an agent or prompt finishes running.
#[derive(Debug, Clone)]
pub struct AgentPrompted {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Agent name (or `"AnonymousAgent"`).
    pub agent: String,
    /// Provider name that produced the final step.
    pub provider: String,
    /// Model ID that produced the final step.
    pub model: String,
    /// Number of steps executed.
    pub steps: usize,
    /// Accumulated token usage across all steps.
    pub usage: Usage,
    /// Why the loop terminated.
    pub stopped_by: StoppedBy,
}

/// Dispatched when one model step completes.
#[derive(Debug, Clone)]
pub struct StepCompleted {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Zero-based step number.
    pub step_number: usize,
    /// Agent name.
    pub agent: String,
    /// Provider name.
    pub provider: String,
    /// Model ID.
    pub model: String,
    /// Token usage for this step.
    pub usage: Usage,
    /// Unified finish reason.
    pub finish_reason: FinishReason,
}

/// Dispatched when a model step fails with an error.
#[derive(Debug, Clone)]
pub struct StepFailed {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Zero-based step number.
    pub step_number: usize,
    /// Agent name.
    pub agent: String,
    /// Provider name.
    pub provider: String,
    /// Model ID.
    pub model: String,
    /// Failure description.
    pub error: String,
    /// Token usage the provider reported before the step failed, if any.
    pub usage: Option<Usage>,
}

/// Dispatched when a tool finishes executing.
#[derive(Debug, Clone)]
pub struct ToolInvoked {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Tool call ID.
    pub tool_call_id: String,
    /// Agent name.
    pub agent: String,
    /// Tool name.
    pub tool: String,
    /// Whether the tool succeeded.
    pub successful: bool,
}

/// Dispatched when a tool fails with an error.
#[derive(Debug, Clone)]
pub struct ToolFailed {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Tool call ID.
    pub tool_call_id: String,
    /// Agent name.
    pub agent: String,
    /// Tool name.
    pub tool: String,
    /// Failure description.
    pub error: String,
}

/// Dispatched when failover moves from one provider to the next.
#[derive(Debug, Clone)]
pub struct AgentFailedOver {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Agent name.
    pub agent: String,
    /// Provider that failed.
    pub from_provider: String,
    /// Next provider being tried.
    pub to_provider: String,
    /// Error that triggered failover.
    pub error: String,
}

/// Dispatched when a run pauses because one or more tool calls require human approval.
#[derive(Debug, Clone)]
pub struct ToolApprovalRequested {
    /// Unique identifier for the run.
    pub invocation_id: String,
    /// Agent name.
    pub agent: String,
    /// Pending approval items.
    pub pending_approvals: Vec<PendingApproval>,
}

/// Dispatched before generating embeddings for one or more inputs.
#[derive(Debug, Clone)]
pub struct GeneratingEmbeddings {
    /// Unique identifier for the embedding request.
    pub invocation_id: String,
    /// Primary provider name resolved for the request.
    pub provider: String,
    /// Model ID resolved for the request.
    pub model: String,
    /// Number of inputs in the request.
    pub input_count: usize,
    /// Requested output dimensionality, if specified.
    pub dimensions: Option<u32>,
}

/// Dispatched after embeddings finish generating.
#[derive(Debug, Clone)]
pub struct EmbeddingsGenerated {
    /// Unique identifier for the embedding request.
    pub invocation_id: String,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the embeddings.
    pub model: String,
    /// Number of inputs embedded.
    pub input_count: usize,
    /// Output dimensionality of the returned vectors, if non-empty.
    pub dimensions: Option<u32>,
    /// Token usage reported by the provider across uncached inputs.
    pub usage: Usage,
    /// Number of inputs served from cache.
    pub cache_hits: usize,
    /// Number of inputs fetched from the provider.
    pub cache_misses: usize,
}

/// Dispatched when an embedding request fails.
#[derive(Debug, Clone)]
pub struct EmbeddingsFailed {
    /// Unique identifier for the embedding request.
    pub invocation_id: String,
    /// Provider name that failed.
    pub provider: String,
    /// Model ID that failed.
    pub model: String,
    /// Failure description.
    pub error: String,
}

/// Dispatched before evaluating classification questions.
#[derive(Debug, Clone)]
pub struct Classifying {
    /// Unique identifier for the classification request.
    pub invocation_id: String,
    /// Primary provider name resolved for the request.
    pub provider: String,
    /// Model ID resolved for the request.
    pub model: String,
    /// Number of questions evaluated in the request.
    pub question_count: usize,
}

/// Dispatched after classification finishes evaluating.
#[derive(Debug, Clone)]
pub struct Classified {
    /// Unique identifier for the classification request.
    pub invocation_id: String,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that evaluated the questions.
    pub model: String,
    /// Number of questions evaluated.
    pub question_count: usize,
    /// Token usage reported by the provider.
    pub usage: Usage,
}

/// Dispatched when classification fails after any provider failover.
#[derive(Debug, Clone)]
pub struct ClassificationFailed {
    /// The identifier from the corresponding [`Classifying`] event.
    pub invocation_id: String,
    /// The last provider Laravel tried.
    pub provider: String,
    /// The model requested from that provider.
    pub model: String,
    /// Number of questions in the request.
    pub question_count: usize,
    /// Failure description.
    pub error: String,
    /// Token usage, if the provider reported it.
    pub usage: Option<Usage>,
}

/// Dispatched before generating one or more images.
#[derive(Debug, Clone)]
pub struct GeneratingImage {
    /// Unique identifier for the image request.
    pub invocation_id: String,
    /// Primary provider name resolved for the request.
    pub provider: String,
    /// Model ID resolved for the request.
    pub model: String,
}

/// Dispatched after image generation finishes.
#[derive(Debug, Clone)]
pub struct ImageGenerated {
    /// Unique identifier for the image request.
    pub invocation_id: String,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that generated the image.
    pub model: String,
    /// Number of images returned.
    pub image_count: usize,
    /// Token usage reported by the provider.
    pub usage: Usage,
}

/// Dispatched when image generation fails.
#[derive(Debug, Clone)]
pub struct ImageFailed {
    /// Unique identifier for the image request.
    pub invocation_id: String,
    /// Provider name that failed.
    pub provider: String,
    /// Model ID that failed.
    pub model: String,
    /// Failure description.
    pub error: String,
}

/// Dispatched before generating speech audio.
#[derive(Debug, Clone)]
pub struct GeneratingAudio {
    /// Unique identifier for the audio request.
    pub invocation_id: String,
    /// Primary provider name resolved for the request.
    pub provider: String,
    /// Model ID resolved for the request.
    pub model: String,
}

/// Dispatched after audio generation finishes.
#[derive(Debug, Clone)]
pub struct AudioGenerated {
    /// Unique identifier for the audio request.
    pub invocation_id: String,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that generated the audio.
    pub model: String,
    /// MIME type of the returned audio.
    pub mime_type: String,
    /// Token usage reported by the provider.
    pub usage: Usage,
}

/// Dispatched when audio generation fails.
#[derive(Debug, Clone)]
pub struct AudioFailed {
    /// Unique identifier for the audio request.
    pub invocation_id: String,
    /// Provider name that failed.
    pub provider: String,
    /// Model ID that failed.
    pub model: String,
    /// Failure description.
    pub error: String,
}

/// Dispatched before transcribing audio.
#[derive(Debug, Clone)]
pub struct GeneratingTranscription {
    /// Unique identifier for the transcription request.
    pub invocation_id: String,
    /// Primary provider name resolved for the request.
    pub provider: String,
    /// Model ID resolved for the request.
    pub model: String,
}

/// Dispatched after audio transcription finishes.
#[derive(Debug, Clone)]
pub struct TranscriptionGenerated {
    /// Unique identifier for the transcription request.
    pub invocation_id: String,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the transcript.
    pub model: String,
    /// Duration of transcribed audio in seconds, if reported.
    pub audio_seconds: Option<f64>,
    /// Token usage reported by the provider.
    pub usage: Usage,
}

/// Dispatched when audio transcription fails.
#[derive(Debug, Clone)]
pub struct TranscriptionFailed {
    /// Unique identifier for the transcription request.
    pub invocation_id: String,
    /// Provider name that failed.
    pub provider: String,
    /// Model ID that failed.
    pub model: String,
    /// Failure description.
    pub error: String,
}

pub(super) async fn dispatch<E: Send + Sync + 'static>(event: E) {
    if crate::context::Context::current().is_some() {
        let _ = crate::event::dispatch(event).await;
    }
}

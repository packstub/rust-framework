//! `laravel::ai`, which the `laravel-rust` package documents behind the `ai` feature.

pub mod config;
pub mod events;

mod agent;
mod audio;
mod audio_fake;
mod classification;
mod classification_fake;
mod conversation;
mod embedding_fake;
mod embeddings;
mod error;
mod ext;
mod fake;
mod image;
mod image_fake;
mod loop_runner;
mod media;
mod message;
mod provider;
mod providers;
mod prune;
mod schema;
mod step;
mod stream;
mod tool;
mod transcription;
mod transcription_fake;

#[cfg(feature = "database")]
pub use laravel_rust_ai_macros::tables;
pub use laravel_rust_ai_macros::{Choice, Classify, Schema, agent, tool, tools};

pub use agent::{
    Agent, AgentOptions, AnonymousAgent, PendingPrompt, Response, Steering, SteeringHandle, SteeringOutcome, steering,
};
pub use audio::{AudioResponse, PendingAudio, Voice, audio};
pub use audio_fake::{AudioFake, RecordedAudio, fake_audio};
pub use classification::{
    BooleanAnswer, BooleanQuestion, Choice, ChoiceAnswer, ChoiceOption, ChoiceQuestion, ClassificationAnswer,
    ClassificationAnswers, ClassificationInput, ClassificationResponse, Classify, IntoChoiceOptions, IntoScoreLevels,
    PendingClassification, PendingSingleClassification, PendingTypedClassification, Question, ScoreAnswer,
    ScoreQuestion, classify, classify_as,
};
pub use classification_fake::{
    ClassificationFake, ClassificationReply, IntoClassificationReply, RecordedClassification, fake_classification,
};
pub use config::{Modality, Model};
pub use conversation::{ConversationId, ConversationStore, ForUser, MessageStatus, Participant, prune_conversations};
pub use embedding_fake::{EmbeddingsFake, RecordedEmbedding, fake_embedding, fake_embedding_for, fake_embeddings};
#[cfg(feature = "database")]
pub use embeddings::db_text_embedder;
pub use embeddings::{
    Embedding, EmbeddingBatch, EmbeddingInput, EmbeddingPurpose, EmbeddingResponse, EmbeddingsResponse,
    PendingEmbedding, PendingEmbeddings, embed, embeddings,
};
pub use error::{
    ApprovalMismatch, Cancelled, InsufficientCredits, InvalidOutput, NoSuchTool, Overloaded, ProviderError,
    RateLimited, TooManySteps, UnsupportedAttachment,
};
pub use ext::{
    AiEmbeddings, AiMedia, AiSlice, AiText, ChoiceItem, DirectChoice, EmbeddableItem, PendingByDecision,
    PendingDecision, PendingEnumDecision, PendingSliceDecision, ThresholdChoice,
};
pub use fake::{AgentFake, AiFake, RecordedPrompt, Reply, fake};
pub use image::{GeneratedImage, ImageQuality, ImageResponse, ImageSize, ImageUsage, PendingImage, image};
pub use image_fake::{ImagesFake, RecordedImage, fake_images};
pub use media::PendingMediaStore;
pub use message::{
    Attachment, AttachmentSource, Citation, ContentPart, FinishReason, Message, ReasoningEffort, ReplayBlock, Role,
    StoppedBy, Usage,
};
pub use provider::{
    Drivers, IntoProvider, ProviderDefinition, ProviderTarget, Registry, TextProvider, custom_provider, failover,
    registry,
};
pub use prune::{Keep, Prune, prune_messages};
pub use schema::Schema;
#[doc(hidden)]
pub use schema::{__from_value, __validate_constraints};
pub use step::{
    BoxedMiddleware, IntoMiddlewareList, IntoStops, Middleware, Next, PendingStep, ProviderOptions, ResponseFormat,
    Step, StepEvent, StepRequest, StepResponse, StepResult, StepStream, Stop, StopContext, middleware_fn,
};
pub use stream::{Event, Stream};
#[cfg(feature = "database")]
pub use tool::SimilaritySearch;
pub use tool::tools_helpers as tools;
#[doc(hidden)]
pub use tool::{
    __IntoApproval, __IntoToolOutputResultDirect, __IntoToolOutputResultSerialize, __IntoToolOutputValueDirect,
    __IntoToolOutputValueSerialize, __ToolFactory, __invalid_tool_input, __invalid_tool_validation,
    __missing_tool_input,
};
pub use tool::{
    Approval, Decision, Decisions, FailedToolCall, FailedToolCallKind, IntoTool, PendingApproval, ProviderTool, Tool,
    ToolCall, ToolChoice, ToolContext, ToolDefinition, ToolOutput, ToolResult, Tools,
};
pub use transcription::{
    PendingTranscription, TranscriptionResponse, TranscriptionSegment, TranscriptionUsage, transcribe,
};
pub use transcription_fake::{RecordedTranscription, TranscriptionsFake, fake_transcriptions};

pub use crate::__ai_middleware as middleware;

/// Start a one-off prompt with no agent struct and default instructions.
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let reply = ai::prompt("Summarize this ticket in one sentence.").await?.output;
/// # Ok(()) }
/// ```
pub fn prompt(text: impl Into<String>) -> PendingPrompt<AnonymousAgent<String>> {
    PendingPrompt::new(AnonymousAgent::new("")).prompt(text)
}

/// Start an ad-hoc agent with `instructions`, supporting tools, structured output, streaming,
/// `prepare_step`, `stop_when`, and step middleware without declaring an agent struct.
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let response = ai::agent("You are a concise copy editor.")
///     .model("claude-sonnet-5-5")
///     .prompt("Tighten this paragraph: ...")
///     .await?;
/// # Ok(()) }
/// ```
pub fn agent(instructions: impl Into<String>) -> PendingPrompt<AnonymousAgent<String>> {
    PendingPrompt::new(AnonymousAgent::new(instructions))
}

//! AI agents, text generation, structured output, tools, streaming, and multi-step loops.
//!
//! Enable the `ai` feature in `Cargo.toml` to use `laravel::ai`:
//!
//! ```toml
//! laravel-rust = { version = "0.2", features = ["ai"] }
//! ```
//!
//! Run a one-off prompt with [`prompt`] or [`agent()`], or define a reusable [`Agent`] with
//! `#[agent]` and `#[tool]`:
//!
//! ```no_run
//! use laravel::ai::{self, Agent};
//!
//! #[derive(Default)]
//! struct SupportAgent;
//!
//! #[ai::agent(model = "claude-sonnet-5-5")]
//! impl Agent for SupportAgent {
//!     fn instructions(&self) -> String {
//!         "You are a helpful customer support assistant.".into()
//!     }
//! }
//!
//! # async fn example() -> laravel::Result<()> {
//! let reply = SupportAgent::default()
//!     .prompt("Where is order #42?")
//!     .await?;
//! println!("{}", reply.output);
//! # Ok(()) }
//! ```
//!
//! The [AI guide](https://github.com/laravel/rust-framework/blob/0.x/docs/ai.md) covers agents,
//! structured output, tools, streaming, step hooks and middleware, tool approvals, conversations,
//! providers, failover, and testing.

use crate::foundation::ServiceProvider;

#[cfg(feature = "database")]
#[doc(inline)]
pub use laravel_ai::ai::SimilaritySearch;
#[cfg(feature = "database")]
/// Define a migration's `migrate` function to create the `agent_conversations` and
/// `agent_conversation_messages` tables used by [`Agent::for_user`].
///
/// Put the macro alone in a migration file:
///
/// ```
/// // database/migrations/0001_01_01_000004_create_agent_conversations_tables.rs
/// laravel::ai::tables!();
/// ```
pub use laravel_ai::ai::tables;
#[doc(hidden)]
pub use laravel_ai::ai::{
    __IntoApproval, __IntoToolOutputResultDirect, __IntoToolOutputResultSerialize, __IntoToolOutputValueDirect,
    __IntoToolOutputValueSerialize, __ToolFactory, __from_value, __invalid_tool_input, __invalid_tool_validation,
    __missing_tool_input, __validate_constraints,
};
#[doc(inline)]
pub use laravel_ai::ai::{
    Agent, AgentFake, AgentOptions, AiEmbeddings, AiFake, AiMedia, AiSlice, AiText, AnonymousAgent, Approval,
    ApprovalMismatch, Attachment, AttachmentSource, AudioFake, AudioResponse, BooleanAnswer, BooleanQuestion,
    BoxedMiddleware, Cancelled, Choice, ChoiceAnswer, ChoiceItem, ChoiceOption, ChoiceQuestion, Citation,
    ClassificationAnswer, ClassificationAnswers, ClassificationFake, ClassificationInput, ClassificationReply,
    ClassificationResponse, Classify, ContentPart, ConversationId, ConversationStore, Decision, Decisions,
    DirectChoice, Drivers, EmbeddableItem, Embedding, EmbeddingBatch, EmbeddingInput, EmbeddingPurpose,
    EmbeddingResponse, EmbeddingsFake, EmbeddingsResponse, Event, FailedToolCall, FailedToolCallKind, FinishReason,
    ForUser, GeneratedImage, ImageQuality, ImageResponse, ImageSize, ImageUsage, ImagesFake, InsufficientCredits,
    IntoChoiceOptions, IntoClassificationReply, IntoMiddlewareList, IntoProvider, IntoScoreLevels, IntoStops, IntoTool,
    InvalidOutput, Keep, Message, MessageStatus, Middleware, Modality, Model, Next, NoSuchTool, Overloaded,
    Participant, PendingApproval, PendingAudio, PendingByDecision, PendingClassification, PendingDecision,
    PendingEmbedding, PendingEmbeddings, PendingEnumDecision, PendingImage, PendingMediaStore, PendingPrompt,
    PendingSingleClassification, PendingSliceDecision, PendingStep, PendingTranscription, PendingTypedClassification,
    ProviderDefinition, ProviderError, ProviderOptions, ProviderTarget, ProviderTool, Prune, Question, RateLimited,
    ReasoningEffort, RecordedAudio, RecordedClassification, RecordedEmbedding, RecordedImage, RecordedPrompt,
    RecordedTranscription, Registry, ReplayBlock, Reply, Response, ResponseFormat, Role, Schema, ScoreAnswer,
    ScoreQuestion, Steering, SteeringHandle, SteeringOutcome, Step, StepEvent, StepRequest, StepResponse, StepResult,
    StepStream, Stop, StopContext, StoppedBy, Stream, TextProvider, ThresholdChoice, TooManySteps, Tool, ToolCall,
    ToolChoice, ToolContext, ToolDefinition, ToolOutput, ToolResult, Tools, TranscriptionResponse,
    TranscriptionSegment, TranscriptionUsage, TranscriptionsFake, UnsupportedAttachment, Usage, Voice, agent, audio,
    classify, classify_as, custom_provider, embed, embeddings, events, failover, fake, fake_audio, fake_classification,
    fake_embedding, fake_embedding_for, fake_embeddings, fake_images, fake_transcriptions, image, middleware,
    middleware_fn, prompt, prune_conversations, prune_messages, steering, tool, tools, transcribe,
};

pub(crate) struct AiServiceProvider;

impl ServiceProvider for AiServiceProvider {
    fn config(&self, config: &mut crate::config::Config, env: &crate::config::Env) {
        config.set(crate::config::ai::Ai::from_env(env));
    }
}

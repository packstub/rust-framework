//! Stored conversations scoped to an owning participant, with optional database persistence.

use std::fmt;
use std::future::Future;

use super::agent::{Agent, PendingPrompt};
use super::message::{Citation, Message, Usage};
use super::tool::Decisions;
use crate::{Error, Result};

/// Status recorded on a stored conversation message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    /// The turn completed normally.
    Completed,
    /// The turn paused waiting for human tool approval.
    AwaitingApproval,
    /// The turn failed before completing.
    Failed,
}

impl MessageStatus {
    /// Wire/database string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Failed => "failed",
        }
    }
}

/// Turn-level metadata persisted alongside conversation messages.
#[derive(Default)]
#[cfg_attr(
    not(feature = "database"),
    expect(
        dead_code,
        reason = "fields are read when database conversation persistence is enabled"
    )
)]
pub(crate) struct TurnRecord<'a> {
    pub(crate) status: Option<MessageStatus>,
    pub(crate) usage: Option<&'a Usage>,
    pub(crate) provider: Option<&'a str>,
    pub(crate) model: Option<&'a str>,
    pub(crate) invocation_id: Option<&'a str>,
    pub(crate) citations: &'a [Citation],
    pub(crate) custom_meta: Option<&'a serde_json::Value>,
}

/// Unique identifier for a stored conversation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ConversationId(String);

impl ConversationId {
    /// Wrap a conversation ID string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Generate a fresh UUIDv7 conversation ID.
    #[must_use]
    pub fn generate() -> Self {
        Self(crate::str::uuid7().to_string())
    }

    /// The underlying ID string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl From<String> for ConversationId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for ConversationId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl From<&String> for ConversationId {
    fn from(value: &String) -> Self {
        Self(value.clone())
    }
}

impl From<&ConversationId> for ConversationId {
    fn from(value: &ConversationId) -> Self {
        value.clone()
    }
}

/// Identifies the owner of a stored conversation passed to [`Agent::for_user`].
///
/// Any [`#[model]`](crate::model) implements `Participant` by reference using its morph name and
/// primary key (for example `.for_user(&user)`). For custom identifiers, pass a `(type, id)` tuple
/// such as `.for_user(("users", "42"))` or `.for_user(("users", user_id))`.
pub trait Participant {
    /// Returns the `(participant_type, participant_id)` pair stored on the conversation.
    fn participant_identity(self) -> (String, String);
}

#[cfg(feature = "database")]
impl<M: crate::model::Model> Participant for &M {
    fn participant_identity(self) -> (String, String) {
        (M::META.morph.to_owned(), M::META.key.get(self).to_string())
    }
}

impl<T, I> Participant for (T, I)
where
    T: AsRef<str>,
    I: fmt::Display,
{
    fn participant_identity(self) -> (String, String) {
        (self.0.as_ref().to_owned(), self.1.to_string())
    }
}

/// Persistence contract for multi-turn conversations.
pub trait ConversationStore: Send + Sync + 'static {
    /// Create a new conversation owned by `(participant_type, participant_id)` and return its ID.
    fn create(
        &self,
        participant_type: &str,
        participant_id: &str,
        title: &str,
    ) -> impl Future<Output = Result<ConversationId>> + Send;

    /// Load messages for `conversation_id`, failing with `404` if it does not exist or belongs
    /// to a different participant.
    fn load(
        &self,
        conversation_id: &ConversationId,
        participant_type: &str,
        participant_id: &str,
    ) -> impl Future<Output = Result<Vec<Message>>> + Send;

    /// Append newly produced messages to `conversation_id`.
    fn append(
        &self,
        conversation_id: &ConversationId,
        participant_type: &str,
        participant_id: &str,
        agent: &str,
        messages: &[Message],
    ) -> impl Future<Output = Result<()>> + Send;
}

#[derive(Debug, Clone)]
#[cfg_attr(
    not(feature = "database"),
    expect(
        dead_code,
        reason = "participant fields are read when database conversation persistence is enabled"
    )
)]
pub(crate) struct ConversationTarget {
    pub(crate) participant_type: String,
    pub(crate) participant_id: String,
    pub(crate) conversation_id: Option<ConversationId>,
}

/// A conversation's ID and recent history, loaded at the start of a turn.
pub(crate) struct LoadedConversation {
    pub(crate) id: ConversationId,
    pub(crate) messages: Vec<Message>,
    /// Whether the latest assistant message paused for tool approval.
    pub(crate) awaiting_approval: bool,
}

/// Default number of prior messages loaded when resuming a stored conversation.
pub(crate) const DEFAULT_MAX_CONVERSATION_MESSAGES: usize = 100;

/// Builder returned by [`Agent::for_user`] to start or ownership-checked resume a conversation.
pub struct ForUser<A: Agent> {
    agent: A,
    participant_type: String,
    participant_id: String,
    conversation_id: Option<ConversationId>,
    max_conversation_messages: Option<usize>,
    meta: Option<serde_json::Value>,
}

impl<A: Agent> fmt::Debug for ForUser<A> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ForUser")
            .field("agent", &self.agent.name())
            .field("participant_type", &self.participant_type)
            .field("conversation_id", &self.conversation_id)
            .finish()
    }
}

impl<A: Agent> ForUser<A> {
    pub(crate) fn new(agent: A, participant_type: String, participant_id: String) -> Self {
        Self {
            agent,
            participant_type,
            participant_id,
            conversation_id: None,
            max_conversation_messages: None,
            meta: None,
        }
    }

    /// Resume an existing conversation. Fails with `404` if the conversation belongs to a
    /// different participant.
    #[must_use]
    pub fn resume(mut self, conversation_id: impl Into<ConversationId>) -> Self {
        self.conversation_id = Some(conversation_id.into());
        self
    }

    /// Continue `conversation_id` when `Some`, or start a new conversation when `None`.
    #[must_use]
    pub fn conversation(mut self, conversation_id: Option<impl Into<ConversationId>>) -> Self {
        self.conversation_id = conversation_id.map(Into::into);
        self
    }

    /// Limit how many prior messages are loaded when resuming this conversation (defaults to 100).
    #[must_use]
    pub fn max_conversation_messages(mut self, limit: usize) -> Self {
        self.max_conversation_messages = Some(limit.max(1));
        self
    }

    /// Attach custom JSON metadata to persist on the conversation and its messages.
    #[must_use]
    pub fn meta(mut self, meta: serde_json::Value) -> Self {
        self.meta = Some(meta);
        self
    }

    /// Send a prompt in this conversation.
    pub fn prompt(self, prompt: impl Into<String>) -> PendingPrompt<A> {
        let mut pending = PendingPrompt::new(self.agent).prompt(prompt);
        pending.conversation = Some(ConversationTarget {
            participant_type: self.participant_type,
            participant_id: self.participant_id,
            conversation_id: self.conversation_id,
        });
        pending.max_conversation_messages = self.max_conversation_messages;
        pending.conversation_meta = self.meta;
        pending
    }

    /// Resume a paused tool-approval turn in this conversation with human [`Decisions`].
    pub fn approvals(self, decisions: impl Into<Decisions>) -> PendingPrompt<A> {
        let mut pending = PendingPrompt::new(self.agent).approvals(decisions);
        pending.conversation = Some(ConversationTarget {
            participant_type: self.participant_type,
            participant_id: self.participant_id,
            conversation_id: self.conversation_id,
        });
        pending.max_conversation_messages = self.max_conversation_messages;
        pending.conversation_meta = self.meta;
        pending
    }
}

#[cfg(feature = "database")]
pub(crate) async fn load_conversation(target: &ConversationTarget, max_messages: usize) -> Result<LoadedConversation> {
    if let Some(id) = &target.conversation_id {
        let rows = crate::db::table("agent_conversations")
            .select(["id", "participant_type", "participant_id"])
            .filter(crate::db::col("id").eq(id.as_str()))
            .first::<ConversationRow>()
            .await?;

        let Some(row) = rows else {
            return Err(crate::abort_with(404, "Conversation not found."));
        };

        if row.participant_type != target.participant_type || row.participant_id != target.participant_id {
            return Err(crate::abort_with(404, "Conversation not found."));
        }

        let mut stored = crate::db::table("agent_conversation_messages")
            .select(["payload", "status"])
            .filter(crate::db::col("conversation_id").eq(id.as_str()))
            .order_by(crate::db::col("id").desc())
            .limit(max_messages.max(1) as u64)
            .get::<StoredMessageRow>()
            .await?;
        stored.reverse();

        let mut messages = Vec::with_capacity(stored.len());
        let mut awaiting_approval = false;
        for row in stored {
            let msg: Message = serde_json::from_str(&row.payload)
                .map_err(|error| Error::msg(format!("stored conversation message isn't valid JSON: {error}")))?;
            if msg.role == super::message::Role::Assistant {
                awaiting_approval = row.status == MessageStatus::AwaitingApproval.as_str();
            }
            messages.push(msg);
        }

        // If the window boundary landed between an assistant tool call and its tool result,
        // drop the leading orphaned tool result messages so providers accept the history...
        let first_non_tool = messages
            .iter()
            .position(|message| message.role != super::message::Role::Tool)
            .unwrap_or(messages.len());
        if first_non_tool > 0 {
            messages.drain(..first_non_tool);
        }

        Ok(LoadedConversation {
            id: id.clone(),
            messages,
            awaiting_approval,
        })
    } else {
        Ok(LoadedConversation {
            id: ConversationId::generate(),
            messages: Vec::new(),
            awaiting_approval: false,
        })
    }
}

/// How many conversations one prune statement deletes, within every database's limit on placeholders.
#[cfg(feature = "database")]
const PRUNE_CHUNK: usize = 1_000;

/// Delete stored conversations (and their messages) whose `updated_at` timestamp is older than
/// `older_than`, returning the number of conversations removed.
///
/// # Errors
///
/// Returns an error if the database query fails, or if no database feature is enabled.
#[cfg(feature = "database")]
pub async fn prune_conversations(older_than: impl Into<jiff::ZonedDateTimeArithmetic>) -> Result<u64> {
    let duration = crate::clock::exact_duration(older_than);
    let cutoff = crate::now()
        .timestamp()
        .checked_sub(jiff::SignedDuration::try_from(duration).unwrap_or_default())
        .map_err(|error| Error::msg(format!("invalid prune duration: {error}")))?;

    let mut deleted = 0;
    loop {
        let ids: Vec<String> = crate::db::table("agent_conversations")
            .filter(crate::db::col("updated_at").lt(cutoff))
            .order_by("updated_at")
            .limit(PRUNE_CHUNK as u64)
            .use_write_connection()
            .pluck("id")
            .await?;

        if ids.is_empty() {
            return Ok(deleted);
        }

        deleted += crate::db::transaction(async |_| {
            crate::db::table("agent_conversation_messages")
                .filter(crate::db::col("conversation_id").is_in(&ids))
                .delete()
                .await?;

            crate::db::table("agent_conversations")
                .filter(crate::db::col("id").is_in(&ids))
                .delete()
                .await
        })
        .await?;
    }
}

/// Delete stored conversations older than `older_than`.
///
/// # Errors
///
/// Always returns an error when compiled without a database feature.
#[cfg(not(feature = "database"))]
pub async fn prune_conversations(_older_than: impl Into<jiff::ZonedDateTimeArithmetic>) -> Result<u64> {
    Err(Error::msg(
        "stored conversations require a database feature (such as `database-sqlite` or `database-postgres`)",
    ))
}

#[cfg(feature = "database")]
fn merge_meta(base: Option<serde_json::Value>, extra: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    match (base, extra) {
        (None, None) => None,
        (Some(value), None) => Some(value),
        (None, Some(value)) => Some(value.clone()),
        (Some(serde_json::Value::Object(mut target)), Some(serde_json::Value::Object(source))) => {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
            Some(serde_json::Value::Object(target))
        }
        (Some(_), Some(value)) => Some(value.clone()),
    }
}

#[cfg(feature = "database")]
fn build_assistant_meta(record: &TurnRecord<'_>) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    if let Some(provider) = record.provider {
        map.insert("provider".into(), serde_json::Value::String(provider.to_owned()));
    }
    if let Some(model) = record.model {
        map.insert("model".into(), serde_json::Value::String(model.to_owned()));
    }
    if let Some(invocation_id) = record.invocation_id {
        map.insert(
            "invocation_id".into(),
            serde_json::Value::String(invocation_id.to_owned()),
        );
    }
    if !record.citations.is_empty()
        && let Ok(citations) = serde_json::to_value(record.citations)
    {
        map.insert("citations".into(), citations);
    }

    let framework_meta = (!map.is_empty()).then_some(serde_json::Value::Object(map));
    merge_meta(framework_meta, record.custom_meta)
}

#[cfg(feature = "database")]
pub(crate) async fn ensure_conversation(
    target: &ConversationTarget,
    id: &ConversationId,
    is_new: bool,
    title: &str,
    custom_meta: Option<&serde_json::Value>,
) -> Result<()> {
    let now = crate::now().timestamp();
    if is_new {
        let title_trimmed: String = title.chars().take(100).collect();
        let conversation_meta = custom_meta.map(serde_json::to_string).transpose()?;
        crate::db::table("agent_conversations")
            .insert(crate::db::values! {
                id: id.as_str(),
                participant_type: target.participant_type.as_str(),
                participant_id: target.participant_id.as_str(),
                title: title_trimmed.as_str(),
                meta: conversation_meta,
                created_at: now,
                updated_at: now,
            })
            .await?;
    } else if let Some(custom_meta) = custom_meta {
        #[derive(crate::db::FromRow)]
        struct MetaRow {
            meta: Option<String>,
        }
        let existing = crate::db::table("agent_conversations")
            .select(["meta"])
            .filter(crate::db::col("id").eq(id.as_str()))
            .first::<MetaRow>()
            .await?
            .and_then(|row| row.meta)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let merged = merge_meta(existing, Some(custom_meta))
            .map(|value| serde_json::to_string(&value))
            .transpose()?;
        crate::db::table("agent_conversations")
            .filter(crate::db::col("id").eq(id.as_str()))
            .update(crate::db::values! {
                meta: merged,
                updated_at: now,
            })
            .await?;
    } else {
        crate::db::table("agent_conversations")
            .filter(crate::db::col("id").eq(id.as_str()))
            .update(crate::db::values! {
                updated_at: now,
            })
            .await?;
    }

    Ok(())
}

/// Run `callback` in a transaction, so the messages it appends are stored together or not at all.
#[cfg(feature = "database")]
pub(crate) async fn store_together(callback: impl AsyncFnOnce() -> Result<()>) -> Result<()> {
    crate::db::transaction(async |_| callback().await).await
}

#[cfg(feature = "database")]
pub(crate) async fn append_conversation_message(
    id: &ConversationId,
    agent_name: &str,
    message: &Message,
    record: &TurnRecord<'_>,
) -> Result<()> {
    let now = crate::now().timestamp();
    let payload = serde_json::to_string(message)?;
    let role = match message.role {
        super::message::Role::System => "system",
        super::message::Role::User => "user",
        super::message::Role::Assistant => "assistant",
        super::message::Role::Tool => "tool",
    };
    let status = record.status.unwrap_or(MessageStatus::Completed).as_str();
    let usage = record.usage.map(serde_json::to_string).transpose()?;
    let meta = if message.role == super::message::Role::Assistant {
        build_assistant_meta(record)
            .map(|value| serde_json::to_string(&value))
            .transpose()?
    } else {
        record.custom_meta.map(serde_json::to_string).transpose()?
    };

    crate::db::table("agent_conversation_messages")
        .insert(crate::db::values! {
            conversation_id: id.as_str(),
            agent: agent_name,
            role: role,
            status: status,
            content: message.text(),
            payload: payload,
            usage: usage,
            meta: meta,
            created_at: now,
        })
        .await?;

    crate::db::table("agent_conversations")
        .filter(crate::db::col("id").eq(id.as_str()))
        .update(crate::db::values! {
            updated_at: now,
        })
        .await?;

    Ok(())
}

#[cfg(feature = "database")]
pub(crate) async fn mark_latest_assistant_status(id: &ConversationId, status: MessageStatus) -> Result<()> {
    #[derive(crate::db::FromRow)]
    struct IdRow {
        id: i64,
    }

    let latest = crate::db::table("agent_conversation_messages")
        .select(["id"])
        .filter(crate::db::col("conversation_id").eq(id.as_str()))
        .filter(crate::db::col("role").eq("assistant"))
        .order_by(crate::db::col("id").desc())
        .first::<IdRow>()
        .await?;

    if let Some(row) = latest {
        crate::db::table("agent_conversation_messages")
            .filter(crate::db::col("id").eq(row.id))
            .update(crate::db::values! {
                status: status.as_str(),
            })
            .await?;
    }

    Ok(())
}

#[cfg(feature = "database")]
#[derive(Debug, crate::db::FromRow)]
struct ConversationRow {
    #[expect(dead_code, reason = "selected for clarity alongside participant columns")]
    id: String,
    participant_type: String,
    participant_id: String,
}

#[cfg(feature = "database")]
#[derive(Debug, crate::db::FromRow)]
struct StoredMessageRow {
    payload: String,
    status: String,
}

#[cfg(not(feature = "database"))]
pub(crate) async fn load_conversation(
    _target: &ConversationTarget,
    _max_messages: usize,
) -> Result<LoadedConversation> {
    Err(Error::msg(
        "stored conversations require a database feature (such as `database-sqlite` or `database-postgres`)",
    ))
}

#[cfg(not(feature = "database"))]
pub(crate) async fn ensure_conversation(
    _target: &ConversationTarget,
    _id: &ConversationId,
    _is_new: bool,
    _title: &str,
    _custom_meta: Option<&serde_json::Value>,
) -> Result<()> {
    Ok(())
}

#[cfg(not(feature = "database"))]
pub(crate) async fn store_together(callback: impl AsyncFnOnce() -> Result<()>) -> Result<()> {
    callback().await
}

#[cfg(not(feature = "database"))]
pub(crate) async fn append_conversation_message(
    _id: &ConversationId,
    _agent_name: &str,
    _message: &Message,
    _record: &TurnRecord<'_>,
) -> Result<()> {
    Ok(())
}

#[cfg(not(feature = "database"))]
pub(crate) async fn mark_latest_assistant_status(_id: &ConversationId, _status: MessageStatus) -> Result<()> {
    Ok(())
}

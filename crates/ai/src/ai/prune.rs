//! Message history pruning for long multi-step loops, preserving tool call/result and approval
//! pair invariants.

use std::collections::{HashMap, HashSet};

use super::message::{ContentPart, Message, Role};

/// Which parts to retain when pruning reasoning blocks or tool calls from message history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// Keep everything (no pruning).
    All,
    /// Remove all matching parts.
    None,
    /// Remove matching parts from every message before the last `n` messages.
    LastMessages(usize),
}

/// Configuration for [`prune_messages`].
///
/// ```
/// use laravel::ai::{Keep, Prune, prune_messages};
///
/// let config = Prune::new()
///     .reasoning(Keep::LastMessages(1))
///     .tool_calls(Keep::LastMessages(4));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prune {
    reasoning: Keep,
    tool_calls: Keep,
    only_tools: Option<HashSet<String>>,
    remove_empty_messages: bool,
}

impl Default for Prune {
    fn default() -> Self {
        Self::new()
    }
}

impl Prune {
    /// Start a pruning configuration that keeps everything until configured.
    #[must_use]
    pub fn new() -> Self {
        Self {
            reasoning: Keep::All,
            tool_calls: Keep::All,
            only_tools: None,
            remove_empty_messages: true,
        }
    }

    /// Control which reasoning parts to keep.
    #[must_use]
    pub fn reasoning(mut self, keep: Keep) -> Self {
        self.reasoning = keep;
        self
    }

    /// Control which tool call, tool result, and tool approval parts to keep.
    #[must_use]
    pub fn tool_calls(mut self, keep: Keep) -> Self {
        self.tool_calls = keep;
        self
    }

    /// Limit tool pruning to only the named tools, leaving other tools untouched.
    #[must_use]
    pub fn only_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.only_tools = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Whether to keep messages whose content becomes empty after pruning. Defaults to removing them.
    #[must_use]
    pub fn keep_empty_messages(mut self, keep: bool) -> Self {
        self.remove_empty_messages = !keep;
        self
    }
}

/// Prune reasoning blocks and tool calls/results from `messages` according to `config`.
///
/// Tool call/result pairs and approval request/response pairs that appear inside the retained tail
/// are kept together across earlier messages so providers never receive orphaned tool results.
#[must_use]
pub fn prune_messages(messages: &[Message], config: &Prune) -> Vec<Message> {
    let mut out = messages.to_vec();
    let total = out.len();

    let keep_reasoning_from = keep_start_index(total, config.reasoning);
    for message in &mut out[..keep_reasoning_from] {
        if message.role == Role::Assistant {
            message
                .content
                .retain(|part| !matches!(part, ContentPart::Reasoning { .. }));
            message.replay_blocks.clear();
        }
    }

    let keep_tools_from = keep_start_index(total, config.tool_calls);
    if keep_tools_from > 0 {
        let kept_ids: HashSet<_> = messages[keep_tools_from..]
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(tool_call_id)
            .collect();
        let filter = config.only_tools.as_ref().map(|only| (only, tool_names(messages)));

        for message in &mut out[..keep_tools_from] {
            if !matches!(message.role, Role::Assistant | Role::Tool) {
                continue;
            }

            message.content.retain(|part| {
                let Some(id) = tool_call_id(part) else {
                    return true;
                };
                if kept_ids.contains(id) {
                    return true;
                }
                if let Some((only, names)) = &filter {
                    return names.get(id).is_none_or(|name| !only.contains(*name));
                }
                false
            });
        }
    }

    if config.remove_empty_messages {
        let mut originals = messages.iter();
        out.retain(|message| {
            let pruned = originals.next().is_some_and(|original| !original.content.is_empty());
            // A turn paused before any text has no content, only replay blocks...
            !message.content.is_empty() || (!pruned && !message.replay_blocks.is_empty())
        });
    }

    out
}

fn tool_call_id(part: &ContentPart) -> Option<&str> {
    match part {
        ContentPart::ToolCall(call) => Some(&call.id),
        ContentPart::ToolResult(result) => Some(&result.id),
        ContentPart::ToolApprovalRequest { tool_call_id, .. }
        | ContentPart::ToolApprovalResponse { tool_call_id, .. } => Some(tool_call_id),
        _ => None,
    }
}

fn tool_names(messages: &[Message]) -> HashMap<&str, &str> {
    // Approval responses carry only the call ID, so look up the name across the whole history...
    let mut names = HashMap::new();
    for part in messages.iter().flat_map(|message| &message.content) {
        let (id, name) = match part {
            ContentPart::ToolCall(call) => (&call.id, &call.name),
            ContentPart::ToolResult(result) => (&result.id, &result.name),
            ContentPart::ToolApprovalRequest {
                tool_call_id,
                tool_name,
                ..
            } => (tool_call_id, tool_name),
            _ => continue,
        };
        names.insert(id.as_str(), name.as_str());
    }
    names
}

fn keep_start_index(total: usize, keep: Keep) -> usize {
    match keep {
        Keep::All => 0,
        Keep::None => total,
        Keep::LastMessages(n) => total.saturating_sub(n),
    }
}

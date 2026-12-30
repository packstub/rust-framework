//! Unified multi-step `TextGenerationLoop` powering both `prompt().await` and `prompt().stream()`.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tracing::Instrument as _;

use super::agent::{Agent, PendingPrompt, Response};
use super::conversation::{
    ConversationId, DEFAULT_MAX_CONVERSATION_MESSAGES, MessageStatus, TurnRecord, append_conversation_message,
    ensure_conversation, load_conversation, mark_latest_assistant_status, store_together,
};
use super::error::{ApprovalMismatch, InvalidOutput, NoSuchTool, is_failoverable, tool_error_for_model};
use super::events;
use super::fake::{Recording, Reply};
use super::message::{AttachmentSource, ContentPart, FinishReason, Message, ReasoningEffort, Role, StoppedBy, Usage};
use super::provider::{
    ErasedTextProvider, ProviderTarget, Registry, ResolvedTarget, collect_step_stream_with_usage,
    unfinished_stream_error,
};
use super::schema::Schema;
use super::step::{
    BoxedMiddleware, Next, PendingStep, ResponseFormat, Step, StepEvent, StepResponse, StepResult, StepResultKind,
    Stop, StopContext,
};
use super::stream::{Event, Stream};
use super::tool::{
    Decision, Decisions, FailedToolCall, FailedToolCallKind, PendingApproval, Tool, ToolCall, ToolChoice, ToolContext,
    ToolDefinition, ToolOutput, ToolResult, Tools,
};
use crate::context::Context;
use crate::{Error, Result};

const DEFAULT_MAX_STEPS_CEILING: usize = 25;

pub(crate) async fn run_prompt<A: Agent>(pending: PendingPrompt<A>) -> Result<Response<A::Output>> {
    execute_loop(pending, None).await
}

pub(crate) fn start_stream<A: Agent>(pending: PendingPrompt<A>) -> Stream<A::Output> {
    let (tx, rx) = mpsc::channel::<Result<Event<A::Output>>>(32);
    let context = Context::current();

    tokio::spawn(
        async move {
            let run = async move {
                let outcome = tokio::select! {
                    biased;
                    () = tx.closed() => return,
                    result = execute_loop(pending, Some(tx.clone())) => result,
                };
                match outcome {
                    Ok(response) => {
                        let _ = tx.send(Ok(Event::Finished(response))).await;
                    }
                    Err(error) => {
                        let _ = tx.send(Err(error)).await;
                    }
                }
            };

            if let Some(ctx) = context {
                ctx.scope(run).await;
            } else {
                run.await;
            }
        }
        .in_current_span(),
    );

    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) });

    Stream::new(Box::pin(stream))
}

struct ActiveFake {
    recording: Arc<Recording>,
    recorded: super::fake::RecordedPrompt,
    prompt_index: Option<usize>,
    replies: Option<VecDeque<Reply>>,
}

impl ActiveFake {
    fn ensure_started<A: Agent>(&mut self) -> Result<&mut VecDeque<Reply>> {
        if self.replies.is_none() {
            let replies = self.recording.take_script_for::<A>(&self.recorded)?;
            let prompt_index = self.recording.record_start(self.recorded.clone());
            self.prompt_index = Some(prompt_index);
            self.replies = Some(replies);
        }
        Ok(self.replies.as_mut().expect("initialized above"))
    }

    fn record_tool_call(&self, name: &str) {
        if let Some(index) = self.prompt_index {
            self.recording.record_tool_call(index, name);
        }
    }
}

async fn execute_loop<A: Agent>(
    mut pending: PendingPrompt<A>,
    stream_tx: Option<mpsc::Sender<Result<Event<A::Output>>>>,
) -> Result<Response<A::Output>> {
    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let agent_name = pending.agent.name().to_owned();
    let agent_options = pending.agent.options();

    let primary_target = pending.provider.clone().or(agent_options.provider.clone());
    let fallbacks = if pending.fallbacks.is_empty() {
        agent_options.fallbacks.clone()
    } else {
        pending.fallbacks.clone()
    };
    let model_choice = pending.model.clone().or(agent_options.model.clone());

    let registry = Registry::current();
    let active_fake_rec = registry.as_ref().and_then(|reg| {
        reg.fakes()
            .recordings()
            .into_iter()
            .rev()
            .find(|rec| rec.matches::<A>())
    });

    let targets: Vec<ResolvedTarget> = if active_fake_rec.is_some() {
        Vec::new()
    } else if let Some(reg) = &registry {
        let effective_target = if fallbacks.is_empty() {
            primary_target.clone()
        } else {
            let mut chain = Vec::with_capacity(1 + fallbacks.len());
            chain.push(
                primary_target
                    .clone()
                    .unwrap_or_else(|| ProviderTarget::from(reg.default_provider_name())),
            );
            chain.extend(fallbacks);
            Some(ProviderTarget::failover(chain))
        };
        reg.resolve_target(effective_target.as_ref(), model_choice.as_ref())
            .await?
    } else {
        return Err(Error::msg(
            "AI calls require a running Laravel application context (or `ai::fake()`)",
        ));
    };

    let primary_provider = targets
        .first()
        .map(|t| t.provider_name.clone())
        .or_else(|| primary_target.as_ref().map(ProviderTarget::display_name))
        .or_else(|| registry.as_ref().map(|r| r.default_provider_name().to_owned()))
        .unwrap_or_else(|| "fake".to_owned());
    let primary_model = targets
        .first()
        .map(|t| t.model.clone())
        .or_else(|| match &model_choice {
            Some(super::config::Model::Named(name)) => Some(name.clone()),
            _ => None,
        })
        .unwrap_or_else(|| "fake".to_owned());

    let mut conversation_id: Option<ConversationId> = None;
    let mut conversation_is_new = false;
    let mut initial_messages = Vec::new();
    let mut stored_message_count = 0;
    let mut denied_calls: Option<Message> = None;
    let has_new_prompt = pending.prompt_text.is_some() || !pending.attachments.is_empty();
    let replaces_paused_turn = has_new_prompt && pending.approval_decisions.is_none();

    if let Some(target) = &pending.conversation {
        conversation_is_new = target.conversation_id.is_none();
        let max_messages = pending
            .max_conversation_messages
            .or(agent_options.max_conversation_messages)
            .unwrap_or(DEFAULT_MAX_CONVERSATION_MESSAGES);
        let stored = load_conversation(target, max_messages).await?;
        conversation_id = Some(stored.id);
        stored_message_count = stored.messages.len();
        initial_messages.extend(stored.messages);

        if replaces_paused_turn && stored.awaiting_approval {
            denied_calls = deny_unanswered_calls(&initial_messages);
            initial_messages.extend(denied_calls.clone());
        }
    }

    let agent_messages = pending.agent.messages().await?;
    initial_messages.extend(agent_messages);

    let mut ad_hoc_messages = std::mem::take(&mut pending.ad_hoc_messages);
    if replaces_paused_turn {
        ad_hoc_messages.extend(deny_unanswered_calls(&ad_hoc_messages));
    }
    initial_messages.extend(ad_hoc_messages);

    let prompt_text_snapshot = pending.prompt_text.clone().unwrap_or_default();
    let attachments_snapshot = pending.attachments.clone();

    let mut user_prompt_index: Option<usize> = None;
    if has_new_prompt {
        let text = pending.prompt_text.take().unwrap_or_default();
        let attachments = std::mem::take(&mut pending.attachments);
        user_prompt_index = Some(initial_messages.len());
        if attachments.is_empty() {
            initial_messages.push(Message::user(text));
        } else {
            initial_messages.push(Message::user_with_attachments(text, attachments));
        }
    }

    let mut persisted_user_msg: Option<Message> = None;
    if pending.conversation.is_some()
        && let Some(index) = user_prompt_index
    {
        initial_messages[index].prepare_attachments_for_storage().await?;
        if active_fake_rec.is_none()
            && initial_messages[index].content.iter().any(|part| {
                matches!(
                    part,
                    ContentPart::Attachment(attachment)
                        if matches!(
                            attachment.source,
                            AttachmentSource::Path { .. } | AttachmentSource::Storage { .. }
                        )
                )
            })
        {
            persisted_user_msg = Some(initial_messages[index].clone());
        }
    }

    if active_fake_rec.is_none() {
        let (stored_messages, new_messages) = initial_messages.split_at_mut(stored_message_count);
        for message in stored_messages {
            message.resolve_stored_attachments().await?;
        }
        for message in new_messages {
            message.resolve_attachments().await?;
        }
    }

    // Persist the conversation row and incoming user prompt immediately before step 0...
    if let (Some(target), Some(conv_id)) = (&pending.conversation, conversation_id.as_ref()) {
        ensure_conversation(
            target,
            conv_id,
            conversation_is_new,
            &prompt_text_snapshot,
            pending.conversation_meta.as_ref(),
        )
        .await?;

        if let Some(denied) = &denied_calls {
            let record = TurnRecord {
                status: Some(MessageStatus::Completed),
                custom_meta: pending.conversation_meta.as_ref(),
                ..TurnRecord::default()
            };
            append_conversation_message(conv_id, &agent_name, denied, &record).await?;
            mark_latest_assistant_status(conv_id, MessageStatus::Completed).await?;
        }

        if let Some(index) = user_prompt_index
            && let Some(user_msg) = persisted_user_msg.as_ref().or_else(|| initial_messages.get(index))
        {
            let record = TurnRecord {
                status: Some(MessageStatus::Completed),
                custom_meta: pending.conversation_meta.as_ref(),
                ..TurnRecord::default()
            };
            append_conversation_message(conv_id, &agent_name, user_msg, &record).await?;
        }
    }

    let mut active_fake = active_fake_rec.map(|recording| ActiveFake {
        recording,
        recorded: super::fake::RecordedPrompt {
            agent_type: TypeId::of::<A>(),
            agent: agent_name.clone(),
            text: prompt_text_snapshot.clone(),
            attachments: attachments_snapshot,
            provider: primary_provider.clone(),
            model: primary_model.clone(),
            messages: initial_messages.clone(),
            tools_called: Vec::new(),
        },
        prompt_index: None,
        replies: None,
    });

    let mut tools: Tools<A> = pending.override_tools.take().unwrap_or_else(|| pending.agent.tools());
    for extra in std::mem::take(&mut pending.extra_tools) {
        tools.push(extra);
    }

    let repair_unknown_tools = pending
        .repair_unknown_tools
        .unwrap_or(agent_options.repair_unknown_tools);
    let concurrency = pending.tool_call_concurrency.or(agent_options.tool_call_concurrency);
    let cache_instructions = pending.cache_instructions.unwrap_or(agent_options.cache_instructions);
    let cache_tool_definitions = pending
        .cache_tool_definitions
        .unwrap_or(agent_options.cache_tool_definitions);
    let reasoning = pending.reasoning.unwrap_or(agent_options.reasoning);
    let base_tool_choice = pending.tool_choice.clone().or(agent_options.tool_choice.clone());
    let max_tokens = pending.max_tokens.or(agent_options.max_tokens);
    let temperature = pending.temperature.or(agent_options.temperature);
    let top_p = pending.top_p.or(agent_options.top_p);
    let stop_sequences = if pending.stop_sequences.is_empty() {
        agent_options.stop_sequences.clone()
    } else {
        pending.stop_sequences.clone()
    };
    let total_timeout = pending.timeout.or(agent_options.timeout);
    let deadline = total_timeout.map(|d| Instant::now() + d);

    let mut stop_conditions = pending.agent.stop_when();
    stop_conditions.extend(pending.stop_conditions.clone());

    let max_steps = pending
        .max_steps
        .or(agent_options.max_steps)
        .unwrap_or_else(|| resolve_default_max_steps(&tools, repair_unknown_tools));

    let mut middleware = pending.agent.middleware();
    middleware.extend(pending.middleware.clone());

    let response_format = build_response_format::<A::Output>();

    let prompt_span = tracing::info_span!(
        "ai.prompt",
        "gen_ai.agent.name" = %agent_name,
        "gen_ai.system" = %primary_provider,
        "gen_ai.request.model" = %primary_model,
    );
    let mut targets = targets.into_iter();
    let outcome = run_steps(
        &mut pending,
        &invocation_id,
        &agent_name,
        &tools,
        &middleware,
        &stop_conditions,
        max_steps,
        max_tokens,
        temperature,
        top_p,
        &stop_sequences,
        reasoning,
        base_tool_choice.as_ref(),
        concurrency,
        repair_unknown_tools,
        cache_instructions,
        cache_tool_definitions,
        &response_format,
        deadline,
        initial_messages,
        conversation_id.as_ref(),
        primary_provider,
        primary_model,
        targets.next().map(|target| target.provider),
        targets,
        active_fake.as_mut(),
        stream_tx.as_ref(),
    )
    .instrument(prompt_span)
    .await;
    if let Some(steering) = pending.steering.as_mut() {
        steering.close_undelivered();
    }
    outcome
}

enum OutputRetry {
    Available,
    Pending { messages: Vec<Message>, usage: Usage },
    Used,
}

#[expect(clippy::too_many_arguments, reason = "internal loop driver keeps all state explicit")]
async fn run_steps<A: Agent>(
    pending: &mut PendingPrompt<A>,
    invocation_id: &str,
    agent_name: &str,
    tools: &Tools<A>,
    middleware: &[BoxedMiddleware],
    stop_conditions: &[Stop],
    max_steps: usize,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    top_p: Option<f32>,
    stop_sequences: &[String],
    reasoning: ReasoningEffort,
    base_tool_choice: Option<&ToolChoice>,
    concurrency: Option<usize>,
    repair_unknown_tools: bool,
    cache_instructions: bool,
    cache_tool_definitions: bool,
    response_format: &ResponseFormat,
    deadline: Option<Instant>,
    initial_messages: Vec<Message>,
    conversation_id: Option<&ConversationId>,
    mut default_provider: String,
    mut default_model: String,
    mut default_provider_impl: Option<Arc<dyn ErasedTextProvider>>,
    mut failover_targets: std::vec::IntoIter<ResolvedTarget>,
    mut active_fake: Option<&mut ActiveFake>,
    stream_tx: Option<&mpsc::Sender<Result<Event<A::Output>>>>,
) -> Result<Response<A::Output>> {
    for hook in &pending.hooks.on_start {
        hook(invocation_id, &default_provider, &default_model).await;
    }

    let base_instructions = pending.agent.instructions();
    let mut all_messages = initial_messages.clone();
    let mut response_messages: Vec<Message> = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut total_usage = Usage::default();
    let mut all_citations = Vec::new();
    let mut stopped_by = StoppedBy::Model;
    let mut pending_approvals: Vec<PendingApproval> = Vec::new();
    let mut continuation_token: Option<String> = None;
    let mut prev_signature: Option<(String, String, Option<String>)> = None;
    let mut stream_started = false;
    let mut output_retry = OutputRetry::Available;

    if let Some(decisions) = pending.approval_decisions.take() {
        let (approval_results, should_continue) = resume_from_approvals(
            &pending.agent,
            tools,
            &all_messages,
            &decisions,
            invocation_id,
            agent_name,
            &pending.hooks.on_tool_start,
            &pending.hooks.on_tool_finish,
            active_fake.as_deref(),
        )
        .await?;

        for result in &approval_results {
            if let Some(tx) = stream_tx {
                if !stream_started {
                    stream_started = true;
                    let _ = tx
                        .send(Ok(Event::StreamStart {
                            invocation_id: invocation_id.to_owned(),
                            conversation_id: conversation_id.map(|id| id.as_str().to_owned()),
                            provider: default_provider.clone(),
                            model: default_model.clone(),
                        }))
                        .await;
                }
                let _ = tx
                    .send(Ok(Event::ToolResult {
                        result: result.clone(),
                        preliminary: false,
                    }))
                    .await;
            }
        }

        if !approval_results.is_empty() {
            let mut msg = Message::tool_results(approval_results);
            let persisted_msg = if active_fake.is_none() {
                if conversation_id.is_some() {
                    msg.prepare_attachments_for_storage().await?;
                }
                let persisted = conversation_id.is_some().then(|| msg.clone());
                msg.resolve_attachments().await?;
                persisted
            } else {
                None
            };
            if let Some(conv_id) = conversation_id {
                let record = TurnRecord {
                    status: Some(MessageStatus::Completed),
                    custom_meta: pending.conversation_meta.as_ref(),
                    ..TurnRecord::default()
                };
                let tool_msg = persisted_msg.as_ref().unwrap_or(&msg);
                store_together(async || {
                    append_conversation_message(conv_id, agent_name, tool_msg, &record).await?;
                    mark_latest_assistant_status(conv_id, MessageStatus::Completed).await
                })
                .await?;
            }
            all_messages.push(msg.clone());
            response_messages.push(msg);
        }

        if !should_continue {
            let final_text = String::new();
            let output = parse_output::<A::Output>(&final_text)?;
            return Ok(Response {
                output,
                text: final_text,
                reasoning: String::new(),
                usage: total_usage,
                steps,
                messages: all_messages,
                citations: all_citations,
                pending_approvals: Vec::new(),
                provider: default_provider,
                model: default_model,
                finish_reason: FinishReason::Stop,
                stopped_by: StoppedBy::Model,
                invocation_id: invocation_id.to_owned(),
                conversation_id: conversation_id.map(|id| id.as_str().to_owned()),
            });
        }
    }

    let mut step_number = 0usize;
    let mut final_step_response: Option<StepResponse> = None;
    let mut next_target: Option<ResolvedTarget> = None;

    while step_number < max_steps {
        if let Some(target) = next_target.take() {
            default_provider = target.provider_name;
            default_model = target.model;
            default_provider_impl = Some(target.provider);
            // Targets can share a provider name and model but use different accounts...
            continuation_token = None;
        }

        if let Some(steering) = pending.steering.as_mut() {
            for msg in steering.drain_immediate(step_number) {
                if let Some(conv_id) = conversation_id {
                    let record = TurnRecord {
                        status: Some(MessageStatus::Completed),
                        custom_meta: pending.conversation_meta.as_ref(),
                        ..TurnRecord::default()
                    };
                    append_conversation_message(conv_id, agent_name, &msg, &record).await?;
                }
                all_messages.push(msg.clone());
                response_messages.push(msg);
            }
        }

        let remaining_timeout = match deadline {
            Some(limit) => {
                let now = Instant::now();
                if now >= limit {
                    return Err(Error::msg("AI run exceeded its configured timeout"));
                }
                Some(limit.saturating_duration_since(now))
            }
            None => None,
        };

        // Auto-release forced `ToolChoice` after step 0 so the model can finish answering...
        let step_tool_choice = match base_tool_choice {
            Some(choice) if step_number > 0 && choice.is_forced() => None,
            other => other.cloned(),
        };

        let mut step_provider_options = pending.agent.provider_options(&default_provider).unwrap_or_default();
        step_provider_options.merge(pending.provider_options.clone());

        let mut pending_step = PendingStep {
            number: step_number,
            max_steps,
            provider: default_provider.clone(),
            model: default_model.clone(),
            instructions: if base_instructions.is_empty() {
                None
            } else {
                Some(base_instructions.clone())
            },
            messages: all_messages.clone(),
            initial_messages: initial_messages.clone(),
            response_messages: response_messages.clone(),
            tools: tools.definitions(),
            tool_choice: step_tool_choice,
            response_format: response_format.clone(),
            max_tokens,
            temperature,
            top_p,
            stop_sequences: stop_sequences.to_vec(),
            reasoning,
            cache_instructions,
            cache_tool_definitions,
            provider_options: step_provider_options,
            steps: steps.clone(),
            usage: total_usage.clone(),
            remaining_timeout,
            invocation_id: invocation_id.to_owned(),
            history_replaced: None,
            history_mutated_for_step: false,
        };

        if let OutputRetry::Pending { messages, .. } = &output_retry {
            pending_step.messages.extend_from_slice(messages);
            pending_step.response_messages.extend_from_slice(messages);
        }

        pending_step = pending.agent.prepare_step(pending_step).await?;
        if let Some(hook) = &pending.prepare_step {
            pending_step = hook(pending_step).await?;
        }

        // Keep the original history until the step succeeds, so a failover prepares the step from it...
        let replaced_history = pending_step.history_replaced.take();

        let step_provider_name = pending_step.provider.clone();
        let step_model_name = pending_step.model.clone();
        let active_tool_defs = pending_step.tools.clone();

        // Only replay continuation token when provider, model, instructions, and history are untouched...
        let current_sig = (
            step_provider_name.clone(),
            step_model_name.clone(),
            pending_step.instructions.clone(),
        );
        let step_continuation =
            if !pending_step.history_mutated_for_step && prev_signature.as_ref() == Some(&current_sig) {
                continuation_token.clone()
            } else {
                None
            };

        for hook in &pending.hooks.on_step_start {
            hook(&pending_step).await;
        }

        let step_span = tracing::info_span!(
            "ai.step",
            step = step_number,
            "gen_ai.system" = %step_provider_name,
            "gen_ai.request.model" = %step_model_name,
        );

        let step = async {
            let fake_reply = if let Some(fake) = active_fake.as_mut() {
                let replies = fake.ensure_started::<A>()?;
                Some(replies.pop_front().unwrap_or_else(|| Reply::text("Fake response.")))
            } else {
                None
            };
            let provider_for_step = if fake_reply.is_some() {
                None
            } else if step_provider_name == default_provider {
                default_provider_impl.clone()
            } else if let Some(reg) = Registry::current() {
                Some(reg.resolve_single(&step_provider_name, None).await?.provider)
            } else {
                None
            };
            let is_streaming = stream_tx.is_some();

            let sent_tool_defs = Arc::new(OnceLock::new());
            let sent_tool_defs_terminal = Arc::clone(&sent_tool_defs);

            let step_result = execute_middleware_chain(middleware, pending_step, move |mut final_step| {
                let fake_reply = fake_reply;
                let provider_for_step = provider_for_step;
                let step_continuation = step_continuation;
                let sent_tool_defs_terminal = sent_tool_defs_terminal;
                Box::pin(async move {
                    let _ = sent_tool_defs_terminal.set(final_step.tools.clone());
                    if let Some(reply) = fake_reply {
                        let resp = reply.into_step_response(&final_step.provider, &final_step.model);
                        return Ok(StepResult::respond(resp));
                    }
                    let provider = provider_for_step.ok_or_else(|| {
                        Error::msg(format!("AI provider `{}` could not be resolved", final_step.provider))
                    })?;
                    for message in &mut final_step.messages {
                        message.resolve_attachments().await?;
                    }
                    let request = final_step.into_request(step_continuation);
                    if is_streaming {
                        let stream = provider.stream_step(&request).await?;
                        Ok(StepResult::stream(stream))
                    } else {
                        let response = provider.generate_step(&request).await?;
                        Ok(StepResult::respond(response))
                    }
                })
            })
            .await;

            let step_result = match step_result {
                Ok(res) => res,
                Err(error) => {
                    let _ = crate::event::dispatch(events::StepFailed {
                        invocation_id: invocation_id.to_owned(),
                        step_number,
                        agent: agent_name.to_owned(),
                        provider: step_provider_name,
                        model: step_model_name,
                        error: error.to_string(),
                        usage: None,
                    })
                    .await;
                    next_target = Some(
                        next_failover_target(
                            error,
                            &mut failover_targets,
                            invocation_id,
                            agent_name,
                            &default_provider,
                        )
                        .await?,
                    );
                    return Ok(ControlFlow::Continue(()));
                }
            };

            let active_tool_defs = Arc::try_unwrap(sent_tool_defs)
                .ok()
                .and_then(OnceLock::into_inner)
                .unwrap_or(active_tool_defs);

            let StepResult { kind, on_complete } = step_result;

            let mut step_response = match kind {
                StepResultKind::Stop => {
                    if let Some(replaced) = replaced_history {
                        all_messages = replaced;
                    }
                    stopped_by = StoppedBy::Middleware;
                    return Ok(ControlFlow::Break(()));
                }
                StepResultKind::Response(resp) => {
                    let mut resp = *resp;
                    resp.drop_cut_off_tool_calls();
                    if let Some(tx) = stream_tx {
                        if !stream_started {
                            stream_started = true;
                            let _ = tx
                                .send(Ok(Event::StreamStart {
                                    invocation_id: invocation_id.to_owned(),
                                    conversation_id: conversation_id.map(|id| id.as_str().to_owned()),
                                    provider: resp.provider.clone(),
                                    model: resp.model.clone(),
                                }))
                                .await;
                        }
                        let _ = tx
                            .send(Ok(Event::StepStart {
                                step: step_number,
                                provider: resp.provider.clone(),
                                model: resp.model.clone(),
                            }))
                            .await;
                        if !resp.reasoning.is_empty() {
                            let id = format!("reasoning_{step_number}");
                            let _ = tx.send(Ok(Event::ReasoningStart { id: id.clone() })).await;
                            let _ = tx
                                .send(Ok(Event::ReasoningDelta {
                                    id: id.clone(),
                                    delta: resp.reasoning.clone(),
                                }))
                                .await;
                            let _ = tx.send(Ok(Event::ReasoningEnd { id })).await;
                        }
                        if !resp.text.is_empty() {
                            let id = format!("text_{step_number}");
                            let _ = tx.send(Ok(Event::TextStart { id: id.clone() })).await;
                            let _ = tx
                                .send(Ok(Event::TextDelta {
                                    id: id.clone(),
                                    delta: resp.text.clone(),
                                }))
                                .await;
                            let _ = tx.send(Ok(Event::TextEnd { id })).await;
                        }
                        for call in &resp.tool_calls {
                            let _ = tx.send(Ok(Event::ToolCall(call.clone()))).await;
                        }
                        for citation in &resp.citations {
                            let _ = tx.send(Ok(Event::Citation(citation.clone()))).await;
                        }
                    }
                    resp
                }
                StepResultKind::Stream(mut step_stream) => {
                    if let Some(tx) = stream_tx {
                        if !stream_started {
                            stream_started = true;
                            let _ = tx
                                .send(Ok(Event::StreamStart {
                                    invocation_id: invocation_id.to_owned(),
                                    conversation_id: conversation_id.map(|id| id.as_str().to_owned()),
                                    provider: step_provider_name.clone(),
                                    model: step_model_name.clone(),
                                }))
                                .await;
                        }
                        let _ = tx
                            .send(Ok(Event::StepStart {
                                step: step_number,
                                provider: step_provider_name.clone(),
                                model: step_model_name.clone(),
                            }))
                            .await;

                        let mut text = String::new();
                        let mut reasoning_buf = String::new();
                        let mut tool_calls = Vec::new();
                        let mut citations = Vec::new();
                        let mut unfinished_inputs: BTreeMap<String, (String, String)> = BTreeMap::new();
                        let mut reported_usage: Option<Usage> = None;
                        let mut finish = None;

                        while let Some(item) = step_stream.next().await {
                            match item {
                                Ok(event) => match event {
                                    StepEvent::TextStart { id } => {
                                        let _ = tx.send(Ok(Event::TextStart { id })).await;
                                    }
                                    StepEvent::TextDelta { id, delta } => {
                                        text.push_str(&delta);
                                        let _ = tx.send(Ok(Event::TextDelta { id, delta })).await;
                                    }
                                    StepEvent::TextEnd { id } => {
                                        let _ = tx.send(Ok(Event::TextEnd { id })).await;
                                    }
                                    StepEvent::ReasoningStart { id } => {
                                        let _ = tx.send(Ok(Event::ReasoningStart { id })).await;
                                    }
                                    StepEvent::ReasoningDelta { id, delta } => {
                                        reasoning_buf.push_str(&delta);
                                        let _ = tx.send(Ok(Event::ReasoningDelta { id, delta })).await;
                                    }
                                    StepEvent::ReasoningEnd { id } => {
                                        let _ = tx.send(Ok(Event::ReasoningEnd { id })).await;
                                    }
                                    StepEvent::ToolInputStart { id, tool_name } => {
                                        unfinished_inputs.insert(id.clone(), (tool_name.clone(), String::new()));
                                        let _ = tx.send(Ok(Event::ToolInputStart { id, tool_name })).await;
                                    }
                                    StepEvent::ToolInputDelta { id, delta } => {
                                        if let Some((_, buf)) = unfinished_inputs.get_mut(&id) {
                                            buf.push_str(&delta);
                                        }
                                        let _ = tx.send(Ok(Event::ToolInputDelta { id, delta })).await;
                                    }
                                    StepEvent::ToolCall(call) => tool_calls.push(call),
                                    StepEvent::Citation(citation) => {
                                        citations.push(citation.clone());
                                        let _ = tx.send(Ok(Event::Citation(citation))).await;
                                    }
                                    StepEvent::ProviderTool {
                                        provider,
                                        item_id,
                                        kind,
                                        data,
                                    } => {
                                        let _ = tx
                                            .send(Ok(Event::ProviderTool {
                                                provider,
                                                item_id,
                                                kind,
                                                data,
                                            }))
                                            .await;
                                    }
                                    StepEvent::Usage(usage) => {
                                        reported_usage = Some(usage);
                                    }
                                    StepEvent::Finish(mut resp) => {
                                        if resp.text.is_empty() && !text.is_empty() {
                                            resp.text = std::mem::take(&mut text);
                                        }
                                        if resp.reasoning.is_empty() && !reasoning_buf.is_empty() {
                                            resp.reasoning = std::mem::take(&mut reasoning_buf);
                                        }
                                        if resp.tool_calls.is_empty() && !tool_calls.is_empty() {
                                            resp.tool_calls = std::mem::take(&mut tool_calls);
                                        }
                                        if resp.citations.is_empty() && !citations.is_empty() {
                                            resp.citations = std::mem::take(&mut citations);
                                        }
                                        // Clients may run a call as soon as they receive it, so wait for the finish reason...
                                        resp.drop_cut_off_tool_calls();
                                        for call in &resp.tool_calls {
                                            unfinished_inputs.remove(&call.id);
                                            let _ = tx.send(Ok(Event::ToolCall(call.clone()))).await;
                                        }
                                        finish = Some(resp);
                                    }
                                },
                                Err(error) => {
                                    let _ = crate::event::dispatch(events::StepFailed {
                                        invocation_id: invocation_id.to_owned(),
                                        step_number,
                                        agent: agent_name.to_owned(),
                                        provider: step_provider_name,
                                        model: step_model_name,
                                        error: error.to_string(),
                                        usage: reported_usage,
                                    })
                                    .await;
                                    return Err(error);
                                }
                            }
                        }

                        // Report any tool calls that started streaming but won't run...
                        for (id, (tool_name, input)) in unfinished_inputs {
                            let _ = tx
                                .send(Ok(Event::ToolInputError {
                                    id,
                                    tool_name,
                                    input,
                                    error: "This tool call was not executed because the reply was cut off.".to_owned(),
                                }))
                                .await;
                        }

                        match finish {
                            Some(resp) => resp,
                            None => {
                                let error = unfinished_stream_error(&step_provider_name);
                                let _ = crate::event::dispatch(events::StepFailed {
                                    invocation_id: invocation_id.to_owned(),
                                    step_number,
                                    agent: agent_name.to_owned(),
                                    provider: step_provider_name,
                                    model: step_model_name,
                                    error: error.to_string(),
                                    usage: reported_usage,
                                })
                                .await;
                                return Err(error);
                            }
                        }
                    } else {
                        match collect_step_stream_with_usage(&mut step_stream, &step_provider_name, &step_model_name)
                            .await
                        {
                            Ok(resp) => resp,
                            Err((error, usage)) => {
                                let _ = crate::event::dispatch(events::StepFailed {
                                    invocation_id: invocation_id.to_owned(),
                                    step_number,
                                    agent: agent_name.to_owned(),
                                    provider: step_provider_name,
                                    model: step_model_name,
                                    error: error.to_string(),
                                    usage,
                                })
                                .await;
                                next_target = Some(
                                    next_failover_target(
                                        error,
                                        &mut failover_targets,
                                        invocation_id,
                                        agent_name,
                                        &default_provider,
                                    )
                                    .await?,
                                );
                                return Ok(ControlFlow::Continue(()));
                            }
                        }
                    }
                }
            };

            if let Some(replaced) = replaced_history {
                all_messages = replaced;
            }

            for callback in on_complete {
                callback(&step_response);
            }

            total_usage = total_usage.merge(&step_response.usage);
            all_citations.extend(step_response.citations.clone());

            let _ = crate::event::dispatch(events::StepCompleted {
                invocation_id: invocation_id.to_owned(),
                step_number,
                agent: agent_name.to_owned(),
                provider: step_response.provider.clone(),
                model: step_response.model.clone(),
                usage: step_response.usage.clone(),
                finish_reason: step_response.finish_reason,
            })
            .await;

            for call in &mut step_response.tool_calls {
                repair_tool_call(
                    &pending.agent,
                    tools,
                    call,
                    &active_tool_defs,
                    pending.repair_tool_call.as_ref(),
                )
                .await?;
            }

            let assistant_msg = Message::assistant_step(
                step_response.text.clone(),
                step_response.reasoning.clone(),
                step_response.tool_calls.clone(),
                step_response.replay_blocks.clone(),
                Some(step_response.provider.clone()),
            );

            let mut step_tool_results = Vec::new();
            let mut client_tool_pause = false;

            if !step_response.tool_calls.is_empty() {
                let outcome = execute_step_tools(
                    &pending.agent,
                    tools,
                    &step_response.tool_calls,
                    &active_tool_defs,
                    step_number + 1 >= max_steps,
                    concurrency,
                    repair_unknown_tools,
                    invocation_id,
                    step_number,
                    agent_name,
                    &pending.hooks.on_tool_start,
                    &pending.hooks.on_tool_finish,
                    active_fake.as_deref(),
                    stream_tx,
                )
                .await?;

                step_tool_results = outcome.results;
                pending_approvals = outcome.pending_approvals;
                client_tool_pause = outcome.tool_without_execute;
            }

            let mut tool_msg =
                (!step_tool_results.is_empty()).then(|| Message::tool_results(step_tool_results.clone()));
            let persisted_tool_msg = if active_fake.is_none()
                && let Some(msg) = &mut tool_msg
            {
                if conversation_id.is_some() {
                    msg.prepare_attachments_for_storage().await?;
                }
                let persisted = conversation_id.is_some().then(|| msg.clone());
                msg.resolve_attachments().await?;
                persisted
            } else {
                None
            };

            let mut message_usage = step_response.usage.clone();
            if let OutputRetry::Pending { usage, .. } = &output_retry {
                message_usage = usage.merge(&message_usage);
                output_retry = OutputRetry::Used;
            }

            let is_answer =
                step_response.tool_calls.is_empty() && step_response.finish_reason != FinishReason::Continue;
            let assistant_msg = if is_answer
                && matches!(output_retry, OutputRetry::Available)
                && !is_plain_text::<A::Output>()
                && step_number + 1 < max_steps
                && let Err(err) = parse_output::<A::Output>(&step_response.text)
            {
                let correction = Message::user(format!(
                    "Your previous response did not match the required JSON schema: {err}. \
                     Reply again with valid JSON matching the schema."
                ));
                output_retry = OutputRetry::Pending {
                    messages: vec![assistant_msg, correction],
                    usage: message_usage.clone(),
                };
                None
            } else {
                Some(assistant_msg)
            };

            // Store the tool calls once their tools finish, so a stopped or failed step leaves no unanswered calls...
            if let (Some(conv_id), Some(message)) = (conversation_id, &assistant_msg) {
                store_together(async || {
                    let record = TurnRecord {
                        status: Some(MessageStatus::Completed),
                        usage: Some(&message_usage),
                        provider: Some(step_response.provider.as_str()),
                        model: Some(step_response.model.as_str()),
                        invocation_id: Some(invocation_id),
                        citations: step_response.citations.as_slice(),
                        custom_meta: pending.conversation_meta.as_ref(),
                    };
                    append_conversation_message(conv_id, agent_name, message, &record).await?;

                    if let Some(tool_msg) = persisted_tool_msg.as_ref().or(tool_msg.as_ref()) {
                        let record = TurnRecord {
                            status: Some(MessageStatus::Completed),
                            custom_meta: pending.conversation_meta.as_ref(),
                            ..TurnRecord::default()
                        };
                        append_conversation_message(conv_id, agent_name, tool_msg, &record).await?;
                    }
                    if !pending_approvals.is_empty() {
                        mark_latest_assistant_status(conv_id, MessageStatus::AwaitingApproval).await?;
                    }
                    Ok(())
                })
                .await?;
            }

            for message in assistant_msg.into_iter().chain(tool_msg) {
                all_messages.push(message.clone());
                response_messages.push(message);
            }

            let completed_step = Step {
                number: step_number,
                provider: step_response.provider.clone(),
                model: step_response.model.clone(),
                text: step_response.text.clone(),
                reasoning: step_response.reasoning.clone(),
                tool_calls: step_response.tool_calls.clone(),
                tool_results: step_tool_results,
                finish_reason: step_response.finish_reason,
                raw_finish_reason: step_response.raw_finish_reason.clone(),
                usage: step_response.usage.clone(),
                raw_usage: step_response.raw_usage.clone(),
                citations: step_response.citations.clone(),
                replay_blocks: step_response.replay_blocks.clone(),
            };

            for hook in &pending.hooks.on_step_finish {
                hook(&completed_step).await;
            }

            if let Some(tx) = stream_tx {
                let _ = tx.send(Ok(Event::StepFinish(completed_step.clone()))).await;
            }

            if completed_step.finish_reason == FinishReason::ContentFilter && !is_plain_text::<A::Output>() {
                let reason = if completed_step.text.is_empty() {
                    "the model refused the request".to_owned()
                } else {
                    format!("the model refused the request: {}", completed_step.text)
                };
                return Err(Error::from(InvalidOutput {
                    reason,
                    raw_text: completed_step.text,
                }));
            }

            steps.push(completed_step);

            continuation_token = step_response.continuation_token.clone();
            prev_signature = Some(current_sig);
            final_step_response = Some(step_response);

            if !pending_approvals.is_empty() {
                stopped_by = StoppedBy::Approval;
                let _ = crate::event::dispatch(events::ToolApprovalRequested {
                    invocation_id: invocation_id.to_owned(),
                    agent: agent_name.to_owned(),
                    pending_approvals: pending_approvals.clone(),
                })
                .await;
                if let Some(tx) = stream_tx {
                    let _ = tx
                        .send(Ok(Event::ToolApprovalRequest {
                            pending_approvals: pending_approvals.clone(),
                        }))
                        .await;
                }
                return Ok(ControlFlow::Break(()));
            }

            if client_tool_pause {
                stopped_by = StoppedBy::ToolWithoutExecute;
                return Ok(ControlFlow::Break(()));
            }

            let stop_ctx = StopContext {
                steps: &steps,
                usage: &total_usage,
            };
            if let Some(met) = stop_conditions.iter().find(|cond| cond.is_met(&stop_ctx)) {
                stopped_by = if met.is_step_limit() {
                    StoppedBy::MaxSteps
                } else {
                    StoppedBy::StopCondition
                };
                return Ok(ControlFlow::Break(()));
            }

            if is_answer && !matches!(output_retry, OutputRetry::Pending { .. }) {
                if let Some(steering) = pending.steering.as_mut()
                    && step_number + 1 < max_steps
                    && let Some(queued_msg) = steering.promote_next_queued(step_number + 1)
                {
                    if let Some(conv_id) = conversation_id {
                        let record = TurnRecord {
                            status: Some(MessageStatus::Completed),
                            custom_meta: pending.conversation_meta.as_ref(),
                            ..TurnRecord::default()
                        };
                        append_conversation_message(conv_id, agent_name, &queued_msg, &record).await?;
                    }
                    all_messages.push(queued_msg.clone());
                    response_messages.push(queued_msg);
                    step_number += 1;
                    return Ok(ControlFlow::Continue(()));
                }

                stopped_by = StoppedBy::Model;
                return Ok(ControlFlow::Break(()));
            }

            step_number += 1;
            if step_number >= max_steps {
                stopped_by = StoppedBy::MaxSteps;
            }

            Ok::<_, Error>(ControlFlow::Continue(()))
        };

        if step.instrument(step_span).await?.is_break() {
            break;
        }
    }

    let final_text = final_step_response.as_ref().map(|r| r.text.clone()).unwrap_or_default();
    let final_provider = final_step_response
        .as_ref()
        .map(|r| r.provider.clone())
        .unwrap_or(default_provider);
    let final_model = final_step_response
        .as_ref()
        .map(|r| r.model.clone())
        .unwrap_or(default_model);
    let final_reason = final_step_response
        .as_ref()
        .map(|r| r.finish_reason)
        .unwrap_or(FinishReason::Stop);

    let combined_reasoning = steps
        .iter()
        .map(|s| s.reasoning.as_str())
        .filter(|r| !r.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    let output = if matches!(
        stopped_by,
        StoppedBy::Approval | StoppedBy::ToolWithoutExecute | StoppedBy::Middleware
    ) && !is_plain_text::<A::Output>()
        && final_text.trim().is_empty()
    {
        // When a structured agent pauses mid-loop for approval or middleware stop, fall back to a placeholder if possible...
        let placeholder = super::schema::example_from_schema(&A::Output::schema());
        serde_json::from_value::<A::Output>(placeholder).map_err(|error| {
            Error::from(InvalidOutput {
                reason: error.to_string(),
                raw_text: final_text.clone(),
            })
        })?
    } else {
        parse_output::<A::Output>(&final_text)?
    };

    let _ = crate::event::dispatch(events::AgentPrompted {
        invocation_id: invocation_id.to_owned(),
        agent: agent_name.to_owned(),
        provider: final_provider.clone(),
        model: final_model.clone(),
        steps: steps.len(),
        usage: total_usage.clone(),
        stopped_by,
    })
    .await;

    Ok(Response {
        output,
        text: final_text,
        reasoning: combined_reasoning,
        usage: total_usage,
        steps,
        messages: all_messages,
        citations: all_citations,
        pending_approvals,
        provider: final_provider,
        model: final_model,
        finish_reason: final_reason,
        stopped_by,
        invocation_id: invocation_id.to_owned(),
        conversation_id: conversation_id.map(|id| id.as_str().to_owned()),
    })
}

/// Take the next target to retry a failed step on, or return `error` when the step can't fail over.
async fn next_failover_target(
    error: Error,
    failover_targets: &mut std::vec::IntoIter<ResolvedTarget>,
    invocation_id: &str,
    agent_name: &str,
    from_provider: &str,
) -> Result<ResolvedTarget> {
    if !is_failoverable(&error) {
        return Err(error);
    }
    let Some(target) = failover_targets.next() else {
        return Err(error);
    };

    let _ = crate::event::dispatch(events::AgentFailedOver {
        invocation_id: invocation_id.to_owned(),
        agent: agent_name.to_owned(),
        from_provider: from_provider.to_owned(),
        to_provider: target.provider_name.clone(),
        error: error.to_string(),
    })
    .await;

    Ok(target)
}

fn resolve_default_max_steps<A: Agent>(tools: &Tools<A>, repair_unknown_tools: bool) -> usize {
    let base = if tools.is_empty() {
        5
    } else {
        ((tools.len() * 3) / 2).clamp(5, DEFAULT_MAX_STEPS_CEILING)
    };
    base + usize::from(repair_unknown_tools)
}

async fn execute_middleware_chain<F>(
    middleware: &[BoxedMiddleware],
    step: PendingStep,
    terminal: F,
) -> Result<StepResult>
where
    F: FnOnce(PendingStep) -> futures_util::future::BoxFuture<'static, Result<StepResult>> + Send + 'static,
{
    let mut next = Next::new(terminal);
    for mw in middleware.iter().rev() {
        let mw = mw.clone();
        let prev = next;
        next = Next::new(move |step| Box::pin(async move { mw.handle(step, prev).await }));
    }
    next.run(step).await
}

struct StepToolsOutcome {
    results: Vec<ToolResult>,
    pending_approvals: Vec<PendingApproval>,
    tool_without_execute: bool,
}

#[expect(clippy::too_many_arguments, reason = "internal tool execution helper")]
async fn execute_step_tools<A: Agent>(
    agent: &A,
    tools: &Tools<A>,
    calls: &[ToolCall],
    active_defs: &[ToolDefinition],
    is_final_step: bool,
    concurrency: Option<usize>,
    repair_unknown_tools: bool,
    invocation_id: &str,
    step_number: usize,
    agent_name: &str,
    on_tool_start: &[super::agent::OnToolStartFn],
    on_tool_finish: &[super::agent::OnToolFinishFn],
    active_fake: Option<&ActiveFake>,
    stream_tx: Option<&mpsc::Sender<Result<Event<A::Output>>>>,
) -> Result<StepToolsOutcome> {
    let mut pending_approvals = Vec::new();
    let mut tool_without_execute = false;
    let mut resolved_plan: Vec<(ToolCall, bool)> = Vec::new();

    for call in calls.iter().cloned() {
        let Some(tool) = find_active_tool(tools, active_defs, &call.name) else {
            if is_final_step || repair_unknown_tools {
                resolved_plan.push((call, false));
                continue;
            }
            return Err(Error::from(NoSuchTool { name: call.name }));
        };

        if !tool.has_execute() {
            tool_without_execute = true;
            continue;
        }

        if let Some(approval) = tool.check_approval(agent, &call.arguments) {
            pending_approvals.push(PendingApproval {
                id: call.id,
                tool: call.name,
                arguments: call.arguments,
                reason: approval.reason,
            });
            continue;
        }

        resolved_plan.push((call, true));
    }

    if tool_without_execute && resolved_plan.is_empty() {
        return Ok(StepToolsOutcome {
            results: Vec::new(),
            pending_approvals,
            tool_without_execute: true,
        });
    }

    let has_sequential = resolved_plan
        .iter()
        .any(|(call, exists)| *exists && tools.find(&call.name).is_some_and(Tool::is_sequential));
    let effective_concurrency = if has_sequential {
        1
    } else {
        concurrency.unwrap_or_else(|| resolved_plan.len().max(1))
    };

    let available_names = available_tool_names(active_defs);

    let results: Vec<ToolResult> = futures_util::stream::iter(resolved_plan)
        .map(|(call, exists)| {
            let available_names = available_names.clone();
            async move {
                let tool = if exists { tools.find(&call.name) } else { None };
                execute_one_tool(
                    agent,
                    tool,
                    call,
                    &available_names,
                    is_final_step,
                    invocation_id,
                    step_number,
                    agent_name,
                    on_tool_start,
                    on_tool_finish,
                    active_fake,
                    stream_tx,
                )
                .await
            }
        })
        .buffered(effective_concurrency)
        .collect()
        .await;

    Ok(StepToolsOutcome {
        results,
        pending_approvals,
        tool_without_execute,
    })
}

#[expect(clippy::too_many_arguments, reason = "internal single-tool runner")]
async fn execute_one_tool<A: Agent>(
    agent: &A,
    tool: Option<&Tool<A>>,
    call: ToolCall,
    available_names: &str,
    is_final_step: bool,
    invocation_id: &str,
    step_number: usize,
    agent_name: &str,
    on_tool_start: &[super::agent::OnToolStartFn],
    on_tool_finish: &[super::agent::OnToolFinishFn],
    active_fake: Option<&ActiveFake>,
    stream_tx: Option<&mpsc::Sender<Result<Event<A::Output>>>>,
) -> ToolResult {
    let Some(tool) = tool else {
        let message = if is_final_step {
            "The agent reached its maximum number of steps without running this tool call.".to_owned()
        } else {
            format!(
                "Tool '{}' does not exist. Available tools: {available_names}.",
                call.name
            )
        };
        let result = ToolResult {
            id: call.id,
            name: call.name,
            arguments: call.arguments,
            output: ToolOutput::Text(message),
            result_id: call.result_id,
            failed: true,
            denied: false,
        };
        if let Some(tx) = stream_tx {
            let _ = tx
                .send(Ok(Event::ToolResult {
                    result: result.clone(),
                    preliminary: false,
                }))
                .await;
        }
        return result;
    };

    if is_final_step {
        let result = ToolResult {
            id: call.id,
            name: call.name,
            arguments: call.arguments,
            output: ToolOutput::Text(
                "The agent reached its maximum number of steps without running this tool call.".to_owned(),
            ),
            result_id: call.result_id,
            failed: true,
            denied: false,
        };
        if let Some(tx) = stream_tx {
            let _ = tx
                .send(Ok(Event::ToolResult {
                    result: result.clone(),
                    preliminary: false,
                }))
                .await;
        }
        return result;
    }

    if let Some(fake) = active_fake {
        fake.record_tool_call(&call.name);
    }

    for hook in on_tool_start {
        hook(&call).await;
    }

    let tool_span = tracing::info_span!(
        "ai.tool",
        "gen_ai.tool.name" = %call.name,
        "gen_ai.tool.call.id" = %call.id,
    );

    async {
        let (prelim_tx, mut prelim_rx) = if stream_tx.is_some() {
            let (tx, rx) = mpsc::unbounded_channel::<ToolOutput>();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };

        let ctx = ToolContext::new(invocation_id.to_owned(), call.id.clone(), step_number, prelim_tx);
        let attempt_result = if let (Some(rx), Some(tx)) = (prelim_rx.as_mut(), stream_tx) {
            let execute = tool.execute(agent, ctx, call.arguments.clone());
            tokio::pin!(execute);

            let result = loop {
                tokio::select! {
                    biased;
                    Some(prelim) = rx.recv() => {
                        let _ = tx
                            .send(Ok(Event::ToolResult {
                                result: ToolResult {
                                    id: call.id.clone(),
                                    name: call.name.clone(),
                                    arguments: call.arguments.clone(),
                                    output: prelim,
                                    result_id: call.result_id.clone(),
                                    failed: false,
                                    denied: false,
                                },
                                preliminary: true,
                            }))
                            .await;
                    }
                    result = &mut execute => break result,
                }
            };

            // Drain any progress updates sent right before `execute` completed...
            while let Ok(prelim) = rx.try_recv() {
                let _ = tx
                    .send(Ok(Event::ToolResult {
                        result: ToolResult {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            arguments: call.arguments.clone(),
                            output: prelim,
                            result_id: call.result_id.clone(),
                            failed: false,
                            denied: false,
                        },
                        preliminary: true,
                    }))
                    .await;
            }

            result
        } else {
            tool.execute(agent, ctx, call.arguments.clone()).await
        };

        let result = match attempt_result {
            Ok(output) => {
                let _ = crate::event::dispatch(events::ToolInvoked {
                    invocation_id: invocation_id.to_owned(),
                    tool_call_id: call.id.clone(),
                    agent: agent_name.to_owned(),
                    tool: call.name.clone(),
                    successful: true,
                })
                .await;
                ToolResult {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                    output,
                    result_id: call.result_id,
                    failed: false,
                    denied: false,
                }
            }
            Err(error) => {
                let (model_msg, should_report) = tool_error_for_model(&error);
                let error_text = error.to_string();
                if should_report {
                    crate::error::report_from_framework(error);
                }
                let _ = crate::event::dispatch(events::ToolFailed {
                    invocation_id: invocation_id.to_owned(),
                    tool_call_id: call.id.clone(),
                    agent: agent_name.to_owned(),
                    tool: call.name.clone(),
                    error: error_text,
                })
                .await;
                let _ = crate::event::dispatch(events::ToolInvoked {
                    invocation_id: invocation_id.to_owned(),
                    tool_call_id: call.id.clone(),
                    agent: agent_name.to_owned(),
                    tool: call.name.clone(),
                    successful: false,
                })
                .await;
                ToolResult {
                    id: call.id,
                    name: call.name,
                    arguments: call.arguments,
                    output: ToolOutput::Text(model_msg),
                    result_id: call.result_id,
                    failed: true,
                    denied: false,
                }
            }
        };

        for hook in on_tool_finish {
            hook(&result).await;
        }

        if let Some(tx) = stream_tx {
            let _ = tx
                .send(Ok(Event::ToolResult {
                    result: result.clone(),
                    preliminary: false,
                }))
                .await;
        }

        result
    }
    .instrument(tool_span)
    .await
}

/// Repair an unknown tool name or invalid arguments in place, so the approval check, the message
/// history, and execution all see the call that will run.
async fn repair_tool_call<A: Agent>(
    agent: &A,
    tools: &Tools<A>,
    call: &mut ToolCall,
    active_defs: &[ToolDefinition],
    prompt_hook: Option<&super::agent::RepairToolCallFn>,
) -> Result<()> {
    if find_active_tool(tools, active_defs, &call.name).is_none() {
        let failed = FailedToolCall {
            tool_call: call.clone(),
            kind: FailedToolCallKind::NoSuchTool,
            error: format!("unknown tool `{}`", call.name),
            available_tools: active_defs.to_vec(),
        };
        if let Some(repaired) = run_repair_hooks(agent, prompt_hook, failed).await? {
            *call = repaired;
        }
    }

    if let Some(tool) = find_active_tool(tools, active_defs, &call.name)
        && let Err(error) = tool.validate_input(&call.arguments)
    {
        let failed = FailedToolCall {
            tool_call: call.clone(),
            kind: FailedToolCallKind::InvalidInput,
            error: error.to_string(),
            available_tools: active_defs.to_vec(),
        };
        if let Ok(Some(repaired)) = run_repair_hooks(agent, prompt_hook, failed).await {
            call.arguments = repaired.arguments;
        }
    }

    Ok(())
}

async fn run_repair_hooks<A: Agent>(
    agent: &A,
    prompt_hook: Option<&super::agent::RepairToolCallFn>,
    failed: FailedToolCall,
) -> Result<Option<ToolCall>> {
    if let Some(hook) = prompt_hook
        && let Some(repaired) = hook(failed.clone()).await?
    {
        return Ok(Some(repaired));
    }
    agent.repair_tool_call(failed).await
}

/// Tool calls from the latest assistant message that have no result yet.
fn unanswered_calls(messages: &[Message]) -> Vec<ToolCall> {
    let Some(last_assistant_idx) = messages.iter().rposition(|m| m.role == Role::Assistant) else {
        return Vec::new();
    };
    let answered: HashSet<&str> = messages[last_assistant_idx + 1..]
        .iter()
        .flat_map(Message::tool_results_iter)
        .map(|result| result.id.as_str())
        .collect();

    messages[last_assistant_idx]
        .tool_calls()
        .filter(|call| !answered.contains(call.id.as_str()))
        .cloned()
        .collect()
}

/// Deny the calls a paused turn left unanswered, because providers reject a tool call that isn't
/// followed by its result.
fn deny_unanswered_calls(messages: &[Message]) -> Option<Message> {
    let denied: Vec<ToolResult> = unanswered_calls(messages)
        .into_iter()
        .map(|call| {
            denied_result(
                call,
                "The user sent a new message instead of responding to this tool call.",
            )
        })
        .collect();

    (!denied.is_empty()).then(|| Message::tool_results(denied))
}

fn denied_result(call: ToolCall, reason: &str) -> ToolResult {
    ToolResult {
        id: call.id,
        name: call.name,
        arguments: call.arguments,
        output: ToolOutput::Text(reason.to_owned()),
        result_id: call.result_id,
        failed: true,
        denied: true,
    }
}

#[expect(clippy::too_many_arguments, reason = "internal approval resumption helper")]
async fn resume_from_approvals<A: Agent>(
    agent: &A,
    tools: &Tools<A>,
    messages: &[Message],
    decisions: &Decisions,
    invocation_id: &str,
    agent_name: &str,
    on_tool_start: &[super::agent::OnToolStartFn],
    on_tool_finish: &[super::agent::OnToolFinishFn],
    active_fake: Option<&ActiveFake>,
) -> Result<(Vec<ToolResult>, bool)> {
    let pending_calls = unanswered_calls(messages);
    if pending_calls.is_empty() {
        return Err(ApprovalMismatch::conflict("there are no tool calls pending approval"));
    }

    let pending_ids: HashSet<&str> = pending_calls.iter().map(|c| c.id.as_str()).collect();
    for id in decisions.by_id.keys() {
        if !pending_ids.contains(id.as_str()) {
            return Err(ApprovalMismatch::conflict(format!(
                "approval decision `{id}` doesn't match any pending tool call"
            )));
        }
    }

    let mut results = Vec::with_capacity(pending_calls.len());
    let mut any_should_continue = false;

    for call in pending_calls {
        let Some(decision) = decisions.decision_for(&call.id) else {
            return Err(ApprovalMismatch::conflict(format!(
                "missing approval decision for pending tool call `{}`",
                call.id
            )));
        };

        match decision {
            Decision::Reject { reason } => {
                // A rejection with an explicit explanation continues the loop so the model can adapt;
                // a bare rejection with no reason stops cleanly if every call was bare-rejected...
                if reason.is_some() {
                    any_should_continue = true;
                }
                let reason = reason.as_deref().unwrap_or("The user rejected this tool call.");
                results.push(denied_result(call, reason));
            }
            Decision::Approve | Decision::Edit { .. } => {
                any_should_continue = true;
                let arguments = match decision {
                    Decision::Edit { arguments } => arguments.clone(),
                    _ => call.arguments.clone(),
                };
                let tool = tools.find(&call.name).ok_or_else(|| {
                    Error::from(NoSuchTool {
                        name: call.name.clone(),
                    })
                })?;

                let mut exec_call = call;
                exec_call.arguments = arguments;

                if let Some(fake) = active_fake {
                    fake.record_tool_call(&exec_call.name);
                }
                for hook in on_tool_start {
                    hook(&exec_call).await;
                }

                let ctx = ToolContext::new(invocation_id.to_owned(), exec_call.id.clone(), 0, None);
                let result = match tool.execute(agent, ctx, exec_call.arguments.clone()).await {
                    Ok(output) => {
                        let _ = crate::event::dispatch(events::ToolInvoked {
                            invocation_id: invocation_id.to_owned(),
                            tool_call_id: exec_call.id.clone(),
                            agent: agent_name.to_owned(),
                            tool: exec_call.name.clone(),
                            successful: true,
                        })
                        .await;
                        ToolResult {
                            id: exec_call.id,
                            name: exec_call.name,
                            arguments: exec_call.arguments,
                            output,
                            result_id: exec_call.result_id,
                            failed: false,
                            denied: false,
                        }
                    }
                    Err(error) => {
                        let (model_msg, should_report) = tool_error_for_model(&error);
                        if should_report {
                            crate::error::report_from_framework(error);
                        }
                        ToolResult {
                            id: exec_call.id,
                            name: exec_call.name,
                            arguments: exec_call.arguments,
                            output: ToolOutput::Text(model_msg),
                            result_id: exec_call.result_id,
                            failed: true,
                            denied: false,
                        }
                    }
                };
                for hook in on_tool_finish {
                    hook(&result).await;
                }
                results.push(result);
            }
        }
    }

    Ok((results, any_should_continue))
}

fn find_active_tool<'a, A: Agent>(
    tools: &'a Tools<A>,
    active_defs: &[ToolDefinition],
    name: &str,
) -> Option<&'a Tool<A>> {
    let is_active = active_defs
        .iter()
        .any(|def| matches!(def, ToolDefinition::Function { name: def_name, .. } if def_name == name));
    if !is_active {
        return None;
    }
    tools.find(name)
}

fn available_tool_names(defs: &[ToolDefinition]) -> String {
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|def| match def {
            ToolDefinition::Function { name, .. } => Some(name.as_str()),
            ToolDefinition::Provider(_) => None,
        })
        .collect();
    if names.is_empty() {
        "none".to_owned()
    } else {
        names.join(", ")
    }
}

fn is_plain_text<O: 'static>() -> bool {
    TypeId::of::<O>() == TypeId::of::<String>()
}

fn build_response_format<O: Schema + 'static>() -> ResponseFormat {
    if is_plain_text::<O>() {
        ResponseFormat::Text
    } else {
        let full = std::any::type_name::<O>();
        let short = full.rsplit("::").next().unwrap_or("Output").to_owned();
        ResponseFormat::JsonSchema {
            name: short,
            description: None,
            schema: O::schema(),
            strict: true,
        }
    }
}

fn parse_output<O: Schema + DeserializeOwned + 'static>(raw_text: &str) -> Result<O> {
    if is_plain_text::<O>() {
        let boxed: Box<dyn Any> = Box::new(raw_text.to_owned());
        return Ok(*boxed.downcast::<O>().expect("checked String"));
    }

    let cleaned = strip_json_fence(raw_text);
    let parsed: O = serde_json::from_str(cleaned)
        .or_else(|error| {
            if error.is_data() {
                super::schema::with_defaults(serde_json::from_str(cleaned)?, error)
            } else {
                Err(error)
            }
        })
        .map_err(|error| {
            Error::from(InvalidOutput {
                reason: error.to_string(),
                raw_text: raw_text.to_owned(),
            })
        })?;

    if let Err(errors) = parsed.validate() {
        return Err(Error::from(InvalidOutput {
            reason: errors.join("; "),
            raw_text: raw_text.to_owned(),
        }));
    }

    Ok(parsed)
}

fn strip_json_fence(text: &str) -> &str {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map_or(rest, |(_, body)| body);
        if let Some(body) = after_lang.strip_suffix("```") {
            return body.trim();
        }
    }
    trimmed
}

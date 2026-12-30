//! Anthropic Messages API text provider (`/v1/messages`).

use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use futures_util::StreamExt;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::{TimeLimit, map_http_error, map_laravel_cloud_http_error, redact_api_key};
use crate::ai::config::Anthropic;
use crate::ai::error::{InsufficientCredits, Overloaded, ProviderError, RateLimited};
use crate::ai::message::{
    Attachment, AttachmentSource, Citation, ContentPart, FinishReason, Message, ReasoningEffort, ReplayBlock, Role,
    Usage,
};
use crate::ai::provider::TextProvider;
use crate::ai::step::{ResponseFormat, StepEvent, StepRequest, StepResponse, StepStream};
use crate::ai::tool::{ProviderTool, ToolCall, ToolChoice, ToolDefinition, ToolOutput};
use crate::http::client;
use crate::{Error, Result};

pub(crate) struct AnthropicProvider {
    name: String,
    config: Anthropic,
    use_bearer_auth: bool,
    anthropic_beta: Option<String>,
    laravel_cloud_errors: bool,
}

impl AnthropicProvider {
    pub(crate) fn new(name: &str, config: Anthropic) -> Self {
        Self {
            name: name.to_owned(),
            config,
            use_bearer_auth: false,
            anthropic_beta: None,
            laravel_cloud_errors: false,
        }
    }

    pub(crate) fn for_laravel_cloud(name: &str, config: Anthropic, anthropic_beta: Option<String>) -> Self {
        Self {
            name: name.to_owned(),
            config,
            use_bearer_auth: true,
            anthropic_beta,
            laravel_cloud_errors: true,
        }
    }

    fn api_key(&self) -> Result<&str> {
        let env_name = if self.laravel_cloud_errors {
            "LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY"
        } else {
            "ANTHROPIC_API_KEY"
        };
        self.config
            .api_key
            .as_deref()
            .filter(|k| !k.is_empty())
            .ok_or_else(|| Error::msg(format!("AI provider `{}` has no `{env_name}` configured", self.name)))
    }

    fn map_error(&self, response: &client::Response) -> Error {
        if self.laravel_cloud_errors {
            map_laravel_cloud_http_error(&self.name, self.config.api_key.as_deref(), response)
        } else {
            map_http_error(&self.name, self.config.api_key.as_deref(), response)
        }
    }

    fn endpoint(&self) -> String {
        format!("{}/messages", self.config.base_url.trim_end_matches('/'))
    }

    fn build_body(&self, request: &StepRequest, stream: bool) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("max_tokens".into(), json!(request.max_tokens.unwrap_or(4096)));
        body.insert("stream".into(), json!(stream));

        if let Some(instructions) = super::system_instructions(request) {
            if request.cache_instructions {
                body.insert(
                    "system".into(),
                    json!([{
                        "type": "text",
                        "text": instructions,
                        "cache_control": { "type": "ephemeral" }
                    }]),
                );
            } else {
                body.insert("system".into(), json!(instructions));
            }
        }

        body.insert(
            "messages".into(),
            Value::Array(encode_messages(&self.name, &request.messages)),
        );

        let version = claude_version(&request.model);
        let mut output_config = Map::new();

        if let Some((thinking, effort)) = encode_reasoning(version, request.reasoning) {
            if request.max_tokens.is_none()
                && let Some(budget) = thinking.get("budget_tokens").and_then(Value::as_u64)
            {
                let required = budget.saturating_add(4096);
                let current = body.get("max_tokens").and_then(Value::as_u64).unwrap_or(4096);
                if current < required {
                    body.insert("max_tokens".into(), json!(required));
                }
            }
            body.insert("thinking".into(), thinking);
            if let Some(effort) = effort {
                output_config.insert("effort".into(), json!(effort));
            }
        }

        if version < (4, 7)
            && matches!(
                request.reasoning,
                ReasoningEffort::ProviderDefault | ReasoningEffort::None
            )
        {
            if let Some(temp) = request.temperature {
                body.insert("temperature".into(), json!(temp));
            }
            if let Some(top_p) = request.top_p {
                body.insert("top_p".into(), json!(top_p));
            }
        }
        if !request.stop_sequences.is_empty() {
            body.insert("stop_sequences".into(), json!(request.stop_sequences));
        }

        // Anthropic's Claude 5.x models return empty responses when given `tools` alongside
        // `tool_choice: {"type": "none"}`. Omit both when history has no prior tool blocks;
        // keep them only when replaying prior tool turns where Anthropic requires tool schemas.
        let omit_tools_for_none =
            matches!(request.tool_choice, Some(ToolChoice::None)) && !history_has_tool_blocks(&request.messages);

        if !omit_tools_for_none {
            if !request.tools.is_empty() {
                let mut tools = encode_tools(&request.tools);
                if request.cache_tool_definitions
                    && let Some(Value::Object(last)) = tools.last_mut()
                {
                    last.insert("cache_control".into(), json!({ "type": "ephemeral" }));
                }
                if !tools.is_empty() {
                    body.insert("tools".into(), Value::Array(tools));
                }
            }

            if let Some(choice) = &request.tool_choice {
                body.insert("tool_choice".into(), encode_tool_choice(choice));
            }
        }

        if let ResponseFormat::JsonSchema { schema, .. } = &request.response_format {
            output_config.insert(
                "format".into(),
                json!({
                    "type": "json_schema",
                    "schema": normalize_anthropic_schema(schema),
                }),
            );
        }

        if !output_config.is_empty() {
            body.insert("output_config".into(), Value::Object(output_config));
        }

        if let Some(extra) = request.provider_options.for_provider("anthropic") {
            for (key, value) in extra {
                body.insert(key.clone(), value.clone());
            }
        }

        Value::Object(body)
    }

    fn prepare_http(&self, request: &StepRequest, body: Value) -> Result<client::PendingRequest> {
        let key = self.api_key()?;
        let mut req = client::post(self.endpoint()).header("anthropic-version", &self.config.version);
        req = if self.use_bearer_auth {
            req.token(key)
        } else {
            req.header("x-api-key", key)
        };
        if let Some(beta) = &self.anthropic_beta {
            req = req.header("anthropic-beta", beta);
        }
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        req = req.json(body);
        if let Some(timeout) = request.timeout {
            req = req.time_limit(timeout);
        }
        Ok(req)
    }
}

impl TextProvider for AnthropicProvider {
    async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
        let body = self.build_body(request, true);
        let pending = self.prepare_http(request, body)?;
        let streamed = pending.stream().await?;

        if !streamed.successful() {
            let full = streamed.into_response().await?;
            return Err(self.map_error(&full));
        }

        let sse = streamed.events();

        let out = futures_util::stream::unfold(
            (
                sse,
                AnthropicStreamState::new(self.name.clone(), self.config.api_key.clone(), request.model.clone()),
                Vec::<Result<StepEvent>>::new(),
                false,
            ),
            |(mut sse, mut state, mut pending_events, done)| async move {
                loop {
                    if !pending_events.is_empty() {
                        let next = pending_events.remove(0);
                        return Some((next, (sse, state, pending_events, done)));
                    }
                    if done || state.finished {
                        return None;
                    }
                    match sse.next().await {
                        Some(Ok(event)) => {
                            let data = event.data().trim();
                            if data.is_empty() {
                                continue;
                            }
                            match serde_json::from_str::<Value>(data) {
                                Ok(payload) => {
                                    if let Err(err) = state.handle_event(&payload, &mut pending_events) {
                                        pending_events.push(Err(err));
                                        return Some((pending_events.remove(0), (sse, state, pending_events, true)));
                                    }
                                }
                                Err(error) => {
                                    return Some((
                                        Err(Error::from(ProviderError::new(
                                            &state.provider,
                                            None,
                                            format!("invalid Anthropic SSE JSON: {error}"),
                                            false,
                                        ))),
                                        (sse, state, pending_events, true),
                                    ));
                                }
                            }
                        }
                        Some(Err(error)) => {
                            return Some((Err(error.into()), (sse, state, pending_events, true)));
                        }
                        None => return None,
                    }
                }
            },
        );

        Ok(Box::pin(out))
    }

    async fn generate_step(&self, request: &StepRequest) -> Result<StepResponse> {
        let body = self.build_body(request, false);
        let response = self.prepare_http(request, body)?.await?;
        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json()?;
        Ok(parse_response(&self.name, &request.model, &payload))
    }
}

struct AnthropicStreamState {
    provider: String,
    api_key: Option<String>,
    model: String,
    response_id: Option<String>,
    text: String,
    reasoning: String,
    tool_calls: Vec<ToolCall>,
    citations: Vec<Citation>,
    seen_citation_urls: HashSet<String>,
    replay_blocks: Vec<ReplayBlock>,
    raw_usage: Value,
    finish_reason: FinishReason,
    raw_finish_reason: Option<String>,
    blocks: BTreeMap<usize, StreamedBlock>,
    finished: bool,
}

struct StreamedBlock {
    content: Value,
    input_json: String,
}

impl StreamedBlock {
    fn new(content: Value) -> Self {
        Self {
            content,
            input_json: String::new(),
        }
    }

    fn append(&mut self, field: &str, piece: &str) {
        if let Value::String(existing) = &mut self.content[field] {
            existing.push_str(piece);
        } else {
            self.content[field] = json!(piece);
        }
    }

    fn append_citation(&mut self, citation: &Value) {
        if let Value::Array(existing) = &mut self.content["citations"] {
            existing.push(citation.clone());
        } else {
            self.content["citations"] = json!([citation]);
        }
    }

    fn finish(mut self) -> Value {
        if !self.input_json.trim().is_empty() {
            self.content["input"] =
                serde_json::from_str(&self.input_json).unwrap_or_else(|_| Value::String(self.input_json));
        } else if block_type(&self.content).ends_with("tool_use") && self.content["input"].is_null() {
            self.content["input"] = json!({});
        }
        self.content
    }
}

impl AnthropicStreamState {
    fn new(provider: String, api_key: Option<String>, model: String) -> Self {
        Self {
            provider,
            api_key,
            model,
            response_id: None,
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            citations: Vec::new(),
            seen_citation_urls: HashSet::new(),
            replay_blocks: Vec::new(),
            raw_usage: Value::Null,
            finish_reason: FinishReason::Stop,
            raw_finish_reason: None,
            blocks: BTreeMap::new(),
            finished: false,
        }
    }

    fn handle_event(&mut self, payload: &Value, out: &mut Vec<Result<StepEvent>>) -> Result<()> {
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or_default();
        match kind {
            "message_start" => {
                if let Some(message) = payload.get("message") {
                    if let Some(id) = message.get("id").and_then(Value::as_str) {
                        self.response_id = Some(id.to_owned());
                    }
                    if let Some(model) = message.get("model").and_then(Value::as_str) {
                        self.model = model.to_owned();
                    }
                    if let Some(usage) = message.get("usage") {
                        merge_anthropic_usage(&mut self.raw_usage, usage);
                        if !self.raw_usage.is_null() {
                            out.push(Ok(StepEvent::Usage(parse_anthropic_usage(&self.raw_usage))));
                        }
                    }
                }
            }
            "content_block_start" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let block = payload.get("content_block").unwrap_or(&Value::Null);
                match block_type(block) {
                    "text" => out.push(Ok(StepEvent::TextStart {
                        id: format!("text_{index}"),
                    })),
                    "thinking" => out.push(Ok(StepEvent::ReasoningStart {
                        id: format!("thinking_{index}"),
                    })),
                    "tool_use" => out.push(Ok(StepEvent::ToolInputStart {
                        id: string_field(block, "id"),
                        tool_name: string_field(block, "name"),
                    })),
                    "fallback" => {
                        hand_off_to_fallback(&mut self.replay_blocks, &mut self.tool_calls);
                        if let Some(model) = block.pointer("/to/model").and_then(Value::as_str) {
                            self.model = model.to_owned();
                        }
                    }
                    _ => {}
                }
                if block.is_object() {
                    self.blocks.insert(index, StreamedBlock::new(block.clone()));
                }
            }
            "content_block_delta" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = payload.get("delta").unwrap_or(&Value::Null);
                let Some(block) = self.blocks.get_mut(&index) else {
                    return Ok(());
                };
                match block_type(delta) {
                    "text_delta" => {
                        let piece = string_field(delta, "text");
                        block.append("text", &piece);
                        self.text.push_str(&piece);
                        out.push(Ok(StepEvent::TextDelta {
                            id: format!("text_{index}"),
                            delta: piece,
                        }));
                    }
                    "thinking_delta" => {
                        let piece = string_field(delta, "thinking");
                        block.append("thinking", &piece);
                        self.reasoning.push_str(&piece);
                        out.push(Ok(StepEvent::ReasoningDelta {
                            id: format!("thinking_{index}"),
                            delta: piece,
                        }));
                    }
                    "signature_delta" => block.append("signature", &string_field(delta, "signature")),
                    "input_json_delta" => {
                        let piece = string_field(delta, "partial_json");
                        block.input_json.push_str(&piece);
                        if block_type(&block.content) == "tool_use" {
                            out.push(Ok(StepEvent::ToolInputDelta {
                                id: string_field(&block.content, "id"),
                                delta: piece,
                            }));
                        }
                    }
                    "citations_delta" => {
                        let Some(raw) = delta.get("citation") else {
                            return Ok(());
                        };
                        block.append_citation(raw);
                        if let Some(citation) = parse_citation(Some(raw))
                            && !citation.url.is_empty()
                            && self.seen_citation_urls.insert(citation.url.clone())
                        {
                            self.citations.push(citation.clone());
                            out.push(Ok(StepEvent::Citation(citation)));
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = self.blocks.remove(&index) {
                    let block = block.finish();
                    match block_type(&block) {
                        "text" => out.push(Ok(StepEvent::TextEnd {
                            id: format!("text_{index}"),
                        })),
                        "thinking" => out.push(Ok(StepEvent::ReasoningEnd {
                            id: format!("thinking_{index}"),
                        })),
                        "tool_use" => self.tool_calls.push(parse_tool_call(&block)),
                        _ => {}
                    }
                    if can_send_back(&block) {
                        self.replay_blocks.push(ReplayBlock::new(block));
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = payload.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.raw_finish_reason = Some(reason.to_owned());
                    self.finish_reason = map_anthropic_stop_reason(reason);
                }
                if let Some(usage) = payload.get("usage") {
                    merge_anthropic_usage(&mut self.raw_usage, usage);
                    if !self.raw_usage.is_null() {
                        out.push(Ok(StepEvent::Usage(parse_anthropic_usage(&self.raw_usage))));
                    }
                }
            }
            "message_stop" => {
                self.emit_finish(out);
            }
            "error" => {
                let message = payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                let error_type = payload
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let message = redact_api_key(message, self.api_key.as_deref());
                return Err(map_anthropic_stream_error(&self.provider, error_type, &message));
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_finish(&mut self, out: &mut Vec<Result<StepEvent>>) {
        self.finished = true;
        // A later `fallback` block discards the calls before it, so they aren't final until now...
        out.extend(
            self.tool_calls
                .iter()
                .cloned()
                .map(|call| Ok(StepEvent::ToolCall(call))),
        );
        out.push(Ok(StepEvent::Finish(StepResponse {
            text: std::mem::take(&mut self.text),
            reasoning: std::mem::take(&mut self.reasoning),
            tool_calls: std::mem::take(&mut self.tool_calls),
            finish_reason: self.finish_reason,
            raw_finish_reason: self.raw_finish_reason.take(),
            usage: parse_anthropic_usage(&self.raw_usage),
            raw_usage: self.raw_usage.take(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response_id: self.response_id.take(),
            continuation_token: None,
            replay_blocks: std::mem::take(&mut self.replay_blocks),
            citations: std::mem::take(&mut self.citations),
        })));
    }
}

fn parse_response(provider: &str, fallback_model: &str, payload: &Value) -> StepResponse {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    let mut replay_blocks = Vec::new();
    let mut citations = Vec::new();
    let mut seen_citation_urls = HashSet::new();

    if let Some(blocks) = payload.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block_type(block) == "fallback" {
                hand_off_to_fallback(&mut replay_blocks, &mut tool_calls);
            }
            if can_send_back(block) {
                replay_blocks.push(ReplayBlock::new(block.clone()));
            }
            match block_type(block) {
                "text" => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                    if let Some(cits) = block.get("citations").and_then(Value::as_array) {
                        for cit in cits {
                            if let Some(parsed) = parse_citation(Some(cit))
                                && !parsed.url.is_empty()
                                && seen_citation_urls.insert(parsed.url.clone())
                            {
                                citations.push(parsed);
                            }
                        }
                    }
                }
                "thinking" => {
                    if let Some(t) = block.get("thinking").and_then(Value::as_str) {
                        reasoning.push_str(t);
                    }
                }
                "tool_use" => tool_calls.push(parse_tool_call(block)),
                _ => {}
            }
        }
    }

    let raw_finish_reason = payload.get("stop_reason").and_then(Value::as_str).map(str::to_owned);
    let finish_reason = raw_finish_reason
        .as_deref()
        .map(map_anthropic_stop_reason)
        .unwrap_or(FinishReason::Stop);

    StepResponse {
        text,
        reasoning,
        tool_calls,
        finish_reason,
        raw_finish_reason,
        usage: parse_anthropic_usage(&payload["usage"]),
        raw_usage: payload["usage"].clone(),
        provider: provider.to_owned(),
        model: payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned(),
        response_id: payload.get("id").and_then(Value::as_str).map(str::to_owned),
        continuation_token: None,
        replay_blocks,
        citations,
    }
}

/// Discard the declining model's thinking and tool calls before a `fallback` block.
///
/// Anthropic wants the `fallback` block sent back between the text of both models, without
/// the declining model's thinking or tool calls.
fn hand_off_to_fallback(replay_blocks: &mut Vec<ReplayBlock>, tool_calls: &mut Vec<ToolCall>) {
    tool_calls.clear();
    replay_blocks.retain(|replay| matches!(block_type(&replay.data), "text" | "fallback"));
}

fn block_type(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn string_field(value: &Value, field: &str) -> String {
    value.get(field).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn parse_tool_call(block: &Value) -> ToolCall {
    ToolCall {
        id: string_field(block, "id"),
        name: string_field(block, "name"),
        arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
        result_id: None,
    }
}

/// Anthropic rejects empty text and unsigned thinking when a turn is sent back.
fn can_send_back(block: &Value) -> bool {
    match block_type(block) {
        "text" => !string_field(block, "text").is_empty(),
        "thinking" => !string_field(block, "signature").is_empty(),
        _ => true,
    }
}

fn replayed_blocks<'a>(provider: &str, message: &'a Message) -> impl Iterator<Item = &'a Value> {
    let same_provider = message.replay_provider.as_deref().is_none_or(|p| p == provider);
    message
        .replay_blocks
        .iter()
        .filter(move |_| same_provider)
        .map(|replay| &replay.data)
}

/// The calls Anthropic runs itself, such as web searches, and the results found in the history.
struct ServerTools<'a> {
    calls: HashSet<&'a str>,
    results: HashSet<&'a str>,
}

impl<'a> ServerTools<'a> {
    fn in_history(provider: &str, messages: &'a [Message]) -> Self {
        let mut calls = HashSet::new();
        let mut results = HashSet::new();
        for block in messages.iter().flat_map(|message| replayed_blocks(provider, message)) {
            calls.extend(server_tool_call_id(block));
            results.extend(server_tool_result_id(block));
        }
        Self { calls, results }
    }

    /// Anthropic rejects a result without its call, and a call without its result once the turn is over.
    fn accepts(&self, block: &Value, turn_is_open: bool) -> bool {
        if let Some(id) = server_tool_result_id(block) {
            return self.calls.contains(id);
        }
        server_tool_call_id(block).is_none_or(|id| turn_is_open || self.results.contains(id))
    }
}

fn server_tool_call_id(block: &Value) -> Option<&str> {
    block_type(block)
        .ends_with("_tool_use")
        .then(|| block.get("id").and_then(Value::as_str))
        .flatten()
}

fn server_tool_result_id(block: &Value) -> Option<&str> {
    block.get("tool_use_id").and_then(Value::as_str)
}

fn encode_assistant_content(message: &Message, replayed: &[&Value]) -> Vec<Value> {
    let replayed_text: String = replayed
        .iter()
        .filter(|block| block_type(block) == "text")
        .map(|block| string_field(block, "text"))
        .collect();
    let text = message.text();
    let mut changed_text = (text != replayed_text && !text.is_empty()).then(|| json!({ "type": "text", "text": text }));
    let mut replayed_calls = HashSet::new();
    let mut blocks = Vec::new();

    // The message's own text and tool calls win, since they may have been edited, repaired, or pruned...
    for &block in replayed {
        match block_type(block) {
            "text" if text != replayed_text => blocks.extend(changed_text.take()),
            "tool_use" => {
                if let Some(call) = message.tool_calls().find(|call| block["id"] == call.id) {
                    let mut block = block.clone();
                    block["name"] = json!(call.name);
                    block["input"] = call.arguments.clone();
                    blocks.push(block);
                    replayed_calls.insert(&call.id);
                }
            }
            _ => blocks.push(block.clone()),
        }
    }
    blocks.extend(changed_text);

    for call in message.tool_calls().filter(|call| !replayed_calls.contains(&call.id)) {
        blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": call.arguments,
        }));
    }
    blocks
}

fn encode_messages(provider: &str, messages: &[Message]) -> Vec<Value> {
    let server_tools = ServerTools::in_history(provider, messages);
    let last_user_message = messages.iter().rposition(|message| message.role == Role::User);
    let mut encoded = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            Role::System => {}
            Role::User => {
                let mut blocks = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } if !text.is_empty() => {
                            blocks.push(json!({ "type": "text", "text": text }));
                        }
                        ContentPart::Attachment(attachment) => {
                            blocks.push(encode_attachment_block(attachment));
                        }
                        _ => {}
                    }
                }
                if !blocks.is_empty() {
                    encoded.push(json!({ "role": "user", "content": blocks }));
                }
            }
            Role::Assistant => {
                let turn_is_open = last_user_message.is_none_or(|last| index > last);
                let replayed: Vec<&Value> = replayed_blocks(provider, message)
                    .filter(|block| server_tools.accepts(block, turn_is_open))
                    .collect();
                let blocks = encode_assistant_content(message, &replayed);
                if !blocks.is_empty() {
                    encoded.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            Role::Tool => {
                let mut blocks = Vec::new();
                for part in &message.content {
                    if let ContentPart::ToolResult(result) = part {
                        let mut block = Map::new();
                        block.insert("type".into(), json!("tool_result"));
                        block.insert("tool_use_id".into(), json!(result.id));
                        block.insert("content".into(), encode_tool_output(&result.output));
                        if result.failed || result.denied {
                            block.insert("is_error".into(), json!(true));
                        }
                        blocks.push(Value::Object(block));
                    }
                }
                if !blocks.is_empty() {
                    encoded.push(json!({ "role": "user", "content": blocks }));
                }
            }
        }
    }
    encoded
}

fn encode_attachment_block(attachment: &Attachment) -> Value {
    let block_type = if attachment.is_image() { "image" } else { "document" };
    let source = match &attachment.source {
        AttachmentSource::Base64 { data } => json!({
            "type": "base64",
            "media_type": attachment.media_type,
            "data": data,
        }),
        AttachmentSource::Url { url } => json!({
            "type": "url",
            "url": url,
        }),
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            unreachable!("attachments are resolved before provider dispatch")
        }
    };
    json!({ "type": block_type, "source": source })
}

fn encode_tool_output(output: &ToolOutput) -> Value {
    if !output.has_attachments() {
        return json!(output.as_text());
    }
    let ToolOutput::Content(parts) = output else {
        unreachable!("only ToolOutput::Content has attachments");
    };
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            ContentPart::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            ContentPart::Attachment(attachment) => {
                blocks.push(encode_attachment_block(attachment));
            }
            _ => {}
        }
    }
    Value::Array(blocks)
}

fn encode_tools(tools: &[ToolDefinition]) -> Vec<Value> {
    let mut encoded = Vec::new();
    for tool in tools {
        match tool {
            ToolDefinition::Function {
                name,
                description,
                parameters,
                strict,
            } => {
                let mut map = Map::new();
                map.insert("name".into(), json!(name));
                map.insert("description".into(), json!(description));
                map.insert("input_schema".into(), parameters.clone());
                if *strict {
                    map.insert("strict".into(), json!(true));
                }
                encoded.push(Value::Object(map));
            }
            ToolDefinition::Provider(ProviderTool::WebSearch {
                max_uses,
                allowed_domains,
                blocked_domains,
            }) => {
                let mut map = Map::new();
                map.insert("type".into(), json!("web_search_20250305"));
                map.insert("name".into(), json!("web_search"));
                if let Some(max) = max_uses {
                    map.insert("max_uses".into(), json!(max));
                }
                if !allowed_domains.is_empty() {
                    map.insert("allowed_domains".into(), json!(allowed_domains));
                }
                if !blocked_domains.is_empty() {
                    map.insert("blocked_domains".into(), json!(blocked_domains));
                }
                encoded.push(Value::Object(map));
            }
            ToolDefinition::Provider(ProviderTool::WebFetch {
                max_uses,
                allowed_domains,
            }) => {
                let mut map = Map::new();
                map.insert("type".into(), json!("web_fetch_20250910"));
                map.insert("name".into(), json!("web_fetch"));
                if let Some(max) = max_uses {
                    map.insert("max_uses".into(), json!(max));
                }
                if !allowed_domains.is_empty() {
                    map.insert("allowed_domains".into(), json!(allowed_domains));
                }
                encoded.push(Value::Object(map));
            }
            ToolDefinition::Provider(_) => {}
        }
    }
    encoded
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!({ "type": "auto" }),
        ToolChoice::None => json!({ "type": "none" }),
        ToolChoice::Required => json!({ "type": "any" }),
        ToolChoice::Tool(name) => json!({ "type": "tool", "name": name }),
    }
}

fn history_has_tool_blocks(messages: &[Message]) -> bool {
    messages.iter().any(|message| {
        message
            .content
            .iter()
            .any(|part| matches!(part, ContentPart::ToolCall(_) | ContentPart::ToolResult(_)))
    })
}

/// Normalize a JSON Schema for Anthropic's structured-output grammar compiler, which rejects
/// numeric/string/array range keywords (`minimum`, `maximum`, `minLength`, `maxLength`, `minItems`,
/// `maxItems`, `pattern`, `multipleOf`). Those bounds are moved into `description` hints for the
/// model while `Schema::validate()` still enforces them at runtime.
fn normalize_anthropic_schema(schema: &Value) -> Value {
    const STRIPPED: &[&str] = &[
        "minimum",
        "maximum",
        "exclusiveMinimum",
        "exclusiveMaximum",
        "multipleOf",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
        "pattern",
    ];

    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };

    let mut out = Map::new();
    let mut hints = Vec::new();

    for (key, value) in obj {
        if STRIPPED.contains(&key.as_str()) {
            hints.push(format!("{key}: {value}"));
            continue;
        }
        match key.as_str() {
            "properties" => {
                if let Some(props) = value.as_object() {
                    let mut normalized = Map::new();
                    for (prop_key, prop_val) in props {
                        normalized.insert(prop_key.clone(), normalize_anthropic_schema(prop_val));
                    }
                    out.insert(key.clone(), Value::Object(normalized));
                }
            }
            "items" => {
                out.insert(key.clone(), normalize_anthropic_schema(value));
            }
            "anyOf" | "oneOf" | "allOf" => {
                if let Some(variants) = value.as_array() {
                    out.insert(
                        key.clone(),
                        Value::Array(variants.iter().map(normalize_anthropic_schema).collect()),
                    );
                }
            }
            _ => {
                out.insert(key.clone(), value.clone());
            }
        }
    }

    if out.contains_key("properties") {
        out.insert("additionalProperties".into(), Value::Bool(false));
    }

    if !hints.is_empty() {
        let suffix = format!("Constraints: {}.", hints.join(", "));
        let desc = match out.get("description").and_then(Value::as_str) {
            Some(existing) if !existing.is_empty() => format!("{existing} ({suffix})"),
            _ => suffix,
        };
        out.insert("description".into(), Value::String(desc));
    }

    Value::Object(out)
}

fn claude_version(model: &str) -> (u8, u8) {
    // Limit each part to two digits so a release date can't become the minor version...
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i-u)\bclaude-(?:[a-z]+-)?(\d{1,2})(?:[-.](\d{1,2}))?\b").expect("valid Claude version pattern")
    });

    let Some(parts) = VERSION.captures(model) else {
        return (u8::MAX, 0);
    };

    let major = parts[1].parse().expect("one or two digits");
    let minor = parts
        .get(2)
        .map_or(0, |part| part.as_str().parse().expect("one or two digits"));
    (major, minor)
}

fn encode_reasoning(version: (u8, u8), effort: ReasoningEffort) -> Option<(Value, Option<&'static str>)> {
    if matches!(effort, ReasoningEffort::ProviderDefault) {
        return None;
    }
    if matches!(effort, ReasoningEffort::None) {
        return Some((json!({ "type": "disabled" }), None));
    }

    if version >= (4, 6) {
        let level = match effort {
            ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::Max => "max",
            ReasoningEffort::ProviderDefault | ReasoningEffort::None => unreachable!(),
        };
        return Some((json!({ "type": "adaptive" }), Some(level)));
    }

    let budget = match effort {
        ReasoningEffort::Minimal => 1024,
        ReasoningEffort::Low => 2048,
        ReasoningEffort::Medium => 4096,
        ReasoningEffort::High => 10240,
        ReasoningEffort::Max => 24576,
        ReasoningEffort::ProviderDefault | ReasoningEffort::None => unreachable!(),
    };
    Some((json!({ "type": "enabled", "budget_tokens": budget }), None))
}

fn merge_anthropic_usage(acc: &mut Value, raw: &Value) {
    let Some(obj) = raw.as_object() else {
        return;
    };
    for (key, value) in obj {
        if value.is_null() {
            continue;
        }
        if let Some(incoming_obj) = value.as_object()
            && let Some(existing_obj) = acc.get_mut(key).and_then(Value::as_object_mut)
        {
            for (nested_key, nested_value) in incoming_obj {
                if !nested_value.is_null() {
                    existing_obj.insert(nested_key.clone(), nested_value.clone());
                }
            }
            continue;
        }
        acc[key] = value.clone();
    }
}

fn parse_anthropic_usage(raw: &Value) -> Usage {
    let input = raw.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = raw.get("cache_read_input_tokens").and_then(Value::as_u64);
    let cache_write = raw.get("cache_creation_input_tokens").and_then(Value::as_u64);
    let output = raw.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let reasoning = raw
        .get("output_tokens_details")
        .and_then(|details| details.get("thinking_tokens"))
        .and_then(Value::as_u64);

    // Anthropic reports input tokens exclusive of the cache buckets...
    Usage {
        input_tokens: input
            .saturating_add(cache_read.unwrap_or(0))
            .saturating_add(cache_write.unwrap_or(0)),
        output_tokens: output,
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: cache_write,
        reasoning_tokens: reasoning,
    }
}

fn map_anthropic_stream_error(provider: &str, error_type: &str, message: &str) -> Error {
    let lower = message.to_ascii_lowercase();
    if error_type == "billing_error"
        || lower.contains("credit balance is too low")
        || lower.contains("insufficient credits")
    {
        return Error::from(InsufficientCredits::new(provider, message));
    }

    match error_type {
        "overloaded_error" => Error::from(Overloaded::new(provider, message, None)),
        "rate_limit_error" => Error::from(RateLimited::new(provider, message, None)),
        "invalid_request_error" => {
            Error::from(ProviderError::new(provider, Some(400), message, false).with_code(error_type))
        }
        "authentication_error" => {
            Error::from(ProviderError::new(provider, Some(401), message, false).with_code(error_type))
        }
        "permission_error" => {
            Error::from(ProviderError::new(provider, Some(403), message, false).with_code(error_type))
        }
        "not_found_error" => Error::from(ProviderError::new(provider, Some(404), message, false).with_code(error_type)),
        "request_too_large" => {
            Error::from(ProviderError::new(provider, Some(413), message, false).with_code(error_type))
        }
        "api_error" => Error::from(ProviderError::new(provider, Some(500), message, true).with_code(error_type)),
        _ => Error::from(ProviderError::new(provider, None, message, false).with_code(error_type)),
    }
}

fn map_anthropic_stop_reason(reason: &str) -> FinishReason {
    match reason {
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "pause_turn" => FinishReason::Continue,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

fn parse_citation(value: Option<&Value>) -> Option<Citation> {
    let value = value?;
    let url = value.get("url").and_then(Value::as_str)?;
    Some(Citation {
        url: url.to_owned(),
        title: value.get("title").and_then(Value::as_str).map(str::to_owned),
        cited_text: value.get("cited_text").and_then(Value::as_str).map(str::to_owned),
    })
}

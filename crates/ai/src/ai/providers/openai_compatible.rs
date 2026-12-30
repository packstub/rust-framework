//! OpenAI Chat Completions compatible provider (`/v1/chat/completions`), covering Ollama, Groq,
//! DeepSeek, Mistral, OpenRouter, xAI, vLLM, and LM Studio.

use std::collections::BTreeMap;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{
    TimeLimit, classify_provider_error, image_mime_for_format, map_http_error, parse_openai_audio_response,
    parse_openai_embeddings_response, parse_openai_image_response, parse_openai_transcription_response,
    push_form_value, require_text_embedding_inputs,
};
use crate::ai::audio::{AudioProviderResponse, AudioRequest, Voice};
use crate::ai::config::OpenAiCompatible;
use crate::ai::embeddings::{EmbeddingProviderResponse, EmbeddingRequest};
use crate::ai::error::{ProviderError, UnsupportedAttachment};
use crate::ai::image::{ImageProviderResponse, ImageRequest, ImageSize};
use crate::ai::media::mime_essence;
use crate::ai::message::{Attachment, AttachmentSource, ContentPart, FinishReason, Message, Role, Usage};
use crate::ai::provider::{AudioProvider, EmbeddingProvider, ImageProvider, TextProvider, TranscriptionProvider};
use crate::ai::step::{ResponseFormat, StepEvent, StepRequest, StepResponse, StepStream};
use crate::ai::tool::{ToolCall, ToolChoice, ToolDefinition, ToolOutput};
use crate::ai::transcription::{TranscriptionProviderResponse, TranscriptionRequest};
use crate::http::client;
use crate::{Error, Result};

pub(crate) struct OpenAiCompatibleProvider {
    name: String,
    config: OpenAiCompatible,
}

impl OpenAiCompatibleProvider {
    pub(crate) fn new(name: &str, config: OpenAiCompatible) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    fn map_error(&self, response: &client::Response) -> Error {
        map_http_error(&self.name, self.config.api_key.as_deref(), response)
    }

    fn endpoint(&self) -> String {
        format!("{}/chat/completions", self.config.base_url.trim_end_matches('/'))
    }

    fn embeddings_endpoint(&self) -> String {
        format!("{}/embeddings", self.config.base_url.trim_end_matches('/'))
    }

    async fn generate_embeddings(&self, request: &EmbeddingRequest) -> Result<EmbeddingProviderResponse> {
        let texts = require_text_embedding_inputs(&self.name, &request.inputs)?;
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("input".into(), json!(texts));
        // Only send `dimensions` when explicitly set so arbitrary endpoints use native dimensions...
        if let Some(dimensions) = request.dimensions {
            body.insert("dimensions".into(), json!(dimensions));
        }
        body.extend(request.provider_options.clone());

        let mut req = client::post(self.embeddings_endpoint()).json(Value::Object(body));
        if let Some(api_key) = self.config.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.token(api_key);
        }
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        for (name, value) in &request.headers {
            req = req.header(name, value);
        }
        if let Some(timeout) = request.timeout {
            req = req.time_limit(timeout);
        }

        let response = req.await?;
        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json().map_err(|error| {
            Error::from(ProviderError::new(
                &self.name,
                Some(response.status().as_u16()),
                format!("invalid OpenAI-compatible embeddings JSON: {error}"),
                false,
            ))
        })?;
        parse_openai_embeddings_response(&self.name, &request.model, &payload)
    }

    fn build_body(&self, request: &StepRequest, stream: bool) -> Result<Value> {
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        body.insert("stream".into(), json!(stream));
        if stream {
            body.insert("stream_options".into(), json!({ "include_usage": true }));
        }

        let mut messages = Vec::new();
        if let Some(instructions) = &request.instructions
            && !instructions.is_empty()
        {
            messages.push(json!({ "role": "system", "content": instructions }));
        }
        messages.extend(encode_messages(&self.name, &request.messages)?);
        body.insert("messages".into(), Value::Array(messages));

        if let Some(max_tokens) = request.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(temp) = request.temperature {
            body.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = request.top_p {
            body.insert("top_p".into(), json!(top_p));
        }
        if !request.stop_sequences.is_empty() {
            body.insert("stop".into(), json!(request.stop_sequences));
        }

        if let Some(effort) = encode_chat_reasoning(request.reasoning) {
            body.insert("reasoning_effort".into(), json!(effort));
        }

        let tools: Vec<Value> = request
            .tools
            .iter()
            .filter_map(|tool| match tool {
                ToolDefinition::Function {
                    name,
                    description,
                    parameters,
                    strict,
                } => {
                    let (parameters, strict) = super::openai_schema(parameters, *strict);
                    Some(json!({
                        "type": "function",
                        "function": {
                            "name": name,
                            "description": description,
                            "parameters": parameters,
                            "strict": strict,
                        }
                    }))
                }
                ToolDefinition::Provider(_) => None,
            })
            .collect();
        if !tools.is_empty() {
            body.insert("tools".into(), Value::Array(tools));
        }

        if let Some(choice) = &request.tool_choice {
            body.insert("tool_choice".into(), encode_tool_choice(choice));
        }

        if let ResponseFormat::JsonSchema {
            name,
            description,
            schema,
            strict,
        } = &request.response_format
        {
            let mut inner = Map::new();
            inner.insert("name".into(), json!(name));
            let (schema, strict) = super::openai_schema(schema, *strict);
            inner.insert("schema".into(), schema);
            inner.insert("strict".into(), json!(strict));
            if let Some(desc) = description {
                inner.insert("description".into(), json!(desc));
            }
            body.insert(
                "response_format".into(),
                json!({ "type": "json_schema", "json_schema": Value::Object(inner) }),
            );
        }

        if let Some(extra) = request.provider_options.for_provider(&self.name) {
            for (key, value) in extra {
                body.insert(key.clone(), value.clone());
            }
        }

        Ok(Value::Object(body))
    }

    fn prepare_http(&self, request: &StepRequest, body: Value) -> client::PendingRequest {
        let mut req = client::post(self.endpoint()).json(body);
        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            req = req.token(key);
        }
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        if let Some(timeout) = request.timeout {
            req = req.time_limit(timeout);
        }
        req
    }
    fn apply_headers(
        &self,
        mut req: client::PendingRequest,
        headers: &BTreeMap<String, String>,
    ) -> client::PendingRequest {
        if let Some(api_key) = self.config.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.token(api_key);
        }
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        for (name, value) in headers {
            req = req.header(name, value);
        }
        req
    }

    async fn generate_image_inner(&self, request: &ImageRequest) -> Result<ImageProviderResponse> {
        let base = self.config.base_url.trim_end_matches('/');
        let output_mime = image_mime_for_format(request.provider_options.get("output_format").and_then(Value::as_str));

        let mut body = Map::new();
        body.extend(request.provider_options.clone());
        body.insert("model".into(), json!(request.model));
        body.insert("prompt".into(), json!(request.prompt));
        body.entry("response_format").or_insert_with(|| json!("b64_json"));
        if let Some(size) = &request.size {
            let mapped = match size {
                ImageSize::Square => "1024x1024",
                ImageSize::Portrait => "1024x1536",
                ImageSize::Landscape => "1536x1024",
                ImageSize::Custom(s) => s.as_str(),
            };
            body.insert("size".into(), json!(mapped));
        }
        if let Some(quality) = request.quality {
            body.insert("quality".into(), json!(quality.as_str()));
        }

        let response = self
            .apply_headers(client::post(format!("{base}/images/generations")), &request.headers)
            .json(Value::Object(body))
            .time_limit(request.timeout)
            .await?;

        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json().map_err(|error| {
            Error::from(ProviderError::new(
                &self.name,
                Some(response.status().as_u16()),
                format!("invalid OpenAI-compatible image JSON: {error}"),
                false,
            ))
        })?;
        parse_openai_image_response(&self.name, &request.model, output_mime, &payload)
    }

    async fn generate_audio_inner(&self, request: &AudioRequest) -> Result<AudioProviderResponse> {
        let base = self.config.base_url.trim_end_matches('/');
        let voice = match &request.voice {
            Voice::Male => "ash",
            Voice::Female => "alloy",
            Voice::Custom(name) => name.as_str(),
        };

        let mut body = Map::new();
        body.extend(request.provider_options.clone());
        body.insert("model".into(), json!(request.model));
        body.insert("input".into(), json!(request.text));
        body.insert("voice".into(), json!(voice));
        let response_format = body
            .entry("response_format")
            .or_insert_with(|| json!("mp3"))
            .as_str()
            .unwrap_or("mp3")
            .to_owned();
        if let Some(instructions) = request.instructions.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("instructions".into(), json!(instructions));
        }

        let response = self
            .apply_headers(client::post(format!("{base}/audio/speech")), &request.headers)
            .json(Value::Object(body))
            .time_limit(request.timeout)
            .await?;

        if !response.successful() {
            return Err(self.map_error(&response));
        }

        Ok(parse_openai_audio_response(request, &response_format, &response))
    }

    async fn transcribe_inner(&self, request: &TranscriptionRequest) -> Result<TranscriptionProviderResponse> {
        let base = self.config.base_url.trim_end_matches('/');
        let part = request.audio.multipart_part("audio")?;

        let mut fields: Vec<(String, String)> = Vec::new();
        fields.push(("model".to_owned(), request.model.clone()));
        if let Some(language) = &request.language {
            fields.push(("language".to_owned(), language.clone()));
        }
        if !request.provider_options.contains_key("response_format") {
            fields.push((
                "response_format".to_owned(),
                if request.diarize { "diarized_json" } else { "json" }.to_owned(),
            ));
        }
        for (key, value) in &request.provider_options {
            push_form_value(&mut fields, key, value);
        }

        let response = self
            .apply_headers(client::post(format!("{base}/audio/transcriptions")), &request.headers)
            .attach("file", part)
            .form(&fields)
            .time_limit(request.timeout)
            .await?;

        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json().map_err(|error| {
            Error::from(ProviderError::new(
                &self.name,
                Some(response.status().as_u16()),
                format!("invalid OpenAI-compatible transcription JSON: {error}"),
                false,
            ))
        })?;
        Ok(parse_openai_transcription_response(&request.model, &payload))
    }
}

impl ImageProvider for OpenAiCompatibleProvider {
    fn generate_image<'a>(&'a self, request: &'a ImageRequest) -> BoxFuture<'a, Result<ImageProviderResponse>> {
        Box::pin(self.generate_image_inner(request))
    }
}

impl AudioProvider for OpenAiCompatibleProvider {
    fn generate_audio<'a>(&'a self, request: &'a AudioRequest) -> BoxFuture<'a, Result<AudioProviderResponse>> {
        Box::pin(self.generate_audio_inner(request))
    }
}

impl TranscriptionProvider for OpenAiCompatibleProvider {
    fn transcribe<'a>(
        &'a self,
        request: &'a TranscriptionRequest,
    ) -> BoxFuture<'a, Result<TranscriptionProviderResponse>> {
        Box::pin(self.transcribe_inner(request))
    }
}

impl EmbeddingProvider for OpenAiCompatibleProvider {
    fn embed<'a>(&'a self, request: &'a EmbeddingRequest) -> BoxFuture<'a, Result<EmbeddingProviderResponse>> {
        Box::pin(self.generate_embeddings(request))
    }
}

impl TextProvider for OpenAiCompatibleProvider {
    async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
        let body = self.build_body(request, true)?;
        let streamed = self.prepare_http(request, body).stream().await?;

        if !streamed.successful() {
            let full = streamed.into_response().await?;
            return Err(self.map_error(&full));
        }

        let sse = streamed.events();
        let state = ChatStreamState::new(self.name.clone(), self.config.api_key.clone(), request.model.clone());

        let out = futures_util::stream::unfold(
            (sse, state, Vec::<Result<StepEvent>>::new(), false),
            |(mut sse, mut state, mut pending_events, done)| async move {
                loop {
                    if !pending_events.is_empty() {
                        let next = pending_events.remove(0);
                        return Some((next, (sse, state, pending_events, done)));
                    }
                    if done {
                        return None;
                    }
                    match sse.next().await {
                        Some(Ok(event)) => {
                            let data = event.data().trim();
                            if data.is_empty() {
                                continue;
                            }
                            if data == "[DONE]" {
                                break;
                            }
                            match serde_json::from_str::<Value>(data) {
                                Ok(payload) => {
                                    if let Err(err) = state.handle_chunk(&payload, &mut pending_events) {
                                        pending_events.push(Err(err));
                                        return Some((pending_events.remove(0), (sse, state, pending_events, true)));
                                    }
                                }
                                Err(error) => {
                                    return Some((
                                        Err(Error::from(ProviderError::new(
                                            &state.provider,
                                            None,
                                            format!("invalid Chat Completions SSE JSON: {error}"),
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
                        None if state.raw_finish_reason.is_some() => break,
                        None => return None,
                    }
                }

                state.emit_finish(&mut pending_events);
                Some((pending_events.remove(0), (sse, state, pending_events, true)))
            },
        );

        Ok(Box::pin(out))
    }

    async fn generate_step(&self, request: &StepRequest) -> Result<StepResponse> {
        let body = self.build_body(request, false)?;
        let response = self.prepare_http(request, body).await?;
        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json()?;
        check_response(&self.name, self.config.api_key.as_deref(), &payload)?;
        Ok(parse_response(&self.name, &request.model, &payload))
    }
}

fn check_response(provider: &str, api_key: Option<&str>, payload: &Value) -> Result<()> {
    let body = if !payload["error"].is_null() || payload["type"] == "error" {
        payload
    } else if let Some(choice) = payload["choices"]
        .as_array()
        .and_then(|choices| choices.iter().find(|choice| !choice["error"].is_null()))
    {
        choice
    } else {
        return Ok(());
    };

    let status = body["error"]["code"]
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
        .filter(|code| (400..600).contains(code));
    let fallback = body["error"].as_str().unwrap_or("Chat Completions error");

    Err(classify_provider_error(provider, api_key, status, None, body, fallback))
}

struct PartialToolCall {
    index: u64,
    id: String,
    name: String,
    arguments: String,
}

struct ChatStreamState {
    provider: String,
    api_key: Option<String>,
    model: String,
    response_id: Option<String>,
    text: String,
    reasoning: String,
    raw_usage: Value,
    finish_reason: FinishReason,
    raw_finish_reason: Option<String>,
    text_started: bool,
    reasoning_started: bool,
    calls: Vec<PartialToolCall>,
}

impl ChatStreamState {
    fn new(provider: String, api_key: Option<String>, model: String) -> Self {
        Self {
            provider,
            api_key,
            model,
            response_id: None,
            text: String::new(),
            reasoning: String::new(),
            raw_usage: Value::Null,
            finish_reason: FinishReason::Stop,
            raw_finish_reason: None,
            text_started: false,
            reasoning_started: false,
            calls: Vec::new(),
        }
    }

    fn handle_chunk(&mut self, payload: &Value, out: &mut Vec<Result<StepEvent>>) -> Result<()> {
        if let Some(id) = payload.get("id").and_then(Value::as_str) {
            self.response_id = Some(id.to_owned());
        }
        if let Some(model) = payload.get("model").and_then(Value::as_str) {
            self.model = model.to_owned();
        }
        if let Some(usage) = payload.get("usage")
            && usage.is_object()
        {
            self.raw_usage = usage.clone();
            out.push(Ok(StepEvent::Usage(parse_chat_usage(usage))));
        }

        check_response(&self.provider, self.api_key.as_deref(), payload)?;

        let Some(choice) = payload.pointer("/choices/0") else {
            return Ok(());
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning_piece) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
                && !reasoning_piece.is_empty()
            {
                if !self.reasoning_started {
                    self.reasoning_started = true;
                    out.push(Ok(StepEvent::ReasoningStart {
                        id: "reasoning_0".into(),
                    }));
                }
                self.reasoning.push_str(reasoning_piece);
                out.push(Ok(StepEvent::ReasoningDelta {
                    id: "reasoning_0".into(),
                    delta: reasoning_piece.to_owned(),
                }));
            }

            if let Some(piece) = content_text(delta)
                && !piece.is_empty()
            {
                if self.reasoning_started {
                    self.reasoning_started = false;
                    out.push(Ok(StepEvent::ReasoningEnd {
                        id: "reasoning_0".into(),
                    }));
                }
                if !self.text_started {
                    self.text_started = true;
                    out.push(Ok(StepEvent::TextStart { id: "text_0".into() }));
                }
                self.text.push_str(&piece);
                out.push(Ok(StepEvent::TextDelta {
                    id: "text_0".into(),
                    delta: piece,
                }));
            }

            if let Some(tool_deltas) = delta.get("tool_calls").and_then(Value::as_array) {
                for tool_delta in tool_deltas {
                    self.handle_tool_delta(tool_delta, out);
                }
            }
        }

        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
        {
            self.raw_finish_reason = Some(reason.to_owned());
            self.finish_reason = map_chat_finish(reason);
        }
        Ok(())
    }

    fn handle_tool_delta(&mut self, tool_delta: &Value, out: &mut Vec<Result<StepEvent>>) {
        let text_at = |pointer| {
            tool_delta
                .pointer(pointer)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let index = tool_delta.get("index").and_then(Value::as_u64);
        let id = text_at("/id");
        let name = text_at("/function/name");

        let position = self.position_of_call(index, id, name).unwrap_or_else(|| {
            let index = index.unwrap_or(self.calls.len() as u64);
            let call = PartialToolCall {
                index,
                id: id.map_or_else(|| format!("call_{index}"), str::to_owned),
                name: name.unwrap_or_default().to_owned(),
                arguments: String::new(),
            };
            out.push(Ok(StepEvent::ToolInputStart {
                id: call.id.clone(),
                tool_name: call.name.clone(),
            }));
            self.calls.push(call);
            self.calls.len() - 1
        });
        let call = &mut self.calls[position];

        if let Some(name) = name {
            call.name = name.to_owned();
        }
        if let Some(arguments) = text_at("/function/arguments") {
            call.arguments.push_str(arguments);
            out.push(Ok(StepEvent::ToolInputDelta {
                id: call.id.clone(),
                delta: arguments.to_owned(),
            }));
        }
    }

    /// The position of the call a delta continues, or `None` when the delta starts a new call.
    ///
    /// Some endpoints omit `index` or send the same one for every call, so a function named under a new ID is a new call.
    fn position_of_call(&self, index: Option<u64>, id: Option<&str>, name: Option<&str>) -> Option<usize> {
        let shares_index = |call: &PartialToolCall| index.is_none_or(|index| call.index == index);
        let same_id = self
            .calls
            .iter()
            .rposition(|call| shares_index(call) && id == Some(call.id.as_str()));

        if same_id.is_some() || (id.is_some() && name.is_some()) {
            return same_id;
        }

        self.calls.iter().rposition(shares_index)
    }

    fn emit_finish(&mut self, out: &mut Vec<Result<StepEvent>>) {
        if self.reasoning_started {
            self.reasoning_started = false;
            out.push(Ok(StepEvent::ReasoningEnd {
                id: "reasoning_0".into(),
            }));
        }
        if self.text_started {
            self.text_started = false;
            out.push(Ok(StepEvent::TextEnd { id: "text_0".into() }));
        }

        let mut tool_calls = Vec::new();
        for partial in std::mem::take(&mut self.calls) {
            let arguments: Value = if partial.arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&partial.arguments).unwrap_or(Value::String(partial.arguments))
            };
            let call = ToolCall {
                id: partial.id,
                name: partial.name,
                arguments,
                result_id: None,
            };
            tool_calls.push(call.clone());
            out.push(Ok(StepEvent::ToolCall(call)));
        }

        if !tool_calls.is_empty() && self.finish_reason == FinishReason::Stop {
            self.finish_reason = FinishReason::ToolCalls;
        }

        out.push(Ok(StepEvent::Finish(StepResponse {
            text: std::mem::take(&mut self.text),
            reasoning: std::mem::take(&mut self.reasoning),
            tool_calls,
            finish_reason: self.finish_reason,
            raw_finish_reason: self.raw_finish_reason.take(),
            usage: parse_chat_usage(&self.raw_usage),
            raw_usage: self.raw_usage.take(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response_id: self.response_id.take(),
            continuation_token: None,
            replay_blocks: Vec::new(),
            citations: Vec::new(),
        })));
    }
}

fn parse_response(provider: &str, fallback_model: &str, payload: &Value) -> StepResponse {
    let choice = payload.pointer("/choices/0").unwrap_or(&Value::Null);
    let message = choice.get("message").unwrap_or(&Value::Null);
    let text = content_text(message).unwrap_or_default();
    let reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let mut tool_calls = Vec::new();
    if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let id = call.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let raw_args = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let arguments: Value =
                serde_json::from_str(raw_args).unwrap_or_else(|_| Value::String(raw_args.to_owned()));
            tool_calls.push(ToolCall {
                id,
                name,
                arguments,
                result_id: None,
            });
        }
    }

    let raw_finish_reason = choice.get("finish_reason").and_then(Value::as_str).map(str::to_owned);
    let finish_reason = raw_finish_reason
        .as_deref()
        .map(map_chat_finish)
        .unwrap_or(if tool_calls.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        });

    StepResponse {
        text,
        reasoning,
        tool_calls,
        finish_reason,
        raw_finish_reason,
        usage: parse_chat_usage(&payload["usage"]),
        raw_usage: payload["usage"].clone(),
        provider: provider.to_owned(),
        model: payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned(),
        response_id: payload.get("id").and_then(Value::as_str).map(str::to_owned),
        continuation_token: None,
        replay_blocks: Vec::new(),
        citations: Vec::new(),
    }
}

/// Reads `content` as text. Some endpoints, such as Cloudflare Workers AI, send numeric text as a JSON number.
fn content_text(message: &Value) -> Option<String> {
    match message.get("content")? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn encode_messages(provider: &str, messages: &[Message]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for message in messages {
        match message.role {
            Role::System => {
                let text = message.text();
                if !text.is_empty() {
                    out.push(json!({ "role": "system", "content": text }));
                }
            }
            Role::User => {
                let has_attachments = message.attachments().next().is_some();
                if !has_attachments {
                    out.push(json!({ "role": "user", "content": message.text() }));
                } else {
                    let mut parts = Vec::new();
                    for part in &message.content {
                        match part {
                            ContentPart::Text { text } if !text.is_empty() => {
                                parts.push(json!({ "type": "text", "text": text }));
                            }
                            ContentPart::Attachment(attachment) => {
                                parts.push(encode_attachment_part(provider, attachment)?);
                            }
                            _ => {}
                        }
                    }
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
            Role::Assistant => {
                let mut msg = Map::new();
                msg.insert("role".into(), json!("assistant"));
                let text = message.text();
                if !text.is_empty() {
                    msg.insert("content".into(), json!(text));
                }
                let calls: Vec<Value> = message
                    .tool_calls()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": serde_json::to_string(&call.arguments).unwrap_or_else(|_| "{}".to_owned()),
                            }
                        })
                    })
                    .collect();
                if text.is_empty() && calls.is_empty() {
                    continue;
                }
                if !calls.is_empty() {
                    msg.insert("tool_calls".into(), Value::Array(calls));
                }
                out.push(Value::Object(msg));
            }
            Role::Tool => {
                let mut attachments = Vec::new();
                for result in message.tool_results_iter() {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": result.id,
                        "content": result.output.as_text(),
                    }));
                    if let ToolOutput::Content(parts) = &result.output {
                        for part in parts {
                            if let ContentPart::Attachment(attachment) = part {
                                attachments.push(encode_attachment_part(provider, attachment)?);
                            }
                        }
                    }
                }
                // Chat Completions tool messages only accept text, so send attachments in a user message...
                if !attachments.is_empty() {
                    out.push(json!({ "role": "user", "content": attachments }));
                }
            }
        }
    }
    Ok(out)
}

fn encode_attachment_part(provider: &str, attachment: &Attachment) -> Result<Value> {
    let is_image = attachment.is_image();
    let url = match &attachment.source {
        AttachmentSource::Base64 { data } => {
            if let Some(subtype) = mime_essence(&attachment.media_type).strip_prefix("audio/") {
                let format = match subtype {
                    "mpeg" => "mp3",
                    "x-wav" => "wav",
                    "mp4" | "x-m4a" => "m4a",
                    "l16" => "pcm",
                    other => other,
                };
                return Ok(json!({ "type": "input_audio", "input_audio": { "data": data, "format": format } }));
            }
            format!("data:{};base64,{data}", attachment.media_type)
        }
        AttachmentSource::Url { url } if is_image => url.clone(),
        AttachmentSource::Url { .. } => {
            return Err(UnsupportedAttachment::unprocessable(
                provider,
                "only images can be attached by URL; attach the file contents instead",
            ));
        }
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            unreachable!("attachments are resolved before provider dispatch")
        }
    };

    if is_image {
        return Ok(json!({ "type": "image_url", "image_url": { "url": url } }));
    }

    let filename = attachment.filename.as_deref().unwrap_or("attachment");
    Ok(json!({ "type": "file", "file": { "filename": filename, "file_data": url } }))
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Tool(name) => json!({ "type": "function", "function": { "name": name } }),
    }
}

fn encode_chat_reasoning(effort: super::super::message::ReasoningEffort) -> Option<&'static str> {
    use super::super::message::ReasoningEffort;
    match effort {
        ReasoningEffort::ProviderDefault => None,
        ReasoningEffort::None => Some("none"),
        ReasoningEffort::Minimal => Some("minimal"),
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::Max => Some("xhigh"),
    }
}

fn parse_chat_usage(raw: &Value) -> Usage {
    Usage {
        input_tokens: raw.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: raw.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0),
        cache_read_input_tokens: raw
            .pointer("/prompt_tokens_details/cached_tokens")
            .and_then(Value::as_u64),
        cache_write_input_tokens: raw
            .pointer("/prompt_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64),
        reasoning_tokens: raw
            .pointer("/completion_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64),
    }
}

fn map_chat_finish(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

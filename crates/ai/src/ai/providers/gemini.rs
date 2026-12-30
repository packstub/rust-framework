//! Google Gemini Interactions API text provider (`/v1beta/interactions`).

use std::collections::{BTreeMap, HashSet};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{TimeLimit, encode_questions, map_gemini_http_error, parse_classification_response, redact_api_key};
use crate::ai::audio::{AudioProviderResponse, AudioRequest, Voice};
use crate::ai::classification::{ClassificationInput, ClassificationProviderResponse, ClassificationRequest};
use crate::ai::config::Gemini;
use crate::ai::embeddings::{Embedding, EmbeddingInput, EmbeddingProviderResponse, EmbeddingPurpose, EmbeddingRequest};
use crate::ai::error::ProviderError;
use crate::ai::image::{GeneratedImage, ImageProviderResponse, ImageQuality, ImageRequest, ImageUsage};
use crate::ai::media::decode_base64;
use crate::ai::message::{
    Attachment, AttachmentSource, Citation, ContentPart, FinishReason, Message, ReasoningEffort, ReplayBlock, Role,
    Usage,
};
use crate::ai::provider::{
    AudioProvider, ClassificationProvider, EmbeddingProvider, ImageProvider, TextProvider, TranscriptionProvider,
};
use crate::ai::step::{ResponseFormat, StepEvent, StepRequest, StepResponse, StepStream};
use crate::ai::tool::{ProviderTool, ToolCall, ToolChoice, ToolDefinition, ToolOutput};
use crate::ai::transcription::{
    TranscriptionProviderResponse, TranscriptionRequest, TranscriptionSegment, TranscriptionUsage,
};
use crate::http::client;
use crate::{Error, Result};

const TOP_LEVEL_INTERACTION_KEYS: &[&str] = &[
    "agent",
    "agent_config",
    "background",
    "environment",
    "labels",
    "previous_interaction_id",
    "response_format",
    "safety_settings",
    "service_tier",
    "store",
    "user_metadata",
    "webhook_config",
];

pub(crate) struct GeminiProvider {
    name: String,
    config: Gemini,
}

impl GeminiProvider {
    pub(crate) fn new(name: &str, config: Gemini) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    fn map_error(&self, response: &client::Response) -> Error {
        map_gemini_http_error(&self.name, self.config.api_key.as_deref(), response)
    }

    fn api_key(&self) -> Result<&str> {
        self.config.api_key.as_deref().filter(|k| !k.is_empty()).ok_or_else(|| {
            Error::msg(format!(
                "AI provider `{}` has no `GEMINI_API_KEY` configured",
                self.name
            ))
        })
    }

    fn endpoint(&self, stream: bool) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        if stream {
            format!("{base}/interactions?alt=sse")
        } else {
            format!("{base}/interactions")
        }
    }

    fn embed_endpoint(&self, model: &str, batch: bool) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        let model_path = model.strip_prefix("models/").unwrap_or(model);
        let action = if batch { "batchEmbedContents" } else { "embedContent" };
        format!("{base}/models/{model_path}:{action}")
    }

    fn decisions_endpoint(&self) -> String {
        let base = self.config.base_url.trim_end_matches('/');
        format!("{base}/decisions")
    }

    async fn evaluate_classification(&self, request: &ClassificationRequest) -> Result<ClassificationProviderResponse> {
        let api_key = self.api_key()?;
        let mut body = request.provider_options.clone();
        body.insert("model".into(), json!(request.model));
        body.insert(
            "input".into(),
            encode_gemini_decision_input(&self.name, &request.input)?,
        );
        body.insert("questions".into(), encode_questions(&request.questions));

        let mut req = client::post(self.decisions_endpoint())
            .header("x-goog-api-key", api_key)
            .json(Value::Object(body));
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
                format!("invalid Gemini decisions JSON: {error}"),
                false,
            ))
        })?;

        parse_classification_response(&self.name, &request.model, &request.questions, &payload)
    }

    async fn generate_embeddings(&self, request: &EmbeddingRequest) -> Result<EmbeddingProviderResponse> {
        let api_key = self.api_key()?;
        let batch = request.inputs.len() > 1;
        let model_name = if request.model.starts_with("models/") {
            request.model.clone()
        } else {
            format!("models/{}", request.model)
        };

        let body = if batch {
            let items: Vec<Value> = request
                .inputs
                .iter()
                .map(|input| self.build_gemini_embed_entry(&model_name, input, request))
                .collect::<Result<_>>()?;
            json!({ "requests": items })
        } else {
            let Some(single) = request.inputs.first() else {
                return Ok(EmbeddingProviderResponse {
                    embeddings: Vec::new(),
                    usage: Usage::default(),
                    model: request.model.clone(),
                });
            };
            self.build_gemini_embed_entry(&model_name, single, request)?
        };

        let mut req = client::post(self.embed_endpoint(&request.model, batch))
            .header("x-goog-api-key", api_key)
            .json(body);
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
                format!("invalid Gemini embeddings JSON: {error}"),
                false,
            ))
        })?;

        let embeddings = if batch {
            let list = payload.get("embeddings").and_then(Value::as_array).ok_or_else(|| {
                Error::from(ProviderError::new(
                    &self.name,
                    None,
                    "Gemini batch embeddings response missing `embeddings` array",
                    false,
                ))
            })?;
            list.iter()
                .map(|entry| parse_gemini_embedding_values(&self.name, entry))
                .collect::<Result<Vec<_>>>()?
        } else {
            let entry = payload.get("embedding").ok_or_else(|| {
                Error::from(ProviderError::new(
                    &self.name,
                    None,
                    "Gemini embeddings response missing `embedding` object",
                    false,
                ))
            })?;
            vec![parse_gemini_embedding_values(&self.name, entry)?]
        };

        let input_tokens = payload
            .pointer("/usageMetadata/promptTokenCount")
            .or_else(|| payload.pointer("/usageMetadata/totalTokenCount"))
            .and_then(Value::as_u64)
            .unwrap_or(0);

        Ok(EmbeddingProviderResponse {
            embeddings,
            usage: Usage {
                input_tokens,
                ..Usage::default()
            },
            model: request.model.clone(),
        })
    }

    fn build_gemini_embed_entry(
        &self,
        model_name: &str,
        input: &EmbeddingInput,
        request: &EmbeddingRequest,
    ) -> Result<Value> {
        let mut entry = request.provider_options.clone();
        let parts = match model_name {
            "models/gemini-embedding-2" | "models/gemini-embedding-2-preview" => {
                let title = entry.remove("title");
                entry.remove("taskType");
                match input {
                    EmbeddingInput::Text { text } => {
                        let title = title.as_ref().and_then(Value::as_str).unwrap_or("none");
                        let text = gemini_embedding_prompt(request.purpose, text, title);
                        vec![json!({ "text": text })]
                    }
                    _ => encode_gemini_embedding_parts(&self.name, input)?,
                }
            }
            "models/gemini-embedding-001" if !matches!(input, EmbeddingInput::Text { .. }) => {
                return Err(Error::from(ProviderError::new(
                    &self.name,
                    None,
                    "gemini-embedding-001 only supports text; use gemini-embedding-2 for attachments",
                    false,
                )));
            }
            _ => {
                if let Some(task_type) = encode_gemini_task_type(request.purpose) {
                    entry.entry("taskType").or_insert(json!(task_type));
                }
                encode_gemini_embedding_parts(&self.name, input)?
            }
        };
        entry.insert("model".into(), json!(model_name));
        entry.insert("content".into(), json!({ "parts": parts }));
        if let Some(dimensions) = request.dimensions {
            entry.insert("outputDimensionality".into(), json!(dimensions));
        }
        Ok(Value::Object(entry))
    }

    fn build_body(&self, request: &StepRequest, stream: bool) -> Result<(Value, bool)> {
        let mut body = Map::new();
        body.insert("model".into(), json!(request.model));
        // Conversation history is replayed from our own state unless the caller explicitly sets `store: true`...
        body.insert("store".into(), json!(false));

        if let Some(prev) = &request.continuation_token {
            let input = trailing_tool_results(&request.messages);
            body.insert("input".into(), Value::Array(input));
            body.insert("previous_interaction_id".into(), json!(prev));
        } else {
            body.insert(
                "input".into(),
                Value::Array(encode_input(&self.name, &request.messages)),
            );
        }

        if let Some(instructions) = super::system_instructions(request) {
            body.insert("system_instruction".into(), json!(instructions));
        }

        if !request.tools.is_empty() {
            let tools = encode_tools(&request.tools)?;
            if !tools.is_empty() {
                body.insert("tools".into(), Value::Array(tools));
            }
        }

        if let ResponseFormat::JsonSchema { schema, .. } = &request.response_format {
            body.insert(
                "response_format".into(),
                json!({
                    "type": "text",
                    "mime_type": "application/json",
                    "schema": convert_gemini_schema(schema),
                }),
            );
        }

        let mut gen_config = Map::new();
        if let Some(max_tokens) = request.max_tokens {
            gen_config.insert("max_output_tokens".into(), json!(max_tokens));
        }
        if let Some(temp) = request.temperature {
            gen_config.insert("temperature".into(), json!(temp));
        }
        if let Some(top_p) = request.top_p {
            gen_config.insert("top_p".into(), json!(top_p));
        }
        if !request.stop_sequences.is_empty() {
            gen_config.insert("stop_sequences".into(), json!(request.stop_sequences));
        }
        if let Some(level) = encode_thinking_level(request.reasoning) {
            gen_config.insert("thinking_level".into(), json!(level));
        }
        if let Some(choice) = &request.tool_choice {
            gen_config.insert("tool_choice".into(), encode_tool_choice(choice));
        }

        if let Some(extra) = request.provider_options.for_provider("gemini") {
            let mut flattened = Map::new();
            for (key, value) in extra {
                if (key == "generation_config" || key == "generationConfig")
                    && let Some(nested) = value.as_object()
                {
                    for (k, v) in nested {
                        flattened.insert(k.clone(), v.clone());
                    }
                } else {
                    flattened.insert(key.clone(), value.clone());
                }
            }

            for (key, value) in flattened {
                let snake = to_snake_case(&key);
                if TOP_LEVEL_INTERACTION_KEYS.contains(&snake.as_str()) {
                    body.insert(snake, value);
                } else {
                    gen_config.insert(key, value);
                }
            }
        }

        if !gen_config.is_empty() {
            body.insert("generation_config".into(), Value::Object(gen_config));
        }

        if stream {
            body.insert("stream".into(), json!(true));
        }

        let stored = body.get("store").and_then(Value::as_bool).unwrap_or(false);
        Ok((Value::Object(body), stored))
    }

    fn prepare_http(&self, request: &StepRequest, body: Value, stream: bool) -> Result<client::PendingRequest> {
        let key = self.api_key()?;
        let mut req = client::post(self.endpoint(stream)).header("x-goog-api-key", key);
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        req = req.json(body);
        if let Some(timeout) = request.timeout {
            req = req.time_limit(timeout);
        }
        Ok(req)
    }

    async fn send_interaction(
        &self,
        body: Value,
        headers: &BTreeMap<String, String>,
        timeout: std::time::Duration,
    ) -> Result<Value> {
        let key = self.api_key()?;
        let mut req = client::post(self.endpoint(false))
            .header("x-goog-api-key", key)
            .json(body)
            .time_limit(timeout);
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        for (name, value) in headers {
            req = req.header(name, value);
        }

        let response = req.await?;
        if !response.successful() {
            return Err(self.map_error(&response));
        }

        response.json().map_err(|error| {
            Error::from(ProviderError::new(
                &self.name,
                Some(response.status().as_u16()),
                format!("invalid Gemini interaction JSON: {error}"),
                false,
            ))
        })
    }

    async fn generate_image_inner(&self, request: &ImageRequest) -> Result<ImageProviderResponse> {
        let mut content = vec![json!({ "type": "text", "text": request.prompt })];
        for attachment in &request.attachments {
            content.push(encode_gemini_media_block(&self.name, attachment)?);
        }

        let image_size = match request.quality {
            Some(ImageQuality::Low) | None => "1K",
            Some(ImageQuality::Medium) => "2K",
            Some(ImageQuality::High) => "4K",
        };

        let mut response_format = request
            .provider_options
            .get("response_format")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        response_format.insert("type".into(), json!("image"));
        response_format.insert("image_size".into(), json!(image_size));
        if let Some(size) = &request.size {
            response_format.insert("aspect_ratio".into(), json!(size.as_str()));
        }

        let mut body = Map::new();
        body.insert("store".into(), json!(false));
        body.extend(request.provider_options.clone());
        body.insert("model".into(), json!(request.model));
        body.insert("input".into(), Value::Array(content));
        body.insert("response_format".into(), Value::Object(response_format));

        let payload = self
            .send_interaction(Value::Object(body), &request.headers, request.timeout)
            .await?;

        let blocks = output_blocks(&payload, "image");
        if blocks.is_empty() {
            return Err(Error::from(ProviderError::new(
                &self.name,
                None,
                "no image data received from Gemini API",
                false,
            )));
        }

        let mut images = Vec::with_capacity(blocks.len());
        for block in blocks {
            let encoded = block.get("data").and_then(Value::as_str).unwrap_or_default();
            let bytes = decode_base64(&self.name, encoded, "image")?;
            let mime = block.get("mime_type").and_then(Value::as_str).unwrap_or("image/png");
            images.push(GeneratedImage::new(bytes, mime));
        }

        Ok(ImageProviderResponse {
            images,
            usage: extract_image_usage(&payload),
            model: request.model.clone(),
        })
    }

    async fn generate_audio_inner(&self, request: &AudioRequest) -> Result<AudioProviderResponse> {
        let voice = match &request.voice {
            Voice::Female => "Kore",
            Voice::Male => "Puck",
            Voice::Custom(name) => name.as_str(),
        };

        let input = match request.instructions.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(instructions) => format!("{instructions}\n\n{}", request.text),
            None => request.text.clone(),
        };

        let mut generation_config = request
            .provider_options
            .get("generation_config")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        generation_config.insert("speech_config".into(), json!([{ "voice": voice }]));

        let mut body = Map::new();
        body.insert("store".into(), json!(false));
        body.extend(request.provider_options.clone());
        body.insert("model".into(), json!(request.model));
        body.insert("input".into(), json!(input));
        body.insert("response_format".into(), json!({ "type": "audio" }));
        body.insert("generation_config".into(), Value::Object(generation_config));

        let payload = self
            .send_interaction(Value::Object(body), &request.headers, request.timeout)
            .await?;

        let blocks = output_blocks(&payload, "audio");
        let audio = blocks.first().ok_or_else(|| {
            Error::from(ProviderError::new(
                &self.name,
                None,
                "no audio data received from Gemini API",
                false,
            ))
        })?;
        let encoded = audio
            .get("data")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::from(ProviderError::new(
                    &self.name,
                    None,
                    "no audio data received from Gemini API",
                    false,
                ))
            })?;
        let pcm = decode_base64(&self.name, encoded, "audio")?;
        let sample_rate = audio
            .get("sample_rate")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(24_000);
        let channels = audio
            .get("channels")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(1);

        Ok(AudioProviderResponse {
            bytes: pcm_to_wav(&pcm, sample_rate, channels, 16),
            mime_type: "audio/wav".to_owned(),
            usage: extract_usage(&payload),
            model: request.model.clone(),
        })
    }

    async fn transcribe_inner(&self, request: &TranscriptionRequest) -> Result<TranscriptionProviderResponse> {
        let audio_block = encode_gemini_audio_block(&self.name, &request.audio)?;

        // Dedicated transcribe models accept `transcription_config`; general Gemini models are prompted...
        if request.model.contains("transcribe") {
            let mut transcription_config = Map::new();
            if let Some(language) = &request.language {
                transcription_config.insert("language_codes".into(), json!([language]));
            }
            if request.diarize {
                transcription_config.insert(
                    "mode".into(),
                    json!({
                        "type": "verbatim",
                        "diarization_mode": "speaker",
                        "timestamp_granularities": ["word"],
                    }),
                );
            }

            let mut generation_config = request
                .provider_options
                .get("generation_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if !transcription_config.is_empty() {
                generation_config.insert("transcription_config".into(), Value::Object(transcription_config));
            }

            let mut body = Map::new();
            body.insert("store".into(), json!(false));
            body.extend(request.provider_options.clone());
            body.insert("model".into(), json!(request.model));
            body.insert("input".into(), json!([audio_block]));
            if !generation_config.is_empty() {
                body.insert("generation_config".into(), Value::Object(generation_config));
            }

            let payload = self
                .send_interaction(Value::Object(body), &request.headers, request.timeout)
                .await?;
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            return Ok(TranscriptionProviderResponse {
                text: extract_text(&steps).trim().to_owned(),
                segments: speaker_segments(&steps),
                usage: TranscriptionUsage {
                    tokens: extract_usage(&payload),
                    audio_seconds: None,
                },
                model: request.model.clone(),
            });
        }

        if request.diarize {
            let prompt = match &request.language {
                Some(lang) => format!(
                    "Transcribe this audio with timestamps in {lang}. Return the full transcript and a list of segments. Use MM:SS or HH:MM:SS timestamps, with optional fractional seconds, for start_time and end_time."
                ),
                None => "Transcribe this audio with timestamps. Return the full transcript and a list of segments. Use MM:SS or HH:MM:SS timestamps, with optional fractional seconds, for start_time and end_time.".to_owned(),
            };

            let mut body = Map::new();
            body.insert("store".into(), json!(false));
            body.extend(request.provider_options.clone());
            body.insert("model".into(), json!(request.model));
            body.insert("input".into(), json!([{ "type": "text", "text": prompt }, audio_block]));
            body.insert(
                "response_format".into(),
                json!({
                    "type": "text",
                    "mime_type": "application/json",
                    "schema": {
                        "type": "object",
                        "properties": {
                            "transcript": { "type": "string" },
                            "segments": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "text": { "type": "string" },
                                        "start_time": { "type": "string" },
                                        "end_time": { "type": "string" }
                                    },
                                    "required": ["text", "start_time", "end_time"]
                                }
                            }
                        },
                        "required": ["transcript", "segments"]
                    }
                }),
            );

            let payload = self
                .send_interaction(Value::Object(body), &request.headers, request.timeout)
                .await?;
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let raw_text = extract_text(&steps);
            let parsed: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| json!({}));
            let text = parsed
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let segments = parsed
                .get("segments")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|seg| TranscriptionSegment {
                            text: seg.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            speaker: String::new(),
                            start_seconds: timestamp_to_seconds(
                                seg.get("start_time").and_then(Value::as_str).unwrap_or("0:00"),
                            ),
                            end_seconds: timestamp_to_seconds(
                                seg.get("end_time").and_then(Value::as_str).unwrap_or("0:00"),
                            ),
                        })
                        .collect()
                })
                .unwrap_or_default();

            Ok(TranscriptionProviderResponse {
                text,
                segments,
                usage: TranscriptionUsage {
                    tokens: extract_usage(&payload),
                    audio_seconds: None,
                },
                model: request.model.clone(),
            })
        } else {
            let prompt = match &request.language {
                Some(lang) => format!("Transcribe this audio. Output only the transcription in {lang}."),
                None => "Transcribe this audio. Output only the transcription text.".to_owned(),
            };

            let mut body = Map::new();
            body.insert("store".into(), json!(false));
            body.extend(request.provider_options.clone());
            body.insert("model".into(), json!(request.model));
            body.insert("input".into(), json!([{ "type": "text", "text": prompt }, audio_block]));

            let payload = self
                .send_interaction(Value::Object(body), &request.headers, request.timeout)
                .await?;
            let steps = payload
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            Ok(TranscriptionProviderResponse {
                text: extract_text(&steps).trim().to_owned(),
                segments: Vec::new(),
                usage: TranscriptionUsage {
                    tokens: extract_usage(&payload),
                    audio_seconds: None,
                },
                model: request.model.clone(),
            })
        }
    }
}

impl ImageProvider for GeminiProvider {
    fn generate_image<'a>(&'a self, request: &'a ImageRequest) -> BoxFuture<'a, Result<ImageProviderResponse>> {
        Box::pin(self.generate_image_inner(request))
    }
}

impl AudioProvider for GeminiProvider {
    fn generate_audio<'a>(&'a self, request: &'a AudioRequest) -> BoxFuture<'a, Result<AudioProviderResponse>> {
        Box::pin(self.generate_audio_inner(request))
    }
}

impl TranscriptionProvider for GeminiProvider {
    fn transcribe<'a>(
        &'a self,
        request: &'a TranscriptionRequest,
    ) -> BoxFuture<'a, Result<TranscriptionProviderResponse>> {
        Box::pin(self.transcribe_inner(request))
    }
}

fn encode_gemini_media_block(provider: &str, attachment: &Attachment) -> Result<Value> {
    let kind = if attachment.is_image() {
        "image"
    } else if attachment.media_type.starts_with("audio/") {
        "audio"
    } else if attachment.media_type.starts_with("video/") {
        "video"
    } else {
        "document"
    };
    match &attachment.source {
        AttachmentSource::Base64 { data } => Ok(json!({
            "type": kind,
            "data": data,
            "mime_type": attachment.media_type,
        })),
        AttachmentSource::Url { url } => Ok(json!({
            "type": kind,
            "uri": url,
            "mime_type": attachment.media_type,
        })),
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            Err(Error::from(ProviderError::new(
                provider,
                None,
                "attachment was not resolved before encoding for Gemini",
                false,
            )))
        }
    }
}

fn encode_gemini_audio_block(provider: &str, attachment: &Attachment) -> Result<Value> {
    let mime = if attachment.media_type.is_empty() || attachment.media_type == "application/octet-stream" {
        "audio/mp3"
    } else {
        attachment.media_type.as_str()
    };
    match &attachment.source {
        AttachmentSource::Base64 { data } => Ok(json!({
            "type": "audio",
            "mime_type": mime,
            "data": data,
        })),
        AttachmentSource::Url { url } => Ok(json!({
            "type": "audio",
            "mime_type": mime,
            "uri": url,
        })),
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            Err(Error::from(ProviderError::new(
                provider,
                None,
                "audio attachment was not resolved before encoding for Gemini",
                false,
            )))
        }
    }
}

fn output_blocks<'a>(payload: &'a Value, kind: &str) -> Vec<&'a Value> {
    let mut blocks = Vec::new();
    if let Some(steps) = payload.get("steps").and_then(Value::as_array) {
        for step in steps {
            if let Some(content) = step.get("content").and_then(Value::as_array) {
                for block in content {
                    if block.get("type").and_then(Value::as_str) == Some(kind) && block.get("data").is_some() {
                        blocks.push(block);
                    }
                }
            }
        }
    }
    if blocks.is_empty()
        && let Some(outputs) = payload.get("outputs").and_then(Value::as_array)
    {
        for block in outputs {
            if block.get("type").and_then(Value::as_str) == Some(kind) && block.get("data").is_some() {
                blocks.push(block);
            }
        }
    }
    blocks
}

fn extract_image_usage(payload: &Value) -> ImageUsage {
    let usage = payload.get("usage");
    ImageUsage {
        tokens: extract_usage(payload),
        image_input_tokens: usage
            .and_then(|u| u.get("input_tokens_by_modality"))
            .and_then(Value::as_array)
            .and_then(|arr| modality_tokens(arr, "IMAGE")),
        image_output_tokens: usage
            .and_then(|u| u.get("output_tokens_by_modality"))
            .and_then(Value::as_array)
            .and_then(|arr| modality_tokens(arr, "IMAGE")),
    }
}

fn modality_tokens(details: &[Value], modality: &str) -> Option<u64> {
    details.iter().find_map(|detail| {
        detail
            .get("modality")
            .and_then(Value::as_str)
            .filter(|m| m.eq_ignore_ascii_case(modality))
            .and_then(|_| detail.get("tokens").and_then(Value::as_u64))
    })
}

fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let data_size = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let block_align = channels.saturating_mul(bits_per_sample / 8);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));

    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&data_size.saturating_add(36).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

fn speaker_segments(steps: &[Value]) -> Vec<TranscriptionSegment> {
    let mut segments: Vec<TranscriptionSegment> = Vec::new();
    for step in steps {
        let Some(content) = step.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in content {
            let Some(annotations) = block.get("annotations").and_then(Value::as_array) else {
                continue;
            };
            for annotation in annotations {
                if annotation.get("type").and_then(Value::as_str) != Some("word_info") {
                    continue;
                }
                let text = annotation.get("text").and_then(Value::as_str).unwrap_or_default();
                let speaker = annotation.get("speaker").and_then(Value::as_str).unwrap_or_default();
                let start = offset_to_seconds(annotation.get("start_offset").and_then(Value::as_str).unwrap_or(""));
                let end = offset_to_seconds(annotation.get("end_offset").and_then(Value::as_str).unwrap_or(""));

                if let Some(last) = segments.last_mut()
                    && last.speaker == speaker
                {
                    if !last.text.is_empty() && !text.is_empty() {
                        last.text.push(' ');
                    }
                    last.text.push_str(text);
                    last.end_seconds = end;
                    continue;
                }
                segments.push(TranscriptionSegment {
                    text: text.to_owned(),
                    speaker: speaker.to_owned(),
                    start_seconds: start,
                    end_seconds: end,
                });
            }
        }
    }
    segments
}

fn offset_to_seconds(offset: &str) -> f64 {
    timestamp_to_seconds(offset.trim_end_matches('s'))
}

fn timestamp_to_seconds(timestamp: &str) -> f64 {
    let normalized = timestamp.trim().replace(',', ".");
    if let Ok(seconds) = normalized.parse::<f64>() {
        return seconds;
    }
    let parts: Vec<&str> = normalized.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return 0.0;
    }
    let mut iter = parts.iter().rev();
    let secs = iter.next().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0);
    let mins = iter.next().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0);
    let hours = iter.next().and_then(|p| p.parse::<f64>().ok()).unwrap_or(0.0);
    secs + mins * 60.0 + hours * 3600.0
}

impl EmbeddingProvider for GeminiProvider {
    fn embed<'a>(&'a self, request: &'a EmbeddingRequest) -> BoxFuture<'a, Result<EmbeddingProviderResponse>> {
        Box::pin(self.generate_embeddings(request))
    }

    fn max_batch_size(&self) -> Option<usize> {
        Some(100)
    }
}

impl ClassificationProvider for GeminiProvider {
    fn classify<'a>(
        &'a self,
        request: &'a ClassificationRequest,
    ) -> BoxFuture<'a, Result<ClassificationProviderResponse>> {
        Box::pin(self.evaluate_classification(request))
    }
}

fn encode_gemini_decision_input(provider: &str, input: &ClassificationInput) -> Result<Value> {
    match input {
        ClassificationInput::Text { text } => Ok(json!(text)),
        ClassificationInput::Json { value } => match value.as_str() {
            Some(text) => Ok(json!(text)),
            None => Ok(json!(value.to_string())),
        },
        ClassificationInput::Multimodal { state, attachments } => {
            let mut parts = Vec::new();
            if let Some(state) = state {
                let text = match state.as_str() {
                    Some(s) => s.to_owned(),
                    None => state.to_string(),
                };
                if !text.is_empty() {
                    parts.push(json!({ "type": "text", "text": text }));
                }
            }
            for attachment in attachments {
                let kind = if attachment.media_type.starts_with("image/") {
                    "image"
                } else if attachment.media_type.starts_with("audio/") {
                    "audio"
                } else if attachment.media_type.starts_with("video/") {
                    "video"
                } else {
                    "document"
                };
                match &attachment.source {
                    AttachmentSource::Base64 { data } => {
                        parts.push(json!({
                            "type": kind,
                            "data": data,
                            "mime_type": attachment.media_type,
                        }));
                    }
                    AttachmentSource::Url { url } => {
                        parts.push(json!({
                            "type": kind,
                            "uri": url,
                            "mime_type": attachment.media_type,
                        }));
                    }
                    AttachmentSource::Path { .. }
                    | AttachmentSource::Storage { .. }
                    | AttachmentSource::Upload { .. } => {
                        return Err(Error::from(ProviderError::new(
                            provider,
                            None,
                            "classification attachment was not resolved before encoding",
                            false,
                        )));
                    }
                }
            }
            Ok(Value::Array(parts))
        }
    }
}

fn gemini_embedding_prompt(purpose: EmbeddingPurpose, text: &str, title: &str) -> String {
    let task = match purpose {
        EmbeddingPurpose::Default => return text.to_owned(),
        EmbeddingPurpose::Document => return format!("title: {title} | text: {text}"),
        EmbeddingPurpose::Query => "search result",
        EmbeddingPurpose::CodeQuery => "code retrieval",
        EmbeddingPurpose::SemanticSimilarity => "sentence similarity",
        EmbeddingPurpose::Classification => "classification",
        EmbeddingPurpose::Clustering => "clustering",
    };
    format!("task: {task} | query: {text}")
}

fn encode_gemini_task_type(purpose: EmbeddingPurpose) -> Option<&'static str> {
    match purpose {
        EmbeddingPurpose::Default => None,
        EmbeddingPurpose::Query => Some("RETRIEVAL_QUERY"),
        EmbeddingPurpose::Document => Some("RETRIEVAL_DOCUMENT"),
        EmbeddingPurpose::SemanticSimilarity => Some("SEMANTIC_SIMILARITY"),
        EmbeddingPurpose::Classification => Some("CLASSIFICATION"),
        EmbeddingPurpose::Clustering => Some("CLUSTERING"),
        EmbeddingPurpose::CodeQuery => Some("CODE_RETRIEVAL_QUERY"),
    }
}

fn encode_gemini_embedding_parts(provider: &str, input: &EmbeddingInput) -> Result<Vec<Value>> {
    let mut parts = Vec::new();
    match input {
        EmbeddingInput::Text { text } => {
            parts.push(json!({ "text": text }));
        }
        EmbeddingInput::Attachment(attachment) => {
            parts.push(encode_gemini_embedding_attachment(provider, attachment)?);
        }
        EmbeddingInput::Multimodal { text, attachments } => {
            if let Some(text) = text
                && !text.is_empty()
            {
                parts.push(json!({ "text": text }));
            }
            for attachment in attachments {
                parts.push(encode_gemini_embedding_attachment(provider, attachment)?);
            }
        }
    }
    Ok(parts)
}

fn encode_gemini_embedding_attachment(provider: &str, attachment: &Attachment) -> Result<Value> {
    match &attachment.source {
        AttachmentSource::Base64 { data } => Ok(json!({
            "inline_data": {
                "mime_type": attachment.media_type,
                "data": data,
            }
        })),
        AttachmentSource::Url { url } => Ok(json!({
            "file_data": {
                "mime_type": attachment.media_type,
                "file_uri": url,
            }
        })),
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            Err(Error::from(ProviderError::new(
                provider,
                None,
                "unresolved attachment source reached Gemini embeddings provider",
                false,
            )))
        }
    }
}

fn parse_gemini_embedding_values(provider: &str, entry: &Value) -> Result<Embedding> {
    let values = entry.get("values").and_then(Value::as_array).ok_or_else(|| {
        Error::from(ProviderError::new(
            provider,
            None,
            "Gemini embedding entry missing `values` array",
            false,
        ))
    })?;
    let mut out = Vec::with_capacity(values.len());
    for num in values {
        let v = num.as_f64().ok_or_else(|| {
            Error::from(ProviderError::new(
                provider,
                None,
                "Gemini embedding `values` contained a non-numeric element",
                false,
            ))
        })?;
        out.push(v as f32);
    }
    Ok(Embedding::new(out))
}

impl TextProvider for GeminiProvider {
    async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
        let (body, stored) = self.build_body(request, true)?;
        let streamed = self.prepare_http(request, body, true)?.stream().await?;

        if !streamed.successful() {
            let full = streamed.into_response().await?;
            return Err(self.map_error(&full));
        }

        let sse = streamed.events();
        let state = GeminiStreamState::new(
            self.name.clone(),
            self.config.api_key.clone(),
            request.model.clone(),
            stored,
        );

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
                            if data.is_empty() || data == "[DONE]" {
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
                                            format!("invalid Gemini SSE JSON: {error}"),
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
        let (body, stored) = self.build_body(request, false)?;
        let response = self.prepare_http(request, body, false)?.await?;
        if !response.successful() {
            return Err(self.map_error(&response));
        }

        let payload: Value = response.json()?;
        validate_response(&self.name, self.config.api_key.as_deref(), &payload)?;
        Ok(parse_response(&self.name, &request.model, &payload, stored))
    }
}

struct GeminiStreamState {
    provider: String,
    api_key: Option<String>,
    model: String,
    stored: bool,
    message_id: String,
    reasoning_id: Option<String>,
    text_started: bool,
    text: String,
    steps: BTreeMap<usize, Map<String, Value>>,
    partial_args: BTreeMap<usize, String>,
}

impl GeminiStreamState {
    fn new(provider: String, api_key: Option<String>, model: String, stored: bool) -> Self {
        Self {
            provider,
            api_key,
            model,
            stored,
            message_id: format!("msg_{}", ulid::Ulid::generate().to_string().to_ascii_lowercase()),
            reasoning_id: None,
            text_started: false,
            text: String::new(),
            steps: BTreeMap::new(),
            partial_args: BTreeMap::new(),
        }
    }

    fn handle_event(&mut self, payload: &Value, out: &mut Vec<Result<StepEvent>>) -> Result<()> {
        let event_type = payload.get("event_type").and_then(Value::as_str).unwrap_or_default();

        if event_type == "error" || payload.get("error").is_some() {
            let usage_container = payload
                .get("interaction")
                .filter(|v| v.get("usage").is_some_and(Value::is_object))
                .or_else(|| payload.get("usage").is_some_and(Value::is_object).then_some(payload));
            if let Some(container) = usage_container {
                out.push(Ok(StepEvent::Usage(extract_usage(container))));
            }
            let message = payload
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown Gemini streaming error");
            let message = redact_api_key(message, self.api_key.as_deref());
            return Err(Error::from(ProviderError::new(&self.provider, None, message, false)));
        }

        if let Some(m) = payload
            .pointer("/interaction/model")
            .or_else(|| payload.get("model"))
            .and_then(Value::as_str)
        {
            self.model = m.to_owned();
        }

        if event_type == "interaction.completed" {
            self.emit_finish(payload.get("interaction").unwrap_or(payload), out);
            return Ok(());
        }

        let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        if let Some(step_obj) = payload.get("step").and_then(Value::as_object) {
            let entry = self.steps.entry(index).or_default();
            for (k, v) in step_obj {
                entry.insert(k.clone(), v.clone());
            }
        }

        if event_type == "step.start" {
            let entry = self.steps.get(&index);
            if entry.and_then(|s| s.get("type")).and_then(Value::as_str) == Some("function_call") {
                let id = entry
                    .and_then(|s| s.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = entry
                    .and_then(|s| s.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                out.push(Ok(StepEvent::ToolInputStart { id, tool_name: name }));
            }
        }

        if let Some(delta) = payload.get("delta").and_then(Value::as_object) {
            let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or_default();
            {
                let entry = self.steps.entry(index).or_default();
                for (k, v) in delta {
                    if !matches!(k.as_str(), "type" | "text" | "content") {
                        entry.insert(k.clone(), v.clone());
                    }
                }
            }

            match delta_type {
                "thought" | "thought_summary" => {
                    let piece = delta
                        .get("content")
                        .and_then(|c| c.get("text"))
                        .or_else(|| delta.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    append_step_text(&mut self.steps, index, "thought", "summary", piece);
                    if !piece.is_empty() {
                        let id = match &self.reasoning_id {
                            Some(id) => id.clone(),
                            None => {
                                let id = format!("rs_{}", ulid::Ulid::generate().to_string().to_ascii_lowercase());
                                self.reasoning_id = Some(id.clone());
                                out.push(Ok(StepEvent::ReasoningStart { id: id.clone() }));
                                id
                            }
                        };
                        out.push(Ok(StepEvent::ReasoningDelta {
                            id,
                            delta: piece.to_owned(),
                        }));
                    }
                }
                "text" => {
                    let piece = delta.get("text").and_then(Value::as_str).unwrap_or_default();
                    append_step_text(&mut self.steps, index, "model_output", "content", piece);

                    if let Some(id) = self.reasoning_id.take() {
                        out.push(Ok(StepEvent::ReasoningEnd { id }));
                    }
                    if !piece.is_empty() {
                        if !self.text_started {
                            self.text_started = true;
                            out.push(Ok(StepEvent::TextStart {
                                id: self.message_id.clone(),
                            }));
                        }
                        self.text.push_str(piece);
                        out.push(Ok(StepEvent::TextDelta {
                            id: self.message_id.clone(),
                            delta: piece.to_owned(),
                        }));
                    }
                }
                "arguments_delta" => {
                    let fragment = delta.get("arguments").and_then(Value::as_str).unwrap_or_default();
                    let buf = self.partial_args.entry(index).or_default();
                    buf.push_str(fragment);
                    let parsed = decode_arguments(Some(&Value::String(buf.clone())));
                    let entry = self.steps.entry(index).or_default();
                    entry.entry("type".to_owned()).or_insert_with(|| json!("function_call"));
                    entry.insert("arguments".into(), parsed);
                    let id = entry.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                    out.push(Ok(StepEvent::ToolInputDelta {
                        id,
                        delta: fragment.to_owned(),
                    }));
                }
                _ => {}
            }
        }

        if event_type == "step.stop"
            && let Some(entry) = self.steps.get(&index)
            && is_provider_tool_step(entry)
        {
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or_default();
            let item_id = entry.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            out.push(Ok(StepEvent::ProviderTool {
                provider: self.provider.clone(),
                item_id,
                kind: kind.to_owned(),
                data: Value::Object(entry.clone()),
            }));
        }

        Ok(())
    }

    fn emit_finish(&mut self, interaction: &Value, out: &mut Vec<Result<StepEvent>>) {
        if let Some(id) = self.reasoning_id.take() {
            out.push(Ok(StepEvent::ReasoningEnd { id }));
        }
        if self.text_started {
            out.push(Ok(StepEvent::TextEnd {
                id: self.message_id.clone(),
            }));
        }

        let mut steps: Vec<Value> = if self.steps.is_empty() {
            interaction
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        } else {
            self.steps.values().cloned().map(Value::Object).collect()
        };

        let tool_calls = extract_tool_calls(&mut steps);
        for call in &tool_calls {
            out.push(Ok(StepEvent::ToolCall(call.clone())));
        }

        let citations = extract_citations(&steps);
        for citation in &citations {
            out.push(Ok(StepEvent::Citation(citation.clone())));
        }

        let usage = extract_usage(interaction);
        let (finish_reason, raw_finish_reason) = extract_finish_reason(interaction, !tool_calls.is_empty());
        let text = if self.text.is_empty() {
            extract_text(&steps)
        } else {
            std::mem::take(&mut self.text)
        };
        let reasoning = extract_reasoning(&steps);
        let response_id = interaction.get("id").and_then(Value::as_str).map(str::to_owned);
        let continuation_token = if self.stored { response_id.clone() } else { None };
        let replay_blocks = extract_replay_blocks(&steps);

        out.push(Ok(StepEvent::Finish(StepResponse {
            text,
            reasoning,
            tool_calls,
            finish_reason,
            raw_finish_reason,
            usage,
            raw_usage: interaction["usage"].clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            response_id,
            continuation_token,
            replay_blocks,
            citations,
        })));
    }
}

fn append_step_text(
    steps: &mut BTreeMap<usize, Map<String, Value>>,
    index: usize,
    step_type: &str,
    field: &str,
    piece: &str,
) {
    let entry = steps.entry(index).or_default();
    entry.entry("type".to_owned()).or_insert_with(|| json!(step_type));
    let arr = entry
        .entry(field.to_owned())
        .or_insert_with(|| json!([{ "type": "text", "text": "" }]));
    if let Some(first) = arr
        .as_array_mut()
        .and_then(|a| a.first_mut())
        .and_then(Value::as_object_mut)
    {
        let existing = first.get("text").and_then(Value::as_str).unwrap_or_default();
        first.insert("text".into(), json!(format!("{existing}{piece}")));
    }
}

fn validate_response(provider: &str, api_key: Option<&str>, payload: &Value) -> Result<()> {
    if let Some(err) = payload.get("error") {
        let code = err.get("code").and_then(Value::as_str).unwrap_or("unknown");
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Gemini error.");
        return Err(Error::from(ProviderError::new(
            provider,
            None,
            redact_api_key(&format!("Gemini Error: [{code}] {message}"), api_key),
            false,
        )));
    }

    let status = payload.get("status").and_then(Value::as_str).unwrap_or_default();
    let errors = payload.get("errors").and_then(Value::as_array);
    if matches!(status, "failed" | "cancelled") && !was_blocked(errors) {
        let first = errors.and_then(|e| e.first());
        let code = first
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or(status);
        let message = first
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("The Gemini interaction did not complete.");
        return Err(Error::from(ProviderError::new(
            provider,
            None,
            redact_api_key(&format!("Gemini Error: [{code}] {message}"), api_key),
            false,
        )));
    }

    Ok(())
}

fn parse_response(provider: &str, fallback_model: &str, payload: &Value, stored: bool) -> StepResponse {
    let mut steps = payload
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let text = extract_text(&steps);
    let reasoning = extract_reasoning(&steps);
    let tool_calls = extract_tool_calls(&mut steps);
    let citations = extract_citations(&steps);
    let usage = extract_usage(payload);
    let (finish_reason, raw_finish_reason) = extract_finish_reason(payload, !tool_calls.is_empty());
    let response_id = payload.get("id").and_then(Value::as_str).map(str::to_owned);
    let continuation_token = if stored { response_id.clone() } else { None };
    let replay_blocks = extract_replay_blocks(&steps);

    StepResponse {
        text,
        reasoning,
        tool_calls,
        finish_reason,
        raw_finish_reason,
        usage,
        raw_usage: payload["usage"].clone(),
        provider: provider.to_owned(),
        model: payload
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(fallback_model)
            .to_owned(),
        response_id,
        continuation_token,
        replay_blocks,
        citations,
    }
}

fn extract_text(steps: &[Value]) -> String {
    let mut out = String::new();
    for step in steps {
        if step.get("type").and_then(Value::as_str) == Some("model_output") {
            out.push_str(&step_text_blocks(step));
        }
    }
    out
}

fn extract_reasoning(steps: &[Value]) -> String {
    let parts: Vec<String> = steps
        .iter()
        .filter(|step| step.get("type").and_then(Value::as_str) == Some("thought"))
        .map(step_text_blocks)
        .filter(|text| !text.is_empty())
        .collect();
    parts.join("\n\n")
}

fn step_text_blocks(step: &Value) -> String {
    let mut out = String::new();
    if let Some(blocks) = step
        .get("summary")
        .or_else(|| step.get("content"))
        .and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    out
}

fn extract_tool_calls(steps: &mut [Value]) -> Vec<ToolCall> {
    steps
        .iter_mut()
        .filter(|step| step.get("type").and_then(Value::as_str) == Some("function_call"))
        .map(|step| {
            let id = match step["id"].as_str() {
                Some(id) if !id.is_empty() => id.to_owned(),
                _ => {
                    let id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
                    step["id"] = json!(id);
                    id
                }
            };
            let name = step.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
            let arguments = decode_arguments(step.get("arguments"));
            ToolCall {
                id: id.clone(),
                name,
                arguments,
                result_id: Some(id),
            }
        })
        .collect()
}

fn decode_arguments(raw: Option<&Value>) -> Value {
    match raw {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(Value::String(text)) if !text.trim().is_empty() => {
            serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.clone()))
        }
        _ => json!({}),
    }
}

fn extract_replay_blocks(steps: &[Value]) -> Vec<ReplayBlock> {
    steps
        .iter()
        .filter(|step| {
            !matches!(
                step.get("type").and_then(Value::as_str),
                Some("user_input" | "function_result")
            )
        })
        .cloned()
        .map(|mut step| {
            // Gemini's API defines a call's arguments as an object, so unparsed ones can't be replayed...
            if step.get("arguments").is_some_and(Value::is_string) {
                step["arguments"] = json!({});
            }
            ReplayBlock::new(step)
        })
        .collect()
}

fn extract_citations(steps: &[Value]) -> Vec<Citation> {
    let mut seen = HashSet::new();
    let mut citations = Vec::new();
    for step in steps {
        let mut all_annotations: Vec<&Value> = Vec::new();
        if let Some(anns) = step.get("annotations").and_then(Value::as_array) {
            all_annotations.extend(anns);
        }
        if let Some(blocks) = step.get("content").and_then(Value::as_array) {
            for block in blocks {
                if let Some(anns) = block.get("annotations").and_then(Value::as_array) {
                    all_annotations.extend(anns);
                }
            }
        }
        for ann in all_annotations {
            if ann.get("type").and_then(Value::as_str) == Some("url_citation")
                && let Some(url) = ann.get("url").and_then(Value::as_str)
                && !url.is_empty()
                && seen.insert(url.to_owned())
            {
                citations.push(Citation {
                    url: url.to_owned(),
                    title: ann.get("title").and_then(Value::as_str).map(str::to_owned),
                    cited_text: ann.get("cited_text").and_then(Value::as_str).map(str::to_owned),
                });
            }
        }
    }
    citations
}

fn extract_usage(payload: &Value) -> Usage {
    let Some(usage) = payload.get("usage") else {
        return Usage::default();
    };
    let reasoning_tokens = usage.get("total_thought_tokens").and_then(Value::as_u64);
    let output_tokens =
        usage.get("total_output_tokens").and_then(Value::as_u64).unwrap_or(0) + reasoning_tokens.unwrap_or(0);
    Usage {
        input_tokens: usage.get("total_input_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens,
        cache_read_input_tokens: usage.get("total_cached_tokens").and_then(Value::as_u64),
        cache_write_input_tokens: None,
        reasoning_tokens,
    }
}

fn extract_finish_reason(payload: &Value, has_tool_calls: bool) -> (FinishReason, Option<String>) {
    let status = payload.get("status").and_then(Value::as_str).map(str::to_owned);
    if !has_tool_calls && was_blocked(payload.get("errors").and_then(Value::as_array)) {
        return (FinishReason::ContentFilter, status);
    }
    let reason = match status.as_deref() {
        Some("incomplete") => FinishReason::Length,
        _ if has_tool_calls => FinishReason::ToolCalls,
        Some("completed") => FinishReason::Stop,
        Some("requires_action") => FinishReason::ToolCalls,
        _ => FinishReason::Unknown,
    };
    (reason, status)
}

fn was_blocked(errors: Option<&Vec<Value>>) -> bool {
    let Some(errors) = errors else {
        return false;
    };
    errors.iter().any(|err| {
        let code = err.get("code").and_then(Value::as_str).unwrap_or_default();
        let msg = err.get("message").and_then(Value::as_str).unwrap_or_default();
        let combined = format!("{code} {msg}").to_ascii_lowercase();
        ["safety", "blocked", "blocklist", "prohibited", "recitation"]
            .iter()
            .any(|needle| combined.contains(needle))
    })
}

fn is_provider_tool_step(step: &Map<String, Value>) -> bool {
    let kind = step.get("type").and_then(Value::as_str).unwrap_or_default();
    !matches!(kind, "function_call" | "function_result") && (kind.ends_with("_call") || kind.ends_with("_result"))
}

fn trailing_tool_results(messages: &[Message]) -> Vec<Value> {
    let Some(last) = messages.last() else {
        return Vec::new();
    };
    if last.role != Role::Tool {
        return Vec::new();
    }
    encode_tool_results(last)
}

fn encode_input(provider: &str, messages: &[Message]) -> Vec<Value> {
    let mut input = Vec::new();
    for message in messages {
        match message.role {
            Role::System => {}
            Role::User => {
                let mut content = Vec::new();
                for part in &message.content {
                    match part {
                        ContentPart::Text { text } if !text.is_empty() => {
                            content.push(json!({ "type": "text", "text": text }));
                        }
                        ContentPart::Attachment(attachment) => {
                            content.push(encode_attachment_block(attachment));
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    input.push(json!({
                        "type": "user_input",
                        "content": content,
                    }));
                }
            }
            Role::Assistant => {
                if !message.replay_blocks.is_empty() && message.replay_provider.as_deref().is_none_or(|p| p == provider)
                {
                    let mut calls = message.tool_calls();
                    for replay in &message.replay_blocks {
                        let mut block = replay.data.clone();
                        if block["type"] == "function_call"
                            && let Some(call) = calls.next()
                        {
                            encode_tool_call(&mut block, call);
                        }
                        input.push(block);
                    }
                    continue;
                }

                let text = message.text();
                if !text.is_empty() {
                    input.push(json!({
                        "type": "model_output",
                        "content": [{ "type": "text", "text": text }],
                    }));
                }
                for call in message.tool_calls() {
                    let mut block = json!({ "type": "function_call" });
                    encode_tool_call(&mut block, call);
                    input.push(block);
                }
            }
            Role::Tool => {
                input.extend(encode_tool_results(message));
            }
        }
    }
    input
}

fn encode_tool_call(block: &mut Value, call: &ToolCall) {
    block["id"] = json!(call.result_id.as_deref().unwrap_or(&call.id));
    block["name"] = json!(call.name);
    block["arguments"] = if call.arguments.is_object() {
        call.arguments.clone()
    } else {
        json!({})
    };
}

fn encode_attachment_block(attachment: &Attachment) -> Value {
    let block_type = attachment_block_type(&attachment.media_type);
    match &attachment.source {
        AttachmentSource::Base64 { data } => json!({
            "type": block_type,
            "mime_type": attachment.media_type,
            "data": data,
        }),
        AttachmentSource::Url { url } => json!({
            "type": block_type,
            "mime_type": attachment.media_type,
            "uri": url,
        }),
        AttachmentSource::Path { .. } | AttachmentSource::Storage { .. } | AttachmentSource::Upload { .. } => {
            unreachable!("attachments are resolved before provider dispatch")
        }
    }
}

fn encode_tool_results(message: &Message) -> Vec<Value> {
    let mut out = Vec::new();
    for result in message.tool_results_iter() {
        out.push(json!({
            "type": "function_result",
            "name": result.name,
            "call_id": result.result_id.as_deref().unwrap_or(&result.id),
            "result": encode_tool_output(&result.output),
        }));
    }
    out
}

fn encode_tool_output(output: &ToolOutput) -> Vec<Value> {
    if !output.has_attachments() {
        return vec![json!({ "type": "text", "text": output.as_text() })];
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
    blocks
}

fn attachment_block_type(media_type: &str) -> &'static str {
    match media_type.split('/').next().unwrap_or_default() {
        "image" => "image",
        "audio" => "audio",
        "video" => "video",
        _ => "document",
    }
}

fn encode_tools(tools: &[ToolDefinition]) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for tool in tools {
        match tool {
            ToolDefinition::Function {
                name,
                description,
                parameters,
                ..
            } => {
                let mut def = Map::new();
                def.insert("type".into(), json!("function"));
                def.insert("name".into(), json!(name));
                def.insert("description".into(), json!(description));
                if parameters
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_some_and(|p| !p.is_empty())
                {
                    def.insert("parameters".into(), convert_gemini_schema(parameters));
                }
                out.push(Value::Object(def));
            }
            ToolDefinition::Provider(provider_tool) => match provider_tool {
                ProviderTool::WebSearch {
                    allowed_domains,
                    blocked_domains,
                    ..
                } => {
                    if !allowed_domains.is_empty() || !blocked_domains.is_empty() {
                        return Err(Error::msg("Gemini doesn't support domain filters for web search"));
                    }
                    out.push(json!({ "type": "google_search" }));
                }
                ProviderTool::WebFetch { .. } => out.push(json!({ "type": "url_context" })),
                ProviderTool::CodeExecution => out.push(json!({ "type": "code_execution" })),
                ProviderTool::FileSearch { store_ids } => out.push(json!({
                    "type": "file_search",
                    "file_search_store_names": store_ids,
                })),
            },
        }
    }
    Ok(out)
}

fn convert_gemini_schema(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };
    let mut out = obj.clone();
    out.remove("additionalProperties");

    if let Some(Value::Array(types)) = obj.get("type") {
        let non_null: Vec<&Value> = types.iter().filter(|t| t.as_str() != Some("null")).collect();
        if non_null.len() == 1 && types.len() > 1 {
            out.insert("type".into(), non_null[0].clone());
            out.insert("nullable".into(), Value::Bool(true));
        }
    }

    if let Some(Value::Object(props)) = obj.get("properties") {
        let mut new_props = Map::new();
        for (k, v) in props {
            new_props.insert(k.clone(), convert_gemini_schema(v));
        }
        out.insert("properties".into(), Value::Object(new_props));
    }

    if let Some(items) = obj.get("items") {
        out.insert("items".into(), convert_gemini_schema(items));
    }

    Value::Object(out)
}

fn encode_tool_choice(choice: &ToolChoice) -> Value {
    match choice {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("any"),
        ToolChoice::Tool(name) => json!({
            "allowed_tools": {
                "mode": "any",
                "tools": [name],
            }
        }),
    }
}

fn encode_thinking_level(effort: ReasoningEffort) -> Option<&'static str> {
    match effort {
        ReasoningEffort::ProviderDefault | ReasoningEffort::None => None,
        ReasoningEffort::Minimal => Some("minimal"),
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High | ReasoningEffort::Max => Some("high"),
    }
}

fn to_snake_case(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for (i, ch) in input.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

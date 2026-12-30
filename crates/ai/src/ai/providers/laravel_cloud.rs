//! Laravel Cloud AI Model Gateway provider (`laravel-cloud`).
//!
//! Routes Claude models (`anthropic/*` and `claude-*`) to `<url>/v1/anthropic/v1/messages` using
//! Anthropic's Messages protocol with bearer auth, and routes all other models to
//! `<url>/v1/openai/v1/responses` using stateless OpenAI Responses.

use std::collections::BTreeMap;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{AnthropicProvider, OpenAiProvider, classification_body, send_classification_request};
use crate::ai::classification::{ClassificationProviderResponse, ClassificationRequest};
use crate::ai::config::{Anthropic, LaravelCloud, OpenAi};
use crate::ai::embeddings::{EmbeddingInput, EmbeddingProviderResponse, EmbeddingPurpose, EmbeddingRequest};
use crate::ai::error::UnsupportedAttachment;
use crate::ai::message::{AttachmentSource, ContentPart, Message, Role};
use crate::ai::provider::{ClassificationProvider, EmbeddingProvider, TextProvider};
use crate::ai::step::{ProviderOptions, StepEvent, StepRequest, StepResponse, StepStream};
use crate::ai::tool::{ToolDefinition, ToolOutput};
use crate::{Error, Result};

pub(crate) struct LaravelCloudProvider {
    name: String,
    root_url: String,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    anthropic: AnthropicProvider,
    open_responses: OpenAiProvider,
}

impl LaravelCloudProvider {
    pub(crate) fn new(name: &str, config: LaravelCloud) -> Self {
        let root = gateway_root_url(&config.url);
        let api_key = config.api_key.clone();
        let headers = config.headers.clone();

        let anthropic_config = Anthropic {
            api_key: config.api_key.clone(),
            base_url: format!("{root}/v1/anthropic/v1"),
            version: config.version.clone(),
            headers: config.headers.clone(),
            default_model: config.default_model.clone(),
            cheapest_model: config.cheapest_model.clone(),
            smartest_model: config.smartest_model.clone(),
        };

        let openai_config = OpenAi {
            api_key: config.api_key,
            base_url: format!("{root}/v1/openai/v1"),
            organization: None,
            project: None,
            default_model: config.default_model,
            cheapest_model: config.cheapest_model,
            smartest_model: config.smartest_model,
            embedding_model: config.embedding_model,
            embedding_dimensions: config.embedding_dimensions,
            ..OpenAi::default()
        };

        let anthropic = AnthropicProvider::for_laravel_cloud(name, anthropic_config, config.anthropic_beta);
        let open_responses = OpenAiProvider::for_laravel_cloud(name, openai_config, config.headers);

        Self {
            name: name.to_owned(),
            root_url: root,
            api_key,
            headers,
            anthropic,
            open_responses,
        }
    }

    fn classification_endpoint(&self) -> String {
        format!("{}/v1/cloudflare/v1/evaluate", self.root_url)
    }
}

impl ClassificationProvider for LaravelCloudProvider {
    fn classify<'a>(
        &'a self,
        request: &'a ClassificationRequest,
    ) -> BoxFuture<'a, Result<ClassificationProviderResponse>> {
        Box::pin(async move {
            let api_key = self.api_key.as_deref().filter(|k| !k.is_empty()).ok_or_else(|| {
                Error::msg(format!(
                    "AI provider `{}` has no `LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY` configured",
                    self.name
                ))
            })?;
            let body = clef_body(&self.name, request)?;
            let req = crate::http::client::post(self.classification_endpoint());
            send_classification_request(&self.name, req, api_key, &self.headers, request, body).await
        })
    }
}

impl EmbeddingProvider for LaravelCloudProvider {
    fn embed<'a>(&'a self, request: &'a EmbeddingRequest) -> BoxFuture<'a, Result<EmbeddingProviderResponse>> {
        Box::pin(async move {
            let body = embedding_body(&self.name, request)?;
            let mut response = self.open_responses.send_embeddings(request, body).await?;
            response.model.clone_from(&request.model);
            Ok(response)
        })
    }

    fn max_batch_size(&self) -> Option<usize> {
        Some(96)
    }
}

fn embedding_body(provider: &str, request: &EmbeddingRequest) -> Result<Map<String, Value>> {
    let nova = request.model == LaravelCloud::NOVA_EMBEDDING_MODEL;
    let mut inputs = Vec::with_capacity(request.inputs.len());
    let mut encoded_bytes = 0;

    for input in &request.inputs {
        let attachment = match input {
            EmbeddingInput::Text { text } => {
                inputs.push(json!(text));
                continue;
            }
            EmbeddingInput::Attachment(attachment) => attachment,
            EmbeddingInput::Multimodal { .. } => {
                return Err(Error::msg(
                    "pass separate inputs to `ai::embeddings` on Laravel Cloud or use `gemini` to combine them into one vector",
                ));
            }
        };

        if !nova {
            return Err(Error::msg(format!(
                "use `{}` to embed files on Laravel Cloud",
                LaravelCloud::NOVA_EMBEDDING_MODEL
            )));
        }

        let AttachmentSource::Base64 { data } = &attachment.source else {
            return Err(UnsupportedAttachment::unprocessable(
                provider,
                "Laravel Cloud can't embed remote URLs; attach the file contents instead",
            ));
        };

        if !matches!(
            attachment.media_type.split_once('/'),
            Some(("image" | "audio" | "video", _))
        ) {
            return Err(Error::msg(format!(
                "Amazon Nova can't embed `{}` files; attach an image, audio clip, or video",
                attachment.media_type
            )));
        }

        encoded_bytes += data.len();
        if encoded_bytes > 10 * 1024 * 1024 {
            return Err(Error::msg(
                "Laravel Cloud accepts 10 MiB of base64 data per request; use smaller files or reduce the batch size",
            ));
        }

        inputs.push(json!({"content_type": attachment.media_type, "base64": data}));
    }

    let mut body = Map::new();
    body.insert("input".into(), Value::Array(inputs));
    if nova {
        let input_type = match request.purpose {
            EmbeddingPurpose::Query | EmbeddingPurpose::CodeQuery => "search_query",
            EmbeddingPurpose::Document => "search_document",
            EmbeddingPurpose::Classification => "classification",
            EmbeddingPurpose::Clustering => "clustering",
            EmbeddingPurpose::Default | EmbeddingPurpose::SemanticSimilarity => return Ok(body),
        };
        body.insert("input_type".into(), json!(input_type));
    }

    Ok(body)
}

impl TextProvider for LaravelCloudProvider {
    async fn generate_step(&self, request: &StepRequest) -> Result<StepResponse> {
        validate_attachments(&self.name, &request.messages)?;
        validate_tools(&request.tools)?;

        let requested_model = request.model.clone();
        if uses_anthropic(&requested_model) {
            let adapted = adapt_for_anthropic(request);
            let mut response = self.anthropic.generate_step(&adapted).await?;
            // Preserve the requested catalog model ID rather than an upstream ARN or unprefixed ID...
            response.model = requested_model;
            Ok(response)
        } else {
            let adapted = adapt_for_open_responses(request);
            let mut response = self.open_responses.generate_step(&adapted).await?;
            response.continuation_token = None;
            Ok(response)
        }
    }

    async fn stream_step(&self, request: &StepRequest) -> Result<StepStream> {
        validate_attachments(&self.name, &request.messages)?;
        validate_tools(&request.tools)?;

        let requested_model = request.model.clone();
        if uses_anthropic(&requested_model) {
            let adapted = adapt_for_anthropic(request);
            let inner = self.anthropic.stream_step(&adapted).await?;
            let mapped = inner.map(move |item| {
                item.map(|event| match event {
                    StepEvent::Finish(mut response) => {
                        response.model = requested_model.clone();
                        StepEvent::Finish(response)
                    }
                    other => other,
                })
            });
            Ok(Box::pin(mapped))
        } else {
            let adapted = adapt_for_open_responses(request);
            let inner = self.open_responses.stream_step(&adapted).await?;
            let mapped = inner.map(|item| {
                item.map(|event| match event {
                    StepEvent::Finish(mut response) => {
                        response.continuation_token = None;
                        StepEvent::Finish(response)
                    }
                    other => other,
                })
            });
            Ok(Box::pin(mapped))
        }
    }
}

/// Normalize the gateway root URL by stripping trailing slashes and any API path suffixes.
pub(crate) fn gateway_root_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return "https://gateway.laravel.cloud".to_owned();
    }

    for suffix in ["/v1/anthropic/v1", "/v1/anthropic", "/v1/openai/v1", "/v1/openai"] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return stripped.to_owned();
        }
    }

    trimmed.to_owned()
}

fn uses_anthropic(model: &str) -> bool {
    model.starts_with("anthropic/") || model.starts_with("claude-")
}

fn catalog_anthropic_model(model: &str) -> String {
    model.strip_prefix("anthropic/").unwrap_or(model).to_owned()
}

fn validate_attachments(provider: &str, messages: &[Message]) -> Result<()> {
    for message in messages {
        for part in &message.content {
            match part {
                ContentPart::Attachment(attachment) => reject_url_attachment(provider, &attachment.source)?,
                ContentPart::ToolResult(result) => {
                    if let ToolOutput::Content(parts) = &result.output {
                        for nested in parts {
                            if let ContentPart::Attachment(attachment) = nested {
                                reject_url_attachment(provider, &attachment.source)?;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn reject_url_attachment(provider: &str, source: &AttachmentSource) -> Result<()> {
    if matches!(source, AttachmentSource::Url { .. }) {
        return Err(UnsupportedAttachment::unprocessable(
            provider,
            "The Laravel Cloud AI gateway does not support remote file URLs. Attach the file contents instead.",
        ));
    }
    Ok(())
}

fn validate_tools(tools: &[ToolDefinition]) -> Result<()> {
    if let Some(ToolDefinition::Provider(tool)) = tools.iter().find(|tool| matches!(tool, ToolDefinition::Provider(_)))
    {
        return Err(Error::msg(format!(
            "The Laravel Cloud AI gateway does not support provider tools such as `{}`; use your own tools instead",
            tool.name()
        )));
    }
    Ok(())
}

fn clef_body(provider: &str, request: &ClassificationRequest) -> Result<Value> {
    let mut body = classification_body(provider, request)?;
    if body["state"] == "" {
        return Err(Error::msg(
            "Cloudflare Clef 2 needs text or structured data to classify, not attachments alone",
        ));
    }

    let attachments = request.input.attachments();
    let mut images = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        let AttachmentSource::Base64 { data } = &attachment.source else {
            return Err(UnsupportedAttachment::unprocessable(
                provider,
                "The Laravel Cloud AI gateway does not support remote file URLs. Attach the file contents instead.",
            ));
        };
        if !matches!(
            attachment.media_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            return Err(Error::msg(format!(
                "Cloudflare Clef 2 can't classify `{}` files; attach PNG, JPEG, or WebP images",
                attachment.media_type
            )));
        }
        images.push(Value::String(format!("data:{};base64,{data}", attachment.media_type)));
    }
    if !images.is_empty() {
        body["images"] = Value::Array(images);
    }
    Ok(body)
}

/// Whether `block` is an Open Responses output item rather than an Anthropic content block.
fn is_open_responses_item(block: &Value) -> bool {
    let Some(obj) = block.as_object() else {
        return false;
    };
    if obj.contains_key("role") {
        return true;
    }
    let kind = obj.get("type").and_then(Value::as_str).unwrap_or_default();
    matches!(kind, "message" | "reasoning" | "function_call" | "function_call_output")
        || kind.ends_with("_call")
        || kind.contains(':')
}

fn adapt_for_anthropic(request: &StepRequest) -> StepRequest {
    let mut adapted = request.clone();
    adapted.model = catalog_anthropic_model(&request.model);
    adapted.continuation_token = None;

    for message in &mut adapted.messages {
        if message.role == Role::Assistant
            && message
                .replay_blocks
                .iter()
                .any(|block| is_open_responses_item(&block.data))
        {
            message.replay_blocks.clear();
        }
    }

    adapted.provider_options =
        merge_provider_options(&request.provider_options, &["anthropic", "laravel-cloud"], "anthropic");
    adapted
}

fn adapt_for_open_responses(request: &StepRequest) -> StepRequest {
    let mut adapted = request.clone();
    adapted.continuation_token = None;

    for message in &mut adapted.messages {
        if message.role == Role::Assistant
            && !message.replay_blocks.is_empty()
            && !message
                .replay_blocks
                .iter()
                .all(|block| is_open_responses_item(&block.data))
        {
            message.replay_blocks.clear();
        }
    }

    adapted.provider_options = merge_provider_options(
        &request.provider_options,
        &["openai", "open-responses", "laravel-cloud"],
        "openai",
    );
    adapted
}

fn merge_provider_options(source: &ProviderOptions, sources: &[&str], target: &str) -> ProviderOptions {
    let mut merged = ProviderOptions::new();
    for key in sources {
        if let Some(entries) = source.for_provider(key) {
            for (field, value) in entries {
                merged = merged.set(target, field.clone(), value.clone());
            }
        }
    }
    merged
}

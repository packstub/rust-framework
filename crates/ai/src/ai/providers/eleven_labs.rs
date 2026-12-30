//! ElevenLabs audio synthesis (`/v1/text-to-speech/{voice}`) and transcription
//! (`/v1/speech-to-text`) provider (`eleven`).

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{TimeLimit, map_http_error, push_form_value};
use crate::ai::audio::{AudioProviderResponse, AudioRequest, Voice};
use crate::ai::config::ElevenLabs;
use crate::ai::error::ProviderError;
use crate::ai::message::{AttachmentSource, Usage};
use crate::ai::provider::{AudioProvider, TranscriptionProvider};
use crate::ai::transcription::{
    TranscriptionProviderResponse, TranscriptionRequest, TranscriptionSegment, TranscriptionUsage,
};
use crate::http::client;
use crate::{Error, Result};

const DEFAULT_MALE_VOICE_ID: &str = "onwK4e9ZLuTAKqWW03F9";
const DEFAULT_FEMALE_VOICE_ID: &str = "XrExE9yKIg1WjnnlVkGX";

const AUDIO_QUERY_OPTIONS: &[&str] = &["output_format", "enable_logging", "optimize_streaming_latency"];
const TRANSCRIPTION_QUERY_OPTIONS: &[&str] = &["enable_logging"];

pub(crate) struct ElevenLabsProvider {
    name: String,
    config: ElevenLabs,
}

impl ElevenLabsProvider {
    pub(crate) fn new(name: &str, config: ElevenLabs) -> Self {
        Self {
            name: name.to_owned(),
            config,
        }
    }

    fn api_key(&self) -> Result<&str> {
        self.config.api_key.as_deref().filter(|k| !k.is_empty()).ok_or_else(|| {
            Error::msg(format!(
                "AI provider `{}` has no `ELEVENLABS_API_KEY` configured",
                self.name
            ))
        })
    }

    fn base_url(&self) -> &str {
        self.config.base_url.trim_end_matches('/')
    }

    async fn synthesize(&self, request: &AudioRequest) -> Result<AudioProviderResponse> {
        let api_key = self.api_key()?;
        let voice_id = match &request.voice {
            Voice::Male => DEFAULT_MALE_VOICE_ID,
            Voice::Female => DEFAULT_FEMALE_VOICE_ID,
            Voice::Custom(voice) => voice.as_str(),
        };

        let (query, mut body) = split_query_options(&request.provider_options, AUDIO_QUERY_OPTIONS);
        body.insert("model_id".into(), json!(request.model));
        body.insert("text".into(), json!(request.text));

        let endpoint = format!("{}/text-to-speech/{voice_id}", self.base_url());
        let mut req = client::post(endpoint)
            .header("xi-api-key", api_key)
            .json(Value::Object(body))
            .time_limit(request.timeout);
        if !query.is_empty() {
            req = req.query(&query);
        }
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        for (name, value) in &request.headers {
            req = req.header(name, value);
        }

        let response = req.await?;
        if !response.successful() {
            return Err(map_http_error(&self.name, self.config.api_key.as_deref(), &response));
        }

        let mime_type = response
            .header("content-type")
            .filter(|ct| !ct.is_empty())
            .unwrap_or("audio/mpeg")
            .to_owned();

        Ok(AudioProviderResponse {
            bytes: response.bytes().to_vec(),
            mime_type,
            usage: Usage::default(),
            model: request.model.clone(),
        })
    }

    async fn transcribe_audio(&self, request: &TranscriptionRequest) -> Result<TranscriptionProviderResponse> {
        let api_key = self.api_key()?;
        let (query, extra) = split_query_options(&request.provider_options, TRANSCRIPTION_QUERY_OPTIONS);

        let mut fields: Vec<(String, String)> = Vec::new();
        fields.push(("model_id".to_owned(), request.model.clone()));
        if let Some(language) = &request.language {
            fields.push(("language_code".to_owned(), language.clone()));
        }
        fields.push((
            "diarize".to_owned(),
            if request.diarize { "true" } else { "false" }.to_owned(),
        ));
        for (key, value) in &extra {
            push_form_value(&mut fields, key, value);
        }

        let endpoint = format!("{}/speech-to-text", self.base_url());
        let mut req = client::post(endpoint)
            .header("xi-api-key", api_key)
            .time_limit(request.timeout);
        if !query.is_empty() {
            req = req.query(&query);
        }

        match &request.audio.source {
            AttachmentSource::Url { url } => {
                fields.push(("source_url".to_owned(), url.clone()));
            }
            _ => {
                req = req.attach("file", request.audio.multipart_part("file")?);
            }
        }

        req = req.form(&fields);
        for (name, value) in &self.config.headers {
            req = req.header(name, value);
        }
        for (name, value) in &request.headers {
            req = req.header(name, value);
        }

        let response = req.await?;
        if !response.successful() {
            return Err(map_http_error(&self.name, self.config.api_key.as_deref(), &response));
        }

        let payload: Value = response.json().map_err(|error| {
            Error::from(ProviderError::new(
                &self.name,
                Some(response.status().as_u16()),
                format!("invalid ElevenLabs transcription JSON: {error}"),
                false,
            ))
        })?;

        let text = payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        let segments = if request.diarize {
            payload
                .get("words")
                .and_then(Value::as_array)
                .map(|words| {
                    words
                        .iter()
                        .filter(|word| word.get("type").and_then(Value::as_str) == Some("word"))
                        .map(|word| TranscriptionSegment {
                            text: word.get("text").and_then(Value::as_str).unwrap_or_default().to_owned(),
                            speaker: word
                                .get("speaker_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            start_seconds: word.get("start").and_then(Value::as_f64).unwrap_or(0.0),
                            end_seconds: word.get("end").and_then(Value::as_f64).unwrap_or(0.0),
                        })
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        let audio_seconds = payload.get("audio_duration_secs").and_then(Value::as_f64);

        Ok(TranscriptionProviderResponse {
            text,
            segments,
            usage: TranscriptionUsage {
                tokens: Usage::default(),
                audio_seconds,
            },
            model: request.model.clone(),
        })
    }
}

impl AudioProvider for ElevenLabsProvider {
    fn generate_audio<'a>(&'a self, request: &'a AudioRequest) -> BoxFuture<'a, Result<AudioProviderResponse>> {
        Box::pin(self.synthesize(request))
    }
}

impl TranscriptionProvider for ElevenLabsProvider {
    fn transcribe<'a>(
        &'a self,
        request: &'a TranscriptionRequest,
    ) -> BoxFuture<'a, Result<TranscriptionProviderResponse>> {
        Box::pin(self.transcribe_audio(request))
    }
}

fn split_query_options(
    options: &Map<String, Value>,
    query_keys: &[&str],
) -> (Vec<(String, String)>, Map<String, Value>) {
    let mut query = Vec::new();
    let mut body = Map::new();
    for (key, value) in options {
        if query_keys.contains(&key.as_str()) {
            let text = match value {
                Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            query.push((key.clone(), text));
        } else {
            body.insert(key.clone(), value.clone());
        }
    }
    (query, body)
}

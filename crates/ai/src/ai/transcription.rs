//! Audio transcription (speech-to-text): file, storage, upload, and URL inputs, language hints,
//! speaker diarization, failover, and events.

use std::collections::BTreeMap;
use std::fmt;
use std::future::IntoFuture;
use std::ops::Deref;
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::Instrument as _;

use super::events;
use super::message::{Attachment, Usage};
use super::provider::{IntoProvider, ProviderTarget, Registry};
use super::step::ProviderOptions;
use super::transcription_fake::RecordedTranscription;
use crate::clock::exact_duration;
use crate::{Error, Result};

/// Default HTTP timeout applied to transcription requests when `.timeout(..)` is omitted.
const DEFAULT_TRANSCRIPTION_TIMEOUT: Duration = Duration::from_secs(30);

/// One timed speaker segment returned by a diarized transcription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionSegment {
    /// Spoken text for this segment.
    pub text: String,
    /// Speaker label reported by the provider (may be empty if only timestamps were returned).
    pub speaker: String,
    /// Segment start time in seconds.
    pub start_seconds: f64,
    /// Segment end time in seconds.
    pub end_seconds: f64,
}

impl TranscriptionSegment {
    /// Construct a transcription segment.
    #[must_use]
    pub fn new(text: impl Into<String>, speaker: impl Into<String>, start_seconds: f64, end_seconds: f64) -> Self {
        Self {
            text: text.into(),
            speaker: speaker.into(),
            start_seconds,
            end_seconds,
        }
    }
}

/// Usage reported for audio transcription, combining optional token counts with audio duration.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionUsage {
    /// Token usage reported by the provider.
    #[serde(flatten)]
    pub tokens: Usage,
    /// Duration of the transcribed audio in seconds, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_seconds: Option<f64>,
}

impl Deref for TranscriptionUsage {
    type Target = Usage;

    fn deref(&self) -> &Self::Target {
        &self.tokens
    }
}

/// Response returned by awaiting [`transcribe`].
///
/// Derefs to `&str` and implements [`Display`](fmt::Display) for the full transcript text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptionResponse {
    /// Full transcribed text.
    pub text: String,
    /// Speaker-labeled or timed segments (populated when diarization is requested).
    pub segments: Vec<TranscriptionSegment>,
    /// Token and duration usage reported by the provider.
    pub usage: TranscriptionUsage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the transcript.
    pub model: String,
}

impl Deref for TranscriptionResponse {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl AsRef<str> for TranscriptionResponse {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for TranscriptionResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

/// Internal request passed to a built-in [`TranscriptionProvider`](super::provider::TranscriptionProvider).
#[derive(Debug, Clone)]
pub(crate) struct TranscriptionRequest {
    pub(crate) model: String,
    pub(crate) audio: Attachment,
    pub(crate) language: Option<String>,
    pub(crate) diarize: bool,
    pub(crate) timeout: Duration,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) provider_options: Map<String, Value>,
}

/// Internal response returned by a built-in [`TranscriptionProvider`](super::provider::TranscriptionProvider).
#[derive(Debug, Clone)]
pub(crate) struct TranscriptionProviderResponse {
    pub(crate) text: String,
    pub(crate) segments: Vec<TranscriptionSegment>,
    pub(crate) usage: TranscriptionUsage,
    pub(crate) model: String,
}

/// Start an audio transcription request from an [`Attachment`] or [`UploadedFile`](crate::http::UploadedFile).
///
/// ```no_run
/// use laravel::ai::{self, Attachment};
///
/// # async fn example() -> laravel::Result<()> {
/// let transcript = ai::transcribe(Attachment::from_storage("recordings/meeting.mp3"))
///     .language("en")
///     .diarize()
///     .await?;
/// println!("{transcript}");
/// # Ok(()) }
/// ```
#[must_use = "transcription requests are lazy; await to execute"]
pub fn transcribe(audio: impl Into<Attachment>) -> PendingTranscription {
    PendingTranscription {
        audio: audio.into(),
        language: None,
        diarize: false,
        provider: None,
        model: None,
        timeout: None,
        headers: BTreeMap::new(),
        provider_options: ProviderOptions::default(),
    }
}

/// Fluent builder for an audio transcription request. Await to run it.
#[must_use = "transcription requests are lazy; await to execute"]
pub struct PendingTranscription {
    audio: Attachment,
    language: Option<String>,
    diarize: bool,
    provider: Option<ProviderTarget>,
    model: Option<String>,
    timeout: Option<Duration>,
    headers: BTreeMap<String, String>,
    provider_options: ProviderOptions,
}

impl fmt::Debug for PendingTranscription {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingTranscription")
            .field("media_type", &self.audio.media_type)
            .field("language", &self.language)
            .field("diarize", &self.diarize)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl PendingTranscription {
    /// Hint the ISO-639-1 language code of the spoken audio (such as `"en"` or `"es"`).
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Request speaker diarization and timestamped segments in addition to the full transcript.
    pub fn diarize(mut self) -> Self {
        self.diarize = true;
        self
    }

    /// Choose a provider by name, runtime BYOK config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.provider = Some(provider.into_provider());
        self
    }

    /// Override the transcription model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set an HTTP timeout for the transcription request (defaults to 30 seconds).
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.timeout = Some(exact_duration(timeout));
        self
    }

    /// Add an extra HTTP header sent with the provider request.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Add multiple extra HTTP headers sent with the provider request.
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.headers.insert(name.into(), value.into());
        }
        self
    }

    /// Merge provider-specific request options for this call.
    pub fn provider_options(mut self, options: ProviderOptions) -> Self {
        self.provider_options.merge(options);
        self
    }

    /// Set a single provider-specific request option key under `provider`.
    pub fn provider_option(mut self, provider: impl Into<String>, key: impl Into<String>, value: Value) -> Self {
        self.provider_options = self.provider_options.set(provider, key, value);
        self
    }
}

impl IntoFuture for PendingTranscription {
    type Output = Result<TranscriptionResponse>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(execute_transcription(self))
    }
}

async fn execute_transcription(mut pending: PendingTranscription) -> Result<TranscriptionResponse> {
    let registry = Registry::expect("laravel::ai::transcribe");
    let targets = registry.resolve_transcription_targets(pending.provider.as_ref(), pending.model.as_deref())?;

    pending.audio.resolve().await?;

    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let primary = &targets[0];
    let timeout = pending.timeout.unwrap_or(DEFAULT_TRANSCRIPTION_TIMEOUT);

    events::dispatch(events::GeneratingTranscription {
        invocation_id: invocation_id.clone(),
        provider: primary.provider_name.clone(),
        model: primary.model.clone(),
    })
    .await;

    let span = tracing::info_span!(
        "ai.transcribe",
        "gen_ai.operation.name" = "transcription",
        "gen_ai.system" = %primary.provider_name,
        "gen_ai.request.model" = %primary.model,
    );

    let result = async {
        if let Some(recording) = registry.transcription_fakes().active() {
            let recorded = RecordedTranscription {
                audio: pending.audio,
                language: pending.language,
                diarized: pending.diarize,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
                headers: pending.headers,
            };
            let (text, segments, usage) = recording.respond(&recorded)?;
            return Ok(TranscriptionResponse {
                text,
                segments,
                usage,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
            });
        }

        let mut last_error: Option<Error> = None;

        for (index, target) in targets.iter().enumerate() {
            let provider_options = pending
                .provider_options
                .for_provider(&target.provider_name)
                .or_else(|| pending.provider_options.for_provider(&target.options_key))
                .cloned()
                .unwrap_or_default();

            let request = TranscriptionRequest {
                model: target.model.clone(),
                audio: pending.audio.clone(),
                language: pending.language.clone(),
                diarize: pending.diarize,
                timeout,
                headers: pending.headers.clone(),
                provider_options,
            };

            match target.provider.transcribe(&request).await {
                Ok(response) => {
                    return Ok(TranscriptionResponse {
                        text: response.text,
                        segments: response.segments,
                        usage: response.usage,
                        provider: target.provider_name.clone(),
                        model: response.model,
                    });
                }
                Err(error) => {
                    let has_next = index + 1 < targets.len();
                    if has_next && super::error::is_failoverable(&error) {
                        last_error = Some(error);
                        continue;
                    }
                    return Err(error);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| Error::msg("no transcription provider available")))
    }
    .instrument(span)
    .await;

    match result {
        Ok(response) => {
            events::dispatch(events::TranscriptionGenerated {
                invocation_id,
                provider: response.provider.clone(),
                model: response.model.clone(),
                audio_seconds: response.usage.audio_seconds,
                usage: response.usage.tokens.clone(),
            })
            .await;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::TranscriptionFailed {
                invocation_id,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
                error: error.to_string(),
            })
            .await;
            Err(error)
        }
    }
}

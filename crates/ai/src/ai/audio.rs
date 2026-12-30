//! Audio generation (text-to-speech): voice selection, coaching instructions, storage helpers,
//! failover, and events.

use std::collections::BTreeMap;
use std::fmt;
use std::future::IntoFuture;
use std::time::Duration;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::Instrument as _;

use super::audio_fake::RecordedAudio;
use super::events;
use super::media::{PendingMediaStore, base64_bytes, data_url};
use super::message::Usage;
use super::provider::{IntoProvider, ProviderTarget, Registry};
use super::step::ProviderOptions;
use crate::clock::exact_duration;
use crate::{Error, Result};

/// Default HTTP timeout applied to audio generation requests when `.timeout(..)` is omitted.
const DEFAULT_AUDIO_TIMEOUT: Duration = Duration::from_secs(30);

/// Voice selection for speech synthesis.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Voice {
    /// Provider's default female voice (`alloy` on OpenAI, `Kore` on Gemini, default female ID on ElevenLabs).
    #[default]
    Female,
    /// Provider's default male voice (`ash` on OpenAI, `Puck` on Gemini, default male ID on ElevenLabs).
    Male,
    /// Explicit provider voice name or ID, such as `"nova"`, `"Kore"`, or an ElevenLabs voice ID.
    Custom(String),
}

impl From<&str> for Voice {
    fn from(voice: &str) -> Self {
        Self::Custom(voice.to_owned())
    }
}

impl From<String> for Voice {
    fn from(voice: String) -> Self {
        Self::Custom(voice)
    }
}

/// Response returned by awaiting [`audio`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioResponse {
    /// Raw decoded audio bytes (such as MP3 or WAV).
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    /// Audio MIME type, such as `audio/mpeg` or `audio/wav`.
    pub mime_type: String,
    /// Token usage reported by the provider.
    pub usage: Usage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the audio.
    pub model: String,
}

impl AudioResponse {
    /// Raw audio bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Audio MIME type.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    /// Standard base64 representation of the audio bytes.
    #[must_use]
    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.bytes)
    }

    /// `data:<mime>;base64,<payload>` URL for embedding audio.
    #[must_use]
    pub fn to_data_url(&self) -> String {
        data_url(&self.bytes, &self.mime_type)
    }

    /// Store this audio in `directory` on the default disk under a random filename. Chain
    /// `.disk("public")` before awaiting to write to a named disk.
    #[track_caller]
    pub fn store(&self, directory: impl Into<String>) -> PendingMediaStore<'_> {
        PendingMediaStore::new(
            &self.bytes,
            &self.mime_type,
            directory,
            None,
            std::panic::Location::caller(),
        )
    }

    /// Store this audio as `directory/name` on the default disk. Chain `.disk("public")` before
    /// awaiting to write to a named disk.
    #[track_caller]
    pub fn store_as(&self, directory: impl Into<String>, name: impl Into<String>) -> PendingMediaStore<'_> {
        PendingMediaStore::new(
            &self.bytes,
            &self.mime_type,
            directory,
            Some(name.into()),
            std::panic::Location::caller(),
        )
    }
}

impl AsRef<[u8]> for AudioResponse {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Internal request passed to a built-in [`AudioProvider`](super::provider::AudioProvider).
#[derive(Debug, Clone)]
pub(crate) struct AudioRequest {
    pub(crate) model: String,
    pub(crate) text: String,
    pub(crate) voice: Voice,
    pub(crate) instructions: Option<String>,
    pub(crate) timeout: Duration,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) provider_options: Map<String, Value>,
}

/// Internal response returned by a built-in [`AudioProvider`](super::provider::AudioProvider).
#[derive(Debug, Clone)]
pub(crate) struct AudioProviderResponse {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mime_type: String,
    pub(crate) usage: Usage,
    pub(crate) model: String,
}

/// Start a text-to-speech audio generation request.
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let clip = ai::audio("I love coding with Laravel.")
///     .female()
///     .instructions("Speak warmly and clearly.")
///     .await?;
/// let path = clip.store("narration").disk("public").await?;
/// # Ok(()) }
/// ```
#[must_use = "audio requests are lazy; await to execute"]
pub fn audio(text: impl Into<String>) -> PendingAudio {
    PendingAudio {
        text: text.into(),
        voice: Voice::Female,
        instructions: None,
        provider: None,
        model: None,
        timeout: None,
        headers: BTreeMap::new(),
        provider_options: ProviderOptions::default(),
    }
}

/// Fluent builder for a text-to-speech audio generation request. Await to run it.
#[must_use = "audio requests are lazy; await to execute"]
pub struct PendingAudio {
    text: String,
    voice: Voice,
    instructions: Option<String>,
    provider: Option<ProviderTarget>,
    model: Option<String>,
    timeout: Option<Duration>,
    headers: BTreeMap<String, String>,
    provider_options: ProviderOptions,
}

impl fmt::Debug for PendingAudio {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingAudio")
            .field("voice", &self.voice)
            .field("has_instructions", &self.instructions.is_some())
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl PendingAudio {
    /// Use the provider's default female voice (also the default).
    pub fn female(mut self) -> Self {
        self.voice = Voice::Female;
        self
    }

    /// Use the provider's default male voice.
    pub fn male(mut self) -> Self {
        self.voice = Voice::Male;
        self
    }

    /// Use a specific voice name, provider voice ID, or [`Voice`] variant.
    pub fn voice(mut self, voice: impl Into<Voice>) -> Self {
        self.voice = voice.into();
        self
    }

    /// Coach the voice model on tone, pacing, or style (such as `"Said like a pirate"`).
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
        self
    }

    /// Choose a provider by name, runtime BYOK config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.provider = Some(provider.into_provider());
        self
    }

    /// Override the audio model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set an HTTP timeout for the audio request (defaults to 30 seconds).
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

impl IntoFuture for PendingAudio {
    type Output = Result<AudioResponse>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(execute_audio(self))
    }
}

async fn execute_audio(pending: PendingAudio) -> Result<AudioResponse> {
    if pending.text.trim().is_empty() {
        return Err(Error::msg("text content is required to generate audio"));
    }

    let registry = Registry::expect("laravel::ai::audio");
    let targets = registry.resolve_audio_targets(pending.provider.as_ref(), pending.model.as_deref())?;

    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let primary = &targets[0];
    let timeout = pending.timeout.unwrap_or(DEFAULT_AUDIO_TIMEOUT);

    events::dispatch(events::GeneratingAudio {
        invocation_id: invocation_id.clone(),
        provider: primary.provider_name.clone(),
        model: primary.model.clone(),
    })
    .await;

    let span = tracing::info_span!(
        "ai.audio",
        "gen_ai.operation.name" = "audio",
        "gen_ai.system" = %primary.provider_name,
        "gen_ai.request.model" = %primary.model,
    );

    let result = async {
        if let Some(recording) = registry.audio_fakes().active() {
            let recorded = RecordedAudio {
                text: pending.text,
                voice: pending.voice,
                instructions: pending.instructions,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
                headers: pending.headers,
            };
            let (bytes, mime_type, usage) = recording.respond(&recorded)?;
            return Ok(AudioResponse {
                bytes,
                mime_type,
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

            let request = AudioRequest {
                model: target.model.clone(),
                text: pending.text.clone(),
                voice: pending.voice.clone(),
                instructions: pending.instructions.clone(),
                timeout,
                headers: pending.headers.clone(),
                provider_options,
            };

            match target.provider.generate_audio(&request).await {
                Ok(response) => {
                    return Ok(AudioResponse {
                        bytes: response.bytes,
                        mime_type: response.mime_type,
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

        Err(last_error.unwrap_or_else(|| Error::msg("no audio provider available")))
    }
    .instrument(span)
    .await;

    match result {
        Ok(response) => {
            events::dispatch(events::AudioGenerated {
                invocation_id,
                provider: response.provider.clone(),
                model: response.model.clone(),
                mime_type: response.mime_type.clone(),
                usage: response.usage.clone(),
            })
            .await;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::AudioFailed {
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

//! The `ai` configuration section, which defines named AI providers, default models, and failover lists.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use jiff::ZonedDateTimeArithmetic;

use crate::clock::exact_duration;
use crate::config::{__Builtin, Config, DriverSettings, Env};
use crate::time::ExactDuration;

/// Model selection for an agent or prompt: a concrete model ID, or a provider tier.
///
/// ```
/// use laravel::ai::Model;
///
/// let explicit: Model = "claude-sonnet-5-5".into();
/// let cheapest = Model::Cheapest;
/// let balanced = Model::Balanced;
/// let smartest = Model::Smartest;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Model {
    /// A provider-specific model ID, such as `claude-sonnet-5-5` or `gpt-6.2-sol`.
    Named(String),
    /// The provider's configured cheapest text model.
    Cheapest,
    /// The provider's configured balanced (default) text model.
    Balanced,
    /// The provider's configured smartest text model.
    Smartest,
}

impl From<&str> for Model {
    fn from(value: &str) -> Self {
        Self::Named(value.to_owned())
    }
}

impl From<String> for Model {
    fn from(value: String) -> Self {
        Self::Named(value)
    }
}

/// A kind of AI task, passed to [`Ai::supports`] to ask whether a provider can do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Modality {
    /// Text generation, including agents.
    Text,
    /// Image generation.
    Image,
    /// Audio (speech) generation.
    Audio,
    /// Audio transcription.
    Transcription,
    /// Embeddings.
    Embeddings,
    /// Classification.
    Classification,
}

/// Caching settings for embedding generation.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `enabled` | `AI_EMBEDDINGS_CACHE` | `false` |
/// | `store` | `AI_EMBEDDINGS_CACHE_STORE` | `None` (default cache store) |
/// | `ttl` | — | `30 days` |
/// | `individually` | `AI_EMBEDDINGS_CACHE_INDIVIDUALLY` | `true` |
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingsCache {
    /// Whether embeddings are cached by default for every call.
    pub enabled: bool,
    /// Optional cache store name (`None` uses the application's default cache store).
    pub store: Option<String>,
    /// How long cached embeddings live. Defaults to 30 days.
    pub ttl: ExactDuration,
    /// Cache each input under its own key (`true`) rather than caching the whole batch as one key.
    pub individually: bool,
}

impl Default for EmbeddingsCache {
    fn default() -> Self {
        Self {
            enabled: false,
            store: None,
            ttl: Duration::from_secs(30 * 24 * 60 * 60).into(),
            individually: true,
        }
    }
}

impl EmbeddingsCache {
    /// Read embedding cache settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            enabled: env.get::<bool>("AI_EMBEDDINGS_CACHE").unwrap_or(defaults.enabled),
            store: env.get::<String>("AI_EMBEDDINGS_CACHE_STORE").filter(|s| !s.is_empty()),
            ttl: defaults.ttl,
            individually: env
                .get::<bool>("AI_EMBEDDINGS_CACHE_INDIVIDUALLY")
                .unwrap_or(defaults.individually),
        }
    }

    /// Enable or disable global embedding caching.
    #[must_use]
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Set the cache store used for embeddings.
    #[must_use]
    pub fn store(mut self, store: impl Into<String>) -> Self {
        self.store = Some(store.into());
        self
    }

    /// Set how long cached embeddings live, such as `7.days()`.
    #[must_use]
    pub fn ttl(mut self, ttl: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.ttl = exact_duration(ttl).into();
        self
    }

    /// Cache each input individually (`true`) or as one key per batch (`false`).
    #[must_use]
    pub fn individually(mut self, individually: bool) -> Self {
        self.individually = individually;
        self
    }
}

/// Configured AI providers and the default provider used when an agent or prompt names none.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | `default` | `AI_PROVIDER` | `"laravel-cloud"` |
/// | `default_embeddings` | `AI_EMBEDDINGS_PROVIDER` | `"laravel-cloud"` |
/// | `default_classification` | `AI_CLASSIFICATION_PROVIDER` | `"laravel-cloud"` |
/// | `embeddings_cache` | `AI_EMBEDDINGS_CACHE`, `AI_EMBEDDINGS_CACHE_STORE`, `AI_EMBEDDINGS_CACHE_INDIVIDUALLY` | disabled, 30 days, individual |
/// | `providers` | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY`, `TYPESAFE_API_KEY`, `OLLAMA_URL` | `anthropic`, `openai`, `gemini`, `laravel-cloud`, `typesafe`, `ollama` |
///
/// Read it as `laravel::config().section::<Ai>()`. To add providers or failover lists in code,
/// write a config file:
///
/// ```
/// use laravel::config::ai::{Ai, Anthropic, OpenAi, ProviderConfig};
/// use laravel::config::{self, Env};
///
/// #[config::section]
/// fn ai(env: &Env) -> Ai {
///     let mut ai = Ai::from_env(env);
///
///     ai.add_provider("anthropic", Anthropic::from_env(env));
///     ai.add_provider("openai", OpenAi::from_env(env));
///     ai.add_provider("failover", ProviderConfig::failover(["anthropic", "openai"]));
///
///     ai
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ai {
    /// The name of the default text provider, read from `AI_PROVIDER`.
    pub default: String,
    /// The name of the default embeddings provider, read from `AI_EMBEDDINGS_PROVIDER`.
    pub default_embeddings: String,
    /// The name of the default classification provider, read from `AI_CLASSIFICATION_PROVIDER`.
    pub default_classification: String,
    /// The name of the default image generation provider, read from `AI_IMAGES_PROVIDER`.
    pub default_images: String,
    /// The name of the default audio generation provider, read from `AI_AUDIO_PROVIDER`.
    pub default_audio: String,
    /// The name of the default transcription provider, read from `AI_TRANSCRIPTION_PROVIDER`.
    pub default_transcription: String,
    /// Global caching settings for embeddings.
    pub embeddings_cache: EmbeddingsCache,
    /// Named providers, keyed by the name passed to `.provider(..)`.
    pub providers: BTreeMap<String, ProviderConfig>,
}

impl Default for Ai {
    fn default() -> Self {
        let mut providers = BTreeMap::new();
        providers.insert("anthropic".to_owned(), ProviderConfig::Anthropic(Anthropic::default()));
        providers.insert("openai".to_owned(), ProviderConfig::OpenAi(OpenAi::default()));
        providers.insert("gemini".to_owned(), ProviderConfig::Gemini(Gemini::default()));
        providers.insert(
            "laravel-cloud".to_owned(),
            ProviderConfig::LaravelCloud(LaravelCloud::default()),
        );
        providers.insert("typesafe".to_owned(), ProviderConfig::TypeSafe(TypeSafe::default()));
        providers.insert("eleven".to_owned(), ProviderConfig::ElevenLabs(ElevenLabs::default()));
        providers.insert("xai".to_owned(), ProviderConfig::Xai(Xai::default()));
        providers.insert(
            "ollama".to_owned(),
            ProviderConfig::OpenAiCompatible(OpenAiCompatible::ollama()),
        );

        Self {
            default: "laravel-cloud".to_owned(),
            default_embeddings: "laravel-cloud".to_owned(),
            default_classification: "laravel-cloud".to_owned(),
            default_images: "gemini".to_owned(),
            default_audio: "openai".to_owned(),
            default_transcription: "openai".to_owned(),
            embeddings_cache: EmbeddingsCache::default(),
            providers,
        }
    }
}

impl Ai {
    /// Read default provider settings, embedding cache settings, and each built-in provider's
    /// environment variables.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let default = env
            .get::<String>("AI_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "laravel-cloud".to_owned());
        let default_embeddings = env
            .get::<String>("AI_EMBEDDINGS_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "laravel-cloud".to_owned());
        let default_classification = env
            .get::<String>("AI_CLASSIFICATION_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "laravel-cloud".to_owned());
        let default_images = env
            .get::<String>("AI_IMAGES_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "gemini".to_owned());
        let default_audio = env
            .get::<String>("AI_AUDIO_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "openai".to_owned());
        let default_transcription = env
            .get::<String>("AI_TRANSCRIPTION_PROVIDER")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "openai".to_owned());
        let embeddings_cache = EmbeddingsCache::from_env(env);

        let mut providers = BTreeMap::new();
        providers.insert(
            "anthropic".to_owned(),
            ProviderConfig::Anthropic(Anthropic::from_env(env)),
        );
        providers.insert("openai".to_owned(), ProviderConfig::OpenAi(OpenAi::from_env(env)));
        providers.insert("gemini".to_owned(), ProviderConfig::Gemini(Gemini::from_env(env)));
        providers.insert(
            "laravel-cloud".to_owned(),
            ProviderConfig::LaravelCloud(LaravelCloud::from_env(env)),
        );
        providers.insert("typesafe".to_owned(), ProviderConfig::TypeSafe(TypeSafe::from_env(env)));
        providers.insert(
            "eleven".to_owned(),
            ProviderConfig::ElevenLabs(ElevenLabs::from_env(env)),
        );
        providers.insert("xai".to_owned(), ProviderConfig::Xai(Xai::from_env(env)));
        providers.insert(
            "ollama".to_owned(),
            ProviderConfig::OpenAiCompatible(OpenAiCompatible::ollama_from_env(env)),
        );

        Self {
            default,
            default_embeddings,
            default_classification,
            default_images,
            default_audio,
            default_transcription,
            embeddings_cache,
            providers,
        }
    }

    /// Add or replace a named provider.
    pub fn add_provider(&mut self, name: impl Into<String>, config: impl Into<ProviderConfig>) -> &mut Self {
        self.providers.insert(name.into(), config.into());
        self
    }

    /// Look up a provider by name.
    #[must_use]
    pub fn provider(&self, name: &str) -> Option<&ProviderConfig> {
        self.providers.get(name)
    }
}

impl __Builtin for Ai {
    fn __assign(self, config: &mut Config) {
        config.set(self);
    }
}

/// Settings for one named AI provider.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderConfig {
    /// Anthropic's Messages API.
    Anthropic(Anthropic),
    /// OpenAI's Responses API.
    OpenAi(OpenAi),
    /// Google Gemini's Interactions API.
    Gemini(Gemini),
    /// Laravel Cloud Model Gate (routes Claude models via Anthropic Messages and other models via Open Responses).
    LaravelCloud(LaravelCloud),
    /// TypeSafe Jev classification and decision API.
    TypeSafe(TypeSafe),
    /// ElevenLabs speech synthesis and transcription API.
    ElevenLabs(ElevenLabs),
    /// xAI Grok text and image generation API.
    Xai(Xai),
    /// Any OpenAI Chat Completions compatible endpoint (Ollama, Groq, DeepSeek, Mistral, OpenRouter, vLLM).
    OpenAiCompatible(OpenAiCompatible),
    /// Tries the named providers in order when a call fails over (rate limit, overload, exhausted credits, connection error).
    Failover(Failover),
    /// A custom provider registered by driver name with `app.ai().extend(..)`.
    Custom(CustomProvider),
}

impl ProviderConfig {
    /// Google Gemini settings with default base URL and model tiers.
    #[must_use]
    pub fn gemini() -> Gemini {
        Gemini::default()
    }

    /// Laravel Cloud Model Gate settings with default URL and model tiers.
    #[must_use]
    pub fn laravel_cloud() -> LaravelCloud {
        LaravelCloud::default()
    }

    /// TypeSafe Jev classification settings with default base URL and model.
    #[must_use]
    pub fn typesafe() -> TypeSafe {
        TypeSafe::default()
    }

    /// ElevenLabs speech synthesis and transcription settings.
    #[must_use]
    pub fn eleven_labs() -> ElevenLabs {
        ElevenLabs::default()
    }

    /// xAI Grok text and image settings.
    #[must_use]
    pub fn xai() -> Xai {
        Xai::default()
    }

    /// An OpenAI-compatible Chat Completions endpoint at `base_url`.
    #[must_use]
    pub fn openai_compatible(base_url: impl Into<String>) -> OpenAiCompatible {
        OpenAiCompatible::new(base_url)
    }

    /// A failover provider that tries `providers` in order.
    #[must_use]
    pub fn failover<I, S>(providers: I) -> Failover
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Failover {
            providers: providers.into_iter().map(Into::into).collect(),
        }
    }

    /// A custom provider whose driver is registered under `driver`.
    #[must_use]
    pub fn custom(driver: impl Into<String>) -> CustomProvider {
        CustomProvider::new(driver)
    }

    /// The driver's name, such as `anthropic`, `openai`, `gemini`, `eleven`, `xai`, or `laravel-cloud`.
    #[must_use]
    pub fn driver(&self) -> &str {
        match self {
            Self::Anthropic(_) => "anthropic",
            Self::OpenAi(_) => "openai",
            Self::Gemini(_) => "gemini",
            Self::LaravelCloud(_) => "laravel-cloud",
            Self::TypeSafe(_) => "typesafe",
            Self::ElevenLabs(_) => "eleven",
            Self::Xai(_) => "xai",
            Self::OpenAiCompatible(_) => "openai_compatible",
            Self::Failover(_) => "failover",
            Self::Custom(custom) => &custom.driver,
        }
    }

    /// Resolve a [`Model`] (or `None` for the provider's default) into a model ID string.
    #[must_use]
    pub fn resolve_model(&self, model: Option<&Model>) -> Option<String> {
        match model {
            Some(Model::Named(name)) => Some(name.clone()),
            Some(Model::Cheapest) => self.cheapest_model().map(str::to_owned),
            Some(Model::Balanced) | None => self.balanced_model().map(str::to_owned),
            Some(Model::Smartest) => self.smartest_model().map(str::to_owned),
        }
    }

    /// The provider's default (balanced) text model, if it has one.
    #[must_use]
    pub fn default_model(&self) -> Option<&str> {
        match self {
            Self::Anthropic(c) => Some(&c.default_model),
            Self::OpenAi(c) => Some(&c.default_model),
            Self::Gemini(c) => Some(&c.default_model),
            Self::LaravelCloud(c) => Some(&c.default_model),
            Self::Xai(c) => Some(&c.default_model),
            Self::OpenAiCompatible(c) => Some(&c.default_model),
            Self::Custom(c) => c.default_model.as_deref(),
            Self::TypeSafe(_) | Self::ElevenLabs(_) | Self::Failover(_) => None,
        }
    }

    /// The provider's balanced text model (matches [`Self::default_model`]).
    #[must_use]
    pub fn balanced_model(&self) -> Option<&str> {
        self.default_model()
    }

    /// The provider's cheapest text model, if it has one.
    #[must_use]
    pub fn cheapest_model(&self) -> Option<&str> {
        match self {
            Self::Anthropic(c) => Some(&c.cheapest_model),
            Self::OpenAi(c) => Some(&c.cheapest_model),
            Self::Gemini(c) => Some(&c.cheapest_model),
            Self::LaravelCloud(c) => Some(&c.cheapest_model),
            Self::Xai(c) => Some(&c.cheapest_model),
            Self::OpenAiCompatible(c) => Some(c.cheapest_model.as_deref().unwrap_or(&c.default_model)),
            Self::Custom(c) => c.cheapest_model.as_deref().or(c.default_model.as_deref()),
            Self::TypeSafe(_) | Self::ElevenLabs(_) | Self::Failover(_) => None,
        }
    }

    /// The provider's smartest text model, if it has one.
    #[must_use]
    pub fn smartest_model(&self) -> Option<&str> {
        match self {
            Self::Anthropic(c) => Some(&c.smartest_model),
            Self::OpenAi(c) => Some(&c.smartest_model),
            Self::Gemini(c) => Some(&c.smartest_model),
            Self::LaravelCloud(c) => Some(&c.smartest_model),
            Self::Xai(c) => Some(&c.smartest_model),
            Self::OpenAiCompatible(c) => Some(c.smartest_model.as_deref().unwrap_or(&c.default_model)),
            Self::Custom(c) => c.smartest_model.as_deref().or(c.default_model.as_deref()),
            Self::TypeSafe(_) | Self::ElevenLabs(_) | Self::Failover(_) => None,
        }
    }

    /// The provider's default embedding model, if it supports embeddings.
    #[must_use]
    pub fn embedding_model(&self) -> Option<&str> {
        match self {
            Self::OpenAi(c) => Some(&c.embedding_model),
            Self::Gemini(c) => Some(&c.embedding_model),
            Self::LaravelCloud(c) => Some(&c.embedding_model),
            Self::OpenAiCompatible(c) => c.embedding_model.as_deref(),
            Self::Anthropic(_)
            | Self::TypeSafe(_)
            | Self::ElevenLabs(_)
            | Self::Xai(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }

    /// The provider's configured default embedding dimensions, if any.
    #[must_use]
    pub fn embedding_dimensions(&self) -> Option<u32> {
        match self {
            Self::OpenAi(c) => c.embedding_dimensions,
            Self::Gemini(c) => c.embedding_dimensions,
            Self::LaravelCloud(c) => c.embedding_dimensions,
            Self::OpenAiCompatible(c) => c.embedding_dimensions,
            Self::Anthropic(_)
            | Self::TypeSafe(_)
            | Self::ElevenLabs(_)
            | Self::Xai(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }

    /// The provider's default classification model, if it supports classification.
    #[must_use]
    pub fn classification_model(&self) -> Option<&str> {
        match self {
            Self::LaravelCloud(c) => Some(&c.classification_model),
            Self::TypeSafe(c) => Some(&c.classification_model),
            Self::Gemini(c) => Some(&c.classification_model),
            Self::Anthropic(_)
            | Self::OpenAi(_)
            | Self::ElevenLabs(_)
            | Self::Xai(_)
            | Self::OpenAiCompatible(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }

    /// The provider's default image generation model, if it supports image generation.
    #[must_use]
    pub fn image_model(&self) -> Option<&str> {
        match self {
            Self::OpenAi(c) => Some(&c.image_model),
            Self::Gemini(c) => Some(&c.image_model),
            Self::Xai(c) => Some(&c.image_model),
            Self::OpenAiCompatible(c) => c.image_model.as_deref(),
            Self::Anthropic(_)
            | Self::LaravelCloud(_)
            | Self::TypeSafe(_)
            | Self::ElevenLabs(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }

    /// The provider's default audio (TTS) model, if it supports audio generation.
    #[must_use]
    pub fn audio_model(&self) -> Option<&str> {
        match self {
            Self::OpenAi(c) => Some(&c.audio_model),
            Self::Gemini(c) => Some(&c.audio_model),
            Self::ElevenLabs(c) => Some(&c.audio_model),
            Self::OpenAiCompatible(c) => c.audio_model.as_deref(),
            Self::Anthropic(_)
            | Self::LaravelCloud(_)
            | Self::TypeSafe(_)
            | Self::Xai(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }

    /// The provider's default transcription (STT) model, if it supports transcription.
    #[must_use]
    pub fn transcription_model(&self) -> Option<&str> {
        match self {
            Self::OpenAi(c) => Some(&c.transcription_model),
            Self::Gemini(c) => Some(&c.transcription_model),
            Self::ElevenLabs(c) => Some(&c.transcription_model),
            Self::OpenAiCompatible(c) => c.transcription_model.as_deref(),
            Self::Anthropic(_)
            | Self::LaravelCloud(_)
            | Self::TypeSafe(_)
            | Self::Xai(_)
            | Self::Failover(_)
            | Self::Custom(_) => None,
        }
    }
}

/// Settings for Anthropic's Messages API.
///
/// Reads `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL`, `ANTHROPIC_MODEL`, `ANTHROPIC_CHEAPEST_MODEL`,
/// `ANTHROPIC_SMARTEST_MODEL`, and `ANTHROPIC_VERSION`.
#[derive(Clone, PartialEq, Eq)]
pub struct Anthropic {
    /// API key sent in `x-api-key`.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://api.anthropic.com/v1`.
    pub base_url: String,
    /// `anthropic-version` header. Defaults to `2023-06-01`.
    pub version: String,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Model used for [`Model::Cheapest`].
    pub cheapest_model: String,
    /// Model used for [`Model::Smartest`].
    pub smartest_model: String,
}

impl Default for Anthropic {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://api.anthropic.com/v1".to_owned(),
            version: "2023-06-01".to_owned(),
            headers: BTreeMap::new(),
            default_model: "claude-sonnet-5-5".to_owned(),
            cheapest_model: "claude-haiku-5-5".to_owned(),
            smartest_model: "claude-fable-5-2".to_owned(),
        }
    }
}

impl Anthropic {
    /// Build Anthropic settings with `api_key` (useful for runtime / BYOK provider overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read Anthropic settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("ANTHROPIC_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("ANTHROPIC_BASE_URL")
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            version: env
                .get::<String>("ANTHROPIC_VERSION")
                .filter(|v| !v.is_empty())
                .unwrap_or(defaults.version),
            headers: BTreeMap::new(),
            default_model: env
                .get::<String>("ANTHROPIC_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.default_model),
            cheapest_model: env
                .get::<String>("ANTHROPIC_CHEAPEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.cheapest_model),
            smartest_model: env
                .get::<String>("ANTHROPIC_SMARTEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.smartest_model),
        }
    }

    /// Set the API key sent in `x-api-key`.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the `anthropic-version` header.
    #[must_use]
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }

    /// Add an extra HTTP header sent with every request, such as `anthropic-beta`.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = model.into();
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = model.into();
        self
    }
}

impl fmt::Debug for Anthropic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Anthropic")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("version", &self.version)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .finish()
    }
}

impl From<Anthropic> for ProviderConfig {
    fn from(config: Anthropic) -> Self {
        Self::Anthropic(config)
    }
}

/// Settings for OpenAI's Responses API.
///
/// Reads `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `OPENAI_ORGANIZATION`, `OPENAI_PROJECT`,
/// `OPENAI_MODEL`, `OPENAI_CHEAPEST_MODEL`, and `OPENAI_SMARTEST_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenAi {
    /// API key sent as a bearer token.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://api.openai.com/v1`.
    pub base_url: String,
    /// Optional `OpenAI-Organization` header.
    pub organization: Option<String>,
    /// Optional `OpenAI-Project` header.
    pub project: Option<String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Model used for [`Model::Cheapest`].
    pub cheapest_model: String,
    /// Model used for [`Model::Smartest`].
    pub smartest_model: String,
    /// Default model used for embeddings (`OPENAI_EMBEDDING_MODEL`).
    pub embedding_model: String,
    /// Optional default dimensionality for embeddings (`None` uses the model's native dimensions).
    pub embedding_dimensions: Option<u32>,
    /// Default model used for image generation (`OPENAI_IMAGE_MODEL`).
    pub image_model: String,
    /// Default model used for audio generation (`OPENAI_AUDIO_MODEL`).
    pub audio_model: String,
    /// Default model used for transcription (`OPENAI_TRANSCRIPTION_MODEL`).
    pub transcription_model: String,
}

impl Default for OpenAi {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://api.openai.com/v1".to_owned(),
            organization: None,
            project: None,
            default_model: "gpt-6.2-sol".to_owned(),
            cheapest_model: "gpt-6-luna".to_owned(),
            smartest_model: "gpt-6.3-astra".to_owned(),
            embedding_model: "text-embedding-3-small".to_owned(),
            embedding_dimensions: None,
            image_model: "gpt-image-2.6-flare".to_owned(),
            audio_model: "gpt-4o-mini-tts".to_owned(),
            transcription_model: "gpt-transcribe".to_owned(),
        }
    }
}

impl OpenAi {
    /// Build OpenAI settings with `api_key` (useful for runtime / BYOK provider overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read OpenAI settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("OPENAI_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("OPENAI_BASE_URL")
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            organization: env.get::<String>("OPENAI_ORGANIZATION").filter(|o| !o.is_empty()),
            project: env.get::<String>("OPENAI_PROJECT").filter(|p| !p.is_empty()),
            default_model: env
                .get::<String>("OPENAI_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.default_model),
            cheapest_model: env
                .get::<String>("OPENAI_CHEAPEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.cheapest_model),
            smartest_model: env
                .get::<String>("OPENAI_SMARTEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.smartest_model),
            embedding_model: env
                .get::<String>("OPENAI_EMBEDDING_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.embedding_model),
            embedding_dimensions: env.get::<u32>("OPENAI_EMBEDDING_DIMENSIONS"),
            image_model: env
                .get::<String>("OPENAI_IMAGE_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.image_model),
            audio_model: env
                .get::<String>("OPENAI_AUDIO_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.audio_model),
            transcription_model: env
                .get::<String>("OPENAI_TRANSCRIPTION_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.transcription_model),
        }
    }

    /// Set the API key sent as a bearer token.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the `OpenAI-Organization` header.
    #[must_use]
    pub fn organization(mut self, organization: impl Into<String>) -> Self {
        self.organization = Some(organization.into());
        self
    }

    /// Set the `OpenAI-Project` header.
    #[must_use]
    pub fn project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = model.into();
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = model.into();
        self
    }

    /// Set the default embedding model ID.
    #[must_use]
    pub fn embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = model.into();
        self
    }

    /// Set the default embedding vector dimensions.
    #[must_use]
    pub fn embedding_dimensions(mut self, dimensions: u32) -> Self {
        self.embedding_dimensions = Some(dimensions);
        self
    }

    /// Set the default image generation model ID.
    #[must_use]
    pub fn image_model(mut self, model: impl Into<String>) -> Self {
        self.image_model = model.into();
        self
    }

    /// Set the default audio (TTS) model ID.
    #[must_use]
    pub fn audio_model(mut self, model: impl Into<String>) -> Self {
        self.audio_model = model.into();
        self
    }

    /// Set the default transcription (STT) model ID.
    #[must_use]
    pub fn transcription_model(mut self, model: impl Into<String>) -> Self {
        self.transcription_model = model.into();
        self
    }
}

impl fmt::Debug for OpenAi {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAi")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("project", &self.project)
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .field("embedding_model", &self.embedding_model)
            .field("embedding_dimensions", &self.embedding_dimensions)
            .field("image_model", &self.image_model)
            .field("audio_model", &self.audio_model)
            .field("transcription_model", &self.transcription_model)
            .finish()
    }
}

impl From<OpenAi> for ProviderConfig {
    fn from(config: OpenAi) -> Self {
        Self::OpenAi(config)
    }
}

/// Settings for Google Gemini's Interactions API (`gemini`).
///
/// Sends requests to `<base_url>/interactions` (and `<base_url>/interactions?alt=sse` when
/// streaming) with `x-goog-api-key`.
///
/// Reads `GEMINI_API_KEY`, `GEMINI_URL` (or `GEMINI_BASE_URL`), `GEMINI_MODEL`,
/// `GEMINI_CHEAPEST_MODEL`, and `GEMINI_SMARTEST_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct Gemini {
    /// API key sent in `x-goog-api-key`.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://generativelanguage.googleapis.com/v1beta`.
    pub base_url: String,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Model used for [`Model::Cheapest`].
    pub cheapest_model: String,
    /// Model used for [`Model::Smartest`].
    pub smartest_model: String,
    /// Default model used for embeddings (`GEMINI_EMBEDDING_MODEL`).
    pub embedding_model: String,
    /// Optional default dimensionality for embeddings (`None` uses the model's native dimensions).
    pub embedding_dimensions: Option<u32>,
    /// Default model used for classification (`GEMINI_CLASSIFICATION_MODEL`).
    pub classification_model: String,
    /// Default model used for image generation (`GEMINI_IMAGE_MODEL`).
    pub image_model: String,
    /// Default model used for audio generation (`GEMINI_AUDIO_MODEL`).
    pub audio_model: String,
    /// Default model used for transcription (`GEMINI_TRANSCRIPTION_MODEL`).
    pub transcription_model: String,
}

impl Default for Gemini {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://generativelanguage.googleapis.com/v1beta".to_owned(),
            headers: BTreeMap::new(),
            default_model: "gemini-4-hydrogen".to_owned(),
            cheapest_model: "gemini-3.5-flash-lite".to_owned(),
            smartest_model: "gemini-4-carbon".to_owned(),
            embedding_model: "gemini-embedding-2".to_owned(),
            embedding_dimensions: None,
            classification_model: "gemini-decision-2".to_owned(),
            image_model: "gemini-nano-banana-3".to_owned(),
            audio_model: "gemini-3.8-flash-lite-tts".to_owned(),
            transcription_model: "gemini-3.5-transcribe".to_owned(),
        }
    }
}

impl Gemini {
    /// Build Gemini settings with `api_key` (useful for runtime / BYOK provider overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read Gemini settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("GEMINI_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("GEMINI_URL")
                .or_else(|| env.get::<String>("GEMINI_BASE_URL"))
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            headers: BTreeMap::new(),
            default_model: env
                .get::<String>("GEMINI_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.default_model),
            cheapest_model: env
                .get::<String>("GEMINI_CHEAPEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.cheapest_model),
            smartest_model: env
                .get::<String>("GEMINI_SMARTEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.smartest_model),
            embedding_model: env
                .get::<String>("GEMINI_EMBEDDING_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.embedding_model),
            embedding_dimensions: env.get::<u32>("GEMINI_EMBEDDING_DIMENSIONS"),
            classification_model: env
                .get::<String>("GEMINI_CLASSIFICATION_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.classification_model),
            image_model: env
                .get::<String>("GEMINI_IMAGE_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.image_model),
            audio_model: env
                .get::<String>("GEMINI_AUDIO_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.audio_model),
            transcription_model: env
                .get::<String>("GEMINI_TRANSCRIPTION_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.transcription_model),
        }
    }

    /// Set the API key sent in `x-goog-api-key`.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = model.into();
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = model.into();
        self
    }

    /// Add an extra HTTP header sent with every request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Set the default embedding model ID.
    #[must_use]
    pub fn embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = model.into();
        self
    }

    /// Set the default embedding vector dimensions.
    #[must_use]
    pub fn embedding_dimensions(mut self, dimensions: u32) -> Self {
        self.embedding_dimensions = Some(dimensions);
        self
    }

    /// Set the default classification model ID.
    #[must_use]
    pub fn classification_model(mut self, model: impl Into<String>) -> Self {
        self.classification_model = model.into();
        self
    }

    /// Set the default image generation model ID.
    #[must_use]
    pub fn image_model(mut self, model: impl Into<String>) -> Self {
        self.image_model = model.into();
        self
    }

    /// Set the default audio (TTS) model ID.
    #[must_use]
    pub fn audio_model(mut self, model: impl Into<String>) -> Self {
        self.audio_model = model.into();
        self
    }

    /// Set the default transcription (STT) model ID.
    #[must_use]
    pub fn transcription_model(mut self, model: impl Into<String>) -> Self {
        self.transcription_model = model.into();
        self
    }
}

impl fmt::Debug for Gemini {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Gemini")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .field("embedding_model", &self.embedding_model)
            .field("embedding_dimensions", &self.embedding_dimensions)
            .field("classification_model", &self.classification_model)
            .field("image_model", &self.image_model)
            .field("audio_model", &self.audio_model)
            .field("transcription_model", &self.transcription_model)
            .finish()
    }
}

impl From<Gemini> for ProviderConfig {
    fn from(config: Gemini) -> Self {
        Self::Gemini(config)
    }
}

/// Settings for Laravel Cloud's AI Model Gateway (`laravel-cloud`).
///
/// Routes Claude models (`anthropic/*` and `claude-*`) to `<url>/v1/anthropic/v1/messages` using
/// Anthropic's Messages protocol with bearer auth, and routes all other models to
/// `<url>/v1/openai/v1/responses` using stateless OpenAI Responses.
///
/// Reads `LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY`, `LARAVEL_CLOUD_MODEL_GATEWAY_URL`,
/// `LARAVEL_CLOUD_MODEL`, `LARAVEL_CLOUD_CHEAPEST_MODEL`, and `LARAVEL_CLOUD_SMARTEST_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct LaravelCloud {
    /// API key sent as `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
    /// Gateway root URL. Defaults to `https://gateway.laravel.cloud`.
    pub url: String,
    /// `anthropic-version` header sent to the Anthropic Messages endpoint. Defaults to `2023-06-01`.
    pub version: String,
    /// Optional `anthropic-beta` header sent to the Anthropic Messages endpoint.
    pub anthropic_beta: Option<String>,
    /// Extra HTTP headers sent on every gateway request.
    pub headers: BTreeMap<String, String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Model used for [`Model::Cheapest`].
    pub cheapest_model: String,
    /// Model used for [`Model::Smartest`].
    pub smartest_model: String,
    /// Default model used for embeddings (`LARAVEL_CLOUD_EMBEDDING_MODEL`).
    pub embedding_model: String,
    /// Optional default dimensionality for embeddings (`None` uses the model's native dimensions).
    pub embedding_dimensions: Option<u32>,
    /// Default model used for classification (`LARAVEL_CLOUD_CLASSIFICATION_MODEL`).
    pub classification_model: String,
}

impl Default for LaravelCloud {
    fn default() -> Self {
        Self {
            api_key: None,
            url: "https://gateway.laravel.cloud".to_owned(),
            version: "2023-06-01".to_owned(),
            anthropic_beta: None,
            headers: BTreeMap::new(),
            default_model: "anthropic/claude-sonnet-5-5".to_owned(),
            cheapest_model: "anthropic/claude-haiku-5-5".to_owned(),
            smartest_model: "anthropic/claude-fable-5-2".to_owned(),
            embedding_model: Self::NOVA_EMBEDDING_MODEL.to_owned(),
            embedding_dimensions: None,
            classification_model: Self::CLEF_2_MODEL.to_owned(),
        }
    }
}

impl LaravelCloud {
    pub(crate) const NOVA_EMBEDDING_MODEL: &str = "amazon/nova-2-multimodal-embeddings";
    pub(crate) const CLEF_2_MODEL: &str = "cloudflare/clef-2";

    /// Build Laravel Cloud Model Gateway settings with `api_key` (useful for runtime / BYOK overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read Laravel Cloud Model Gateway settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env
                .get::<String>("LARAVEL_CLOUD_MODEL_GATEWAY_API_KEY")
                .filter(|k| !k.is_empty()),
            url: env
                .get::<String>("LARAVEL_CLOUD_MODEL_GATEWAY_URL")
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.url),
            version: defaults.version,
            anthropic_beta: None,
            headers: BTreeMap::new(),
            default_model: env
                .get::<String>("LARAVEL_CLOUD_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.default_model),
            cheapest_model: env
                .get::<String>("LARAVEL_CLOUD_CHEAPEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.cheapest_model),
            smartest_model: env
                .get::<String>("LARAVEL_CLOUD_SMARTEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.smartest_model),
            embedding_model: env
                .get::<String>("LARAVEL_CLOUD_EMBEDDING_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.embedding_model),
            embedding_dimensions: env.get::<u32>("LARAVEL_CLOUD_EMBEDDING_DIMENSIONS"),
            classification_model: env
                .get::<String>("LARAVEL_CLOUD_CLASSIFICATION_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.classification_model),
        }
    }

    /// Set the API key sent as a bearer token.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the gateway root URL.
    #[must_use]
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = url.into();
        self
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = model.into();
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = model.into();
        self
    }

    /// Add an extra HTTP header sent with every gateway request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Set the default embedding model ID.
    #[must_use]
    pub fn embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = model.into();
        self
    }

    /// Set the default embedding vector dimensions.
    #[must_use]
    pub fn embedding_dimensions(mut self, dimensions: u32) -> Self {
        self.embedding_dimensions = Some(dimensions);
        self
    }

    /// Set the default classification model ID.
    #[must_use]
    pub fn classification_model(mut self, model: impl Into<String>) -> Self {
        self.classification_model = model.into();
        self
    }
}

impl fmt::Debug for LaravelCloud {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LaravelCloud")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("url", &self.url)
            .field("version", &self.version)
            .field("anthropic_beta", &self.anthropic_beta)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .field("embedding_model", &self.embedding_model)
            .field("embedding_dimensions", &self.embedding_dimensions)
            .field("classification_model", &self.classification_model)
            .finish()
    }
}

impl From<LaravelCloud> for ProviderConfig {
    fn from(config: LaravelCloud) -> Self {
        Self::LaravelCloud(config)
    }
}

/// Settings for TypeSafe's Jev classification API (`typesafe`).
///
/// Reads `TYPESAFE_API_KEY`, `TYPESAFE_URL` (or `TYPESAFE_BASE_URL`), and
/// `TYPESAFE_CLASSIFICATION_MODEL` (or `TYPESAFE_MODEL`).
#[derive(Clone, PartialEq, Eq)]
pub struct TypeSafe {
    /// API key sent as `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://api.typesafe.ai/v1`.
    pub base_url: String,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
    /// Default model used for classification.
    pub classification_model: String,
}

impl Default for TypeSafe {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://api.typesafe.ai/v1".to_owned(),
            headers: BTreeMap::new(),
            classification_model: "jev-1.14.0".to_owned(),
        }
    }
}

impl TypeSafe {
    /// Build TypeSafe settings with `api_key` (useful for runtime / BYOK overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read TypeSafe settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("TYPESAFE_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("TYPESAFE_URL")
                .or_else(|| env.get::<String>("TYPESAFE_BASE_URL"))
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            headers: BTreeMap::new(),
            classification_model: env
                .get::<String>("TYPESAFE_CLASSIFICATION_MODEL")
                .or_else(|| env.get::<String>("TYPESAFE_MODEL"))
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.classification_model),
        }
    }

    /// Set the API key sent as a bearer token.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the default classification model ID.
    #[must_use]
    pub fn classification_model(mut self, model: impl Into<String>) -> Self {
        self.classification_model = model.into();
        self
    }

    /// Add an extra HTTP header sent with every request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

impl fmt::Debug for TypeSafe {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TypeSafe")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("classification_model", &self.classification_model)
            .finish()
    }
}

impl From<TypeSafe> for ProviderConfig {
    fn from(config: TypeSafe) -> Self {
        Self::TypeSafe(config)
    }
}

/// Settings for ElevenLabs' speech synthesis and transcription API (`eleven`).
///
/// Reads `ELEVENLABS_API_KEY`, `ELEVENLABS_URL` (or `ELEVENLABS_BASE_URL`),
/// `ELEVENLABS_AUDIO_MODEL`, and `ELEVENLABS_TRANSCRIPTION_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct ElevenLabs {
    /// API key sent in `xi-api-key`.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://api.elevenlabs.io/v1`.
    pub base_url: String,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
    /// Default model used for audio generation (`ELEVENLABS_AUDIO_MODEL`).
    pub audio_model: String,
    /// Default model used for transcription (`ELEVENLABS_TRANSCRIPTION_MODEL`).
    pub transcription_model: String,
}

impl Default for ElevenLabs {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://api.elevenlabs.io/v1".to_owned(),
            headers: BTreeMap::new(),
            audio_model: "eleven_multilingual_v2".to_owned(),
            transcription_model: "scribe_v2".to_owned(),
        }
    }
}

impl ElevenLabs {
    /// Build ElevenLabs settings with `api_key` (useful for runtime / BYOK overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read ElevenLabs settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("ELEVENLABS_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("ELEVENLABS_URL")
                .or_else(|| env.get::<String>("ELEVENLABS_BASE_URL"))
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            headers: BTreeMap::new(),
            audio_model: env
                .get::<String>("ELEVENLABS_AUDIO_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.audio_model),
            transcription_model: env
                .get::<String>("ELEVENLABS_TRANSCRIPTION_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.transcription_model),
        }
    }

    /// Set the API key sent in `xi-api-key`.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the default audio (TTS) model ID.
    #[must_use]
    pub fn audio_model(mut self, model: impl Into<String>) -> Self {
        self.audio_model = model.into();
        self
    }

    /// Set the default transcription (STT) model ID.
    #[must_use]
    pub fn transcription_model(mut self, model: impl Into<String>) -> Self {
        self.transcription_model = model.into();
        self
    }

    /// Add an extra HTTP header sent with every request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

impl fmt::Debug for ElevenLabs {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ElevenLabs")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("audio_model", &self.audio_model)
            .field("transcription_model", &self.transcription_model)
            .finish()
    }
}

impl From<ElevenLabs> for ProviderConfig {
    fn from(config: ElevenLabs) -> Self {
        Self::ElevenLabs(config)
    }
}

/// Settings for xAI's Grok text and image generation API (`xai`).
///
/// Reads `XAI_API_KEY`, `XAI_URL` (or `XAI_BASE_URL`), `XAI_MODEL`, `XAI_CHEAPEST_MODEL`,
/// `XAI_SMARTEST_MODEL`, and `XAI_IMAGE_MODEL`.
#[derive(Clone, PartialEq, Eq)]
pub struct Xai {
    /// API key sent as `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
    /// API base URL. Defaults to `https://api.x.ai/v1`.
    pub base_url: String,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Model used for [`Model::Cheapest`].
    pub cheapest_model: String,
    /// Model used for [`Model::Smartest`].
    pub smartest_model: String,
    /// Default model used for image generation (`XAI_IMAGE_MODEL`).
    pub image_model: String,
}

impl Default for Xai {
    fn default() -> Self {
        Self {
            api_key: None,
            base_url: "https://api.x.ai/v1".to_owned(),
            headers: BTreeMap::new(),
            default_model: "grok-4.7".to_owned(),
            cheapest_model: "grok-4.20-non-reasoning".to_owned(),
            smartest_model: "grok-4.7".to_owned(),
            image_model: "grok-imagine-image-2.0".to_owned(),
        }
    }
}

impl Xai {
    /// Build xAI settings with `api_key` (useful for runtime / BYOK overrides).
    #[must_use]
    pub fn with_api_key(api_key: impl Into<String>) -> Self {
        Self::default().api_key(api_key)
    }

    /// Read xAI settings from `env`.
    #[must_use]
    pub fn from_env(env: &Env) -> Self {
        let defaults = Self::default();
        Self {
            api_key: env.get::<String>("XAI_API_KEY").filter(|k| !k.is_empty()),
            base_url: env
                .get::<String>("XAI_URL")
                .or_else(|| env.get::<String>("XAI_BASE_URL"))
                .filter(|u| !u.is_empty())
                .unwrap_or(defaults.base_url),
            headers: BTreeMap::new(),
            default_model: env
                .get::<String>("XAI_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.default_model),
            cheapest_model: env
                .get::<String>("XAI_CHEAPEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.cheapest_model),
            smartest_model: env
                .get::<String>("XAI_SMARTEST_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.smartest_model),
            image_model: env
                .get::<String>("XAI_IMAGE_MODEL")
                .filter(|m| !m.is_empty())
                .unwrap_or(defaults.image_model),
        }
    }

    /// Set the API key sent as a bearer token.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the API base URL.
    #[must_use]
    pub fn base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Set the default text model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = model.into();
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = model.into();
        self
    }

    /// Set the default image generation model ID.
    #[must_use]
    pub fn image_model(mut self, model: impl Into<String>) -> Self {
        self.image_model = model.into();
        self
    }

    /// Add an extra HTTP header sent with every request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }
}

impl fmt::Debug for Xai {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Xai")
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("base_url", &self.base_url)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .field("image_model", &self.image_model)
            .finish()
    }
}

impl From<Xai> for ProviderConfig {
    fn from(config: Xai) -> Self {
        Self::Xai(config)
    }
}

/// Settings for an OpenAI Chat Completions compatible endpoint (Ollama, Groq, DeepSeek, Mistral,
/// OpenRouter, xAI, vLLM, LM Studio).
#[derive(Clone, PartialEq, Eq)]
pub struct OpenAiCompatible {
    /// API base URL, such as `http://localhost:11434/v1`.
    pub base_url: String,
    /// Optional API key sent as a bearer token.
    pub api_key: Option<String>,
    /// Default model when none is named.
    pub default_model: String,
    /// Optional model for [`Model::Cheapest`].
    pub cheapest_model: Option<String>,
    /// Optional model for [`Model::Smartest`].
    pub smartest_model: Option<String>,
    /// Optional default embedding model ID.
    pub embedding_model: Option<String>,
    /// Optional default dimensionality for embeddings (`None` omits `dimensions` on the wire).
    pub embedding_dimensions: Option<u32>,
    /// Optional default image generation model ID.
    pub image_model: Option<String>,
    /// Optional default audio (TTS) model ID.
    pub audio_model: Option<String>,
    /// Optional default transcription (STT) model ID.
    pub transcription_model: Option<String>,
    /// Extra HTTP headers sent on every request.
    pub headers: BTreeMap<String, String>,
}

impl OpenAiCompatible {
    /// Create settings targeting `base_url` with no API key.
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: None,
            default_model: "llama3.2".to_owned(),
            cheapest_model: None,
            smartest_model: None,
            embedding_model: None,
            embedding_dimensions: None,
            image_model: None,
            audio_model: None,
            transcription_model: None,
            headers: BTreeMap::new(),
        }
    }

    /// Default settings for a local Ollama server at `http://localhost:11434/v1`.
    #[must_use]
    pub fn ollama() -> Self {
        Self::new("http://localhost:11434/v1").embedding_model("nomic-embed-text")
    }

    /// Read Ollama settings from `OLLAMA_URL`, `OLLAMA_API_KEY`, `OLLAMA_MODEL`,
    /// `OLLAMA_EMBEDDING_MODEL`, and `OLLAMA_EMBEDDING_DIMENSIONS`.
    #[must_use]
    pub fn ollama_from_env(env: &Env) -> Self {
        let mut config = Self::ollama();
        if let Some(url) = env.get::<String>("OLLAMA_URL").filter(|u| !u.is_empty()) {
            config.base_url = url;
        }
        config.api_key = env.get::<String>("OLLAMA_API_KEY").filter(|k| !k.is_empty());
        if let Some(model) = env.get::<String>("OLLAMA_MODEL").filter(|m| !m.is_empty()) {
            config.default_model = model;
        }
        if let Some(model) = env.get::<String>("OLLAMA_EMBEDDING_MODEL").filter(|m| !m.is_empty()) {
            config.embedding_model = Some(model);
        }
        if let Some(dims) = env.get::<u32>("OLLAMA_EMBEDDING_DIMENSIONS") {
            config.embedding_dimensions = Some(dims);
        }
        config
    }

    /// Set the API key sent as a bearer token.
    #[must_use]
    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = model.into();
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = Some(model.into());
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = Some(model.into());
        self
    }

    /// Add an extra HTTP header sent with every request.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Set the default embedding model ID.
    #[must_use]
    pub fn embedding_model(mut self, model: impl Into<String>) -> Self {
        self.embedding_model = Some(model.into());
        self
    }

    /// Set the default embedding vector dimensions.
    #[must_use]
    pub fn embedding_dimensions(mut self, dimensions: u32) -> Self {
        self.embedding_dimensions = Some(dimensions);
        self
    }

    /// Set the default image generation model ID.
    #[must_use]
    pub fn image_model(mut self, model: impl Into<String>) -> Self {
        self.image_model = Some(model.into());
        self
    }

    /// Set the default audio (TTS) model ID.
    #[must_use]
    pub fn audio_model(mut self, model: impl Into<String>) -> Self {
        self.audio_model = Some(model.into());
        self
    }

    /// Set the default transcription (STT) model ID.
    #[must_use]
    pub fn transcription_model(mut self, model: impl Into<String>) -> Self {
        self.transcription_model = Some(model.into());
        self
    }
}

impl fmt::Debug for OpenAiCompatible {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatible")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("default_model", &self.default_model)
            .field("cheapest_model", &self.cheapest_model)
            .field("smartest_model", &self.smartest_model)
            .field("embedding_model", &self.embedding_model)
            .field("embedding_dimensions", &self.embedding_dimensions)
            .field("image_model", &self.image_model)
            .field("audio_model", &self.audio_model)
            .field("transcription_model", &self.transcription_model)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl From<OpenAiCompatible> for ProviderConfig {
    fn from(config: OpenAiCompatible) -> Self {
        Self::OpenAiCompatible(config)
    }
}

/// A failover list of configured provider names tried in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failover {
    /// Provider names to try in order.
    pub providers: Vec<String>,
}

impl From<Failover> for ProviderConfig {
    fn from(config: Failover) -> Self {
        Self::Failover(config)
    }
}

/// Settings for a custom provider driver registered via `app.ai().extend(..)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProvider {
    /// Registered driver name.
    pub driver: String,
    /// Optional default model ID.
    pub default_model: Option<String>,
    /// Optional cheapest model ID.
    pub cheapest_model: Option<String>,
    /// Optional smartest model ID.
    pub smartest_model: Option<String>,
    /// Driver-specific typed settings.
    pub settings: Option<DriverSettings>,
}

impl CustomProvider {
    fn new(driver: impl Into<String>) -> Self {
        Self {
            driver: driver.into(),
            default_model: None,
            cheapest_model: None,
            smartest_model: None,
            settings: None,
        }
    }

    /// Set the default model ID.
    #[must_use]
    pub fn default_model(mut self, model: impl Into<String>) -> Self {
        self.default_model = Some(model.into());
        self
    }

    /// Set the model used for [`Model::Cheapest`].
    #[must_use]
    pub fn cheapest_model(mut self, model: impl Into<String>) -> Self {
        self.cheapest_model = Some(model.into());
        self
    }

    /// Set the model used for [`Model::Smartest`].
    #[must_use]
    pub fn smartest_model(mut self, model: impl Into<String>) -> Self {
        self.smartest_model = Some(model.into());
        self
    }

    /// Attach typed settings read by the driver factory via [`ProviderDefinition::settings`](crate::ai::ProviderDefinition::settings).
    #[must_use]
    pub fn settings<T: fmt::Debug + Send + Sync + 'static>(mut self, settings: T) -> Self {
        self.settings = Some(crate::config::driver_settings(settings));
        self
    }
}

impl From<CustomProvider> for ProviderConfig {
    fn from(config: CustomProvider) -> Self {
        Self::Custom(config)
    }
}

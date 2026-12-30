//! Vector embeddings: single and batch generation, multimodal inputs, caching, concurrent
//! batching, and pure-Rust vector math.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::IntoFuture;
use std::ops::Deref;
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use tracing::Instrument as _;

use super::config::EmbeddingsCache;
use super::embedding_fake::{EmbeddingRecording, RecordedEmbedding};
use super::events;
use super::message::{Attachment, AttachmentSource, Usage};
use super::provider::{IntoProvider, ProviderTarget, Registry, ResolvedEmbeddingTarget};
use super::step::ProviderOptions;
use crate::clock::exact_duration;
use crate::context::Context;
use crate::{Error, Result};

const CACHE_KEY_PREFIX: &str = "ai:embeddings:v2:";

/// A dense floating-point embedding vector produced by an AI embedding model.
///
/// Derefs to `&[f32]` and converts to and from `Vec<f32>` (and `laravel::db::Vector` when the
/// `database` feature is enabled).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Embedding(Vec<f32>);

impl Embedding {
    /// Wrap a vector of `f32` components as an [`Embedding`].
    #[must_use]
    pub fn new(values: Vec<f32>) -> Self {
        Self(values)
    }

    /// The vector's components as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[f32] {
        &self.0
    }

    /// Consume the embedding and return its underlying `Vec<f32>`.
    #[must_use]
    pub fn into_vec(self) -> Vec<f32> {
        self.0
    }

    /// Number of dimensions in this vector.
    #[must_use]
    pub fn dimensions(&self) -> usize {
        self.0.len()
    }

    /// Whether the vector has zero dimensions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Deref for Embedding {
    type Target = [f32];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<[f32]> for Embedding {
    fn as_ref(&self) -> &[f32] {
        &self.0
    }
}

impl From<Vec<f32>> for Embedding {
    fn from(values: Vec<f32>) -> Self {
        Self(values)
    }
}

impl From<&[f32]> for Embedding {
    fn from(values: &[f32]) -> Self {
        Self(values.to_vec())
    }
}

impl<const N: usize> From<[f32; N]> for Embedding {
    fn from(values: [f32; N]) -> Self {
        Self(values.to_vec())
    }
}

impl From<Embedding> for Vec<f32> {
    fn from(embedding: Embedding) -> Self {
        embedding.0
    }
}

impl IntoIterator for Embedding {
    type Item = f32;
    type IntoIter = std::vec::IntoIter<f32>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

#[cfg(feature = "database")]
impl From<Embedding> for crate::db::Vector {
    fn from(embedding: Embedding) -> Self {
        Self::from(embedding.0)
    }
}

#[cfg(feature = "database")]
impl From<crate::db::Vector> for Embedding {
    fn from(vector: crate::db::Vector) -> Self {
        Self(Vec::from(vector))
    }
}

#[cfg(feature = "database")]
impl From<Embedding> for crate::db::Expr {
    fn from(embedding: Embedding) -> Self {
        crate::db::Vector::from(embedding).into()
    }
}

#[cfg(feature = "database")]
impl From<Embedding> for crate::db::Value<'_> {
    fn from(embedding: Embedding) -> Self {
        crate::db::Vector::from(embedding).into()
    }
}

#[cfg(feature = "database")]
impl crate::db::IntoVector for Embedding {
    fn into_vector(self) -> crate::db::Expr {
        crate::db::vector(self.0)
    }
}

#[cfg(feature = "database")]
impl crate::db::IntoVector for &Embedding {
    fn into_vector(self) -> crate::db::Expr {
        crate::db::vector(self.as_slice())
    }
}

/// One input item sent to an embedding model: plain text, a multimodal [`Attachment`], or a fused
/// text-and-attachment item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EmbeddingInput {
    /// Plain text string.
    Text {
        /// The text to embed.
        text: String,
    },
    /// A single media attachment (image, audio, document, or video).
    Attachment(Attachment),
    /// Fused multimodal input combining optional text and one or more attachments into one vector.
    Multimodal {
        /// Optional accompanying text (such as a caption or query).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// Media attachments combined into the same embedding vector.
        attachments: Vec<Attachment>,
    },
}

impl EmbeddingInput {
    /// Create a plain-text embedding input.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Create an attachment embedding input (image, audio, PDF/document, video, or uploaded file).
    #[must_use]
    pub fn attachment(attachment: impl Into<Attachment>) -> Self {
        Self::Attachment(attachment.into())
    }

    /// Create a fused multimodal input that embeds `text` together with `attachments` into a
    /// single vector on multimodal providers such as Gemini.
    #[must_use]
    pub fn multimodal(text: impl Into<String>, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        let text = text.into();
        Self::Multimodal {
            text: (!text.is_empty()).then_some(text),
            attachments: attachments.into_iter().map(Into::into).collect(),
        }
    }

    /// Return the text payload if this input carries text.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text.as_str()),
            Self::Attachment(_) => None,
            Self::Multimodal { text, .. } => text.as_deref(),
        }
    }

    /// Whether this input contains any non-text media attachment.
    #[must_use]
    pub fn is_multimodal(&self) -> bool {
        match self {
            Self::Text { .. } => false,
            Self::Attachment(_) => true,
            Self::Multimodal { attachments, .. } => !attachments.is_empty(),
        }
    }

    /// Whether this input's text (if any) contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.as_text().is_some_and(|text| text.contains(needle))
    }

    pub(crate) async fn resolve(&mut self) -> Result<()> {
        match self {
            Self::Text { .. } => Ok(()),
            Self::Attachment(attachment) => attachment.resolve().await,
            Self::Multimodal { attachments, .. } => {
                for attachment in attachments {
                    attachment.resolve().await?;
                }
                Ok(())
            }
        }
    }

    /// Canonical SHA-256 fingerprint of this (already resolved) input for deduplication, caching,
    /// and deterministic test fakes.
    pub(crate) fn cache_fingerprint(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        match self {
            Self::Text { text } => {
                hasher.update(b"text:");
                hasher.update((text.len() as u64).to_le_bytes());
                hasher.update(text.as_bytes());
            }
            Self::Attachment(attachment) => {
                hasher.update(b"attachment:");
                hash_attachment(&mut hasher, attachment);
            }
            Self::Multimodal { text, attachments } => {
                hasher.update(b"multimodal:");
                if let Some(text) = text {
                    hasher.update(b"t:");
                    hasher.update((text.len() as u64).to_le_bytes());
                    hasher.update(text.as_bytes());
                } else {
                    hasher.update(b"n:");
                }
                hasher.update((attachments.len() as u64).to_le_bytes());
                for attachment in attachments {
                    hash_attachment(&mut hasher, attachment);
                }
            }
        }
        hasher.finalize().into()
    }
}

fn hash_attachment(hasher: &mut Sha256, attachment: &Attachment) {
    hasher.update((attachment.media_type.len() as u64).to_le_bytes());
    hasher.update(attachment.media_type.as_bytes());
    match &attachment.source {
        AttachmentSource::Base64 { data } => {
            hasher.update(b"b64:");
            hasher.update((data.len() as u64).to_le_bytes());
            hasher.update(data.as_bytes());
        }
        AttachmentSource::Url { url } => {
            hasher.update(b"url:");
            hasher.update((url.len() as u64).to_le_bytes());
            hasher.update(url.as_bytes());
        }
        AttachmentSource::Path { path } => {
            let s = path.to_string_lossy();
            hasher.update(b"path:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        AttachmentSource::Storage { disk, path } => {
            hasher.update(b"storage:");
            if let Some(disk) = disk {
                hasher.update((disk.len() as u64).to_le_bytes());
                hasher.update(disk.as_bytes());
            }
            hasher.update((path.len() as u64).to_le_bytes());
            hasher.update(path.as_bytes());
        }
        AttachmentSource::Upload { file } => {
            let s = file.path().to_string_lossy();
            hasher.update(b"upload:");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
    }
}

impl From<&str> for EmbeddingInput {
    fn from(value: &str) -> Self {
        Self::text(value)
    }
}

impl From<String> for EmbeddingInput {
    fn from(value: String) -> Self {
        Self::text(value)
    }
}

impl From<&String> for EmbeddingInput {
    fn from(value: &String) -> Self {
        Self::text(value.as_str())
    }
}

impl From<Attachment> for EmbeddingInput {
    fn from(attachment: Attachment) -> Self {
        Self::Attachment(attachment)
    }
}

impl From<crate::http::UploadedFile> for EmbeddingInput {
    fn from(upload: crate::http::UploadedFile) -> Self {
        Self::Attachment(Attachment::from_upload(&upload))
    }
}

impl From<&crate::http::UploadedFile> for EmbeddingInput {
    fn from(upload: &crate::http::UploadedFile) -> Self {
        Self::Attachment(Attachment::from_upload(upload))
    }
}

/// Hint describing how the generated embedding will be used.
///
/// Asymmetric retrieval models (such as Gemini) optimize the vector differently for search queries
/// versus indexed documents. Symmetric models (such as OpenAI `text-embedding-3-*`) ignore this
/// hint cleanly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingPurpose {
    /// Leave task type at the provider's default.
    #[default]
    Default,
    /// A search query used to retrieve matching documents.
    Query,
    /// A document or chunk being indexed for later retrieval.
    Document,
    /// General semantic similarity comparison.
    SemanticSimilarity,
    /// Text classification.
    Classification,
    /// Clustering similar items.
    Clustering,
    /// Code retrieval query.
    CodeQuery,
}

impl EmbeddingPurpose {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Query => "query",
            Self::Document => "document",
            Self::SemanticSimilarity => "semantic_similarity",
            Self::Classification => "classification",
            Self::Clustering => "clustering",
            Self::CodeQuery => "code_query",
        }
    }
}

/// Internal request passed to a built-in [`EmbeddingProvider`](super::provider::EmbeddingProvider).
#[derive(Debug, Clone)]
pub(crate) struct EmbeddingRequest {
    pub(crate) model: String,
    pub(crate) inputs: Vec<EmbeddingInput>,
    pub(crate) dimensions: Option<u32>,
    pub(crate) purpose: EmbeddingPurpose,
    pub(crate) timeout: Option<Duration>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) provider_options: Map<String, Value>,
}

/// Internal response returned by a built-in [`EmbeddingProvider`](super::provider::EmbeddingProvider).
#[derive(Debug, Clone)]
pub(crate) struct EmbeddingProviderResponse {
    pub(crate) embeddings: Vec<Embedding>,
    pub(crate) usage: Usage,
    pub(crate) model: String,
}

/// Response returned by awaiting [`embed`].
///
/// Derefs to `&[f32]`, so `&response` can be passed straight to `similar_to` and `cosine_distance`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingResponse {
    /// The generated embedding vector.
    pub embedding: Embedding,
    /// Token usage reported by the provider (`0` when served from cache).
    pub usage: Usage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the vector.
    pub model: String,
    /// Whether this vector was served from the application cache.
    pub cached: bool,
}

impl Deref for EmbeddingResponse {
    type Target = [f32];

    fn deref(&self) -> &Self::Target {
        self.embedding.as_slice()
    }
}

impl AsRef<[f32]> for EmbeddingResponse {
    fn as_ref(&self) -> &[f32] {
        self.embedding.as_slice()
    }
}

impl From<EmbeddingResponse> for Embedding {
    fn from(response: EmbeddingResponse) -> Self {
        response.embedding
    }
}

impl From<EmbeddingResponse> for Vec<f32> {
    fn from(response: EmbeddingResponse) -> Self {
        response.embedding.into_vec()
    }
}

#[cfg(feature = "database")]
impl From<EmbeddingResponse> for crate::db::Vector {
    fn from(response: EmbeddingResponse) -> Self {
        Self::from(response.embedding)
    }
}

#[cfg(feature = "database")]
impl crate::db::IntoVector for EmbeddingResponse {
    fn into_vector(self) -> crate::db::Expr {
        crate::db::vector(self.embedding.into_vec())
    }
}

#[cfg(feature = "database")]
impl crate::db::IntoVector for &EmbeddingResponse {
    fn into_vector(self) -> crate::db::Expr {
        crate::db::vector(self.embedding.as_slice())
    }
}

/// Response returned by awaiting [`embeddings`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingsResponse {
    /// Generated embedding vectors in the exact order of the inputs.
    pub embeddings: Vec<Embedding>,
    /// Aggregated token usage across all uncached provider requests.
    pub usage: Usage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the vectors.
    pub model: String,
    /// Number of inputs served from cache.
    pub cache_hits: usize,
    /// Number of inputs fetched from the provider.
    pub cache_misses: usize,
}

impl EmbeddingsResponse {
    /// The first embedding in the response, if any.
    #[must_use]
    pub fn first(&self) -> Option<&Embedding> {
        self.embeddings.first()
    }

    /// Number of embeddings returned.
    #[must_use]
    pub fn len(&self) -> usize {
        self.embeddings.len()
    }

    /// Whether no embeddings were returned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.embeddings.is_empty()
    }

    /// Consume the response and return plain `Vec<Vec<f32>>` vectors.
    #[must_use]
    pub fn into_vectors(self) -> Vec<Vec<f32>> {
        self.embeddings.into_iter().map(Embedding::into_vec).collect()
    }
}

impl IntoIterator for EmbeddingsResponse {
    type Item = Embedding;
    type IntoIter = std::vec::IntoIter<Embedding>;

    fn into_iter(self) -> Self::IntoIter {
        self.embeddings.into_iter()
    }
}

/// One completed chunk yielded by [`PendingEmbeddings::stream`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingBatch {
    /// Zero-based starting index of this chunk in the original input sequence.
    pub offset: usize,
    /// Embeddings for inputs `offset .. offset + embeddings.len()`.
    pub embeddings: Vec<Embedding>,
    /// Token usage billed for this chunk.
    pub usage: Usage,
    /// Provider name that fulfilled this chunk.
    pub provider: String,
    /// Model ID that produced this chunk.
    pub model: String,
    /// Number of inputs in this chunk served from cache.
    pub cache_hits: usize,
    /// Number of inputs in this chunk fetched from the provider.
    pub cache_misses: usize,
}

#[derive(Debug, Clone, Default)]
enum CacheMode {
    #[default]
    ConfigDefault,
    Enabled {
        ttl: Option<Duration>,
        store: Option<String>,
    },
    Disabled,
}

#[derive(Debug, Clone)]
struct EmbeddingCallOptions {
    provider: Option<ProviderTarget>,
    model: Option<String>,
    dimensions: Option<u32>,
    purpose: EmbeddingPurpose,
    timeout: Option<Duration>,
    headers: BTreeMap<String, String>,
    provider_options: ProviderOptions,
    cache: CacheMode,
    cache_store: Option<String>,
    batch: Option<usize>,
    concurrency: usize,
    deduplicate: bool,
}

impl Default for EmbeddingCallOptions {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            dimensions: None,
            purpose: EmbeddingPurpose::Default,
            timeout: None,
            headers: BTreeMap::new(),
            provider_options: ProviderOptions::new(),
            cache: CacheMode::ConfigDefault,
            cache_store: None,
            batch: None,
            concurrency: 1,
            deduplicate: true,
        }
    }
}

/// Generate a vector embedding for a single text string or multimodal [`Attachment`].
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let response = ai::embed("Napa Valley has great wine.").await?;
/// let dims = response.embedding.dimensions();
/// # Ok(()) }
/// ```
pub fn embed(input: impl Into<EmbeddingInput>) -> PendingEmbedding {
    PendingEmbedding {
        inner: PendingEmbeddings {
            inputs: vec![input.into()],
            options: EmbeddingCallOptions::default(),
        },
    }
}

/// Generate vector embeddings for multiple inputs at once.
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let batch = ai::embeddings([
///     "Napa Valley has great wine.",
///     "Laravel is a Rust web framework.",
/// ])
/// .dimensions(1536)
/// .await?;
/// # Ok(()) }
/// ```
pub fn embeddings<I, T>(inputs: I) -> PendingEmbeddings
where
    I: IntoIterator<Item = T>,
    T: Into<EmbeddingInput>,
{
    PendingEmbeddings {
        inputs: inputs.into_iter().map(Into::into).collect(),
        options: EmbeddingCallOptions::default(),
    }
}

/// Builder for generating a single embedding, returned by [`embed`].
#[must_use = "a pending embedding does nothing unless it's awaited"]
pub struct PendingEmbedding {
    inner: PendingEmbeddings,
}

impl fmt::Debug for PendingEmbedding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingEmbedding")
            .field("provider", &self.inner.options.provider)
            .field("model", &self.inner.options.model)
            .field("dimensions", &self.inner.options.dimensions)
            .finish_non_exhaustive()
    }
}

impl PendingEmbedding {
    /// Choose a single provider by name or pass a runtime configuration such as `OpenAi::with_api_key(..)`.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.inner = self.inner.provider(provider);
        self
    }

    /// Override the embedding model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.model(model);
        self
    }

    /// Request a specific output dimensionality (for models that support configurable dimensions).
    pub fn dimensions(mut self, dimensions: u32) -> Self {
        self.inner = self.inner.dimensions(dimensions);
        self
    }

    /// Set the retrieval purpose hint for asymmetric embedding models.
    pub fn purpose(mut self, purpose: EmbeddingPurpose) -> Self {
        self.inner = self.inner.purpose(purpose);
        self
    }

    /// Shorthand for `.purpose(EmbeddingPurpose::Query)`.
    pub fn for_query(mut self) -> Self {
        self.inner = self.inner.for_query();
        self
    }

    /// Shorthand for `.purpose(EmbeddingPurpose::Document)`.
    pub fn for_document(mut self) -> Self {
        self.inner = self.inner.for_document();
        self
    }

    /// Set a timeout for this call, such as `30.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Add a per-request HTTP header (excluded from embedding cache keys).
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.header(name, value);
        self
    }

    /// Add multiple per-request HTTP headers (excluded from embedding cache keys).
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.inner = self.inner.headers(headers);
        self
    }

    /// Merge provider-specific request options for this call.
    pub fn provider_options(mut self, options: ProviderOptions) -> Self {
        self.inner = self.inner.provider_options(options);
        self
    }

    /// Set a single provider-specific request option key under `provider`.
    pub fn provider_option(mut self, provider: impl Into<String>, key: impl Into<String>, value: Value) -> Self {
        self.inner = self.inner.provider_option(provider, key, value);
        self
    }

    /// Cache this embedding using the configured TTL (default 30 days).
    pub fn cache(mut self) -> Self {
        self.inner = self.inner.cache();
        self
    }

    /// Cache this embedding for `ttl`, such as `1.hour()`.
    pub fn cache_for(mut self, ttl: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.cache_for(ttl);
        self
    }

    /// Choose a named cache store when caching this embedding.
    pub fn cache_store(mut self, store: impl Into<String>) -> Self {
        self.inner = self.inner.cache_store(store);
        self
    }

    /// Bypass caching for this call even when global embedding caching is enabled.
    pub fn without_cache(mut self) -> Self {
        self.inner = self.inner.without_cache();
        self
    }
}

impl IntoFuture for PendingEmbedding {
    type Output = Result<EmbeddingResponse>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let mut batch = self.inner.await?;
            let embedding = batch
                .embeddings
                .pop()
                .ok_or_else(|| Error::msg("embedding provider returned no vector"))?;
            Ok(EmbeddingResponse {
                embedding,
                usage: batch.usage,
                provider: batch.provider,
                model: batch.model,
                cached: batch.cache_hits > 0,
            })
        })
    }
}

/// Builder for generating a batch of embeddings, returned by [`embeddings`].
#[must_use = "pending embeddings do nothing unless awaited or turned into a stream"]
pub struct PendingEmbeddings {
    inputs: Vec<EmbeddingInput>,
    options: EmbeddingCallOptions,
}

impl fmt::Debug for PendingEmbeddings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingEmbeddings")
            .field("input_count", &self.inputs.len())
            .field("provider", &self.options.provider)
            .field("model", &self.options.model)
            .field("dimensions", &self.options.dimensions)
            .field("batch", &self.options.batch)
            .field("concurrency", &self.options.concurrency)
            .finish_non_exhaustive()
    }
}

impl PendingEmbeddings {
    /// Append another input (text, [`Attachment`], or [`EmbeddingInput::multimodal`]) to the batch.
    pub fn input(mut self, input: impl Into<EmbeddingInput>) -> Self {
        self.inputs.push(input.into());
        self
    }

    /// Choose a single provider by name or pass a runtime configuration for the entire batch.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.options.provider = Some(provider.into_provider());
        self
    }

    /// Override the embedding model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.options.model = Some(model.into());
        self
    }

    /// Request a specific output dimensionality (for models that support configurable dimensions).
    pub fn dimensions(mut self, dimensions: u32) -> Self {
        self.options.dimensions = Some(dimensions);
        self
    }

    /// Set the retrieval purpose hint for asymmetric embedding models.
    pub fn purpose(mut self, purpose: EmbeddingPurpose) -> Self {
        self.options.purpose = purpose;
        self
    }

    /// Shorthand for `.purpose(EmbeddingPurpose::Query)`.
    pub fn for_query(mut self) -> Self {
        self.options.purpose = EmbeddingPurpose::Query;
        self
    }

    /// Shorthand for `.purpose(EmbeddingPurpose::Document)`.
    pub fn for_document(mut self) -> Self {
        self.options.purpose = EmbeddingPurpose::Document;
        self
    }

    /// Set an overall timeout for the embedding run, such as `30.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.options.timeout = Some(exact_duration(timeout));
        self
    }

    /// Add a per-request HTTP header (excluded from embedding cache keys).
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.headers.insert(name.into(), value.into());
        self
    }

    /// Add multiple per-request HTTP headers (excluded from embedding cache keys).
    pub fn headers<I, K, V>(mut self, headers: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        for (name, value) in headers {
            self.options.headers.insert(name.into(), value.into());
        }
        self
    }

    /// Merge provider-specific request options for this call.
    pub fn provider_options(mut self, options: ProviderOptions) -> Self {
        self.options.provider_options.merge(options);
        self
    }

    /// Set a single provider-specific request option key under `provider`.
    pub fn provider_option(mut self, provider: impl Into<String>, key: impl Into<String>, value: Value) -> Self {
        self.options.provider_options = self.options.provider_options.set(provider, key, value);
        self
    }

    /// Cache these embeddings using the configured TTL (default 30 days).
    pub fn cache(mut self) -> Self {
        let store = self.options.cache_store.clone();
        self.options.cache = CacheMode::Enabled { ttl: None, store };
        self
    }

    /// Cache these embeddings for `ttl`, such as `1.hour()`.
    pub fn cache_for(mut self, ttl: impl Into<ZonedDateTimeArithmetic>) -> Self {
        let store = self.options.cache_store.clone();
        self.options.cache = CacheMode::Enabled {
            ttl: Some(exact_duration(ttl)),
            store,
        };
        self
    }

    /// Choose a named cache store when caching these embeddings.
    pub fn cache_store(mut self, store: impl Into<String>) -> Self {
        let store = store.into();
        self.options.cache_store = Some(store.clone());
        if let CacheMode::Enabled { store: slot, .. } = &mut self.options.cache {
            *slot = Some(store);
        }
        self
    }

    /// Bypass caching for this call even when global embedding caching is enabled.
    pub fn without_cache(mut self) -> Self {
        self.options.cache = CacheMode::Disabled;
        self
    }

    /// Split large input lists into provider requests of at most `size` inputs each.
    pub fn batch(mut self, size: usize) -> Self {
        self.options.batch = Some(size.max(1));
        self
    }

    /// Maximum number of chunked batch requests to run concurrently (defaults to `1`).
    pub fn concurrency(mut self, concurrency: usize) -> Self {
        self.options.concurrency = concurrency.max(1);
        self
    }

    /// Whether to deduplicate identical inputs within this batch before calling the provider
    /// (defaults to `true`).
    pub fn deduplicate(mut self, deduplicate: bool) -> Self {
        self.options.deduplicate = deduplicate;
        self
    }

    /// Yield batches in completion order. Use [`EmbeddingBatch::offset`] to match each batch
    /// to the original inputs when requests run concurrently.
    pub fn stream(self) -> BoxStream<'static, Result<EmbeddingBatch>> {
        let PendingEmbeddings { inputs, options } = self;
        let context = Context::current();
        let batch_size = options.batch.unwrap_or(100).min(inputs.len()).max(1);
        let concurrency = options.concurrency;

        let stream = futures_util::stream::iter(inputs)
            .chunks(batch_size)
            .enumerate()
            .map(move |(index, chunk_inputs)| {
                let mut chunk_options = options.clone();
                chunk_options.concurrency = 1;
                let context = context.clone();
                async move {
                    let run = execute_embeddings(chunk_inputs, chunk_options);
                    let response = match context {
                        Some(ctx) => ctx.scope(run).await?,
                        None => run.await?,
                    };
                    Ok(EmbeddingBatch {
                        offset: index * batch_size,
                        embeddings: response.embeddings,
                        usage: response.usage,
                        provider: response.provider,
                        model: response.model,
                        cache_hits: response.cache_hits,
                        cache_misses: response.cache_misses,
                    })
                }
            })
            .buffer_unordered(concurrency);

        Box::pin(stream)
    }
}

impl IntoFuture for PendingEmbeddings {
    type Output = Result<EmbeddingsResponse>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(execute_embeddings(self.inputs, self.options))
    }
}

struct ResolvedCacheSettings {
    enabled: bool,
    store: Option<String>,
    ttl: Duration,
    individually: bool,
}

fn resolve_cache_settings(config: &EmbeddingsCache, options: &EmbeddingCallOptions) -> ResolvedCacheSettings {
    match &options.cache {
        CacheMode::Disabled => ResolvedCacheSettings {
            enabled: false,
            store: None,
            ttl: *config.ttl,
            individually: config.individually,
        },
        CacheMode::Enabled { ttl, store } => ResolvedCacheSettings {
            enabled: true,
            store: store
                .clone()
                .or_else(|| options.cache_store.clone())
                .or_else(|| config.store.clone()),
            ttl: ttl.unwrap_or(*config.ttl),
            individually: config.individually,
        },
        CacheMode::ConfigDefault => ResolvedCacheSettings {
            enabled: config.enabled,
            store: options.cache_store.clone().or_else(|| config.store.clone()),
            ttl: *config.ttl,
            individually: config.individually,
        },
    }
}

async fn execute_embeddings(
    mut inputs: Vec<EmbeddingInput>,
    options: EmbeddingCallOptions,
) -> Result<EmbeddingsResponse> {
    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let registry = Registry::expect("laravel::ai::embeddings()");
    let target = registry.resolve_embedding_target(options.provider.as_ref(), options.model.as_deref())?;
    let active_fake = registry.embedding_fakes().active();

    if inputs.is_empty() {
        return Ok(EmbeddingsResponse {
            embeddings: Vec::new(),
            usage: Usage::default(),
            provider: target.provider_name,
            model: target.model,
            cache_hits: 0,
            cache_misses: 0,
        });
    }

    // Resolve lazy path/storage attachments up front so cache keys and deduplication see bytes...
    for input in &mut inputs {
        input.resolve().await?;
    }

    let cache_settings = resolve_cache_settings(registry.embeddings_cache(), &options);
    let provider_options = options
        .provider_options
        .for_provider(&target.provider_name)
        .or_else(|| options.provider_options.for_provider(&target.options_key))
        .cloned()
        .unwrap_or_default();
    let dimensions = options.dimensions.or(target.default_dimensions);
    let span = tracing::info_span!(
        "ai.embed",
        "gen_ai.operation.name" = "embeddings",
        "gen_ai.system" = %target.provider_name,
        "gen_ai.request.model" = %target.model,
        "ai.embeddings.input_count" = inputs.len() as u64,
        "gen_ai.embeddings.dimension.count" = tracing::field::Empty,
        "gen_ai.usage.input_tokens" = tracing::field::Empty,
        "ai.embeddings.cache_hits" = tracing::field::Empty,
    );
    if let Some(dims) = dimensions {
        span.record("gen_ai.embeddings.dimension.count", u64::from(dims));
    }

    async move {
        events::dispatch(events::GeneratingEmbeddings {
            invocation_id: invocation_id.clone(),
            provider: target.provider_name.clone(),
            model: target.model.clone(),
            input_count: inputs.len(),
            dimensions,
        })
        .await;

        let deadline = options.timeout.map(|d| Instant::now() + d);
        let cache_repo = if cache_settings.enabled {
            let manager = crate::cache::manager();
            let store = cache_settings
                .store
                .as_deref()
                .unwrap_or_else(|| manager.default_store_name());
            Some(match &active_fake {
                Some(fake) => fake.cache(store),
                None => manager.store(store)?,
            })
        } else {
            None
        };

        let batch_cache_key = if let Some(repo) = &cache_repo
            && !cache_settings.individually
        {
            let key = build_batch_cache_key(
                &target.provider_name,
                &target.model,
                dimensions,
                options.purpose,
                &provider_options,
                &inputs,
            );
            if let Some(embeddings) = repo.get::<Vec<Embedding>>(&key).await?
                && embeddings.len() == inputs.len()
            {
                return Ok(cached_embeddings(invocation_id, target, embeddings).await);
            }
            Some(key)
        } else {
            None
        };

        let mut results: Vec<Option<Embedding>> = vec![None; inputs.len()];
        let mut individual_keys: Vec<String> = Vec::new();

        if let Some(repo) = &cache_repo
            && cache_settings.individually
        {
            individual_keys = inputs
                .iter()
                .map(|input| {
                    build_input_cache_key(
                        &target.provider_name,
                        &target.model,
                        dimensions,
                        options.purpose,
                        &provider_options,
                        input,
                    )
                })
                .collect();

            let cached = repo.many::<Embedding>(&individual_keys).await?;
            for (slot, embedding) in results.iter_mut().zip(cached) {
                *slot = embedding;
            }
        }

        let miss_indices: Vec<usize> = results
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.is_none().then_some(i))
            .collect();
        let cache_misses = miss_indices.len();

        if miss_indices.is_empty() {
            let embeddings = results.into_iter().flatten().collect();
            return Ok(cached_embeddings(invocation_id, target, embeddings).await);
        }

        // Deduplicate identical misses within the batch so we only pay for each unique input once...
        let mut unique_inputs: Vec<EmbeddingInput> = Vec::new();
        let mut miss_to_unique: Vec<(usize, usize)> = Vec::with_capacity(miss_indices.len());
        if options.deduplicate {
            let mut seen: HashMap<[u8; 32], usize> = HashMap::new();
            for index in miss_indices {
                let fingerprint = inputs[index].cache_fingerprint();
                let unique_pos = *seen.entry(fingerprint).or_insert_with(|| {
                    let pos = unique_inputs.len();
                    unique_inputs.push(inputs[index].clone());
                    pos
                });
                miss_to_unique.push((index, unique_pos));
            }
        } else {
            for index in miss_indices {
                let pos = unique_inputs.len();
                unique_inputs.push(inputs[index].clone());
                miss_to_unique.push((index, pos));
            }
        }

        let outcome = generate_batches(
            &target,
            active_fake.as_deref(),
            unique_inputs,
            &options,
            &provider_options,
            deadline,
        )
        .await;
        let EmbeddingProviderResponse {
            embeddings: unique_embeddings,
            usage: total_usage,
            model: used_model,
        } = match outcome {
            Ok(response) => response,
            Err(error) => {
                events::dispatch(events::EmbeddingsFailed {
                    invocation_id,
                    provider: target.provider_name,
                    model: target.model,
                    error: error.to_string(),
                })
                .await;
                return Err(error);
            }
        };

        // Fan vectors back out to all original miss indices...
        let mut to_cache_individually: Vec<(String, Embedding)> = Vec::new();
        let mut cached_key_seen = std::collections::HashSet::new();
        for (orig_index, unique_pos) in miss_to_unique {
            let embedding = unique_embeddings
                .get(unique_pos)
                .ok_or_else(|| Error::msg("embedding provider returned fewer vectors than inputs"))?
                .clone();
            if let Some(key) = individual_keys.get(orig_index)
                && cached_key_seen.insert(key)
            {
                to_cache_individually.push((key.clone(), embedding.clone()));
            }
            results[orig_index] = Some(embedding);
        }

        let embeddings: Vec<Embedding> = results
            .into_iter()
            .map(|slot| slot.ok_or_else(|| Error::msg("missing embedding result")))
            .collect::<Result<Vec<_>>>()?;

        if let Some(repo) = &cache_repo {
            if let Some(key) = batch_cache_key {
                repo.put(&key, &embeddings, cache_settings.ttl).await?;
            } else if !to_cache_individually.is_empty() {
                repo.put_many(to_cache_individually, cache_settings.ttl).await?;
            }
        }

        let response = EmbeddingsResponse {
            embeddings,
            usage: total_usage,
            provider: target.provider_name,
            model: used_model,
            cache_hits: inputs.len() - cache_misses,
            cache_misses,
        };
        report_generated(invocation_id, &response).await;
        Ok(response)
    }
    .instrument(span)
    .await
}

async fn cached_embeddings(
    invocation_id: String,
    target: ResolvedEmbeddingTarget,
    embeddings: Vec<Embedding>,
) -> EmbeddingsResponse {
    let response = EmbeddingsResponse {
        cache_hits: embeddings.len(),
        cache_misses: 0,
        embeddings,
        usage: Usage::default(),
        provider: target.provider_name,
        model: target.model,
    };
    report_generated(invocation_id, &response).await;
    response
}

async fn report_generated(invocation_id: String, response: &EmbeddingsResponse) {
    let dimensions = response.first().map(|embedding| embedding.dimensions() as u32);
    tracing::Span::current().record("gen_ai.usage.input_tokens", response.usage.input_tokens);
    tracing::Span::current().record("ai.embeddings.cache_hits", response.cache_hits as u64);
    if let Some(dimensions) = dimensions {
        tracing::Span::current().record("gen_ai.embeddings.dimension.count", u64::from(dimensions));
    }

    events::dispatch(events::EmbeddingsGenerated {
        invocation_id,
        provider: response.provider.clone(),
        model: response.model.clone(),
        input_count: response.len(),
        dimensions,
        usage: response.usage.clone(),
        cache_hits: response.cache_hits,
        cache_misses: response.cache_misses,
    })
    .await;
}

async fn generate_batches(
    target: &ResolvedEmbeddingTarget,
    fake: Option<&EmbeddingRecording>,
    unique_inputs: Vec<EmbeddingInput>,
    options: &EmbeddingCallOptions,
    provider_options: &Map<String, Value>,
    deadline: Option<Instant>,
) -> Result<EmbeddingProviderResponse> {
    let count = unique_inputs.len();
    let max = target.provider.max_batch_size().unwrap_or(count).min(count);
    let chunk_size = options.batch.unwrap_or(max).min(max).max(1);
    let dimensions = options.dimensions.or(target.default_dimensions);
    let mut results = futures_util::stream::iter(unique_inputs)
        .chunks(chunk_size)
        .map(|chunk| async move {
            let input_count = chunk.len();
            let response = if let Some(fake) = fake {
                let (embeddings, usage) = fake.respond(&RecordedEmbedding {
                    inputs: chunk,
                    provider: target.provider_name.clone(),
                    model: target.model.clone(),
                    dimensions,
                    purpose: options.purpose,
                    headers: options.headers.clone(),
                })?;
                EmbeddingProviderResponse {
                    embeddings,
                    usage,
                    model: target.model.clone(),
                }
            } else {
                let timeout = deadline.map(|end| end.saturating_duration_since(Instant::now()));
                if timeout == Some(Duration::ZERO) {
                    return Err(Error::msg("AI embeddings request timed out"));
                }
                let request = EmbeddingRequest {
                    model: target.model.clone(),
                    inputs: chunk,
                    dimensions,
                    purpose: options.purpose,
                    timeout,
                    headers: options.headers.clone(),
                    provider_options: provider_options.clone(),
                };
                let call = target.provider.embed(&request);
                match timeout {
                    Some(duration) => tokio::time::timeout(duration, call)
                        .await
                        .map_err(|_| Error::msg("AI embeddings request timed out"))??,
                    None => call.await?,
                }
            };
            if response.embeddings.len() != input_count {
                return Err(Error::msg(format!(
                    "AI provider `{}` returned {} embedding(s) for {input_count} input(s)",
                    target.provider_name,
                    response.embeddings.len()
                )));
            }
            Ok(response)
        })
        .buffered(options.concurrency.max(1));

    let mut batch = EmbeddingProviderResponse {
        embeddings: Vec::with_capacity(count),
        usage: Usage::default(),
        model: target.model.clone(),
    };
    while let Some(result) = results.next().await {
        let response = result?;
        batch.embeddings.extend(response.embeddings);
        batch.usage = batch.usage.merge(&response.usage);
        batch.model = response.model;
    }
    Ok(batch)
}

fn build_input_cache_key(
    provider: &str,
    model: &str,
    dimensions: Option<u32>,
    purpose: EmbeddingPurpose,
    provider_options: &Map<String, Value>,
    input: &EmbeddingInput,
) -> String {
    let mut hasher = Sha256::new();
    hash_cache_header(&mut hasher, provider, model, dimensions, purpose, provider_options);
    hasher.update(b"|input:");
    hasher.update(input.cache_fingerprint());
    format!("{CACHE_KEY_PREFIX}{}", hex::encode(hasher.finalize()))
}

fn build_batch_cache_key(
    provider: &str,
    model: &str,
    dimensions: Option<u32>,
    purpose: EmbeddingPurpose,
    provider_options: &Map<String, Value>,
    inputs: &[EmbeddingInput],
) -> String {
    let mut hasher = Sha256::new();
    hash_cache_header(&mut hasher, provider, model, dimensions, purpose, provider_options);
    hasher.update(b"|batch:");
    hasher.update((inputs.len() as u64).to_le_bytes());
    for input in inputs {
        hasher.update(input.cache_fingerprint());
    }
    format!("{CACHE_KEY_PREFIX}batch:{}", hex::encode(hasher.finalize()))
}

fn hash_cache_header(
    hasher: &mut Sha256,
    provider: &str,
    model: &str,
    dimensions: Option<u32>,
    purpose: EmbeddingPurpose,
    provider_options: &Map<String, Value>,
) {
    hasher.update(b"p:");
    hasher.update((provider.len() as u64).to_le_bytes());
    hasher.update(provider.as_bytes());
    hasher.update(b"|m:");
    hasher.update((model.len() as u64).to_le_bytes());
    hasher.update(model.as_bytes());
    hasher.update(b"|d:");
    if let Some(dims) = dimensions {
        hasher.update(dims.to_le_bytes());
    } else {
        hasher.update(b"none");
    }
    hasher.update(b"|u:");
    hasher.update(purpose.as_str().as_bytes());
    hasher.update(b"|o:");
    if !provider_options.is_empty() {
        let serialized = serde_json::to_vec(provider_options).expect("provider options are JSON values");
        hasher.update((serialized.len() as u64).to_le_bytes());
        hasher.update(serialized);
    }
}

/// Build the framework-internal [`crate::db::TextEmbedder`] hook registered into `App::parts` so
/// database queries (`similar_to`, `cosine_distance`, `db::vector`) and semantic model search can
/// embed plain strings automatically.
#[cfg(feature = "database")]
pub fn db_text_embedder() -> crate::db::TextEmbedder {
    crate::db::TextEmbedder::new(|texts, dimensions, for_query| async move {
        let mut pending = embeddings(texts);
        if let Some(dims) = dimensions {
            pending = pending.dimensions(dims);
        }
        let pending = if for_query {
            pending.for_query().cache()
        } else {
            pending.for_document().cache()
        };
        let response = pending.await?;
        Ok(response.into_vectors())
    })
}

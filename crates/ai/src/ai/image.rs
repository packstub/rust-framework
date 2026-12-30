//! Image generation and editing: prompts, aspect ratios, quality levels, reference images,
//! storage helpers, failover, and events.

use std::collections::BTreeMap;
use std::fmt;
use std::future::IntoFuture;
use std::ops::Deref;
use std::time::Duration;

use base64::Engine as _;
use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::Instrument as _;

use super::events;
use super::image_fake::RecordedImage;
use super::media::{PendingMediaStore, base64_bytes, data_url};
use super::message::{Attachment, Usage};
use super::provider::{IntoProvider, ProviderTarget, Registry};
use super::step::ProviderOptions;
use crate::clock::exact_duration;
use crate::{Error, Result};

/// Default HTTP timeout applied to image generation requests when `.timeout(..)` is omitted.
const DEFAULT_IMAGE_TIMEOUT: Duration = Duration::from_secs(120);

/// Aspect ratio or explicit size for a generated image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSize {
    /// Square aspect ratio (`1:1`).
    Square,
    /// Portrait aspect ratio (`2:3`).
    Portrait,
    /// Landscape aspect ratio (`3:2`).
    Landscape,
    /// Provider-specific ratio or pixel dimensions, such as `"16:9"` or `"1024x1024"`.
    Custom(String),
}

impl ImageSize {
    /// Canonical aspect-ratio or raw size string (`"1:1"`, `"2:3"`, `"3:2"`, or custom).
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Square => "1:1",
            Self::Portrait => "2:3",
            Self::Landscape => "3:2",
            Self::Custom(size) => size.as_str(),
        }
    }
}

impl From<&str> for ImageSize {
    fn from(size: &str) -> Self {
        match size {
            "1:1" => Self::Square,
            "2:3" => Self::Portrait,
            "3:2" => Self::Landscape,
            other => Self::Custom(other.to_owned()),
        }
    }
}

impl From<String> for ImageSize {
    fn from(size: String) -> Self {
        match size.as_str() {
            "1:1" => Self::Square,
            "2:3" => Self::Portrait,
            "3:2" => Self::Landscape,
            _ => Self::Custom(size),
        }
    }
}

/// Output quality hint for image generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageQuality {
    /// Lower detail / faster generation (`low` on OpenAI, `1K` on Gemini, `1k` on xAI).
    Low,
    /// Balanced detail (`medium` on OpenAI, `2K` on Gemini, `2k` on xAI).
    Medium,
    /// Highest detail (`high` on OpenAI, `4K` on Gemini, `2k` on xAI).
    High,
}

impl ImageQuality {
    /// Canonical lowercase quality label (`"low"`, `"medium"`, or `"high"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Token usage reported for image generation, including optional per-modality image token counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUsage {
    /// Total token counts reported by the provider.
    #[serde(flatten)]
    pub tokens: Usage,
    /// Subset of input tokens billed for reference images, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input_tokens: Option<u64>,
    /// Subset of output tokens billed for generated images, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_output_tokens: Option<u64>,
}

impl Deref for ImageUsage {
    type Target = Usage;

    fn deref(&self) -> &Self::Target {
        &self.tokens
    }
}

/// A single generated image returned by an image provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedImage {
    /// Raw decoded image bytes.
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    /// Image MIME type, such as `image/png`, `image/jpeg`, or `image/webp`.
    pub mime_type: String,
}

impl GeneratedImage {
    /// Construct a generated image from raw bytes and a MIME type.
    #[must_use]
    pub fn new(bytes: impl Into<Vec<u8>>, mime_type: impl Into<String>) -> Self {
        let mime_type = mime_type.into();
        Self {
            bytes: bytes.into(),
            mime_type: if mime_type.is_empty() {
                "image/png".to_owned()
            } else {
                mime_type
            },
        }
    }

    /// Raw image bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Image MIME type.
    #[must_use]
    pub fn mime_type(&self) -> &str {
        &self.mime_type
    }

    /// Standard base64 representation of the image bytes.
    #[must_use]
    pub fn to_base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.bytes)
    }

    /// `data:<mime>;base64,<payload>` URL suitable for HTML `<img>` elements.
    #[must_use]
    pub fn to_data_url(&self) -> String {
        data_url(&self.bytes, &self.mime_type)
    }

    /// Store this image in `directory` on the default disk under a random filename. Chain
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

    /// Store this image as `directory/name` on the default disk. Chain `.disk("public")` before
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

impl AsRef<[u8]> for GeneratedImage {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Response returned by awaiting [`image`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageResponse {
    /// All images generated by the provider (at least one for a valid response).
    pub images: Vec<GeneratedImage>,
    /// Token usage reported by the provider.
    pub usage: ImageUsage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that produced the images.
    pub model: String,
}

impl ImageResponse {
    /// Return the first generated image, if any.
    #[must_use]
    pub fn first(&self) -> Option<&GeneratedImage> {
        self.images.first()
    }

    /// Raw bytes of the first generated image (empty if no images were returned).
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.first().map_or(&[], GeneratedImage::bytes)
    }

    /// MIME type of the first generated image (defaults to `"image/png"`).
    #[must_use]
    pub fn mime_type(&self) -> &str {
        self.first().map_or("image/png", GeneratedImage::mime_type)
    }

    /// Standard base64 representation of the first generated image.
    #[must_use]
    pub fn to_base64(&self) -> String {
        self.first().map_or_else(String::new, GeneratedImage::to_base64)
    }

    /// `data:<mime>;base64,<payload>` URL for the first generated image.
    #[must_use]
    pub fn to_data_url(&self) -> String {
        self.first().map_or_else(String::new, GeneratedImage::to_data_url)
    }

    /// Store the first generated image in `directory` on the default disk under a random filename.
    /// Chain `.disk("public")` before awaiting to write to a named disk.
    #[track_caller]
    pub fn store(&self, directory: impl Into<String>) -> PendingMediaStore<'_> {
        PendingMediaStore::new(
            self.bytes(),
            self.mime_type(),
            directory,
            None,
            std::panic::Location::caller(),
        )
    }

    /// Store the first generated image as `directory/name` on the default disk. Chain
    /// `.disk("public")` before awaiting to write to a named disk.
    #[track_caller]
    pub fn store_as(&self, directory: impl Into<String>, name: impl Into<String>) -> PendingMediaStore<'_> {
        PendingMediaStore::new(
            self.bytes(),
            self.mime_type(),
            directory,
            Some(name.into()),
            std::panic::Location::caller(),
        )
    }

    /// Number of generated images.
    #[must_use]
    pub fn len(&self) -> usize {
        self.images.len()
    }

    /// Whether the response contains zero images.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Iterate over all generated images.
    pub fn iter(&self) -> std::slice::Iter<'_, GeneratedImage> {
        self.images.iter()
    }
}

impl AsRef<[u8]> for ImageResponse {
    fn as_ref(&self) -> &[u8] {
        self.bytes()
    }
}

impl<'a> IntoIterator for &'a ImageResponse {
    type Item = &'a GeneratedImage;
    type IntoIter = std::slice::Iter<'a, GeneratedImage>;

    fn into_iter(self) -> Self::IntoIter {
        self.images.iter()
    }
}

impl IntoIterator for ImageResponse {
    type Item = GeneratedImage;
    type IntoIter = std::vec::IntoIter<GeneratedImage>;

    fn into_iter(self) -> Self::IntoIter {
        self.images.into_iter()
    }
}

/// Internal request passed to a built-in [`ImageProvider`](super::provider::ImageProvider).
#[derive(Debug, Clone)]
pub(crate) struct ImageRequest {
    pub(crate) model: String,
    pub(crate) prompt: String,
    pub(crate) attachments: Vec<Attachment>,
    pub(crate) mask: Option<Attachment>,
    pub(crate) size: Option<ImageSize>,
    pub(crate) quality: Option<ImageQuality>,
    pub(crate) timeout: Duration,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) provider_options: Map<String, Value>,
}

/// Internal response returned by a built-in [`ImageProvider`](super::provider::ImageProvider).
#[derive(Debug, Clone)]
pub(crate) struct ImageProviderResponse {
    pub(crate) images: Vec<GeneratedImage>,
    pub(crate) usage: ImageUsage,
    pub(crate) model: String,
}

/// Start an image generation request.
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let image = ai::image("A donut sitting on the kitchen counter")
///     .landscape()
///     .await?;
/// let path = image.store("generated").disk("public").await?;
/// # Ok(()) }
/// ```
#[must_use = "image requests are lazy; await to execute"]
pub fn image(prompt: impl Into<String>) -> PendingImage {
    PendingImage {
        prompt: prompt.into(),
        attachments: Vec::new(),
        mask: None,
        size: None,
        quality: None,
        provider: None,
        model: None,
        timeout: None,
        headers: BTreeMap::new(),
        provider_options: ProviderOptions::default(),
    }
}

/// Fluent builder for an image generation or editing request. Await to run it.
#[must_use = "image requests are lazy; await to execute"]
pub struct PendingImage {
    prompt: String,
    attachments: Vec<Attachment>,
    mask: Option<Attachment>,
    size: Option<ImageSize>,
    quality: Option<ImageQuality>,
    provider: Option<ProviderTarget>,
    model: Option<String>,
    timeout: Option<Duration>,
    headers: BTreeMap<String, String>,
    provider_options: ProviderOptions,
}

impl fmt::Debug for PendingImage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingImage")
            .field("attachments", &self.attachments.len())
            .field("has_mask", &self.mask.is_some())
            .field("size", &self.size)
            .field("quality", &self.quality)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl PendingImage {
    /// Attach a reference image (from storage, disk, bytes, URL, or upload) for image editing or
    /// style transfer.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.attachments.push(attachment.into());
        self
    }

    /// Attach multiple reference images.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.attachments.extend(attachments.into_iter().map(Into::into));
        self
    }

    /// Attach an alpha mask image indicating the transparent region to edit (OpenAI image edits).
    pub fn mask(mut self, mask: impl Into<Attachment>) -> Self {
        self.mask = Some(mask.into());
        self
    }

    /// Set the size or aspect ratio of the generated image.
    pub fn size(mut self, size: impl Into<ImageSize>) -> Self {
        self.size = Some(size.into());
        self
    }

    /// Generate a square (`1:1`) image.
    pub fn square(mut self) -> Self {
        self.size = Some(ImageSize::Square);
        self
    }

    /// Generate a portrait (`2:3`) image.
    pub fn portrait(mut self) -> Self {
        self.size = Some(ImageSize::Portrait);
        self
    }

    /// Generate a landscape (`3:2`) image.
    pub fn landscape(mut self) -> Self {
        self.size = Some(ImageSize::Landscape);
        self
    }

    /// Set the output image quality (`Low`, `Medium`, or `High`).
    pub fn quality(mut self, quality: ImageQuality) -> Self {
        self.quality = Some(quality);
        self
    }

    /// Choose a provider by name, runtime BYOK config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.provider = Some(provider.into_provider());
        self
    }

    /// Override the image model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// Set an HTTP timeout for the image request (defaults to 120 seconds).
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

impl IntoFuture for PendingImage {
    type Output = Result<ImageResponse>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(execute_image(self))
    }
}

async fn execute_image(mut pending: PendingImage) -> Result<ImageResponse> {
    if pending.prompt.trim().is_empty() {
        return Err(Error::msg("a prompt is required to generate an image"));
    }

    if pending.attachments.is_empty() && pending.mask.is_some() {
        return Err(Error::msg(
            "an image mask can only be used when editing an attached reference image",
        ));
    }

    let registry = Registry::expect("laravel::ai::image");
    let targets = registry.resolve_image_targets(pending.provider.as_ref(), pending.model.as_deref())?;

    for attachment in &mut pending.attachments {
        attachment.resolve().await?;
    }
    if let Some(mask) = &mut pending.mask {
        mask.resolve().await?;
    }

    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let primary = &targets[0];
    let timeout = pending.timeout.unwrap_or(DEFAULT_IMAGE_TIMEOUT);

    events::dispatch(events::GeneratingImage {
        invocation_id: invocation_id.clone(),
        provider: primary.provider_name.clone(),
        model: primary.model.clone(),
    })
    .await;

    let span = tracing::info_span!(
        "ai.image",
        "gen_ai.operation.name" = "image",
        "gen_ai.system" = %primary.provider_name,
        "gen_ai.request.model" = %primary.model,
    );

    let result = async {
        if let Some(recording) = registry.image_fakes().active() {
            let recorded = RecordedImage {
                prompt: pending.prompt,
                attachments: pending.attachments,
                mask: pending.mask,
                size: pending.size,
                quality: pending.quality,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
                headers: pending.headers,
            };
            let (images, usage) = recording.respond(&recorded)?;
            return Ok(ImageResponse {
                images,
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

            let request = ImageRequest {
                model: target.model.clone(),
                prompt: pending.prompt.clone(),
                attachments: pending.attachments.clone(),
                mask: pending.mask.clone(),
                size: pending.size.clone(),
                quality: pending.quality,
                timeout,
                headers: pending.headers.clone(),
                provider_options,
            };

            match target.provider.generate_image(&request).await {
                Ok(response) => {
                    return Ok(ImageResponse {
                        images: response.images,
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

        Err(last_error.unwrap_or_else(|| Error::msg("no image provider available")))
    }
    .instrument(span)
    .await;

    match result {
        Ok(response) => {
            events::dispatch(events::ImageGenerated {
                invocation_id,
                provider: response.provider.clone(),
                model: response.model.clone(),
                image_count: response.images.len(),
                usage: response.usage.tokens.clone(),
            })
            .await;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::ImageFailed {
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

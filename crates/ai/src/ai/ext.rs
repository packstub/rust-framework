//! Ergonomic extension traits for chaining AI operations directly onto strings, uploaded files,
//! attachments, slices, and vectors.
//!
//! These traits are re-exported anonymously in [`laravel::prelude`](crate::prelude) (when the `ai`
//! feature is enabled) and publicly in `laravel::ai`, so any handler that imports
//! `laravel::prelude::*` can write:
//!
//! ```no_run
//! use laravel::prelude::*;
//!
//! # async fn example(message: &str, ticket_body: &str) -> laravel::Result<()> {
//! if message.decide("Is this spam?").await? {
//!     // Reject spam...
//! }
//!
//! let team = ["billing", "technical", "sales"]
//!     .decide("Which team should handle this request?", ticket_body)
//!     .await?;
//!
//! let vector = message.to_embedding().await?;
//! let audio = message.to_audio().female().await?;
//! # let _ = (team, vector, audio);
//! # Ok(()) }
//! ```

use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;

use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::Serialize;
use serde_json::Value;

use super::audio::{PendingAudio, audio};
use super::classification::{
    BooleanAnswer, BooleanQuestion, Choice, ChoiceAnswer, ChoiceOption, ClassificationInput, PendingClassification,
    PendingSingleClassification, classify,
};
use super::embeddings::{EmbeddingInput, PendingEmbedding, PendingEmbeddings, embed, embeddings};
use super::image::{PendingImage, image};
use super::message::Attachment;
use super::provider::IntoProvider;
use super::step::ProviderOptions;
use super::transcription::{PendingTranscription, transcribe};
use crate::http::UploadedFile;
use crate::{Error, Result};

mod sealed {
    use super::{Attachment, EmbeddingInput, UploadedFile};

    pub trait TextSealed {}
    impl TextSealed for str {}

    pub trait MediaSealed {}
    impl MediaSealed for UploadedFile {}
    impl MediaSealed for Attachment {}

    pub trait SliceSealed<T> {}
    impl<T> SliceSealed<T> for [T] {}
    impl<T, const N: usize> SliceSealed<T> for [T; N] {}

    pub trait EmbeddableSealed {}
    impl EmbeddableSealed for &str {}
    impl EmbeddableSealed for String {}
    impl EmbeddableSealed for UploadedFile {}
    impl EmbeddableSealed for &UploadedFile {}
    impl EmbeddableSealed for Attachment {}
    impl EmbeddableSealed for &Attachment {}
    impl EmbeddableSealed for EmbeddingInput {}
}

/// Ergonomic AI shortcuts chained onto strings (`&str`, `String`, `Cow<str>`, `Box<str>`).
pub trait AiText: sealed::TextSealed {
    /// Ask a single yes/no classification question about this text.
    ///
    /// Awaiting returns `Result<bool>` (using a `0.5` probability threshold by default). Chain
    /// `.if_true(...)`, `.if_false(...)`, `.threshold(...)`, `.provider(...)`, or `.answer()`
    /// before awaiting to customize the request or inspect probabilities.
    fn decide(&self, question: impl Into<String>) -> PendingDecision;

    /// Generate an embedding vector for this text.
    ///
    /// Returns a [`PendingEmbedding`] builder so you can chain `.dimensions(...)`, `.cache()`,
    /// `.for_query()`, `.for_document()`, or `.provider(...)` before awaiting.
    fn to_embedding(&self) -> PendingEmbedding;

    /// Generate an image using this text as the prompt.
    ///
    /// Returns a [`PendingImage`] builder so you can chain `.landscape()`, `.quality(...)`,
    /// `.attach(...)`, `.provider(...)`, or `.timeout(...)` before awaiting.
    fn to_image(&self) -> PendingImage;

    /// Synthesize spoken audio from this text.
    ///
    /// Returns a [`PendingAudio`] builder so you can chain `.female()`, `.male()`, `.voice(...)`,
    /// `.instructions(...)`, or `.provider(...)` before awaiting.
    fn to_audio(&self) -> PendingAudio;
}

impl AiText for str {
    fn decide(&self, question: impl Into<String>) -> PendingDecision {
        PendingDecision::new(self.to_owned(), question)
    }

    fn to_embedding(&self) -> PendingEmbedding {
        embed(self.to_owned())
    }

    fn to_image(&self) -> PendingImage {
        image(self.to_owned())
    }

    fn to_audio(&self) -> PendingAudio {
        audio(self.to_owned())
    }
}

/// Ergonomic AI shortcuts chained onto [`UploadedFile`] and [`Attachment`].
pub trait AiMedia: sealed::MediaSealed {
    /// Ask a single yes/no classification question about this file or attachment.
    ///
    /// Awaiting returns `Result<bool>` (using a `0.5` probability threshold by default).
    fn decide(&self, question: impl Into<String>) -> PendingDecision;

    /// Generate a multimodal embedding vector for this file or attachment.
    fn to_embedding(&self) -> PendingEmbedding;

    /// Transcribe spoken audio from this file or attachment.
    fn to_transcription(&self) -> PendingTranscription;
}

impl AiMedia for UploadedFile {
    fn decide(&self, question: impl Into<String>) -> PendingDecision {
        PendingDecision::new(self, question)
    }

    fn to_embedding(&self) -> PendingEmbedding {
        embed(self)
    }

    fn to_transcription(&self) -> PendingTranscription {
        transcribe(self)
    }
}

impl AiMedia for Attachment {
    fn decide(&self, question: impl Into<String>) -> PendingDecision {
        PendingDecision::new(self.clone(), question)
    }

    fn to_embedding(&self) -> PendingEmbedding {
        embed(self.clone())
    }

    fn to_transcription(&self) -> PendingTranscription {
        transcribe(self.clone())
    }
}

/// An item in a slice or `Vec` that can be chosen directly with `.decide(question, input)` without
/// calling `.by(...)`.
///
/// Implemented out of the box for string slices (`&str`), owned strings (`String`),
/// `(key, description)` pairs, and enums deriving [`Choice`](super::Choice).
pub trait ChoiceItem: Sync {
    /// The value returned when this item is selected.
    type Output: Send;

    /// Option identifier sent to the classification provider.
    fn choice_key(&self) -> String;

    /// Optional description explaining when to choose this option.
    fn choice_description(&self) -> Option<String> {
        None
    }

    /// Value returned when this item wins.
    fn choice_output(&self) -> Self::Output;
}

impl<'s> ChoiceItem for &'s str {
    type Output = &'s str;

    fn choice_key(&self) -> String {
        (*self).to_owned()
    }

    fn choice_output(&self) -> Self::Output {
        self
    }
}

impl ChoiceItem for String {
    type Output = String;

    fn choice_key(&self) -> String {
        self.clone()
    }

    fn choice_output(&self) -> Self::Output {
        self.clone()
    }
}

impl<'s> ChoiceItem for (&'s str, &str) {
    type Output = &'s str;

    fn choice_key(&self) -> String {
        self.0.to_owned()
    }

    fn choice_description(&self) -> Option<String> {
        (!self.1.is_empty()).then(|| self.1.to_owned())
    }

    fn choice_output(&self) -> Self::Output {
        self.0
    }
}

impl<'s> ChoiceItem for (&'s str, String) {
    type Output = &'s str;

    fn choice_key(&self) -> String {
        self.0.to_owned()
    }

    fn choice_description(&self) -> Option<String> {
        (!self.1.is_empty()).then(|| self.1.clone())
    }

    fn choice_output(&self) -> Self::Output {
        self.0
    }
}

impl ChoiceItem for (String, &str) {
    type Output = String;

    fn choice_key(&self) -> String {
        self.0.clone()
    }

    fn choice_description(&self) -> Option<String> {
        (!self.1.is_empty()).then(|| self.1.to_owned())
    }

    fn choice_output(&self) -> Self::Output {
        self.0.clone()
    }
}

impl ChoiceItem for (String, String) {
    type Output = String;

    fn choice_key(&self) -> String {
        self.0.clone()
    }

    fn choice_description(&self) -> Option<String> {
        (!self.1.is_empty()).then(|| self.1.clone())
    }

    fn choice_output(&self) -> Self::Output {
        self.0.clone()
    }
}

/// Choose a single item from a slice, array, or `Vec` using AI classification.
pub trait AiSlice<T>: sealed::SliceSealed<T> {
    /// Ask the classification model to pick one item from this collection given `question` and
    /// `input`.
    ///
    /// Collections of strings, `(key, description)` pairs, and `#[derive(ai::Choice)]` enums can
    /// be awaited directly. For models or custom structs, chain `.by(|item| &item.name)` (and
    /// optionally `.describe(|item| &item.description)`) before awaiting.
    fn decide(
        &self,
        question: impl Into<String>,
        input: impl Into<ClassificationInput>,
    ) -> PendingSliceDecision<'_, T, DirectChoice>;
}

impl<T> AiSlice<T> for [T] {
    fn decide(
        &self,
        question: impl Into<String>,
        input: impl Into<ClassificationInput>,
    ) -> PendingSliceDecision<'_, T, DirectChoice> {
        PendingSliceDecision::new(self, question, input)
    }
}

impl<T, const N: usize> AiSlice<T> for [T; N] {
    fn decide(
        &self,
        question: impl Into<String>,
        input: impl Into<ClassificationInput>,
    ) -> PendingSliceDecision<'_, T, DirectChoice> {
        PendingSliceDecision::new(self.as_slice(), question, input)
    }
}

/// Element type accepted by [`AiEmbeddings::to_embeddings`].
pub trait EmbeddableItem: sealed::EmbeddableSealed {
    /// Convert this element into an [`EmbeddingInput`].
    fn to_embedding_input(&self) -> EmbeddingInput;
}

impl EmbeddableItem for &str {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::text(*self)
    }
}

impl EmbeddableItem for String {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::text(self.as_str())
    }
}

impl EmbeddableItem for UploadedFile {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::from(self)
    }
}

impl EmbeddableItem for &UploadedFile {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::from(*self)
    }
}

impl EmbeddableItem for Attachment {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::attachment(self.clone())
    }
}

impl EmbeddableItem for &Attachment {
    fn to_embedding_input(&self) -> EmbeddingInput {
        EmbeddingInput::attachment((*self).clone())
    }
}

impl EmbeddableItem for EmbeddingInput {
    fn to_embedding_input(&self) -> EmbeddingInput {
        self.clone()
    }
}

/// Generate batch embeddings directly from a slice, array, or `Vec` of strings or media.
pub trait AiEmbeddings<T: EmbeddableItem>: sealed::SliceSealed<T> {
    /// Generate embeddings for every element in this collection in order.
    fn to_embeddings(&self) -> PendingEmbeddings;
}

impl<T: EmbeddableItem> AiEmbeddings<T> for [T] {
    fn to_embeddings(&self) -> PendingEmbeddings {
        embeddings(self.iter().map(EmbeddableItem::to_embedding_input))
    }
}

impl<T: EmbeddableItem, const N: usize> AiEmbeddings<T> for [T; N] {
    fn to_embeddings(&self) -> PendingEmbeddings {
        embeddings(self.iter().map(EmbeddableItem::to_embedding_input))
    }
}

/// Type-level marker for a choice decision that returns `Result<T>` directly.
#[derive(Debug, Clone, Copy)]
pub struct DirectChoice;

/// Type-level marker for a choice decision with a probability threshold that returns
/// `Result<Option<T>>`.
#[derive(Debug, Clone, Copy)]
pub struct ThresholdChoice;

/// Pending boolean decision returned by `.decide(question)` on strings, [`UploadedFile`], and
/// [`Attachment`].
///
/// Awaiting returns `Result<bool>` comparing the answer's probability against `threshold` (which
/// defaults to `0.5`). Call [`.answer()`](Self::answer) before awaiting to inspect the full
/// [`BooleanAnswer`](super::BooleanAnswer) and token usage instead.
#[must_use = "a pending decision does nothing unless it's awaited"]
pub struct PendingDecision {
    inner: PendingClassification,
    question: BooleanQuestion,
    threshold: f64,
}

impl fmt::Debug for PendingDecision {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingDecision")
            .field("question", &self.question)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl PendingDecision {
    fn new(input: impl Into<ClassificationInput>, question: impl Into<String>) -> Self {
        Self {
            inner: classify(input),
            question: BooleanQuestion::new(question),
            threshold: 0.5,
        }
    }

    /// Describe what qualifies as a `true` ("yes") answer.
    pub fn if_true(mut self, description: impl Into<String>) -> Self {
        self.question = self.question.true_description(description);
        self
    }

    /// Describe what qualifies as a `false` ("no") answer.
    pub fn if_false(mut self, description: impl Into<String>) -> Self {
        self.question = self.question.false_description(description);
        self
    }

    /// Require at least `threshold` probability (`0.0..=1.0`, default `0.5`) to return `true`.
    pub fn threshold(mut self, threshold: f64) -> Self {
        self.threshold = threshold;
        self
    }

    /// Attach a media file (image, PDF, or upload) alongside the input.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files alongside the input.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input.
    pub fn context(mut self, value: &impl Serialize) -> Self {
        self.inner = self.inner.context(value);
        self
    }

    /// Choose a provider by name, runtime config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.inner = self.inner.provider(provider);
        self
    }

    /// Override the classification model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.model(model);
        self
    }

    /// Set a timeout for this call, such as `10.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Add a per-request HTTP header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.header(name, value);
        self
    }

    /// Add multiple per-request HTTP headers.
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

    /// Return the full [`PendingSingleClassification<BooleanAnswer>`] instead of a plain `bool`,
    /// exposing `probability`, `confidence`, and token `usage`.
    pub fn answer(self) -> PendingSingleClassification<BooleanAnswer> {
        self.inner.decide(self.question)
    }
}

impl IntoFuture for PendingDecision {
    type Output = Result<bool>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let threshold = self.threshold;
        let pending = self.answer();
        Box::pin(async move {
            let response = pending.await?;
            Ok(response.is_true_above(threshold))
        })
    }
}

/// Pending collection decision returned by `.decide(question, input)` on slices, arrays, and
/// `Vec<T>`.
#[must_use = "a pending decision does nothing unless it's awaited"]
pub struct PendingSliceDecision<'a, T, Mode = DirectChoice> {
    items: &'a [T],
    question: String,
    inner: PendingClassification,
    descriptions: Option<Vec<Option<String>>>,
    threshold: Option<f64>,
    _mode: PhantomData<Mode>,
}

impl<T, Mode> fmt::Debug for PendingSliceDecision<'_, T, Mode> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingSliceDecision")
            .field("items", &self.items.len())
            .field("question", &self.question)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl<'a, T, Mode> PendingSliceDecision<'a, T, Mode> {
    fn new(items: &'a [T], question: impl Into<String>, input: impl Into<ClassificationInput>) -> Self {
        Self {
            items,
            question: question.into(),
            inner: classify(input),
            descriptions: None,
            threshold: None,
            _mode: PhantomData,
        }
    }

    /// Name each item with a key closure (for models or custom structs), returning a
    /// [`PendingByDecision`] that resolves to `&T` (or `Option<&T>` with `.threshold(...)`).
    pub fn by<F, S>(self, key: F) -> PendingByDecision<'a, T, Mode>
    where
        F: Fn(&T) -> S,
        S: AsRef<str>,
    {
        let keys: Vec<String> = self.items.iter().map(|item| key(item).as_ref().to_owned()).collect();
        PendingByDecision {
            items: self.items,
            keys,
            descriptions: self.descriptions,
            question: self.question,
            inner: self.inner,
            threshold: self.threshold,
            _mode: PhantomData,
        }
    }

    /// Provide per-item descriptive criteria to help the model distinguish options.
    pub fn describe<F, S>(mut self, describe: F) -> Self
    where
        F: Fn(&T) -> S,
        S: AsRef<str>,
    {
        let descriptions = self
            .items
            .iter()
            .map(|item| {
                let text = describe(item).as_ref().to_owned();
                (!text.is_empty()).then_some(text)
            })
            .collect();
        self.descriptions = Some(descriptions);
        self
    }

    /// Require at least `threshold` probability (`0.0..=1.0`) for the winning option; otherwise
    /// resolve to `Ok(None)`.
    pub fn threshold(self, threshold: f64) -> PendingSliceDecision<'a, T, ThresholdChoice> {
        PendingSliceDecision {
            items: self.items,
            question: self.question,
            inner: self.inner,
            descriptions: self.descriptions,
            threshold: Some(threshold),
            _mode: PhantomData,
        }
    }

    /// Attach a media file alongside the input.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files alongside the input.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input.
    pub fn context(mut self, value: &impl Serialize) -> Self {
        self.inner = self.inner.context(value);
        self
    }

    /// Choose a provider by name, runtime config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.inner = self.inner.provider(provider);
        self
    }

    /// Override the classification model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.model(model);
        self
    }

    /// Set a timeout for this call, such as `10.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Add a per-request HTTP header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.header(name, value);
        self
    }

    /// Add multiple per-request HTTP headers.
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
}

impl<T: ChoiceItem, Mode> PendingSliceDecision<'_, T, Mode> {
    fn build_options(&self) -> Vec<ChoiceOption> {
        self.items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let key = item.choice_key();
                let description = self
                    .descriptions
                    .as_ref()
                    .and_then(|list| list.get(index).cloned().flatten())
                    .or_else(|| item.choice_description());
                match description {
                    Some(desc) => ChoiceOption::described(key, desc),
                    None => ChoiceOption::new(key),
                }
            })
            .collect()
    }

    /// Return the full [`PendingSingleClassification<ChoiceAnswer<String>>`] exposing all option
    /// probabilities, confidence, and token usage.
    pub fn answer(self) -> PendingSingleClassification<ChoiceAnswer<String>> {
        let options = self.build_options();
        self.inner.choose(self.question, options)
    }
}

impl<'a, T: ChoiceItem> IntoFuture for PendingSliceDecision<'a, T, DirectChoice> {
    type Output = Result<T::Output>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let items = self.items;
        let options = self.build_options();
        let keys: Vec<String> = options.iter().map(|opt| opt.key.clone()).collect();
        let pending = self.inner.choose(self.question, options);
        Box::pin(async move {
            if items.len() < 2 {
                return Err(Error::msg("choosing from a collection requires at least two items"));
            }
            let response = pending.await?;
            let index = keys.iter().position(|k| k == &response.choice).ok_or_else(|| {
                Error::msg(format!(
                    "classification provider returned option `{}`, which isn't in the provided collection",
                    response.choice
                ))
            })?;
            Ok(items[index].choice_output())
        })
    }
}

impl<'a, T: ChoiceItem> IntoFuture for PendingSliceDecision<'a, T, ThresholdChoice> {
    type Output = Result<Option<T::Output>>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let items = self.items;
        let threshold = self.threshold.unwrap_or(0.0);
        let options = self.build_options();
        let keys: Vec<String> = options.iter().map(|opt| opt.key.clone()).collect();
        let pending = self.inner.choose(self.question, options);
        Box::pin(async move {
            if items.len() < 2 {
                return Err(Error::msg("choosing from a collection requires at least two items"));
            }
            let response = pending.await?;
            if response.probability < threshold {
                return Ok(None);
            }
            let index = keys.iter().position(|k| k == &response.choice).ok_or_else(|| {
                Error::msg(format!(
                    "classification provider returned option `{}`, which isn't in the provided collection",
                    response.choice
                ))
            })?;
            Ok(Some(items[index].choice_output()))
        })
    }
}

/// Pending decision over a slice of arbitrary models or structs, created by
/// [`PendingSliceDecision::by`].
#[must_use = "a pending decision does nothing unless it's awaited"]
pub struct PendingByDecision<'a, T, Mode = DirectChoice> {
    items: &'a [T],
    keys: Vec<String>,
    descriptions: Option<Vec<Option<String>>>,
    question: String,
    inner: PendingClassification,
    threshold: Option<f64>,
    _mode: PhantomData<Mode>,
}

impl<T, Mode> fmt::Debug for PendingByDecision<'_, T, Mode> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingByDecision")
            .field("items", &self.items.len())
            .field("question", &self.question)
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl<'a, T, Mode> PendingByDecision<'a, T, Mode> {
    /// Provide per-item descriptive criteria to help the model distinguish options.
    pub fn describe<F, S>(mut self, describe: F) -> Self
    where
        F: Fn(&T) -> S,
        S: AsRef<str>,
    {
        let descriptions = self
            .items
            .iter()
            .map(|item| {
                let text = describe(item).as_ref().to_owned();
                (!text.is_empty()).then_some(text)
            })
            .collect();
        self.descriptions = Some(descriptions);
        self
    }

    /// Require at least `threshold` probability (`0.0..=1.0`) for the winning item; otherwise
    /// resolve to `Ok(None)`.
    pub fn threshold(self, threshold: f64) -> PendingByDecision<'a, T, ThresholdChoice> {
        PendingByDecision {
            items: self.items,
            keys: self.keys,
            descriptions: self.descriptions,
            question: self.question,
            inner: self.inner,
            threshold: Some(threshold),
            _mode: PhantomData,
        }
    }

    /// Attach a media file alongside the input.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files alongside the input.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input.
    pub fn context(mut self, value: &impl Serialize) -> Self {
        self.inner = self.inner.context(value);
        self
    }

    /// Choose a provider by name, runtime config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.inner = self.inner.provider(provider);
        self
    }

    /// Override the classification model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.model(model);
        self
    }

    /// Set a timeout for this call, such as `10.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Add a per-request HTTP header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.header(name, value);
        self
    }

    /// Add multiple per-request HTTP headers.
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

    fn build_options(&self) -> Vec<ChoiceOption> {
        self.keys
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let description = self
                    .descriptions
                    .as_ref()
                    .and_then(|list| list.get(index).cloned().flatten());
                match description {
                    Some(desc) => ChoiceOption::described(key.clone(), desc),
                    None => ChoiceOption::new(key.clone()),
                }
            })
            .collect()
    }

    /// Return the full [`PendingSingleClassification<ChoiceAnswer<String>>`] exposing all option
    /// probabilities, confidence, and token usage.
    pub fn answer(self) -> PendingSingleClassification<ChoiceAnswer<String>> {
        let options = self.build_options();
        self.inner.choose(self.question, options)
    }
}

impl<'a, T: Sync> IntoFuture for PendingByDecision<'a, T, DirectChoice> {
    type Output = Result<&'a T>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let items = self.items;
        let options = self.build_options();
        let keys = self.keys;
        let pending = self.inner.choose(self.question, options);
        Box::pin(async move {
            if items.len() < 2 {
                return Err(Error::msg("choosing from a collection requires at least two items"));
            }
            let response = pending.await?;
            let index = keys.iter().position(|k| k == &response.choice).ok_or_else(|| {
                Error::msg(format!(
                    "classification provider returned option `{}`, which isn't in the provided collection",
                    response.choice
                ))
            })?;
            Ok(&items[index])
        })
    }
}

impl<'a, T: Sync> IntoFuture for PendingByDecision<'a, T, ThresholdChoice> {
    type Output = Result<Option<&'a T>>;
    type IntoFuture = BoxFuture<'a, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let items = self.items;
        let threshold = self.threshold.unwrap_or(0.0);
        let options = self.build_options();
        let keys = self.keys;
        let pending = self.inner.choose(self.question, options);
        Box::pin(async move {
            if items.len() < 2 {
                return Err(Error::msg("choosing from a collection requires at least two items"));
            }
            let response = pending.await?;
            if response.probability < threshold {
                return Ok(None);
            }
            let index = keys.iter().position(|k| k == &response.choice).ok_or_else(|| {
                Error::msg(format!(
                    "classification provider returned option `{}`, which isn't in the provided collection",
                    response.choice
                ))
            })?;
            Ok(Some(&items[index]))
        })
    }
}

/// Pending decision over a [`Choice`] enum, returned by `MyEnum::decide(question, input)`.
#[must_use = "a pending decision does nothing unless it's awaited"]
pub struct PendingEnumDecision<E, Mode = DirectChoice> {
    inner: PendingSingleClassification<ChoiceAnswer<E>>,
    threshold: Option<f64>,
    _mode: PhantomData<Mode>,
}

impl<E, Mode> fmt::Debug for PendingEnumDecision<E, Mode> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingEnumDecision")
            .field("threshold", &self.threshold)
            .finish_non_exhaustive()
    }
}

impl<E: Choice, Mode> PendingEnumDecision<E, Mode> {
    pub(crate) fn new(question: impl Into<String>, input: impl Into<ClassificationInput>) -> Self {
        Self {
            inner: classify(input).choose_enum::<E>(question),
            threshold: None,
            _mode: PhantomData,
        }
    }

    /// Require at least `threshold` probability (`0.0..=1.0`) for the winning variant; otherwise
    /// resolve to `Ok(None)`.
    pub fn threshold(self, threshold: f64) -> PendingEnumDecision<E, ThresholdChoice> {
        PendingEnumDecision {
            inner: self.inner,
            threshold: Some(threshold),
            _mode: PhantomData,
        }
    }

    /// Attach a media file alongside the input.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files alongside the input.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input.
    pub fn context(mut self, value: &impl Serialize) -> Self {
        self.inner = self.inner.context(value);
        self
    }

    /// Choose a provider by name, runtime config, or failover list.
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.inner = self.inner.provider(provider);
        self
    }

    /// Override the classification model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.inner = self.inner.model(model);
        self
    }

    /// Set a timeout for this call, such as `10.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.inner = self.inner.timeout(timeout);
        self
    }

    /// Add a per-request HTTP header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.inner = self.inner.header(name, value);
        self
    }

    /// Add multiple per-request HTTP headers.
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

    /// Return the full [`PendingSingleClassification<ChoiceAnswer<E>>`] exposing all option
    /// probabilities, confidence, and token usage.
    pub fn answer(self) -> PendingSingleClassification<ChoiceAnswer<E>> {
        self.inner
    }
}

impl<E: Choice + Send + 'static> IntoFuture for PendingEnumDecision<E, DirectChoice> {
    type Output = Result<E>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let pending = self.inner;
        Box::pin(async move { Ok(pending.await?.output.choice) })
    }
}

impl<E: Choice + Send + 'static> IntoFuture for PendingEnumDecision<E, ThresholdChoice> {
    type Output = Result<Option<E>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let threshold = self.threshold.unwrap_or(0.0);
        let pending = self.inner;
        Box::pin(async move {
            let response = pending.await?;
            if response.probability < threshold {
                Ok(None)
            } else {
                Ok(Some(response.output.choice))
            }
        })
    }
}

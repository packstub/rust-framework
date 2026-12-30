//! Structured classification and decision-making using dedicated "System One" decision models
//! (Cloudflare Clef 2 via Laravel Cloud, TypeSafe Jev, and Google Gemini Decision models).
//!
//! Evaluates one or many typed questions (`Boolean`, `Choice`, `Score`) against shared text,
//! JSON, or multimodal input in a single forward pass, returning calibrated probabilities and
//! confidence scores.

use std::collections::BTreeMap;
use std::fmt;
use std::future::IntoFuture;
use std::marker::PhantomData;
use std::ops::Deref;
use std::time::Duration;

use futures_util::future::BoxFuture;
use jiff::ZonedDateTimeArithmetic;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::Instrument as _;

use super::classification_fake::RecordedClassification;
use super::events;
use super::ext::{DirectChoice, PendingEnumDecision};
use super::message::{Attachment, Usage};
use super::provider::{IntoProvider, ProviderTarget, Registry};
use super::step::ProviderOptions;
use crate::clock::exact_duration;
use crate::{Error, Result};

/// Input state evaluated by a classification model: plain text, structured JSON, or multimodal
/// content combining state with media [`Attachment`]s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClassificationInput {
    /// Plain text string.
    Text {
        /// The text to evaluate.
        text: String,
    },
    /// Structured JSON payload (object, array, or scalar).
    Json {
        /// The JSON state to evaluate.
        value: Value,
    },
    /// Multimodal input combining optional text or JSON state with one or more [`Attachment`]s.
    Multimodal {
        /// Optional accompanying text or structured JSON state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<Value>,
        /// Media attachments (images, PDFs, audio, or video) evaluated alongside the state.
        attachments: Vec<Attachment>,
    },
}

impl ClassificationInput {
    /// Create a plain-text classification input.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Create a structured JSON classification input from any [`Serialize`] value.
    ///
    /// # Errors
    ///
    /// Returns an error if `value` cannot be serialized to JSON.
    pub fn json(value: &impl Serialize) -> Result<Self> {
        let value =
            serde_json::to_value(value).map_err(|error| Error::msg(format!("failed to serialize state: {error}")))?;
        Ok(Self::Json { value })
    }

    /// Create an attachment-only classification input.
    #[must_use]
    pub fn attachment(attachment: impl Into<Attachment>) -> Self {
        Self::Multimodal {
            state: None,
            attachments: vec![attachment.into()],
        }
    }

    /// Create a multimodal classification input combining text and attachments.
    #[must_use]
    pub fn multimodal(text: impl Into<String>, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        let text = text.into();
        Self::Multimodal {
            state: (!text.is_empty()).then_some(Value::String(text)),
            attachments: attachments.into_iter().map(Into::into).collect(),
        }
    }

    /// Return the text payload if this input carries plain text.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text.as_str()),
            Self::Json { value } => value.as_str(),
            Self::Multimodal { state, .. } => state.as_ref().and_then(Value::as_str),
        }
    }

    /// Return the JSON state representation, if any.
    #[must_use]
    pub fn state_value(&self) -> Option<Value> {
        match self {
            Self::Text { text } => Some(Value::String(text.clone())),
            Self::Json { value } => Some(value.clone()),
            Self::Multimodal { state, .. } => state.clone(),
        }
    }

    /// All attachments on this input.
    #[must_use]
    pub fn attachments(&self) -> &[Attachment] {
        match self {
            Self::Text { .. } | Self::Json { .. } => &[],
            Self::Multimodal { attachments, .. } => attachments,
        }
    }

    /// Whether this input contains any media attachments.
    #[must_use]
    pub fn is_multimodal(&self) -> bool {
        !self.attachments().is_empty()
    }

    /// Whether the text or serialized JSON representation of this input contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        match self {
            Self::Text { text } => text.contains(needle),
            Self::Json { value } => match value.as_str() {
                Some(s) => s.contains(needle),
                None => value.to_string().contains(needle),
            },
            Self::Multimodal { state, .. } => state.as_ref().is_some_and(|value| match value.as_str() {
                Some(s) => s.contains(needle),
                None => value.to_string().contains(needle),
            }),
        }
    }

    pub(crate) fn push_attachment(&mut self, attachment: Attachment) {
        match self {
            Self::Text { text } => {
                let state = (!text.is_empty()).then(|| Value::String(std::mem::take(text)));
                *self = Self::Multimodal {
                    state,
                    attachments: vec![attachment],
                };
            }
            Self::Json { value } => {
                let state = Some(std::mem::replace(value, Value::Null));
                *self = Self::Multimodal {
                    state,
                    attachments: vec![attachment],
                };
            }
            Self::Multimodal { attachments, .. } => attachments.push(attachment),
        }
    }

    pub(crate) fn merge_context(&mut self, context: Value) {
        let merge_state = |existing: Option<Value>, ctx: Value| -> Value {
            match existing {
                None => ctx,
                Some(Value::String(text)) => serde_json::json!({
                    "input": text,
                    "context": ctx,
                }),
                Some(Value::Object(mut obj)) => {
                    obj.insert("context".into(), ctx);
                    Value::Object(obj)
                }
                Some(other) => serde_json::json!({
                    "input": other,
                    "context": ctx,
                }),
            }
        };

        match self {
            Self::Text { text } => {
                let existing = (!text.is_empty()).then(|| Value::String(std::mem::take(text)));
                *self = Self::Json {
                    value: merge_state(existing, context),
                };
            }
            Self::Json { value } => {
                let existing = Some(std::mem::replace(value, Value::Null));
                *value = merge_state(existing, context);
            }
            Self::Multimodal { state, .. } => {
                let existing = state.take();
                *state = Some(merge_state(existing, context));
            }
        }
    }

    pub(crate) async fn resolve(&mut self) -> Result<()> {
        if let Self::Multimodal { attachments, .. } = self {
            for attachment in attachments {
                attachment.resolve().await?;
            }
        }
        Ok(())
    }
}

impl From<&str> for ClassificationInput {
    fn from(value: &str) -> Self {
        Self::text(value)
    }
}

impl From<String> for ClassificationInput {
    fn from(value: String) -> Self {
        Self::text(value)
    }
}

impl From<&String> for ClassificationInput {
    fn from(value: &String) -> Self {
        Self::text(value.as_str())
    }
}

impl From<Value> for ClassificationInput {
    fn from(value: Value) -> Self {
        Self::Json { value }
    }
}

impl From<Attachment> for ClassificationInput {
    fn from(attachment: Attachment) -> Self {
        Self::attachment(attachment)
    }
}

impl From<crate::http::UploadedFile> for ClassificationInput {
    fn from(upload: crate::http::UploadedFile) -> Self {
        Self::attachment(Attachment::from_upload(&upload))
    }
}

impl From<&crate::http::UploadedFile> for ClassificationInput {
    fn from(upload: &crate::http::UploadedFile) -> Self {
        Self::attachment(Attachment::from_upload(upload))
    }
}

/// One selectable option in a [`Question::Choice`] question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChoiceOption {
    /// Option identifier returned in [`ChoiceAnswer::choice`].
    pub key: String,
    /// Optional human-readable criteria describing when to choose this option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl ChoiceOption {
    /// Create a choice option with only a key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            description: None,
        }
    }

    /// Create a choice option with a key and descriptive criteria.
    #[must_use]
    pub fn described(key: impl Into<String>, description: impl Into<String>) -> Self {
        let description = description.into();
        Self {
            key: key.into(),
            description: (!description.is_empty()).then_some(description),
        }
    }
}

/// Conversion into a list of [`ChoiceOption`]s accepted by `.choice(..)` and `.choose(..)`.
pub trait IntoChoiceOptions {
    /// Convert this value into choice options.
    fn into_choice_options(self) -> Vec<ChoiceOption>;
}

impl IntoChoiceOptions for Vec<ChoiceOption> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self
    }
}

impl<const N: usize> IntoChoiceOptions for [ChoiceOption; N] {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter().collect()
    }
}

impl<const N: usize> IntoChoiceOptions for [&str; N] {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter().map(ChoiceOption::new).collect()
    }
}

impl IntoChoiceOptions for &[&str] {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.iter().copied().map(ChoiceOption::new).collect()
    }
}

impl IntoChoiceOptions for Vec<&str> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter().map(ChoiceOption::new).collect()
    }
}

impl IntoChoiceOptions for Vec<String> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter().map(ChoiceOption::new).collect()
    }
}

impl<const N: usize> IntoChoiceOptions for [(&str, &str); N] {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter()
            .map(|(key, desc)| ChoiceOption::described(key, desc))
            .collect()
    }
}

impl IntoChoiceOptions for &[(&str, &str)] {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.iter()
            .copied()
            .map(|(key, desc)| ChoiceOption::described(key, desc))
            .collect()
    }
}

impl IntoChoiceOptions for Vec<(&str, &str)> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter()
            .map(|(key, desc)| ChoiceOption::described(key, desc))
            .collect()
    }
}

impl IntoChoiceOptions for Vec<(String, String)> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter()
            .map(|(key, desc)| ChoiceOption::described(key, desc))
            .collect()
    }
}

impl IntoChoiceOptions for BTreeMap<String, String> {
    fn into_choice_options(self) -> Vec<ChoiceOption> {
        self.into_iter()
            .map(|(key, desc)| ChoiceOption::described(key, desc))
            .collect()
    }
}

/// Conversion into ordered rubric levels accepted by `.score(..)` and `.rate(..)`.
pub trait IntoScoreLevels {
    /// Convert this value into ordered rubric level descriptions, lowest first.
    fn into_score_levels(self) -> Vec<String>;
}

impl<const N: usize> IntoScoreLevels for [&str; N] {
    fn into_score_levels(self) -> Vec<String> {
        self.into_iter().map(str::to_owned).collect()
    }
}

impl IntoScoreLevels for &[&str] {
    fn into_score_levels(self) -> Vec<String> {
        self.iter().map(|s| (*s).to_owned()).collect()
    }
}

impl IntoScoreLevels for Vec<&str> {
    fn into_score_levels(self) -> Vec<String> {
        self.into_iter().map(str::to_owned).collect()
    }
}

impl IntoScoreLevels for Vec<String> {
    fn into_score_levels(self) -> Vec<String> {
        self
    }
}

impl IntoScoreLevels for usize {
    fn into_score_levels(self) -> Vec<String> {
        (1..=self).map(|n| n.to_string()).collect()
    }
}

impl IntoScoreLevels for u8 {
    fn into_score_levels(self) -> Vec<String> {
        usize::from(self).into_score_levels()
    }
}

/// One typed question asked of a classification model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Question {
    /// Yes/no binary question returning a calibrated probability.
    Boolean {
        /// Prompt describing the condition to evaluate.
        instructions: String,
        /// Optional description of what counts as `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        true_description: Option<String>,
        /// Optional description of what counts as `false`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        false_description: Option<String>,
    },
    /// Mutually exclusive single-select question over `options`.
    Choice {
        /// Prompt describing how to choose among `options`.
        instructions: String,
        /// Allowed options (at least 2).
        options: Vec<ChoiceOption>,
    },
    /// Ordered rubric rating question, lowest level first.
    Score {
        /// Prompt describing what quality to rate.
        instructions: String,
        /// Ordered rubric level labels/descriptions, lowest first (at least 2).
        levels: Vec<String>,
    },
}

/// Builder for a yes/no [`Question::Boolean`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BooleanQuestion {
    instructions: String,
    true_description: Option<String>,
    false_description: Option<String>,
}

impl BooleanQuestion {
    /// Create a yes/no question with `instructions`.
    #[must_use]
    pub fn new(instructions: impl Into<String>) -> Self {
        Self {
            instructions: instructions.into(),
            true_description: None,
            false_description: None,
        }
    }

    /// Describe what qualifies as a `true` answer.
    #[must_use]
    pub fn true_description(mut self, description: impl Into<String>) -> Self {
        let description = description.into();
        self.true_description = (!description.is_empty()).then_some(description);
        self
    }

    /// Describe what qualifies as a `false` answer.
    #[must_use]
    pub fn false_description(mut self, description: impl Into<String>) -> Self {
        let description = description.into();
        self.false_description = (!description.is_empty()).then_some(description);
        self
    }
}

impl From<&str> for BooleanQuestion {
    fn from(instructions: &str) -> Self {
        Self::new(instructions)
    }
}

impl From<String> for BooleanQuestion {
    fn from(instructions: String) -> Self {
        Self::new(instructions)
    }
}

impl From<&String> for BooleanQuestion {
    fn from(instructions: &String) -> Self {
        Self::new(instructions)
    }
}

impl From<BooleanQuestion> for Question {
    fn from(question: BooleanQuestion) -> Self {
        Self::Boolean {
            instructions: question.instructions,
            true_description: question.true_description,
            false_description: question.false_description,
        }
    }
}

/// Builder for a single-select [`Question::Choice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceQuestion {
    instructions: String,
    options: Vec<ChoiceOption>,
}

impl ChoiceQuestion {
    /// Create a single-select question with `instructions` and allowed `options`.
    #[must_use]
    pub fn new(instructions: impl Into<String>, options: impl IntoChoiceOptions) -> Self {
        Self {
            instructions: instructions.into(),
            options: options.into_choice_options(),
        }
    }

    /// Create a single-select question whose options come from a [`Choice`] enum.
    #[must_use]
    pub fn for_enum<E: Choice>(instructions: impl Into<String>) -> Self {
        Self {
            instructions: instructions.into(),
            options: E::options(),
        }
    }
}

impl From<ChoiceQuestion> for Question {
    fn from(question: ChoiceQuestion) -> Self {
        Self::Choice {
            instructions: question.instructions,
            options: question.options,
        }
    }
}

/// Builder for an ordered rubric [`Question::Score`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoreQuestion {
    instructions: String,
    levels: Vec<String>,
}

impl ScoreQuestion {
    /// Create a rubric rating question with `instructions` and ordered `levels` (lowest first).
    #[must_use]
    pub fn new(instructions: impl Into<String>, levels: impl IntoScoreLevels) -> Self {
        Self {
            instructions: instructions.into(),
            levels: levels.into_score_levels(),
        }
    }
}

impl From<ScoreQuestion> for Question {
    fn from(question: ScoreQuestion) -> Self {
        Self::Score {
            instructions: question.instructions,
            levels: question.levels,
        }
    }
}

/// Calibrated answer to a yes/no [`Question::Boolean`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BooleanAnswer {
    /// `true` when [`probability`](Self::probability) is at least `0.5`.
    pub value: bool,
    /// Calibrated probability that the answer is `true` (`0.0..=1.0`).
    pub probability: f64,
    /// Confidence score (`0.0..=1.0`), reported by the provider or derived as `|2p - 1|`.
    pub confidence: f64,
}

impl BooleanAnswer {
    /// Construct a [`BooleanAnswer`] from a `true` probability (`0.0..=1.0`) and optional provider
    /// confidence.
    #[must_use]
    pub fn new(probability: f64, confidence: Option<f64>) -> Self {
        let probability = probability.clamp(0.0, 1.0);
        let confidence = confidence.map_or_else(|| (2.0 * probability - 1.0).abs(), |c| c.clamp(0.0, 1.0));
        Self {
            value: probability >= 0.5,
            probability,
            confidence,
        }
    }

    /// Whether the answer is `true` (`probability >= 0.5`).
    #[must_use]
    pub const fn is_true(&self) -> bool {
        self.value
    }

    /// Whether the answer is `false` (`probability < 0.5`).
    #[must_use]
    pub const fn is_false(&self) -> bool {
        !self.value
    }

    /// Whether `probability >= threshold`.
    #[must_use]
    pub fn is_true_above(&self, threshold: f64) -> bool {
        self.probability >= threshold
    }

    /// Whether `1.0 - probability >= threshold`.
    #[must_use]
    pub fn is_false_above(&self, threshold: f64) -> bool {
        (1.0 - self.probability) >= threshold
    }

    /// Whether `confidence >= threshold`.
    #[must_use]
    pub fn is_confident(&self, threshold: f64) -> bool {
        self.confidence >= threshold
    }
}

/// Calibrated answer to a single-select [`Question::Choice`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceAnswer<T = String> {
    /// The highest-probability option selected by the model.
    pub choice: T,
    /// Probability assigned to [`choice`](Self::choice) (`0.0..=1.0`).
    pub probability: f64,
    /// Confidence score (`0.0..=1.0`).
    pub confidence: f64,
    /// Full normalized probability distribution across all allowed option keys.
    pub probabilities: BTreeMap<String, f64>,
}

impl<T> ChoiceAnswer<T> {
    /// Probability assigned to a specific option key, if present.
    #[must_use]
    pub fn probability_of(&self, key: &str) -> Option<f64> {
        self.probabilities.get(key).copied()
    }

    /// Whether `confidence >= threshold`.
    #[must_use]
    pub fn is_confident(&self, threshold: f64) -> bool {
        self.confidence >= threshold
    }

    /// Map the winning [`choice`](Self::choice) into a typed enum or custom type.
    ///
    /// # Errors
    ///
    /// Propagates any conversion error returned by `f`.
    pub fn try_map<U>(self, f: impl FnOnce(T) -> Result<U>) -> Result<ChoiceAnswer<U>> {
        Ok(ChoiceAnswer {
            choice: f(self.choice)?,
            probability: self.probability,
            confidence: self.confidence,
            probabilities: self.probabilities,
        })
    }
}

impl<T: Choice> ChoiceAnswer<T> {
    /// Probability assigned to a specific enum variant.
    #[must_use]
    pub fn probability_for(&self, option: &T) -> Option<f64> {
        self.probability_of(option.choice_key())
    }
}

/// Calibrated answer to an ordered rubric [`Question::Score`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreAnswer {
    /// Probability-weighted expected score on the rubric's `0..=(levels - 1)` scale.
    pub score: f64,
    /// Confidence score (`0.0..=1.0`).
    pub confidence: f64,
    /// Per-level probabilities ordered from lowest to highest level.
    pub probabilities: Vec<f64>,
    /// Rubric level labels ordered from lowest to highest level.
    pub legend: Vec<String>,
}

impl ScoreAnswer {
    /// Expected score normalized into `0.0..=1.0` (`score / (levels - 1)`).
    #[must_use]
    pub fn normalized(&self) -> f64 {
        let count = self.probabilities.len().max(self.legend.len());
        if count >= 2 {
            (self.score / (count - 1) as f64).clamp(0.0, 1.0)
        } else {
            self.score.clamp(0.0, 1.0)
        }
    }

    /// Whether `score >= threshold` on the raw rubric scale.
    #[must_use]
    pub fn meets(&self, threshold: f64) -> bool {
        self.score >= threshold
    }

    /// Whether [`normalized`](Self::normalized) is at least `threshold` (`0.0..=1.0`).
    #[must_use]
    pub fn meets_normalized(&self, threshold: f64) -> bool {
        self.normalized() >= threshold
    }

    /// Whether `confidence >= threshold`.
    #[must_use]
    pub fn is_confident(&self, threshold: f64) -> bool {
        self.confidence >= threshold
    }

    /// Zero-based index of the highest-probability rubric level, if probabilities were returned.
    #[must_use]
    pub fn top_level(&self) -> Option<usize> {
        self.probabilities
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(idx, _)| idx)
    }

    /// Label of the highest-probability rubric level, if both probabilities and legend are present.
    #[must_use]
    pub fn top_label(&self) -> Option<&str> {
        self.top_level()
            .and_then(|idx| self.legend.get(idx))
            .map(String::as_str)
    }
}

/// One typed answer in a [`ClassificationAnswers`] map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClassificationAnswer {
    /// Answer to a yes/no question.
    Boolean(BooleanAnswer),
    /// Answer to a single-select choice question.
    Choice(ChoiceAnswer<String>),
    /// Answer to an ordered rubric score question.
    Score(ScoreAnswer),
}

/// Collection of named classification answers returned by [`classify`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClassificationAnswers {
    answers: BTreeMap<String, ClassificationAnswer>,
}

impl ClassificationAnswers {
    /// Create an empty answer map.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert one named answer.
    pub fn insert(&mut self, key: impl Into<String>, answer: ClassificationAnswer) {
        self.answers.insert(key.into(), answer);
    }

    /// Look up the raw [`ClassificationAnswer`] for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&ClassificationAnswer> {
        self.answers.get(key)
    }

    /// Read a [`BooleanAnswer`] by question key.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` is missing or was not a boolean question.
    pub fn boolean(&self, key: &str) -> Result<&BooleanAnswer> {
        match self.answers.get(key) {
            Some(ClassificationAnswer::Boolean(answer)) => Ok(answer),
            Some(_) => Err(Error::msg(format!("classification answer `{key}` is not a boolean"))),
            None => Err(Error::msg(format!("missing classification answer `{key}`"))),
        }
    }

    /// Read a [`ChoiceAnswer`] by question key.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` is missing or was not a choice question.
    pub fn choice(&self, key: &str) -> Result<&ChoiceAnswer<String>> {
        match self.answers.get(key) {
            Some(ClassificationAnswer::Choice(answer)) => Ok(answer),
            Some(_) => Err(Error::msg(format!("classification answer `{key}` is not a choice"))),
            None => Err(Error::msg(format!("missing classification answer `{key}`"))),
        }
    }

    /// Read a [`ChoiceAnswer`] by question key and parse its winning choice into `T`.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` is missing, is not a choice answer, or cannot be parsed as `T`.
    pub fn choice_as<T: Choice>(&self, key: &str) -> Result<ChoiceAnswer<T>> {
        self.choice(key)?.clone().try_map(|k| T::from_choice_key(&k))
    }

    /// Read a [`ScoreAnswer`] by question key.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` is missing or was not a score question.
    pub fn score(&self, key: &str) -> Result<&ScoreAnswer> {
        match self.answers.get(key) {
            Some(ClassificationAnswer::Score(answer)) => Ok(answer),
            Some(_) => Err(Error::msg(format!("classification answer `{key}` is not a score"))),
            None => Err(Error::msg(format!("missing classification answer `{key}`"))),
        }
    }

    /// Number of answers in this map.
    #[must_use]
    pub fn len(&self) -> usize {
        self.answers.len()
    }

    /// Whether no answers were returned.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.answers.is_empty()
    }

    /// Iterate over `(key, answer)` pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &ClassificationAnswer)> {
        self.answers.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// Response returned by awaiting [`classify`] or [`classify_as`].
///
/// Derefs to `output`, so `response.boolean("is_urgent")`, `response.is_true_above(0.8)`, or
/// `response.department` work directly on the response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassificationResponse<T = ClassificationAnswers> {
    /// Structured answer(s) returned by the classification model.
    pub output: T,
    /// Token usage reported by the provider (decision models produce `0` output tokens).
    pub usage: Usage,
    /// Provider name that fulfilled the request.
    pub provider: String,
    /// Model ID that evaluated the questions.
    pub model: String,
}

impl<T> Deref for ClassificationResponse<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.output
    }
}

/// A Rust enum whose variants define the allowed options for a classification choice question.
///
/// Derive it with `#[derive(laravel::ai::Choice)]`. Variant names become `snake_case` option keys
/// (override with `#[choice(rename = "...")]`) and doc comments become option criteria.
pub trait Choice: Sized {
    /// All allowed options for this enum.
    fn options() -> Vec<ChoiceOption>;

    /// Parse a wire option key returned by a classification provider back into this enum.
    ///
    /// # Errors
    ///
    /// Returns an error if `key` does not match any variant.
    fn from_choice_key(key: &str) -> Result<Self>;

    /// Wire option key for this variant.
    fn choice_key(&self) -> &'static str;

    /// Optional criteria description for this variant (populated from its doc comment by
    /// `#[derive(laravel::ai::Choice)]`).
    fn description(&self) -> Option<&'static str> {
        None
    }

    /// Ask the classification model to choose a variant of this enum for `input`.
    ///
    /// Awaiting returns `Result<Self>`, or `Result<Option<Self>>` when `.threshold(...)` is
    /// chained. Call `.answer()` before awaiting to inspect full probabilities and token usage.
    fn decide(
        question: impl Into<String>,
        input: impl Into<ClassificationInput>,
    ) -> PendingEnumDecision<Self, DirectChoice> {
        PendingEnumDecision::new(question, input)
    }
}

/// A strongly-typed classification schema whose fields map to typed questions and answers.
///
/// Derive it with `#[derive(laravel::ai::Classify)]`. Doc comments on fields become question
/// instructions, `BooleanAnswer` / `bool` fields ask yes/no questions, `ChoiceAnswer<E>` / `E`
/// fields ask choice questions, and `ScoreAnswer` / `f64` fields ask rubric score questions.
pub trait Classify: Sized {
    /// Build the ordered `(key, question)` list for this struct.
    fn questions() -> Vec<(String, Question)>;

    /// Extract this struct from the provider's [`ClassificationAnswers`].
    ///
    /// # Errors
    ///
    /// Returns an error if any expected answer is missing, has an unexpected type, or contains an
    /// unknown choice key.
    fn from_answers(answers: &ClassificationAnswers) -> Result<Self>;

    /// Classify `input` directly into this typed schema.
    ///
    /// Equivalent to `ai::classify_as::<Self>(input)`.
    fn classify(input: impl Into<ClassificationInput>) -> PendingTypedClassification<Self> {
        classify_as::<Self>(input)
    }
}

/// Internal request passed to a [`ClassificationProvider`](super::provider::ClassificationProvider).
#[derive(Debug, Clone)]
pub(crate) struct ClassificationRequest {
    pub(crate) model: String,
    pub(crate) input: ClassificationInput,
    pub(crate) questions: Vec<(String, Question)>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) provider_options: Map<String, Value>,
}

/// Internal response returned by a [`ClassificationProvider`](super::provider::ClassificationProvider).
#[derive(Debug, Clone)]
pub(crate) struct ClassificationProviderResponse {
    pub(crate) answers: ClassificationAnswers,
    pub(crate) usage: Usage,
    pub(crate) model: String,
}

#[derive(Debug, Clone, Default)]
struct ClassificationCallOptions {
    provider: Option<ProviderTarget>,
    model: Option<String>,
    timeout: Option<Duration>,
    headers: BTreeMap<String, String>,
    provider_options: ProviderOptions,
}

/// Start a classification request against `input` (text, JSON [`Value`], or [`Attachment`]).
///
/// ```no_run
/// use laravel::ai;
///
/// # async fn example() -> laravel::Result<()> {
/// let response = ai::classify("My order arrived cracked and I need a refund ASAP.")
///     .boolean("is_urgent", "Does this message convey urgency?")
///     .choice("department", "Which team should handle this?", [
///         ("billing", "Payments, invoicing, refunds"),
///         ("shipping", "Damaged, missing, or delayed deliveries"),
///     ])
///     .await?;
///
/// if response.boolean("is_urgent")?.is_true_above(0.8) {
///     println!("Urgent ticket for {}", response.choice("department")?.choice);
/// }
/// # Ok(()) }
/// ```
pub fn classify(input: impl Into<ClassificationInput>) -> PendingClassification {
    PendingClassification {
        input: input.into(),
        context_error: None,
        questions: Vec::new(),
        options: ClassificationCallOptions::default(),
    }
}

/// Classify `input` directly into a strongly-typed [`Classify`] struct.
///
/// Equivalent to `ai::classify(input).as_type::<T>()`.
pub fn classify_as<T: Classify>(input: impl Into<ClassificationInput>) -> PendingTypedClassification<T> {
    classify(input).as_type::<T>()
}

/// Builder for a multi-question classification request, returned by [`classify`].
#[must_use = "a pending classification does nothing unless it's awaited"]
pub struct PendingClassification {
    input: ClassificationInput,
    context_error: Option<String>,
    questions: Vec<(String, Question)>,
    options: ClassificationCallOptions,
}

impl fmt::Debug for PendingClassification {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingClassification")
            .field("question_count", &self.questions.len())
            .field("provider", &self.options.provider)
            .field("model", &self.options.model)
            .finish_non_exhaustive()
    }
}

impl PendingClassification {
    /// Add a yes/no boolean question under `key`.
    pub fn boolean(mut self, key: impl Into<String>, instructions: impl Into<String>) -> Self {
        self.questions
            .push((key.into(), BooleanQuestion::new(instructions).into()));
        self
    }

    /// Add a customized [`BooleanQuestion`] (with true/false criteria) under `key`.
    pub fn boolean_with(mut self, key: impl Into<String>, question: BooleanQuestion) -> Self {
        self.questions.push((key.into(), question.into()));
        self
    }

    /// Add a single-select choice question under `key`.
    ///
    /// `options` accepts either bare labels (`["billing", "technical"]`) or `(key, description)`
    /// pairs (`[("billing", "Payments and refunds"), ("technical", "Bugs and outages")]`).
    pub fn choice(
        mut self,
        key: impl Into<String>,
        instructions: impl Into<String>,
        options: impl IntoChoiceOptions,
    ) -> Self {
        self.questions
            .push((key.into(), ChoiceQuestion::new(instructions, options).into()));
        self
    }

    /// Add a single-select choice question whose options come from a [`Choice`] enum.
    pub fn choice_enum<E: Choice>(mut self, key: impl Into<String>, instructions: impl Into<String>) -> Self {
        self.questions
            .push((key.into(), ChoiceQuestion::for_enum::<E>(instructions).into()));
        self
    }

    /// Add an ordered rubric score question under `key` (lowest level first).
    ///
    /// `levels` accepts level descriptions (`["Low", "Medium", "High"]`) or a level count (`5usize`).
    pub fn score(
        mut self,
        key: impl Into<String>,
        instructions: impl Into<String>,
        levels: impl IntoScoreLevels,
    ) -> Self {
        self.questions
            .push((key.into(), ScoreQuestion::new(instructions, levels).into()));
        self
    }

    /// Add one pre-built [`Question`] under `key`.
    pub fn question(mut self, key: impl Into<String>, question: impl Into<Question>) -> Self {
        self.questions.push((key.into(), question.into()));
        self
    }

    /// Add multiple `(key, question)` pairs at once.
    pub fn questions<I, K, Q>(mut self, questions: I) -> Self
    where
        I: IntoIterator<Item = (K, Q)>,
        K: Into<String>,
        Q: Into<Question>,
    {
        for (key, question) in questions {
            self.questions.push((key.into(), question.into()));
        }
        self
    }

    /// Attach a media file (such as an image, PDF, or uploaded file) to be evaluated alongside the state.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.input.push_attachment(attachment.into());
        self
    }

    /// Attach multiple media files to be evaluated alongside the state.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        for attachment in attachments {
            self.input.push_attachment(attachment.into());
        }
        self
    }

    /// Attach structured JSON context alongside the input state.
    pub fn context(mut self, value: &impl Serialize) -> Self {
        match serde_json::to_value(value) {
            Ok(json) => self.input.merge_context(json),
            Err(error) => self.context_error = Some(format!("failed to serialize classification context: {error}")),
        }
        self
    }

    /// Choose a provider by name, runtime config (e.g. `LaravelCloud::with_api_key(..)`), or
    /// failover list (`ai::failover(["laravel-cloud", "gemini"])`).
    pub fn provider(mut self, provider: impl IntoProvider) -> Self {
        self.options.provider = Some(provider.into_provider());
        self
    }

    /// Override the classification model ID for this call.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.options.model = Some(model.into());
        self
    }

    /// Set a timeout for this call, such as `10.seconds()`.
    pub fn timeout(mut self, timeout: impl Into<ZonedDateTimeArithmetic>) -> Self {
        self.options.timeout = Some(exact_duration(timeout));
        self
    }

    /// Add a per-request HTTP header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.headers.insert(name.into(), value.into());
        self
    }

    /// Add multiple per-request HTTP headers.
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

    /// Shorthand for asking a single yes/no question.
    ///
    /// Accepts either a plain question string or a [`BooleanQuestion`] with true/false criteria.
    pub fn decide(mut self, question: impl Into<BooleanQuestion>) -> PendingSingleClassification<BooleanAnswer> {
        self.questions.clear();
        self.questions.push(("answer".to_owned(), question.into().into()));
        PendingSingleClassification {
            inner: self,
            extract: |answers| answers.boolean("answer").copied(),
        }
    }

    /// Shorthand for asking a single choice question.
    pub fn choose(
        mut self,
        instructions: impl Into<String>,
        options: impl IntoChoiceOptions,
    ) -> PendingSingleClassification<ChoiceAnswer<String>> {
        self.questions.clear();
        self.questions
            .push(("answer".to_owned(), ChoiceQuestion::new(instructions, options).into()));
        PendingSingleClassification {
            inner: self,
            extract: |answers| answers.choice("answer").cloned(),
        }
    }

    /// Shorthand for asking a single choice question over a [`Choice`] enum.
    pub fn choose_enum<E: Choice>(
        mut self,
        instructions: impl Into<String>,
    ) -> PendingSingleClassification<ChoiceAnswer<E>> {
        self.questions.clear();
        self.questions
            .push(("answer".to_owned(), ChoiceQuestion::for_enum::<E>(instructions).into()));
        PendingSingleClassification {
            inner: self,
            extract: |answers| answers.choice_as::<E>("answer"),
        }
    }

    /// Shorthand for asking a single rubric score question.
    pub fn rate(
        mut self,
        instructions: impl Into<String>,
        levels: impl IntoScoreLevels,
    ) -> PendingSingleClassification<ScoreAnswer> {
        self.questions.clear();
        self.questions
            .push(("answer".to_owned(), ScoreQuestion::new(instructions, levels).into()));
        PendingSingleClassification {
            inner: self,
            extract: |answers| answers.score("answer").cloned(),
        }
    }

    /// Evaluate all questions defined by a [`Classify`] struct and return the typed result.
    pub fn as_type<T: Classify>(mut self) -> PendingTypedClassification<T> {
        self.questions = T::questions();
        PendingTypedClassification {
            inner: self,
            _marker: PhantomData,
        }
    }
}

impl IntoFuture for PendingClassification {
    type Output = Result<ClassificationResponse<ClassificationAnswers>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(execute_classification(self))
    }
}

/// Builder for a single-question classification shorthand (`.decide`, `.choose`, `.choose_enum`,
/// `.rate`).
#[must_use = "a pending classification does nothing unless it's awaited"]
pub struct PendingSingleClassification<T> {
    inner: PendingClassification,
    extract: fn(&ClassificationAnswers) -> Result<T>,
}

impl<T> fmt::Debug for PendingSingleClassification<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingSingleClassification")
            .field("provider", &self.inner.options.provider)
            .field("model", &self.inner.options.model)
            .finish_non_exhaustive()
    }
}

impl<T> PendingSingleClassification<T> {
    /// Attach a media file (such as an image, PDF, or uploaded file) to be evaluated alongside the state.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files to be evaluated alongside the state.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input state.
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

impl<T: Send + 'static> IntoFuture for PendingSingleClassification<T> {
    type Output = Result<ClassificationResponse<T>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        let extract = self.extract;
        Box::pin(async move {
            let response = execute_classification(self.inner).await?;
            let output = extract(&response.output)?;
            Ok(ClassificationResponse {
                output,
                usage: response.usage,
                provider: response.provider,
                model: response.model,
            })
        })
    }
}

/// Builder for a strongly-typed [`Classify`] request, returned by [`classify_as`] or
/// [`PendingClassification::as_type`].
#[must_use = "a pending classification does nothing unless it's awaited"]
pub struct PendingTypedClassification<T> {
    inner: PendingClassification,
    _marker: PhantomData<fn() -> T>,
}

impl<T> fmt::Debug for PendingTypedClassification<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PendingTypedClassification")
            .field("provider", &self.inner.options.provider)
            .field("model", &self.inner.options.model)
            .finish_non_exhaustive()
    }
}

impl<T> PendingTypedClassification<T> {
    /// Attach a media file (such as an image, PDF, or uploaded file) to be evaluated alongside the state.
    pub fn attach(mut self, attachment: impl Into<Attachment>) -> Self {
        self.inner = self.inner.attach(attachment);
        self
    }

    /// Attach multiple media files to be evaluated alongside the state.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = impl Into<Attachment>>) -> Self {
        self.inner = self.inner.attachments(attachments);
        self
    }

    /// Attach structured JSON context alongside the input state.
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

impl<T: Classify + Send + 'static> IntoFuture for PendingTypedClassification<T> {
    type Output = Result<ClassificationResponse<T>>;
    type IntoFuture = BoxFuture<'static, Self::Output>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let response = execute_classification(self.inner).await?;
            let output = T::from_answers(&response.output)?;
            Ok(ClassificationResponse {
                output,
                usage: response.usage,
                provider: response.provider,
                model: response.model,
            })
        })
    }
}

fn validate_questions(questions: &[(String, Question)]) -> Result<()> {
    if questions.is_empty() {
        return Err(Error::msg(
            "classification requires at least one question; call `.boolean(..)`, `.choice(..)`, or `.score(..)`",
        ));
    }

    for (key, question) in questions {
        if key.trim().is_empty() {
            return Err(Error::msg("classification question keys must not be empty"));
        }
        match question {
            Question::Boolean { instructions, .. } => {
                if instructions.trim().is_empty() {
                    return Err(Error::msg(format!(
                        "classification question `{key}` must have non-empty instructions"
                    )));
                }
            }
            Question::Choice { instructions, options } => {
                if instructions.trim().is_empty() {
                    return Err(Error::msg(format!(
                        "classification question `{key}` must have non-empty instructions"
                    )));
                }
                if options.len() < 2 {
                    return Err(Error::msg(format!(
                        "choice question `{key}` must provide at least 2 options"
                    )));
                }
            }
            Question::Score { instructions, levels } => {
                if instructions.trim().is_empty() {
                    return Err(Error::msg(format!(
                        "classification question `{key}` must have non-empty instructions"
                    )));
                }
                if levels.len() < 2 {
                    return Err(Error::msg(format!(
                        "score question `{key}` must provide at least 2 levels"
                    )));
                }
            }
        }
    }

    Ok(())
}

async fn execute_classification(
    mut pending: PendingClassification,
) -> Result<ClassificationResponse<ClassificationAnswers>> {
    if let Some(message) = pending.context_error.take() {
        return Err(Error::msg(message));
    }
    validate_questions(&pending.questions)?;

    let registry = Registry::expect("laravel::ai::classify");
    let targets =
        registry.resolve_classification_targets(pending.options.provider.as_ref(), pending.options.model.as_deref())?;

    pending.input.resolve().await?;

    let invocation_id = ulid::Ulid::generate().to_string().to_ascii_lowercase();
    let primary = &targets[0];
    let question_count = pending.questions.len();

    events::dispatch(events::Classifying {
        invocation_id: invocation_id.clone(),
        provider: primary.provider_name.clone(),
        model: primary.model.clone(),
        question_count,
    })
    .await;

    let mut attempted = primary;
    let span = tracing::info_span!(
        "laravel.ai.classify",
        provider = %primary.provider_name,
        model = %primary.model,
        question_count,
    );

    let result = async {
        if let Some(recording) = registry.classification_fakes().active() {
            let recorded = RecordedClassification {
                input: pending.input,
                questions: pending.questions,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
                headers: pending.options.headers,
            };
            let (answers, usage) = recording.respond(&recorded)?;
            return Ok(ClassificationResponse {
                output: answers,
                usage,
                provider: primary.provider_name.clone(),
                model: primary.model.clone(),
            });
        }

        for (index, target) in targets.iter().enumerate() {
            attempted = target;
            let provider_options = pending
                .options
                .provider_options
                .for_provider(&target.options_key)
                .cloned()
                .unwrap_or_default();

            let request = ClassificationRequest {
                model: target.model.clone(),
                input: pending.input.clone(),
                questions: pending.questions.clone(),
                timeout: pending.options.timeout,
                headers: pending.options.headers.clone(),
                provider_options,
            };

            match target.provider.classify(&request).await {
                Ok(response) => {
                    return Ok(ClassificationResponse {
                        output: response.answers,
                        usage: response.usage,
                        provider: target.provider_name.clone(),
                        model: response.model,
                    });
                }
                Err(error) => {
                    let has_next = index + 1 < targets.len();
                    if has_next && super::error::is_failoverable(&error) {
                        continue;
                    }
                    return Err(error);
                }
            }
        }

        unreachable!("the last classification target always returns its result")
    }
    .instrument(span)
    .await;

    let response = match result {
        Ok(response) => response,
        Err(error) => {
            events::dispatch(events::ClassificationFailed {
                invocation_id,
                provider: attempted.provider_name.clone(),
                model: attempted.model.clone(),
                question_count,
                error: error.to_string(),
                usage: error
                    .downcast_ref::<super::error::ProviderError>()
                    .and_then(|e| e.usage.clone()),
            })
            .await;
            return Err(error);
        }
    };

    events::dispatch(events::Classified {
        invocation_id,
        provider: response.provider.clone(),
        model: response.model.clone(),
        question_count,
        usage: response.usage.clone(),
    })
    .await;

    Ok(response)
}

//! Scoped classification test fake: deterministic defaults, scripted replies, and assertions.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use super::classification::{
    BooleanAnswer, ChoiceAnswer, ClassificationAnswer, ClassificationAnswers, ClassificationInput, Question,
    ScoreAnswer,
};
use super::ext::ChoiceItem;
use super::message::Usage;
use super::provider::Registry;
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

/// Snapshot of one recorded classification call passed to [`ClassificationFake::assert_classified`].
#[derive(Debug, Clone)]
pub struct RecordedClassification {
    /// Input state sent for classification.
    pub input: ClassificationInput,
    /// Ordered `(key, question)` list evaluated in the call.
    pub questions: Vec<(String, Question)>,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Extra HTTP headers attached to the call.
    pub headers: BTreeMap<String, String>,
}

impl RecordedClassification {
    /// Whether the input text or serialized JSON state contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.input.contains(needle)
    }

    /// Whether a question with `key` was included in the call.
    #[must_use]
    pub fn has_question(&self, key: &str) -> bool {
        self.questions.iter().any(|(k, _)| k == key)
    }

    /// Look up a question by `key`.
    #[must_use]
    pub fn question(&self, key: &str) -> Option<&Question> {
        self.questions.iter().find(|(k, _)| k == key).map(|(_, q)| q)
    }
}

/// Scripted classification answers queued with [`ClassificationFake::reply`].
#[derive(Debug, Clone, Default)]
pub struct ClassificationReply {
    answers: ClassificationAnswers,
}

impl ClassificationReply {
    /// Start an empty scripted classification reply.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a scripted boolean answer for `key` with `true` probability `probability` (`0.0..=1.0`).
    #[must_use]
    pub fn boolean(mut self, key: impl Into<String>, probability: f64) -> Self {
        self.answers.insert(
            key,
            ClassificationAnswer::Boolean(BooleanAnswer::new(probability, None)),
        );
        self
    }

    /// Add a scripted single-question yes/no answer (key `"answer"`).
    #[must_use]
    pub fn decide(self, probability: f64) -> Self {
        self.boolean("answer", probability)
    }

    /// Add a scripted choice answer for `key` with winning `choice` and `probability`.
    #[must_use]
    pub fn choice(mut self, key: impl Into<String>, choice: impl Into<String>, probability: f64) -> Self {
        let choice = choice.into();
        let probability = probability.clamp(0.0, 1.0);
        let mut probabilities = BTreeMap::new();
        probabilities.insert(choice.clone(), probability);
        self.answers.insert(
            key,
            ClassificationAnswer::Choice(ChoiceAnswer {
                choice,
                probability,
                confidence: probability,
                probabilities,
            }),
        );
        self
    }

    /// Add a scripted choice answer with an explicit probability distribution across options.
    #[must_use]
    pub fn choice_probabilities<I, K>(
        mut self,
        key: impl Into<String>,
        choice: impl Into<String>,
        probabilities: I,
    ) -> Self
    where
        I: IntoIterator<Item = (K, f64)>,
        K: Into<String>,
    {
        let choice = choice.into();
        let probabilities: BTreeMap<String, f64> = probabilities.into_iter().map(|(k, p)| (k.into(), p)).collect();
        let probability = probabilities.get(&choice).copied().unwrap_or(1.0);
        self.answers.insert(
            key,
            ClassificationAnswer::Choice(ChoiceAnswer {
                choice,
                probability,
                confidence: probability,
                probabilities,
            }),
        );
        self
    }

    /// Add a scripted single-question choice answer (key `"answer"`).
    #[must_use]
    pub fn choose(self, choice: impl Into<String>, probability: f64) -> Self {
        self.choice("answer", choice, probability)
    }

    /// Add a scripted score answer for `key` with expected `score` and per-level `probabilities`.
    #[must_use]
    pub fn score(mut self, key: impl Into<String>, score: f64, probabilities: impl IntoIterator<Item = f64>) -> Self {
        let probabilities: Vec<f64> = probabilities.into_iter().collect();
        let confidence = probabilities.iter().copied().fold(0.0_f64, f64::max);
        let legend = (0..probabilities.len()).map(|idx| (idx + 1).to_string()).collect();
        self.answers.insert(
            key,
            ClassificationAnswer::Score(ScoreAnswer {
                score,
                confidence,
                probabilities,
                legend,
            }),
        );
        self
    }

    /// Add a scripted single-question score answer (key `"answer"`).
    #[must_use]
    pub fn rate(self, score: f64, probabilities: impl IntoIterator<Item = f64>) -> Self {
        self.score("answer", score, probabilities)
    }

    /// Insert a raw [`ClassificationAnswer`] under `key`.
    #[must_use]
    pub fn answer(mut self, key: impl Into<String>, answer: ClassificationAnswer) -> Self {
        self.answers.insert(key, answer);
        self
    }

    /// Convert into [`ClassificationAnswers`].
    #[must_use]
    pub fn into_answers(self) -> ClassificationAnswers {
        self.answers
    }
}

/// Conversion into a [`ClassificationReply`] accepted by [`ClassificationFake::reply`] and
/// [`ClassificationFake::reply_with`].
///
/// Implemented for [`ClassificationReply`], [`ClassificationAnswers`], `bool`, `f64` (yes/no
/// probability), `&str` / `String` (choice key), `(&str, f64)` / `(String, f64)` (choice key with
/// probability), and every enum deriving [`Choice`](super::Choice).
pub trait IntoClassificationReply {
    /// Convert this value into a scripted [`ClassificationReply`].
    fn into_classification_reply(self) -> ClassificationReply;
}

impl IntoClassificationReply for ClassificationReply {
    fn into_classification_reply(self) -> ClassificationReply {
        self
    }
}

impl IntoClassificationReply for ClassificationAnswers {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply { answers: self }
    }
}

impl IntoClassificationReply for bool {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply::new().decide(if self { 1.0 } else { 0.0 })
    }
}

impl IntoClassificationReply for f64 {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply::new().decide(self)
    }
}

impl IntoClassificationReply for &str {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply::new().choose(self, 1.0)
    }
}

impl IntoClassificationReply for String {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply::new().choose(self, 1.0)
    }
}

impl<T: ChoiceItem> IntoClassificationReply for (T, f64) {
    fn into_classification_reply(self) -> ClassificationReply {
        ClassificationReply::new().choose(self.0.choice_key(), self.1)
    }
}

impl From<ClassificationAnswers> for ClassificationReply {
    fn from(answers: ClassificationAnswers) -> Self {
        Self { answers }
    }
}

type DynamicClassificationFn = Arc<dyn Fn(&RecordedClassification) -> ClassificationReply + Send + Sync>;

enum FakeReply {
    Static(ClassificationReply),
    Dynamic(DynamicClassificationFn),
}

#[derive(Default)]
pub(crate) struct ClassificationRecording {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    replies: VecDeque<FakeReply>,
    recorded: Vec<RecordedClassification>,
    prevent_stray: bool,
}

impl ClassificationRecording {
    pub(crate) fn respond(&self, request: &RecordedClassification) -> Result<(ClassificationAnswers, Usage)> {
        // Extract scripted reply or dynamic callback before dropping the mutex so user closures
        // never run while holding a framework lock.
        let next = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.recorded.push(request.clone());
            match state.replies.pop_front() {
                Some(FakeReply::Static(reply)) => Some(Ok(reply)),
                Some(FakeReply::Dynamic(callback)) => {
                    if state.replies.is_empty() {
                        state.replies.push_back(FakeReply::Dynamic(Arc::clone(&callback)));
                    }
                    Some(Err(callback))
                }
                None if state.prevent_stray => {
                    return Err(Error::msg(format!(
                        "unexpected AI classification call to `{}` while `prevent_stray_classifications()` is active",
                        request.provider
                    )));
                }
                None => None,
            }
        };

        let answers = match next {
            Some(Ok(reply)) => fill_missing_defaults(reply.into_answers(), &request.questions),
            Some(Err(callback)) => fill_missing_defaults(callback(request).into_answers(), &request.questions),
            None => default_answers(&request.questions),
        };

        let estimated_tokens = request
            .input
            .as_text()
            .map_or(16, |t| (t.split_whitespace().count() as u64).max(1));

        Ok((
            answers,
            Usage {
                input_tokens: estimated_tokens,
                ..Usage::default()
            },
        ))
    }
}

fn fill_missing_defaults(
    mut answers: ClassificationAnswers,
    questions: &[(String, Question)],
) -> ClassificationAnswers {
    for (key, question) in questions {
        if answers.get(key).is_none() {
            answers.insert(key.clone(), default_answer_for(question));
        }
    }
    answers
}

fn default_answers(questions: &[(String, Question)]) -> ClassificationAnswers {
    let mut answers = ClassificationAnswers::new();
    for (key, question) in questions {
        answers.insert(key.clone(), default_answer_for(question));
    }
    answers
}

fn default_answer_for(question: &Question) -> ClassificationAnswer {
    match question {
        Question::Boolean { .. } => ClassificationAnswer::Boolean(BooleanAnswer::new(0.5, Some(0.0))),
        Question::Choice { options, .. } => {
            let count = options.len().max(1);
            let uniform = 1.0 / count as f64;
            let mut probabilities = BTreeMap::new();
            for option in options {
                probabilities.insert(option.key.clone(), uniform);
            }
            let choice = options.first().map(|o| o.key.clone()).unwrap_or_default();
            ClassificationAnswer::Choice(ChoiceAnswer {
                choice,
                probability: uniform,
                confidence: 0.0,
                probabilities,
            })
        }
        Question::Score { levels, .. } => {
            let count = levels.len().max(1);
            let uniform = 1.0 / count as f64;
            let probabilities = vec![uniform; count];
            let midpoint = if count >= 2 { (count - 1) as f64 / 2.0 } else { 0.0 };
            ClassificationAnswer::Score(ScoreAnswer {
                score: midpoint,
                confidence: 0.0,
                probabilities,
                legend: levels.clone(),
            })
        }
    }
}

/// Intercept every classification call in this application until the returned guard drops.
///
/// Without explicit replies, generates neutral default answers matching each question's type.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake_classification() -> ClassificationFake {
    let registry = Registry::expect("laravel::ai::fake_classification()");
    ClassificationFake {
        recording: registry.classification_fakes().push(),
    }
}

/// An active classification test fake with scripted responses and assertions.
#[must_use = "bind the classification fake to a name, as in `let fake = ai::fake_classification();`, because dropping it restores live providers"]
pub struct ClassificationFake {
    recording: FakeGuard<ClassificationRecording>,
}

impl fmt::Debug for ClassificationFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .len();
        formatter
            .debug_struct("ClassificationFake")
            .field("recorded", &count)
            .finish()
    }
}

impl ClassificationFake {
    /// Queue a scripted reply for the next classification call. Multiple calls answer requests in
    /// order.
    ///
    /// Accepts `bool`, `f64`, `&str`, `String`, `(&str, f64)`, `(String, f64)`, any
    /// `#[derive(ai::Choice)]` enum (or `(Enum, f64)`), or a full [`ClassificationReply`].
    pub fn reply(self, reply: impl IntoClassificationReply) -> Self {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replies
            .push_back(FakeReply::Static(reply.into_classification_reply()));
        self
    }

    /// Compute classification replies dynamically from each recorded request.
    ///
    /// The closure may return any [`IntoClassificationReply`] value, including `bool`, `f64`,
    /// `&str`, `String`, `(&str, f64)`, a `#[derive(ai::Choice)]` enum, or a
    /// [`ClassificationReply`].
    pub fn reply_with<F, R>(self, f: F) -> Self
    where
        F: Fn(&RecordedClassification) -> R + Send + Sync + 'static,
        R: IntoClassificationReply,
    {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replies
            .push_back(FakeReply::Dynamic(Arc::new(move |request| {
                f(request).into_classification_reply()
            })));
        self
    }

    /// Fail any classification call that doesn't have an explicit queued or dynamic reply.
    pub fn prevent_stray_classifications(self) -> Self {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prevent_stray = true;
        self
    }

    /// Assert that at least one recorded classification request satisfies `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded request satisfies `predicate`.
    #[track_caller]
    pub fn assert_classified(&self, predicate: impl Fn(&RecordedClassification) -> bool) {
        let recorded = self.recorded();
        assert!(
            recorded.iter().any(predicate),
            "expected an AI classification request matching the predicate (recorded {} request(s))",
            recorded.len()
        );
    }

    /// Assert that classification was called exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics if the recorded count differs from `times`.
    #[track_caller]
    pub fn assert_classified_times(&self, times: usize) {
        let count = self.recorded().len();
        assert_eq!(
            count, times,
            "expected AI classification to be called {times} time(s), got {count}"
        );
    }

    /// Assert that no recorded classification request satisfies `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if any recorded request matches `predicate`.
    #[track_caller]
    pub fn assert_not_classified(&self, predicate: impl Fn(&RecordedClassification) -> bool) {
        let recorded = self.recorded();
        assert!(
            !recorded.iter().any(predicate),
            "expected no AI classification request matching the predicate"
        );
    }

    /// Assert that no classification calls were made at all.
    ///
    /// # Panics
    ///
    /// Panics if any classification request was recorded.
    #[track_caller]
    pub fn assert_nothing_classified(&self) {
        let count = self.recorded().len();
        assert_eq!(
            count, 0,
            "expected no AI classification calls, but {count} request(s) were recorded"
        );
    }

    /// Snapshot of every recorded classification request so far.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedClassification> {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

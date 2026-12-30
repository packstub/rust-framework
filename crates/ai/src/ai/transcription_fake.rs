//! Scoped transcription test fake: default transcripts, scripted replies, and assertions.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use super::message::Attachment;
use super::provider::Registry;
use super::transcription::{TranscriptionSegment, TranscriptionUsage};
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

/// Snapshot of one recorded transcription call passed to [`TranscriptionsFake::assert_generated`].
#[derive(Debug, Clone)]
pub struct RecordedTranscription {
    /// Resolved audio attachment sent for transcription.
    pub audio: Attachment,
    /// Optional ISO-639-1 language hint.
    pub language: Option<String>,
    /// Whether speaker diarization was requested.
    pub diarized: bool,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Extra HTTP headers attached to the call.
    pub headers: BTreeMap<String, String>,
}

impl RecordedTranscription {
    /// Whether speaker diarization was requested.
    #[must_use]
    pub fn is_diarized(&self) -> bool {
        self.diarized
    }
}

type DynamicTranscriptionScript =
    Arc<dyn Fn(&RecordedTranscription) -> Result<(String, Vec<TranscriptionSegment>)> + Send + Sync>;

enum TranscriptionScript {
    Fixed(String, Vec<TranscriptionSegment>),
    Dynamic(DynamicTranscriptionScript),
}

#[derive(Default)]
struct TranscriptionRecordingState {
    recorded: Vec<RecordedTranscription>,
    scripts: VecDeque<TranscriptionScript>,
    prevent_stray: bool,
}

#[derive(Default)]
pub(crate) struct TranscriptionRecording {
    state: Mutex<TranscriptionRecordingState>,
}

impl TranscriptionRecording {
    pub(crate) fn respond(
        &self,
        recorded: &RecordedTranscription,
    ) -> Result<(String, Vec<TranscriptionSegment>, TranscriptionUsage)> {
        let script = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.recorded.push(recorded.clone());
            match guard.scripts.pop_front() {
                Some(TranscriptionScript::Dynamic(f)) => {
                    if guard.scripts.is_empty() {
                        guard.scripts.push_back(TranscriptionScript::Dynamic(Arc::clone(&f)));
                    }
                    Some(TranscriptionScript::Dynamic(f))
                }
                Some(fixed) => Some(fixed),
                None if guard.prevent_stray => {
                    return Err(Error::msg(format!(
                        "stray AI transcription to provider `{}` (`{}`) with no scripted fake reply",
                        recorded.provider, recorded.model
                    )));
                }
                None => None,
            }
        };

        let (text, segments) = match script {
            Some(TranscriptionScript::Fixed(text, segments)) => (text, segments),
            Some(TranscriptionScript::Dynamic(f)) => f(recorded)?,
            None => {
                let text = "Fake transcription text.".to_owned();
                let segments = vec![TranscriptionSegment::new(text.clone(), "Speaker 1", 0.0, 1.0)];
                (text, segments)
            }
        };

        Ok((text, segments, TranscriptionUsage::default()))
    }

    fn push_script(&self, script: TranscriptionScript) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scripts
            .push_back(script);
    }

    fn set_prevent_stray(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).prevent_stray = true;
    }

    fn snapshot(&self) -> Vec<RecordedTranscription> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

/// Intercept all `laravel::ai::transcribe` calls in the current application scope until the
/// returned guard is dropped.
#[must_use = "the transcription fake stays active only while this guard is held"]
pub fn fake_transcriptions() -> TranscriptionsFake {
    let registry = Registry::expect("laravel::ai::fake_transcriptions");
    let guard = registry.transcription_fakes().push();
    TranscriptionsFake { guard }
}

/// Guard keeping a scoped transcription fake active.
#[must_use = "the transcription fake stays active only while this guard is held"]
pub struct TranscriptionsFake {
    guard: FakeGuard<TranscriptionRecording>,
}

impl fmt::Debug for TranscriptionsFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranscriptionsFake")
            .field("recorded", &self.guard.snapshot().len())
            .finish()
    }
}

impl TranscriptionsFake {
    /// Queue a plain transcript string for the next `ai::transcribe` call.
    pub fn reply(self, text: impl Into<String>) -> Self {
        let text = text.into();
        let segments = vec![TranscriptionSegment::new(text.clone(), "Speaker 1", 0.0, 1.0)];
        self.guard.push_script(TranscriptionScript::Fixed(text, segments));
        self
    }

    /// Queue a transcript string with explicit diarized [`TranscriptionSegment`] entries.
    pub fn reply_segments(
        self,
        text: impl Into<String>,
        segments: impl IntoIterator<Item = TranscriptionSegment>,
    ) -> Self {
        self.guard
            .push_script(TranscriptionScript::Fixed(text.into(), segments.into_iter().collect()));
        self
    }

    /// Queue a dynamic closure returning `(text, segments)` for incoming requests.
    pub fn reply_with<F>(self, f: F) -> Self
    where
        F: Fn(&RecordedTranscription) -> Result<(String, Vec<TranscriptionSegment>)> + Send + Sync + 'static,
    {
        self.guard.push_script(TranscriptionScript::Dynamic(Arc::new(f)));
        self
    }

    /// Fail any transcription call that doesn't have an explicit queued or dynamic reply.
    pub fn prevent_stray_transcriptions(self) -> Self {
        self.guard.set_prevent_stray();
        self
    }

    /// Assert that at least one recorded transcription matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_generated(&self, predicate: impl Fn(&RecordedTranscription) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.iter().any(predicate),
            "expected a transcription matching predicate, but none of {} recorded calls matched",
            recorded.len()
        );
    }

    /// Assert that `ai::transcribe` was called exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics if the recorded call count differs from `times`.
    #[track_caller]
    pub fn assert_generated_times(&self, times: usize) {
        let recorded = self.guard.snapshot();
        assert_eq!(
            recorded.len(),
            times,
            "expected {times} transcription call(s), got {}",
            recorded.len()
        );
    }

    /// Assert that no recorded transcription matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if any recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_not_generated(&self, predicate: impl Fn(&RecordedTranscription) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            !recorded.iter().any(predicate),
            "expected no transcription matching predicate, but one matched"
        );
    }

    /// Assert that no transcription calls were made while this fake was active.
    ///
    /// # Panics
    ///
    /// Panics if any transcription calls were recorded.
    #[track_caller]
    pub fn assert_nothing_generated(&self) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.is_empty(),
            "expected no transcriptions, but {} were recorded",
            recorded.len()
        );
    }

    /// Return a snapshot of every recorded transcription call.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedTranscription> {
        self.guard.snapshot()
    }
}

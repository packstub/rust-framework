//! Scoped audio generation test fake: placeholder defaults, scripted replies, and assertions.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use super::audio::Voice;
use super::message::Usage;
use super::provider::Registry;
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

/// Snapshot of one recorded audio generation call passed to [`AudioFake::assert_generated`].
#[derive(Debug, Clone)]
pub struct RecordedAudio {
    /// Text sent for speech synthesis.
    pub text: String,
    /// Selected voice.
    pub voice: Voice,
    /// Optional coaching instructions.
    pub instructions: Option<String>,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Extra HTTP headers attached to the call.
    pub headers: BTreeMap<String, String>,
}

impl RecordedAudio {
    /// Whether the input text contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.text.contains(needle)
    }

    /// Whether the request selected the default female voice.
    #[must_use]
    pub fn is_female(&self) -> bool {
        matches!(self.voice, Voice::Female)
    }

    /// Whether the request selected the default male voice.
    #[must_use]
    pub fn is_male(&self) -> bool {
        matches!(self.voice, Voice::Male)
    }
}

type DynamicAudioScript = Arc<dyn Fn(&RecordedAudio) -> Result<(Vec<u8>, String)> + Send + Sync>;

enum AudioScript {
    Fixed(Vec<u8>, String),
    Dynamic(DynamicAudioScript),
}

#[derive(Default)]
struct AudioRecordingState {
    recorded: Vec<RecordedAudio>,
    scripts: VecDeque<AudioScript>,
    prevent_stray: bool,
}

#[derive(Default)]
pub(crate) struct AudioRecording {
    state: Mutex<AudioRecordingState>,
}

impl AudioRecording {
    pub(crate) fn respond(&self, recorded: &RecordedAudio) -> Result<(Vec<u8>, String, Usage)> {
        let script = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.recorded.push(recorded.clone());
            match guard.scripts.pop_front() {
                Some(AudioScript::Dynamic(f)) => {
                    if guard.scripts.is_empty() {
                        guard.scripts.push_back(AudioScript::Dynamic(Arc::clone(&f)));
                    }
                    Some(AudioScript::Dynamic(f))
                }
                Some(fixed) => Some(fixed),
                None if guard.prevent_stray => {
                    return Err(Error::msg(format!(
                        "stray AI audio generation to provider `{}` (`{}`) with no scripted fake reply",
                        recorded.provider, recorded.model
                    )));
                }
                None => None,
            }
        };

        let (bytes, mime_type) = match script {
            Some(AudioScript::Fixed(bytes, mime_type)) => (bytes, mime_type),
            Some(AudioScript::Dynamic(f)) => f(recorded)?,
            None => (b"fake-audio-content".to_vec(), "audio/mpeg".to_owned()),
        };

        Ok((bytes, mime_type, Usage::default()))
    }

    fn push_script(&self, script: AudioScript) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scripts
            .push_back(script);
    }

    fn set_prevent_stray(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).prevent_stray = true;
    }

    fn snapshot(&self) -> Vec<RecordedAudio> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

/// Intercept all `laravel::ai::audio` calls in the current application scope until the returned
/// guard is dropped.
#[must_use = "the audio fake stays active only while this guard is held"]
pub fn fake_audio() -> AudioFake {
    let registry = Registry::expect("laravel::ai::fake_audio");
    let guard = registry.audio_fakes().push();
    AudioFake { guard }
}

/// Guard keeping a scoped audio fake active.
#[must_use = "the audio fake stays active only while this guard is held"]
pub struct AudioFake {
    guard: FakeGuard<AudioRecording>,
}

impl fmt::Debug for AudioFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AudioFake")
            .field("recorded", &self.guard.snapshot().len())
            .finish()
    }
}

impl AudioFake {
    /// Queue fake MP3 audio bytes for the next `ai::audio` call.
    pub fn reply(self, bytes: impl Into<Vec<u8>>) -> Self {
        self.reply_with_mime(bytes, "audio/mpeg")
    }

    /// Queue fake audio bytes with an explicit MIME type for the next `ai::audio` call.
    pub fn reply_with_mime(self, bytes: impl Into<Vec<u8>>, mime_type: impl Into<String>) -> Self {
        self.guard
            .push_script(AudioScript::Fixed(bytes.into(), mime_type.into()));
        self
    }

    /// Queue a dynamic closure returning `(bytes, mime_type)` for incoming requests.
    pub fn reply_with<F>(self, f: F) -> Self
    where
        F: Fn(&RecordedAudio) -> Result<(Vec<u8>, String)> + Send + Sync + 'static,
    {
        self.guard.push_script(AudioScript::Dynamic(Arc::new(f)));
        self
    }

    /// Fail any audio generation call that doesn't have an explicit queued or dynamic reply.
    pub fn prevent_stray_audio(self) -> Self {
        self.guard.set_prevent_stray();
        self
    }

    /// Assert that at least one recorded audio generation matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_generated(&self, predicate: impl Fn(&RecordedAudio) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.iter().any(predicate),
            "expected an audio generation matching predicate, but none of {} recorded calls matched",
            recorded.len()
        );
    }

    /// Assert that `ai::audio` was called exactly `times` times.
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
            "expected {times} audio generation call(s), got {}",
            recorded.len()
        );
    }

    /// Assert that no recorded audio generation matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if any recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_not_generated(&self, predicate: impl Fn(&RecordedAudio) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            !recorded.iter().any(predicate),
            "expected no audio generation matching predicate, but one matched"
        );
    }

    /// Assert that no audio generation calls were made while this fake was active.
    ///
    /// # Panics
    ///
    /// Panics if any audio generation calls were recorded.
    #[track_caller]
    pub fn assert_nothing_generated(&self) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.is_empty(),
            "expected no audio generations, but {} were recorded",
            recorded.len()
        );
    }

    /// Return a snapshot of every recorded audio generation call.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedAudio> {
        self.guard.snapshot()
    }
}

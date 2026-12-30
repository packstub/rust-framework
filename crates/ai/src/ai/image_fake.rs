//! Scoped image generation test fake: valid PNG defaults, scripted replies, and assertions.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use super::image::{GeneratedImage, ImageQuality, ImageSize, ImageUsage};
use super::message::Attachment;
use super::provider::Registry;
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

/// Minimal valid 1x1 transparent PNG returned by default when image generation is faked.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
    0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49,
    0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00,
    0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Snapshot of one recorded image generation call passed to [`ImagesFake::assert_generated`].
#[derive(Debug, Clone)]
pub struct RecordedImage {
    /// Prompt text submitted for generation.
    pub prompt: String,
    /// Reference attachments sent with the request.
    pub attachments: Vec<Attachment>,
    /// Optional edit mask attachment.
    pub mask: Option<Attachment>,
    /// Requested image size or aspect ratio, if set.
    pub size: Option<ImageSize>,
    /// Requested image quality, if set.
    pub quality: Option<ImageQuality>,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Extra HTTP headers attached to the call.
    pub headers: BTreeMap<String, String>,
}

impl RecordedImage {
    /// Whether the prompt text contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.prompt.contains(needle)
    }

    /// Whether the request asked for a square (`1:1`) image.
    #[must_use]
    pub fn is_square(&self) -> bool {
        matches!(self.size, Some(ImageSize::Square))
    }

    /// Whether the request asked for a landscape (`3:2`) image.
    #[must_use]
    pub fn is_landscape(&self) -> bool {
        matches!(self.size, Some(ImageSize::Landscape))
    }

    /// Whether the request asked for a portrait (`2:3`) image.
    #[must_use]
    pub fn is_portrait(&self) -> bool {
        matches!(self.size, Some(ImageSize::Portrait))
    }
}

type DynamicImageScript = Arc<dyn Fn(&RecordedImage) -> Result<Vec<GeneratedImage>> + Send + Sync>;

enum ImageScript {
    Fixed(Vec<GeneratedImage>),
    Dynamic(DynamicImageScript),
}

#[derive(Default)]
struct ImageRecordingState {
    recorded: Vec<RecordedImage>,
    scripts: VecDeque<ImageScript>,
    prevent_stray: bool,
}

#[derive(Default)]
pub(crate) struct ImageRecording {
    state: Mutex<ImageRecordingState>,
}

impl ImageRecording {
    pub(crate) fn respond(&self, recorded: &RecordedImage) -> Result<(Vec<GeneratedImage>, ImageUsage)> {
        let script = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.recorded.push(recorded.clone());
            match guard.scripts.pop_front() {
                Some(ImageScript::Dynamic(f)) => {
                    if guard.scripts.is_empty() {
                        guard.scripts.push_back(ImageScript::Dynamic(Arc::clone(&f)));
                    }
                    Some(ImageScript::Dynamic(f))
                }
                Some(fixed) => Some(fixed),
                None if guard.prevent_stray => {
                    return Err(Error::msg(format!(
                        "stray AI image generation to provider `{}` (`{}`) with no scripted fake reply",
                        recorded.provider, recorded.model
                    )));
                }
                None => None,
            }
        };

        let images = match script {
            Some(ImageScript::Fixed(images)) => images,
            Some(ImageScript::Dynamic(f)) => f(recorded)?,
            None => vec![GeneratedImage::new(TINY_PNG.to_vec(), "image/png")],
        };

        Ok((images, ImageUsage::default()))
    }

    fn push_script(&self, script: ImageScript) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .scripts
            .push_back(script);
    }

    fn set_prevent_stray(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).prevent_stray = true;
    }

    fn snapshot(&self) -> Vec<RecordedImage> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

/// Intercept all `laravel::ai::image` calls in the current application scope until the returned
/// guard is dropped.
///
/// Without scripted replies, every call returns a valid 1x1 PNG (`image/png`).
#[must_use = "the image fake stays active only while this guard is held"]
pub fn fake_images() -> ImagesFake {
    let registry = Registry::expect("laravel::ai::fake_images");
    let guard = registry.image_fakes().push();
    ImagesFake { guard }
}

/// Guard keeping a scoped image fake active.
#[must_use = "the image fake stays active only while this guard is held"]
pub struct ImagesFake {
    guard: FakeGuard<ImageRecording>,
}

impl fmt::Debug for ImagesFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImagesFake")
            .field("recorded", &self.guard.snapshot().len())
            .finish()
    }
}

impl ImagesFake {
    /// Queue a single fake PNG image from raw bytes for the next `ai::image` call.
    pub fn reply(self, bytes: impl Into<Vec<u8>>) -> Self {
        self.guard
            .push_script(ImageScript::Fixed(vec![GeneratedImage::new(bytes, "image/png")]));
        self
    }

    /// Queue one or more [`GeneratedImage`] values for the next `ai::image` call.
    pub fn reply_images(self, images: impl IntoIterator<Item = GeneratedImage>) -> Self {
        self.guard.push_script(ImageScript::Fixed(images.into_iter().collect()));
        self
    }

    /// Queue a dynamic closure producing images for incoming requests.
    pub fn reply_with<F>(self, f: F) -> Self
    where
        F: Fn(&RecordedImage) -> Result<Vec<GeneratedImage>> + Send + Sync + 'static,
    {
        self.guard.push_script(ImageScript::Dynamic(Arc::new(f)));
        self
    }

    /// Fail any image generation call that doesn't have an explicit queued or dynamic reply.
    pub fn prevent_stray_images(self) -> Self {
        self.guard.set_prevent_stray();
        self
    }

    /// Assert that at least one recorded image generation matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_generated(&self, predicate: impl Fn(&RecordedImage) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.iter().any(predicate),
            "expected an image generation matching predicate, but none of {} recorded calls matched",
            recorded.len()
        );
    }

    /// Assert that `ai::image` was called exactly `times` times.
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
            "expected {times} image generation call(s), got {}",
            recorded.len()
        );
    }

    /// Assert that no recorded image generation matched `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if any recorded call satisfied `predicate`.
    #[track_caller]
    pub fn assert_not_generated(&self, predicate: impl Fn(&RecordedImage) -> bool) {
        let recorded = self.guard.snapshot();
        assert!(
            !recorded.iter().any(predicate),
            "expected no image generation matching predicate, but one matched"
        );
    }

    /// Assert that no image generation calls were made while this fake was active.
    ///
    /// # Panics
    ///
    /// Panics if any image generation calls were recorded.
    #[track_caller]
    pub fn assert_nothing_generated(&self) {
        let recorded = self.guard.snapshot();
        assert!(
            recorded.is_empty(),
            "expected no image generations, but {} were recorded",
            recorded.len()
        );
    }

    /// Return a snapshot of every recorded image generation call.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedImage> {
        self.guard.snapshot()
    }
}

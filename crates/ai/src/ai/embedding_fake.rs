//! Scoped embeddings test fake: deterministic unit vectors, scripted replies, and assertions.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use sha2::{Digest as _, Sha256};

use super::embeddings::{Embedding, EmbeddingInput, EmbeddingPurpose};
use super::message::Usage;
use super::provider::Registry;
use crate::testing::fake_stack::FakeGuard;
use crate::{Error, Result};

const DEFAULT_FAKE_DIMENSIONS: usize = 1536;

/// Snapshot of one recorded embeddings call passed to [`EmbeddingsFake::assert_generated`].
#[derive(Debug, Clone)]
pub struct RecordedEmbedding {
    /// Inputs sent for embedding.
    pub inputs: Vec<EmbeddingInput>,
    /// Provider name resolved for the call.
    pub provider: String,
    /// Model ID resolved for the call.
    pub model: String,
    /// Requested output dimensionality, if specified.
    pub dimensions: Option<u32>,
    /// Retrieval purpose hint supplied on the call.
    pub purpose: EmbeddingPurpose,
    /// Extra HTTP headers attached to the call.
    pub headers: BTreeMap<String, String>,
}

impl RecordedEmbedding {
    /// Whether any text or multimodal text part in `inputs` contains `needle`.
    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.inputs.iter().any(|input| input.contains(needle))
    }

    /// All text slices across `inputs` (excluding attachment-only items).
    #[must_use]
    pub fn texts(&self) -> Vec<&str> {
        self.inputs.iter().filter_map(EmbeddingInput::as_text).collect()
    }
}

type DynamicEmbeddingFn = Arc<dyn Fn(&RecordedEmbedding) -> Vec<Embedding> + Send + Sync>;

enum FakeReply {
    Static(Vec<Embedding>),
    Dynamic(DynamicEmbeddingFn),
}

#[derive(Default)]
pub(crate) struct EmbeddingRecording {
    state: Mutex<FakeState>,
}

#[derive(Default)]
struct FakeState {
    caches: BTreeMap<String, crate::cache::Repository>,
    replies: VecDeque<FakeReply>,
    recorded: Vec<RecordedEmbedding>,
    prevent_stray: bool,
}

impl EmbeddingRecording {
    pub(crate) fn cache(&self, store: &str) -> crate::cache::Repository {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .caches
            .entry(store.to_owned())
            .or_insert_with(|| crate::cache::memory_repository(store))
            .clone()
    }

    pub(crate) fn respond(&self, request: &RecordedEmbedding) -> Result<(Vec<Embedding>, Usage)> {
        // Extract the next scripted reply or dynamic callback before dropping the lock so user...
        // closures never run while holding the mutex...
        let next = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.recorded.push(request.clone());
            match state.replies.pop_front() {
                Some(FakeReply::Static(vectors)) => Some(Ok(vectors)),
                Some(FakeReply::Dynamic(callback)) => {
                    if state.replies.is_empty() {
                        state.replies.push_back(FakeReply::Dynamic(Arc::clone(&callback)));
                    }
                    Some(Err(callback))
                }
                None if state.prevent_stray => {
                    return Err(Error::msg(format!(
                        "unexpected AI embeddings call to `{}` while `prevent_stray_embeddings()` is active",
                        request.provider
                    )));
                }
                None => None,
            }
        };

        let embeddings = match next {
            Some(Ok(vectors)) => vectors,
            Some(Err(callback)) => callback(request),
            None => {
                let dims = request.dimensions.map_or(DEFAULT_FAKE_DIMENSIONS, |d| d as usize);
                request
                    .inputs
                    .iter()
                    .map(|input| match input {
                        EmbeddingInput::Text { text } => fake_embedding_for(text, dims),
                        _ => fake_embedding_for(input.cache_fingerprint(), dims),
                    })
                    .collect()
            }
        };

        let estimated_tokens: u64 = request
            .inputs
            .iter()
            .map(|input| {
                input
                    .as_text()
                    .map_or(16, |t| (t.split_whitespace().count() as u64).max(1))
            })
            .sum();

        Ok((
            embeddings,
            Usage {
                input_tokens: estimated_tokens,
                ..Usage::default()
            },
        ))
    }
}

/// Generate a deterministic L2-normalized fake embedding vector of length `dimensions`.
///
/// Useful for test fixtures and scripted [`EmbeddingsFake::reply`] responses.
///
/// ```
/// use laravel::ai;
///
/// let vector = ai::fake_embedding(1536);
/// assert_eq!(vector.dimensions(), 1536);
/// ```
#[must_use]
pub fn fake_embedding(dimensions: usize) -> Embedding {
    fake_embedding_for(b"laravel-ai-fake-embedding", dimensions)
}

/// Generate a deterministic L2-normalized fake embedding vector of length `dimensions` seeded by
/// `seed`. Identical seeds produce identical vectors; distinct seeds produce distinct unit vectors
/// with realistic cosine similarities.
///
/// ```
/// use laravel::ai;
///
/// let a = ai::fake_embedding_for("Napa Valley wine", 256);
/// let b = ai::fake_embedding_for("Napa Valley wine", 256);
/// let c = ai::fake_embedding_for("Rust async runtime", 256);
///
/// assert_eq!(a, b);
/// assert_ne!(a, c);
/// ```
#[must_use]
pub fn fake_embedding_for(seed: impl AsRef<[u8]>, dimensions: usize) -> Embedding {
    if dimensions == 0 {
        return Embedding::new(Vec::new());
    }

    let seed = seed.as_ref();
    let mut values = Vec::with_capacity(dimensions);
    let mut block: u32 = 0;

    while values.len() < dimensions {
        let mut hasher = Sha256::new();
        hasher.update(seed);
        hasher.update(block.to_le_bytes());
        let digest = hasher.finalize();

        for &chunk in digest.as_chunks::<4>().0 {
            if values.len() == dimensions {
                break;
            }
            let bits = u32::from_le_bytes(chunk);
            // Map uniformly into [-1.0, 1.0]...
            let unit = (f64::from(bits) / f64::from(u32::MAX)) * 2.0 - 1.0;
            values.push(unit as f32);
        }
        block = block.wrapping_add(1);
    }

    let norm = values.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>().sqrt() as f32;
    if norm > 0.0 && norm.is_finite() {
        for v in &mut values {
            *v /= norm;
        }
    }

    Embedding::new(values)
}

/// Intercept every embedding call in this application until the returned guard drops.
///
/// Without explicit replies, generates deterministic L2-normalized vectors matching the requested
/// dimensions (defaulting to 1536) seeded by each input's content. Cached embeddings live
/// in memory for the lifetime of this fake and never touch the application's cache.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn fake_embeddings() -> EmbeddingsFake {
    let registry = Registry::expect("laravel::ai::fake_embeddings()");
    EmbeddingsFake {
        recording: registry.embedding_fakes().push(),
    }
}

/// An active embeddings test fake with scripted responses and assertions.
#[must_use = "bind the embeddings fake to a name, as in `let fake = ai::fake_embeddings();`, because dropping it restores live providers"]
pub struct EmbeddingsFake {
    recording: FakeGuard<EmbeddingRecording>,
}

impl fmt::Debug for EmbeddingsFake {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self
            .recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .len();
        formatter
            .debug_struct("EmbeddingsFake")
            .field("recorded", &count)
            .finish()
    }
}

impl EmbeddingsFake {
    /// Queue a scripted list of embedding vectors for the next `ai::embed` or `ai::embeddings`
    /// call. Multiple calls answer requests in order.
    pub fn reply<I, E>(self, embeddings: I) -> Self
    where
        I: IntoIterator<Item = E>,
        E: Into<Embedding>,
    {
        let vectors: Vec<Embedding> = embeddings.into_iter().map(Into::into).collect();
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replies
            .push_back(FakeReply::Static(vectors));
        self
    }

    /// Compute embedding vectors dynamically from each recorded request.
    pub fn reply_with<F>(self, f: F) -> Self
    where
        F: Fn(&RecordedEmbedding) -> Vec<Embedding> + Send + Sync + 'static,
    {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replies
            .push_back(FakeReply::Dynamic(Arc::new(f)));
        self
    }

    /// Fail any embedding call that doesn't have an explicit queued or dynamic reply.
    pub fn prevent_stray_embeddings(self) -> Self {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prevent_stray = true;
        self
    }

    /// Assert that at least one recorded embedding request satisfies `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if no recorded request satisfies `predicate`.
    #[track_caller]
    pub fn assert_generated(&self, predicate: impl Fn(&RecordedEmbedding) -> bool) {
        let recorded = self.recorded();
        assert!(
            recorded.iter().any(predicate),
            "expected an AI embeddings request matching the predicate (recorded {} request(s))",
            recorded.len()
        );
    }

    /// Assert that embeddings were generated exactly `times` times.
    ///
    /// # Panics
    ///
    /// Panics if the recorded count differs from `times`.
    #[track_caller]
    pub fn assert_generated_times(&self, times: usize) {
        let count = self.recorded().len();
        assert_eq!(
            count, times,
            "expected AI embeddings to be generated {times} time(s), got {count}"
        );
    }

    /// Assert that no recorded embedding request satisfies `predicate`.
    ///
    /// # Panics
    ///
    /// Panics if any recorded request matches `predicate`.
    #[track_caller]
    pub fn assert_not_generated(&self, predicate: impl Fn(&RecordedEmbedding) -> bool) {
        let recorded = self.recorded();
        assert!(
            !recorded.iter().any(predicate),
            "expected no AI embeddings request matching the predicate"
        );
    }

    /// Assert that no embeddings were generated at all.
    ///
    /// # Panics
    ///
    /// Panics if any embedding request was recorded.
    #[track_caller]
    pub fn assert_nothing_generated(&self) {
        let count = self.recorded().len();
        assert_eq!(
            count, 0,
            "expected no AI embeddings to be generated, but {count} request(s) were recorded"
        );
    }

    /// Snapshot of every recorded embedding request so far.
    #[must_use]
    pub fn recorded(&self) -> Vec<RecordedEmbedding> {
        self.recording
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recorded
            .clone()
    }
}

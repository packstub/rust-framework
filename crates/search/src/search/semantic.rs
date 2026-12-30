//! What semantic and hybrid searches share on every engine: the application's embedder, and the
//! fusion of a text ranking with a semantic one.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::Value as Json;

use super::engine::Hits;
use super::index::Index;
use crate::Result;
use crate::context::{Context, Internals as _};
use crate::db::{TextEmbedder, Vector};
use crate::error::ErrorContext as _;

/// How many texts Laravel passes the embedder at once.
pub(crate) const BATCH: usize = 100;

/// A semantic search's least similarity without `min_similarity`.
pub(crate) const DEFAULT_MIN_SIMILARITY: f64 = 0.4;

/// How many text matches and semantic matches a hybrid search fuses, and so how many matches it
/// has at most.
pub(crate) const FUSED: usize = 1000;

/// Damps reciprocal rank fusion, so the first few ranks don't outweigh the rest.
const RANK_CONSTANT: f64 = 60.0;

type Embed = dyn Fn(Vec<String>) -> BoxFuture<'static, Result<Vec<Vector>>> + Send + Sync;

#[derive(Clone)]
pub(crate) enum Embedder {
    Custom(Arc<Embed>),
    Ai(TextEmbedder),
}

impl fmt::Debug for Embedder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Embedder").finish_non_exhaustive()
    }
}

impl Embedder {
    pub(crate) fn new<F, Fut>(embed: F) -> Self
    where
        F: Fn(Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<Vector>>> + Send + 'static,
    {
        Self::Custom(Arc::new(move |texts| Box::pin(embed(texts))))
    }

    fn current() -> Option<Self> {
        let context = Context::current()?;
        context
            .part::<super::Engines>()
            .embedder()
            .or_else(|| context.try_part::<TextEmbedder>().cloned().map(Self::Ai))
    }
}

/// The error of a search or a sync of `model`, as `what` describes, that needs embeddings when
/// the application has no embedder.
fn no_embedder(what: &str, model: &str) -> crate::Error {
    crate::error::fail(format!(
        "a {what} of `{model}` needs embeddings, and the application has no embedder; enable the `ai` feature on \
         `laravel-rust` or register one with `app.search().embed_with(..)`"
    ))
}

/// The embeddings of `texts` from the application's embedder (or the AI SDK's default embedder
/// when the `ai` feature is enabled), at most [`BATCH`] at a time, after checking that there's
/// one for each text with the dimensions that `index`'s model declares.
pub(crate) async fn embed(index: &Index, what: &str, texts: Vec<String>, for_query: bool) -> Result<Vec<Vector>> {
    let model = index.model;
    let embedder = Embedder::current().ok_or_else(|| no_embedder(what, model))?;
    let dimensions = index.dimensions.ok_or_else(|| no_embedding_field(what, model))?;

    let mut all = Vec::with_capacity(texts.len());
    for batch in texts.chunks(BATCH) {
        let count = batch.len();
        let vectors = match &embedder {
            Embedder::Custom(embed) => embed(batch.to_vec()).await,
            Embedder::Ai(ai) => ai
                .embed(batch.to_vec(), Some(dimensions), for_query)
                .await
                .map(|vectors| vectors.into_iter().map(Vector::from).collect()),
        }
        .with_context(|| format!("embedding {count} texts for `{model}`"))?;

        if vectors.len() != count {
            return Err(crate::error::fail(format!(
                "the embedder returned {} embeddings for {count} texts of `{model}`; return one embedding for each \
                 text, in order",
                vectors.len()
            )));
        }
        if let Some(vector) = vectors.iter().find(|vector| vector.len() != dimensions as usize) {
            return Err(crate::error::fail(format!(
                "the embedder returned an embedding of {} dimensions for `{model}`, which declares \
                 `embedding(dimensions = {dimensions})`; declare the dimensions your embedding model returns",
                vector.len()
            )));
        }
        all.extend(vectors);
    }

    Ok(all)
}

/// The error of a search of `model`, as `what` describes, that compares embeddings when the model
/// doesn't declare an embedding.
pub(crate) fn no_embedding_field(what: &str, model: &str) -> crate::Error {
    crate::error::fail(format!(
        "a {what} of `{model}` compares embeddings, but `{model}` declares none; declare them with \
         `#[model(searchable(embedding(dimensions = 1536)))]`, add an `embedding` vector column to its table, and \
         register an embedder with `app.search().embed_with(..)`, or search with Meilisearch, Typesense, or \
         Turbopuffer and set its embedding variable, so the engine embeds the documents itself"
    ))
}

/// The window of `limit` keys after `offset` among `rankings`, each a list of keys best first with
/// how much it counts, fused by weighted reciprocal rank, and how many fused keys there are.
///
/// Each ranking gives the key at rank `r`, counting from 1, `weight / (60 + r)`, and the keys with
/// the highest sums come first, with ties newest key first. Each ranking counts its first
/// [`FUSED`] keys, and a key that repeats within one ranking counts once. The fused list holds at
/// most [`FUSED`] keys, so a window past them is empty and still reports the total.
pub(crate) fn fuse(rankings: &[(&[Json], f64)], offset: u64, limit: Option<u64>) -> Hits {
    let mut scored: HashMap<String, (Json, f64)> = HashMap::new();
    for (ranking, weight) in rankings {
        let mut seen = HashSet::new();
        let mut rank = 0.0;
        for key in ranking.iter().take(FUSED) {
            let text = key.to_string();
            if !seen.insert(text.clone()) {
                continue;
            }
            rank += 1.0;
            scored.entry(text).or_insert_with(|| (key.clone(), 0.0)).1 += weight / (RANK_CONSTANT + rank);
        }
    }
    let mut keys: Vec<(Json, f64)> = scored.into_values().collect();
    keys.sort_by(|(a, a_score), (b, b_score)| {
        b_score
            .partial_cmp(a_score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| compare_keys(b, a))
    });
    keys.truncate(FUSED);
    let total = keys.len() as u64;
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    let limit = limit.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap_or(usize::MAX));

    Hits::new(
        keys.into_iter().skip(offset).take(limit).map(|(key, _)| key).collect(),
        total,
    )
}

/// Order two keys of one model: numbers by value, and other keys by their text.
fn compare_keys(a: &Json, b: &Json) -> Ordering {
    match (a, b) {
        (Json::Number(a), Json::Number(b)) => match (a.as_i64(), b.as_i64(), a.as_u64(), b.as_u64()) {
            (Some(a), Some(b), ..) => a.cmp(&b),
            (.., Some(a), Some(b)) => a.cmp(&b),
            _ => a.as_f64().partial_cmp(&b.as_f64()).unwrap_or(Ordering::Equal),
        },
        (Json::String(a), Json::String(b)) => a.cmp(b),
        (a, b) => a.to_string().cmp(&b.to_string()),
    }
}

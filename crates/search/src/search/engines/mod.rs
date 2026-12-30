//! The built-in engines with an index: Meilisearch, Typesense, Turbopuffer, and `discard`.
//!
//! Each one talks to its service through the framework's HTTP client, so `http::client::fake()`
//! records and answers their requests in tests.

mod meilisearch;
mod turbopuffer;
mod typesense;

use serde_json::Value as Json;

pub(crate) use self::meilisearch::Meilisearch;
pub(crate) use self::turbopuffer::Turbopuffer;
pub(crate) use self::typesense::Typesense;
use super::engine::{Engine, Hits, Ranking, Search};
use super::index::{Document, Field, Index};
use crate::Result;
use crate::db::Vector;
use crate::http::client::{Error as HttpError, Response};

/// How many results a search returns without `limit`.
const DEFAULT_LIMIT: u64 = 1000;

/// Keeps nothing and finds nothing, for environments that shouldn't reach a search service.
pub(crate) struct Discard;

impl Engine for Discard {
    async fn upsert(&self, _index: &Index, _documents: &[Document]) -> Result<()> {
        Ok(())
    }

    async fn delete(&self, _index: &Index, _keys: &[Json]) -> Result<()> {
        Ok(())
    }

    async fn search(&self, _index: &Index, _search: &Search) -> Result<Hits> {
        Ok(Hits::new(Vec::new(), 0))
    }

    async fn flush(&self, _index: &Index) -> Result<()> {
        Ok(())
    }

    async fn sync_index(&self, _index: &Index) -> Result<()> {
        Ok(())
    }

    async fn delete_index(&self, _name: &str) -> Result<bool> {
        Ok(false)
    }
}

/// What a semantic or hybrid search compares: the terms' embedding, or `None` when the engine
/// embeds the terms, and the least similarity of a match, when the search sets one. `None` for a
/// text search.
const fn meaning(search: &Search) -> Option<(Option<&Vector>, Option<f64>)> {
    match &search.ranking {
        Ranking::Semantic { vector, min_similarity }
        | Ranking::Hybrid {
            vector, min_similarity, ..
        } => Some((vector.as_ref(), *min_similarity)),
        Ranking::Text => None,
    }
}

/// A hybrid search's text and semantic weights, or `None` for another search.
const fn weights(search: &Search) -> Option<(f64, f64)> {
    match search.ranking {
        Ranking::Hybrid {
            text_weight,
            semantic_weight,
            ..
        } => Some((text_weight, semantic_weight)),
        _ => None,
    }
}

/// How much of a semantic or hybrid search's ranking is semantic: 1 for a semantic search, and
/// the semantic weight's share of both weights for a hybrid one.
fn semantic_ratio(search: &Search) -> f64 {
    weights(search).map_or(1.0, |(text, semantic)| semantic / (text + semantic))
}

/// The error of a semantic or hybrid search on `engine` of a model that declares no embeddings,
/// when the engine doesn't embed either. `native` says how the engine would.
fn needs_embeddings(engine: &str, index: &Index, native: &str) -> crate::Error {
    let model = index.model;
    crate::error::fail(format!(
        "a semantic or hybrid search of `{model}` on {engine} needs embeddings; declare them with \
         `#[model(searchable(embedding(dimensions = 1536)))]` and register an embedder with \
         `app.search().embed_with(..)`, or set {native}"
    ))
}

/// The index's text fields, highest weight first.
fn text_fields(index: &Index) -> Vec<&Field> {
    let mut fields: Vec<&Field> = index.fields.iter().filter(|field| field.text.is_some()).collect();
    fields.sort_by_key(|field| std::cmp::Reverse(field.weight));
    fields
}

fn no_text_fields(engine: &str, index: &Index) -> crate::Error {
    crate::error::fail(format!(
        "{engine} matches only text fields, and index `{}` has none; mark a `String` field with `#[search]`",
        index.name
    ))
}

/// No hits, and no response for `raw`, from an index that doesn't exist, such as one just flushed.
fn missing() -> Hits {
    Hits::new(Vec::new(), 0)
}

/// The response, or `None` for a `404`, which means the index doesn't exist.
fn found(response: Result<Response, HttpError>) -> Result<Option<Response>> {
    match response {
        Ok(response) if response.status() == 404 => Ok(None),
        Ok(response) => Ok(Some(response.ensure_successful()?)),
        Err(error) => Err(error.into()),
    }
}

/// The response, failing for a status outside `2xx`.
fn successful(response: Result<Response, HttpError>) -> Result<Response> {
    Ok(response?.ensure_successful()?)
}

/// The key as text, as Typesense and some filters need it.
fn key_text(key: &Json) -> String {
    match key {
        Json::String(key) => key.clone(),
        other => other.to_string(),
    }
}

/// `search`'s window: how many results to skip and how many to return.
fn window(search: &Search) -> (u64, u64) {
    (search.offset, search.limit.unwrap_or(DEFAULT_LIMIT))
}

/// An index name as a URL path segment.
fn segment(name: &str) -> String {
    name.bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(byte).to_string(),
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

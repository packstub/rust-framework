//! [Turbopuffer](https://turbopuffer.com/docs) namespaces.
//!
//! Each row's `id` holds the model's key. A search ranks rows by the BM25 score of the text
//! fields, each multiplied by its weight, and the first write to a missing namespace creates it.

use serde_json::{Map, Value as Json, json};

use super::{found, meaning, missing, needs_embeddings, segment, successful, text_fields, weights, window};
use crate::Result;
use crate::http::client::{self, PendingRequest};
use crate::search::config::TurbopufferEngine as Settings;
use crate::search::engine::{Engine, Hits, Search};
use crate::search::filter::{Filter, Operator};
use crate::search::index::{Document, EMBEDDING_COLUMN, Field, Index, Kind};

/// The most results Turbopuffer returns from one query, counting the ones it skips.
const MAX_WINDOW: u64 = 10_000;

/// The attribute that holds the text Turbopuffer embeds with `TURBOPUFFER_EMBEDDING_MODEL`.
const NATIVE_INPUT: &str = "embedding_input";

pub(crate) struct Turbopuffer {
    settings: Settings,
    api_key: String,
}

impl Turbopuffer {
    pub(crate) fn new(settings: Settings) -> Result<Self> {
        let api_key = settings.api_key.clone().ok_or_else(|| {
            crate::error::fail("the `turbopuffer` search engine needs an API key; set `TURBOPUFFER_API_KEY`")
        })?;

        Ok(Self { settings, api_key })
    }

    fn request(&self, request: PendingRequest) -> PendingRequest {
        request.token(&self.api_key)
    }

    fn namespace(&self, name: &str, path: &str) -> String {
        format!(
            "{}/v2/namespaces/{}{path}",
            self.settings.url().trim_end_matches('/'),
            segment(name)
        )
    }

    async fn query(&self, index: &Index, body: Json) -> Result<Option<Json>> {
        let request = client::post(self.namespace(&index.name, "/query")).json(body);
        let Some(response) = found(self.request(request).send().await)? else {
            return Ok(None);
        };
        if response.status() == 202 {
            return Err(crate::error::fail(format!(
                "Turbopuffer answered a query of namespace `{}` with HTTP 202, because the index the query needs is \
                 still building; try again shortly",
                index.name
            )));
        }

        Ok(Some(response.json()?))
    }

    /// Write to the namespace, creating it with the marks' schema when it's missing. A namespace
    /// with vectors compares them by cosine distance.
    async fn write(&self, index: &Index, mut body: Map<String, Json>) -> Result<()> {
        check_name(&index.name)?;
        body.insert("schema".into(), self.schema(index));
        if index.dimensions.is_some() || self.native(index).is_some() {
            body.insert("distance_metric".into(), json!("cosine_distance"));
        }
        let request = client::post(self.namespace(&index.name, "")).json(body);
        successful(self.request(request).send().await)?;

        Ok(())
    }
}

impl Engine for Turbopuffer {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> Result<()> {
        let mut rows = Vec::new();
        for document in documents {
            let mut row = document.fields.clone();
            row.insert("id".to_owned(), document.key.clone());
            // Every row of a namespace with a vector attribute needs a vector, so a row without...
            // an embedding gets a zero vector, which ranks last by meaning and keeps the row in...
            // text searches...
            if let Some(dimensions) = index.dimensions
                && row.get(EMBEDDING_COLUMN).is_none_or(Json::is_null)
            {
                row.insert(EMBEDDING_COLUMN.to_owned(), json!(vec![0.0; dimensions as usize]));
            }
            // Turbopuffer refuses to embed an empty string, so a row without text embeds a space...
            if self.native(index).is_some() {
                let text = document.text(text_fields(index));
                row.insert(
                    NATIVE_INPUT.to_owned(),
                    json!(if text.is_empty() { " ".to_owned() } else { text }),
                );
            }
            rows.push(Json::Object(row));
        }
        let mut body = Map::new();
        body.insert("upsert_rows".into(), json!(rows));
        self.write(index, body).await
    }

    async fn delete(&self, index: &Index, keys: &[Json]) -> Result<()> {
        let request = client::post(self.namespace(&index.name, "")).json(json!({ "deletes": keys }));
        found(self.request(request).send().await)?;

        Ok(())
    }

    async fn search(&self, index: &Index, search: &Search) -> Result<Hits> {
        // Turbopuffer ranks a search by its text's BM25 score, or a search without...
        // terms by one attribute, the key by default...
        let blank = search.terms.trim().is_empty();
        let order = match (blank, search.sort.as_slice()) {
            (_, []) => None,
            (true, [sort]) => Some(sort),
            (true, _) => {
                return Err(crate::error::fail(format!(
                    "Turbopuffer orders a search of `{}` by one attribute, and the search has {}; order by one",
                    index.model,
                    search.sort.len()
                )));
            }
            (false, _) => {
                return Err(crate::error::fail(format!(
                    "Turbopuffer can't order a search of `{}` with terms: it ranks it by its text's BM25 score or \
                     by one attribute, not both; remove `order_by`, or search without terms",
                    index.model
                )));
            }
        };
        if meaning(search).is_some_and(|(_, min_similarity)| min_similarity.is_some()) {
            return Err(crate::error::fail(format!(
                "Turbopuffer has no similarity cutoff, so a search of namespace `{}` can't use `min_similarity`; \
                 remove `min_similarity`, or use another engine",
                index.name
            )));
        }
        let fields = text_fields(index);
        if fields.is_empty() {
            return Err(super::no_text_fields("Turbopuffer", index));
        }
        let filters = self::filters(index, &search.filters);
        let semantic = meaning(search).is_some();
        let (offset, limit) = window(search);

        // A page past the first 10,000 matches, such as one a reader typed into the URL, is...
        // empty, and still counts them...
        let mut raw = json!({ "rows": [] });
        let mut keys: Vec<Json> = Vec::new();
        if offset < MAX_WINDOW && semantic {
            // A semantic or hybrid query has no offset, so it reads the matches up to the end of...
            // the page and keeps the page...
            let end = (offset + limit).min(MAX_WINDOW);
            let body = self.semantic(index, search, &fields, filters.as_ref(), end)?;
            let Some(found) = self.query(index, body).await? else {
                return Ok(missing());
            };
            // A reranked multi-query answers with one list, under its first result...
            let rows = if found["rows"].is_array() {
                &found["rows"]
            } else {
                &found["results"][0]["rows"]
            };
            keys = ids(rows)
                .into_iter()
                .take(usize::try_from(end).unwrap_or(usize::MAX))
                .skip(usize::try_from(offset).unwrap_or(usize::MAX))
                .collect();
            raw = found;
        } else if offset < MAX_WINDOW {
            let mut body = Map::new();
            let ranking = match order {
                _ if !blank => rank_by(&fields, &search.terms),
                Some(sort) => {
                    let attribute = if sort.field == index.key {
                        "id"
                    } else {
                        sort.field.as_str()
                    };
                    json!([attribute, if sort.descending { "desc" } else { "asc" }])
                }
                None => json!(["id", "asc"]),
            };
            body.insert("rank_by".into(), ranking);
            if let Some(filters) = &filters {
                body.insert("filters".into(), filters.clone());
            }
            body.insert("offset".into(), json!(offset));
            body.insert("limit".into(), json!(limit.min(MAX_WINDOW - offset)));
            body.extend(search.options.clone());
            let Some(found) = self.query(index, Json::Object(body)).await? else {
                return Ok(missing());
            };
            keys = ids(&found["rows"]);
            raw = found;
        }
        if !search.count {
            let total = keys.len() as u64;
            return Ok(Hits::new(keys, total).raw(raw));
        }

        // BM25 ranks only the rows with one of the terms' tokens or a word that starts with the...
        // last one, so the count matches those rows. Blank terms and a nearest-neighbor query rank...
        // every row, so they count every row...
        let mut count: Vec<Json> = Vec::new();
        if !blank && !semantic {
            let matches: Vec<Json> = fields
                .iter()
                .map(|field| json!([field.name, "ContainsAnyToken", search.terms, { "last_as_prefix": true }]))
                .collect();
            if let Some(matched) = combine("Or", matches) {
                count.push(matched);
            }
        }
        count.extend(filters);
        let mut body = json!({ "aggregate_by": { "count": ["Count"] } });
        if let Some(filter) = combine("And", count) {
            body["filters"] = filter;
        }
        let counted = self.query(index, body).await?;
        let total = counted
            .and_then(|counted| counted["aggregations"]["count"].as_u64())
            .unwrap_or_default()
            .min(MAX_WINDOW);

        Ok(Hits::new(keys, total).raw(raw))
    }

    async fn flush(&self, index: &Index) -> Result<()> {
        // Flushing deletes the namespace, and the next write creates it again...
        self.delete_index(&index.name).await?;

        Ok(())
    }

    /// Send the marks' schema through a write, which creates the namespace when it's missing.
    /// Turbopuffer adds attributes and changes their indexes in place, and refuses another type.
    async fn sync_index(&self, index: &Index) -> Result<()> {
        let mut body = Map::new();
        body.insert("create_namespace".into(), json!(true));
        self.write(index, body).await
    }

    async fn delete_index(&self, name: &str) -> Result<bool> {
        let request = client::delete(self.namespace(name, ""));

        Ok(found(self.request(request).send().await)?.is_some())
    }
}

impl Turbopuffer {
    /// The model that Turbopuffer embeds the namespace's text with: `TURBOPUFFER_EMBEDDING_MODEL`,
    /// when the model doesn't declare embeddings.
    fn native(&self, index: &Index) -> Option<&str> {
        match index.dimensions {
            Some(_) => None,
            None => self.settings.embedding_model.as_deref(),
        }
    }

    /// The query of a semantic or hybrid search's first `limit` matches. A
    /// semantic search ranks by the nearest neighbors to the terms' embedding, and a hybrid
    /// search sends a BM25 query and that nearest-neighbor query in one multi-query, which
    /// Turbopuffer fuses by reciprocal rank fusion with the search's weights.
    fn semantic(
        &self,
        index: &Index,
        search: &Search,
        fields: &[&Field],
        filters: Option<&Json>,
        limit: u64,
    ) -> Result<Json> {
        let nearest = match (index.dimensions, self.native(index)) {
            (Some(_), _) => json!([EMBEDDING_COLUMN, "ANN", meaning(search).and_then(|(vector, _)| vector)]),
            (None, Some(_)) => json!([NATIVE_INPUT, "ANN", ["Embed", search.terms]]),
            (None, None) => {
                return Err(needs_embeddings(
                    "Turbopuffer",
                    index,
                    "`TURBOPUFFER_EMBEDDING_MODEL` to a model Turbopuffer embeds with",
                ));
            }
        };
        let query = |rank_by: Json| {
            let mut query = Map::new();
            query.insert("rank_by".into(), rank_by);
            if let Some(filters) = filters {
                query.insert("filters".into(), filters.clone());
            }
            query.insert("limit".into(), json!(limit));
            query.extend(search.options.clone());
            Json::Object(query)
        };

        Ok(match weights(search) {
            Some((text, semantic)) => json!({
                "queries": [query(rank_by(fields, &search.terms)), query(nearest)],
                "rerank_by": ["RRF", { "weights": [text, semantic] }],
            }),
            None => query(nearest),
        })
    }

    /// The namespace's schema, from the marks: `id` typed by the key, each other marked field
    /// typed by its Rust type, full-text search on each text field, which a filter mark makes
    /// filterable, and an ANN index on the embedding. With `TURBOPUFFER_EMBEDDING_MODEL`, a model
    /// without embeddings gets an attribute of its text that Turbopuffer embeds.
    fn schema(&self, index: &Index) -> Json {
        let mut schema = Map::new();
        schema.insert(
            "id".into(),
            json!(if index.key_kind == Kind::Integer {
                "uint"
            } else {
                "string"
            }),
        );
        for field in index
            .fields
            .iter()
            .filter(|field| field.name != index.key && field.name != "id")
        {
            let kind = match field.kind {
                Kind::Text | Kind::Id => "string",
                Kind::Integer | Kind::Timestamp | Kind::Date => "int",
                Kind::Float => "float",
                Kind::Bool => "bool",
            };
            let value = if field.text.is_some() && field.kind == Kind::Text {
                json!({ "type": "string", "full_text_search": true, "filterable": field.filter })
            } else {
                json!(kind)
            };
            schema.insert(field.name.to_owned(), value);
        }
        if let Some(dimensions) = index.dimensions {
            schema.insert(
                EMBEDDING_COLUMN.to_owned(),
                json!({ "type": format!("[{dimensions}]f32"), "ann": true }),
            );
        }
        if let Some(model) = self.native(index) {
            schema.insert(
                NATIVE_INPUT.to_owned(),
                json!({ "type": "string", "embed": model, "filterable": false }),
            );
        }

        Json::Object(schema)
    }
}

/// The BM25 ranking of `terms` in the text fields, each multiplied by its weight.
///
/// Turbopuffer scores every prefix match 1.0, even a whole word, so each field adds a prefix
/// match of the last word to the BM25 score of the whole terms rather than matching the terms
/// with `last_as_prefix`: "carb" finds "carbonara", and whole words keep their BM25 order.
fn rank_by(fields: &[&Field], terms: &str) -> Json {
    let last = terms.split_whitespace().last().unwrap_or(terms);
    let ranks: Vec<Json> = fields
        .iter()
        .map(|field| {
            let bm25 = json!([
                "Sum",
                [
                    [field.name, "BM25", terms],
                    [field.name, "BM25", last, { "last_as_prefix": true }]
                ]
            ]);
            if field.weight == 1 {
                bm25
            } else {
                json!(["Product", field.weight, bm25])
            }
        })
        .collect();
    if let [rank] = ranks.as_slice() {
        rank.clone()
    } else {
        json!(["Sum", ranks])
    }
}

/// The `id`s of a query's rows.
fn ids(rows: &Json) -> Vec<Json> {
    rows.as_array()
        .into_iter()
        .flatten()
        .map(|row| row["id"].clone())
        .collect()
}

/// Turbopuffer names a namespace with up to 128 letters, digits, `_`, `.`, and `-`.
fn check_name(name: &str) -> Result<()> {
    let valid = (1..=128).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    if valid {
        return Ok(());
    }

    Err(crate::error::fail(format!(
        "Turbopuffer can't name a namespace `{name}`: use up to 128 letters, digits, `_`, `.`, and `-`, such as in \
         `SEARCH_PREFIX` or `#[model(searchable(index = \"..\"))]`"
    )))
}

/// The filters as a Turbopuffer filter, such as `["published", "Eq", true]`, or `None` without
/// filters. The key is `id`.
fn filters(index: &Index, filters: &[Filter]) -> Option<Json> {
    let all: Vec<Json> = filters
        .iter()
        .map(|filter| {
            let name = if filter.field == index.key {
                "id"
            } else {
                filter.field.as_str()
            };
            let operator = match filter.operator {
                Operator::Eq => "Eq",
                Operator::Ne => "NotEq",
                Operator::Lt => "Lt",
                Operator::Le => "Lte",
                Operator::Gt => "Gt",
                Operator::Ge => "Gte",
                Operator::In => "In",
                Operator::NotIn => "NotIn",
            };
            json!([name, operator, filter.value])
        })
        .collect();

    combine("And", all)
}

fn combine(operator: &str, mut items: Vec<Json>) -> Option<Json> {
    match items.len() {
        0 => None,
        1 => items.pop(),
        _ => Some(json!([operator, items])),
    }
}

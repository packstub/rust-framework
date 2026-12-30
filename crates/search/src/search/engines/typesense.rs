//! [Typesense](https://typesense.org/docs/latest/api/) collections.
//!
//! Every Typesense document has a text `id`, which holds the model's key. The collection's schema
//! comes from the marks, and the first write to a missing collection creates it.

use serde_json::{Map, Value as Json, json};

use super::{
    found, key_text, meaning, missing, needs_embeddings, segment, semantic_ratio, successful, text_fields, weights,
    window,
};
use crate::Result;
use crate::http::client::{self, PendingRequest};
use crate::search::config::TypesenseEngine as Settings;
use crate::search::engine::{Engine, Hits, Search};
use crate::search::filter::{Filter, Operator};
use crate::search::index::{Document, EMBEDDING_COLUMN, Field, Index, Kind};

/// The most results Typesense returns from one request.
const MAX_PER_PAGE: u64 = 250;

/// How many nearest neighbors a semantic or hybrid search asks for at least, so it counts up to
/// that many matches.
const NEIGHBORS: u64 = 1000;

pub(crate) struct Typesense {
    settings: Settings,
    api_key: String,
}

impl Typesense {
    pub(crate) fn new(settings: Settings) -> Result<Self> {
        let api_key = settings.api_key.clone().ok_or_else(|| {
            crate::error::fail("the `typesense` search engine needs an API key; set `TYPESENSE_API_KEY`")
        })?;

        Ok(Self { settings, api_key })
    }

    fn request(&self, request: PendingRequest) -> PendingRequest {
        request.header("X-TYPESENSE-API-KEY", &self.api_key)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.settings.url())
    }

    fn collection(&self, name: &str, path: &str) -> String {
        self.url(&format!("/collections/{}{path}", segment(name)))
    }

    async fn create(&self, index: &Index) -> Result<()> {
        let response = self
            .request(client::post(self.url("/collections")).json(self.schema(index)))
            .send()
            .await?;
        // `409` means the collection exists, perhaps from another worker's first write...
        if response.status() != 409 {
            response.ensure_successful()?;
        }

        Ok(())
    }

    async fn import(&self, index: &Index, body: &str) -> Result<Option<String>> {
        let request = client::post(self.collection(&index.name, "/documents/import"))
            .query([("action", "upsert")])
            .body(body.to_owned(), "text/plain");
        let Some(response) = found(self.request(request).send().await)? else {
            return Ok(None);
        };

        Ok(Some(response.text().into_owned()))
    }
}

impl Engine for Typesense {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> Result<()> {
        // An upsert without the optional vector keeps the document's old one in the vector index,...
        // so a row that lost its embedding is deleted first, and imported again without one...
        if index.dimensions.is_some() {
            let unembedded: Vec<Json> = documents
                .iter()
                .filter(|document| document.fields.get(EMBEDDING_COLUMN).is_none_or(Json::is_null))
                .map(|document| document.key.clone())
                .collect();
            self.delete(index, &unembedded).await?;
        }
        let mut body = String::new();
        for document in documents {
            body.push_str(&serde_json::to_string(&self::document(document))?);
            body.push('\n');
        }
        let results = match self.import(index, &body).await? {
            Some(results) => results,
            None => {
                self.create(index).await?;
                self.import(index, &body).await?.unwrap_or_default()
            }
        };
        for line in results.lines().filter(|line| !line.trim().is_empty()) {
            let result: Json = serde_json::from_str(line)?;
            if result["success"] != Json::Bool(true) {
                return Err(crate::error::fail(format!(
                    "Typesense didn't import a document into `{}`: {}",
                    index.name,
                    result["error"].as_str().unwrap_or(line)
                )));
            }
        }

        Ok(())
    }

    async fn delete(&self, index: &Index, keys: &[Json]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = keys.iter().map(|key| quote(&key_text(key))).collect::<Result<_>>()?;
        let request = client::delete(self.collection(&index.name, "/documents"))
            .query([("filter_by", format!("id:=[{}]", ids.join(",")))]);
        found(self.request(request).send().await)?;

        Ok(())
    }

    async fn search(&self, index: &Index, search: &Search) -> Result<Hits> {
        let mut parameters = text_parameters(index, search)?;
        let vector = self.semantic(index, search, &mut parameters)?;

        // Typesense returns at most 250 results a request, so a longer window takes several. A...
        // request that starts at a multiple of its size pages by `page` and `per_page`, and any...
        // other by `offset` and `limit`...
        let (offset, limit) = window(search);
        let mut keys = Vec::new();
        let mut first: Option<Json> = None;
        let mut total = 0;
        let mut start = offset;
        while start < offset + limit {
            let wanted = (offset + limit - start).min(MAX_PER_PAGE);
            let mut page = parameters.clone();
            if start % wanted == 0 {
                page.insert("page".into(), json!(start / wanted + 1));
                page.insert("per_page".into(), json!(wanted));
            } else {
                page.insert("offset".into(), json!(start));
                page.insert("limit".into(), json!(wanted));
            }
            page.extend(search.options.clone());
            start += wanted;
            let Some(raw) = self.page(index, page, vector).await? else {
                return Ok(missing());
            };
            let hits = ids(&raw);
            total = raw["found"].as_u64().unwrap_or_default();
            let short = (hits.len() as u64) < wanted;
            keys.extend(hits);
            first.get_or_insert(raw);
            if short {
                break;
            }
        }

        Ok(Hits::new(keys, total).raw(first.unwrap_or_default()))
    }

    async fn flush(&self, index: &Index) -> Result<()> {
        // Truncating deletes the documents and keeps the collection and its fields...
        let request = client::delete(self.collection(&index.name, "/documents")).query([("truncate", "true")]);
        found(self.request(request).send().await)?;

        Ok(())
    }

    /// Create the collection when it's missing. When it exists, add the fields of the marks'
    /// schema that the collection doesn't have, as optional fields, because the documents it
    /// already holds lack them, and leave the others as they are, so a field whose type changed
    /// fails Typesense's next write of it.
    async fn sync_index(&self, index: &Index) -> Result<()> {
        let request = client::get(self.collection(&index.name, ""));
        let Some(response) = found(self.request(request).send().await)? else {
            return self.create(index).await;
        };
        let existing: Json = response.json()?;
        let existing = existing["fields"].as_array().cloned().unwrap_or_default();
        let missing: Vec<Json> = self.schema(index)["fields"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|field| !existing.iter().any(|current| current["name"] == field["name"]))
            .cloned()
            .map(|mut field| {
                if field.get("optional").is_some() {
                    field["optional"] = json!(true);
                }
                field
            })
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let request = client::patch(self.collection(&index.name, "")).json(json!({ "fields": missing }));
        successful(self.request(request).send().await)?;

        Ok(())
    }

    async fn delete_index(&self, name: &str) -> Result<bool> {
        let request = client::delete(self.collection(name, ""));

        Ok(found(self.request(request).send().await)?.is_some())
    }
}

impl Typesense {
    /// The collection's schema, from the marks: each field's type from its Rust type, `facet`
    /// for a filter, `sort` for a sort, and an optional `float[]` `embedding` with the model's
    /// dimensions. Typesense's `id` is the key, so it isn't a field. With
    /// `TYPESENSE_EMBEDDING_MODEL`, a model without embeddings gets an `embedding` field that
    /// Typesense embeds from the text fields.
    fn schema(&self, index: &Index) -> Json {
        let mut fields: Vec<Json> = index
            .fields
            .iter()
            .filter(|field| field.name != "id")
            .map(|field| {
                // `sort` is explicit, because Typesense sorts numbers by default, so dropping...
                // the mark changes the field...
                json!({
                    "name": field.name,
                    "type": kind(field.kind),
                    "facet": field.filter,
                    "optional": field.optional,
                    "sort": field.sort,
                })
            })
            .collect();
        if let Some(dimensions) = index.dimensions {
            fields.push(json!({
                "name": EMBEDDING_COLUMN,
                "type": "float[]",
                "num_dim": dimensions,
                "optional": true,
            }));
        } else if let Some(model) = &self.settings.embedding_model {
            let from: Vec<&str> = queried(index).iter().map(|field| field.name).collect();
            let mut model_config = json!({ "model_name": model });
            if let Some(api_key) = &self.settings.embedding_api_key {
                model_config["api_key"] = json!(api_key);
            }
            fields.push(json!({
                "name": EMBEDDING_COLUMN,
                "type": "float[]",
                "embed": { "from": from, "model_config": model_config },
            }));
        }

        json!({ "name": index.name, "fields": fields })
    }

    /// Set the parameters of a semantic or hybrid search, and return whether the
    /// search has a vector query. With the application's embeddings, a semantic search matches
    /// every document by its vector, and a hybrid search queries the text fields beside it. With
    /// Typesense's embeddings, a semantic search queries the `embedding` field with the terms, and
    /// a hybrid search queries it after the text fields, with a weight of 0. The `vector_query`
    /// holds the terms' embedding when the application embeds, how many neighbors to count, a
    /// hybrid search's `alpha`, the semantic weight's share of both weights, and the least
    /// similarity, when the search sets one, as a distance threshold.
    fn semantic(&self, index: &Index, search: &Search, parameters: &mut Map<String, Json>) -> Result<bool> {
        let Some((vector, min_similarity)) = meaning(search) else {
            return Ok(false);
        };
        let hybrid = weights(search).is_some();
        let components = match (index.dimensions, &self.settings.embedding_model) {
            (Some(_), _) => {
                if !hybrid {
                    parameters.insert("q".into(), json!("*"));
                }
                let components: Vec<String> = vector
                    .iter()
                    .flat_map(|vector| vector.iter())
                    .map(ToString::to_string)
                    .collect();
                components.join(",")
            }
            (None, Some(_)) if !hybrid => {
                // Remote embedders refuse a prefix search of the embedding field...
                parameters.insert("query_by".into(), json!(EMBEDDING_COLUMN));
                parameters.remove("query_by_weights");
                parameters.insert("prefix".into(), json!("false"));
                String::new()
            }
            (None, Some(_)) => {
                let query_by = parameters["query_by"].as_str().unwrap_or_default().to_owned();
                let fields = query_by.split(',').count();
                parameters.insert("query_by".into(), json!(format!("{query_by},{EMBEDDING_COLUMN}")));
                if let Some(Json::String(weights)) = parameters.get("query_by_weights") {
                    let weights = format!("{weights},0");
                    parameters.insert("query_by_weights".into(), json!(weights));
                }
                parameters.insert("prefix".into(), json!(format!("{}false", "true,".repeat(fields))));
                String::new()
            }
            (None, None) => {
                return Err(needs_embeddings(
                    "Typesense",
                    index,
                    "`TYPESENSE_EMBEDDING_MODEL` to a model Typesense embeds with, such as `ts/all-MiniLM-L12-v2`",
                ));
            }
        };
        let (offset, limit) = window(search);
        let mut options = vec![format!("k: {}", (offset + limit).max(NEIGHBORS))];
        if hybrid {
            options.push(format!("alpha: {}", semantic_ratio(search)));
        }
        if let Some(min_similarity) = min_similarity {
            options.push(format!("distance_threshold: {}", 1.0 - min_similarity));
        }
        parameters.insert(
            "vector_query".into(),
            json!(format!("{EMBEDDING_COLUMN}:([{components}], {})", options.join(", "))),
        );
        parameters.insert("exclude_fields".into(), json!(EMBEDDING_COLUMN));

        Ok(true)
    }

    /// One page of the search with `parameters`, or `None` when the collection is missing. A
    /// search with a vector query goes through `multi_search` in a JSON body, because an embedding
    /// overflows a query string.
    async fn page(&self, index: &Index, parameters: Map<String, Json>, vector: bool) -> Result<Option<Json>> {
        if !vector {
            let query: Vec<(String, String)> = parameters
                .into_iter()
                .map(|(name, value)| (name, text(value)))
                .collect();
            let request = client::get(self.collection(&index.name, "/documents/search")).query(query);
            return match found(self.request(request).send().await)? {
                Some(response) => Ok(Some(response.json()?)),
                None => Ok(None),
            };
        }
        let request =
            client::post(self.url("/multi_search")).json(json!({ "searches": [searched(index, parameters)] }));
        let mut answer: Json = successful(self.request(request).send().await)?.json()?;
        result(index, answer["results"][0].take())
    }
}

/// One search of a `multi_search` of the collection, with each parameter as text, as a query
/// string sends it.
fn searched(index: &Index, parameters: Map<String, Json>) -> Json {
    let mut one: Map<String, Json> = parameters
        .into_iter()
        .map(|(name, value)| (name, Json::String(text(value))))
        .collect();
    one.insert("collection".into(), json!(index.name));
    Json::Object(one)
}

/// A parameter's value as a query string sends it.
fn text(value: Json) -> String {
    match value {
        Json::String(value) => value,
        value => value.to_string(),
    }
}

/// One result of a `multi_search`, or `None` when the collection is missing.
fn result(index: &Index, result: Json) -> Result<Option<Json>> {
    match (&result["error"], result["code"].as_u64()) {
        (Json::Null, _) if result.is_object() => Ok(Some(result)),
        (_, Some(404)) => Ok(None),
        (error, code) => Err(crate::error::fail(format!(
            "Typesense answered a search of collection `{}` with HTTP {}: {}",
            index.name,
            code.unwrap_or_default(),
            error.as_str().unwrap_or("no search result")
        ))),
    }
}

/// The `id`s of a search result's hits.
fn ids(result: &Json) -> Vec<Json> {
    result["hits"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|hit| hit["document"]["id"].clone())
        .collect()
}

/// The parameters of a text search: the terms, the text fields with their weights, the filters,
/// and the orders.
fn text_parameters(index: &Index, search: &Search) -> Result<Map<String, Json>> {
    let fields = queried(index);
    if fields.is_empty() {
        return Err(super::no_text_fields("Typesense", index));
    }
    let mut parameters = Map::new();
    // Typesense matches every document with `*`...
    let terms = if search.terms.trim().is_empty() {
        "*"
    } else {
        &search.terms
    };
    parameters.insert("q".into(), json!(terms));
    let names: Vec<&str> = fields.iter().map(|field| field.name).collect();
    let weights: Vec<u32> = fields.iter().map(|field| field.weight).collect();
    parameters.insert("query_by".into(), json!(names.join(",")));
    if weights.iter().any(|weight| *weight != 1) {
        let weights: Vec<String> = weights.iter().map(ToString::to_string).collect();
        parameters.insert("query_by_weights".into(), json!(weights.join(",")));
    }
    if !search.filters.is_empty() {
        let filters = search
            .filters
            .iter()
            .map(|filter| self::filter(index, filter))
            .collect::<Result<Vec<_>>>()?;
        parameters.insert("filter_by".into(), json!(filters.join(" && ")));
    }
    if !search.sort.is_empty() {
        if search.sort.iter().any(|sort| sort.field == index.key) {
            return Err(crate::error::fail(format!(
                "Typesense can't order a search of `{}` by its key, because it keeps the key as each document's \
                 text `id`, which it can't sort by; mark another field `#[search(sortable)]`, such as a timestamp, and \
                 order by it",
                index.model
            )));
        }
        let sort: Vec<String> = search
            .sort
            .iter()
            .map(|sort| format!("{}:{}", sort.field, if sort.descending { "desc" } else { "asc" }))
            .collect();
        parameters.insert("sort_by".into(), json!(sort.join(",")));
    }
    parameters.insert("include_fields".into(), json!("id"));

    Ok(parameters)
}

/// The text fields that a search queries: the text fields other than `id`, highest weight first.
fn queried(index: &Index) -> Vec<&Field> {
    text_fields(index)
        .into_iter()
        .filter(|field| field.name != "id")
        .collect()
}

const fn kind(kind: Kind) -> &'static str {
    match kind {
        Kind::Text | Kind::Id => "string",
        Kind::Integer | Kind::Timestamp | Kind::Date => "int64",
        Kind::Float => "float",
        Kind::Bool => "bool",
    }
}

/// A document with the key as its text `id`. The `embedding` field is optional, and Typesense
/// rejects a `null` vector, so a row without an embedding leaves it out.
fn document(document: &Document) -> Json {
    let mut object = document.fields.clone();
    if object.get(EMBEDDING_COLUMN).is_some_and(Json::is_null) {
        object.remove(EMBEDDING_COLUMN);
    }
    object.insert("id".to_owned(), Json::String(key_text(&document.key)));
    Json::Object(object)
}

/// The filter as a condition of a Typesense `filter_by`, such as `rank:>2`.
fn filter(index: &Index, filter: &Filter) -> Result<String> {
    let field = filter.field.as_str();
    let name = if field == index.key { "id" } else { field };
    // The key is each document's text `id`, which Typesense compares only for equality...
    let value = |value: &Json| {
        if value.is_null() {
            return Err(crate::error::fail(format!(
                "Typesense can't filter `{field}` by null; filter by an indexed boolean field instead"
            )));
        }
        if field == index.key {
            quote(&key_text(value))
        } else {
            self::value(value)
        }
    };
    let symbol = match filter.operator {
        Operator::Eq | Operator::In => ":=",
        Operator::Ne | Operator::NotIn => ":!=",
        _ if field == index.key => {
            return Err(crate::error::fail(format!(
                "Typesense keeps the key of collection `{}` as each document's `id`, which it compares only as \
                 text; filter the key with `eq`, `ne`, `is_in`, or `is_not_in`",
                index.name
            )));
        }
        _ if is_text(index, field) => return Err(text_range(field)),
        Operator::Lt => ":<",
        Operator::Le => ":<=",
        Operator::Gt => ":>",
        Operator::Ge => ":>=",
    };
    let value = match &filter.value {
        Json::Array(values) => format!("[{}]", values.iter().map(value).collect::<Result<Vec<_>>>()?.join(",")),
        other => value(other)?,
    };

    Ok(format!("{name}{symbol}{value}"))
}

/// A value in `filter_by`. Text is wrapped in backticks, so commas and operators in it stay text.
fn value(value: &Json) -> Result<String> {
    match value {
        Json::String(text) => quote(text),
        other => Ok(other.to_string()),
    }
}

fn quote(text: &str) -> Result<String> {
    if text.contains('`') {
        return Err(crate::error::fail(format!(
            "Typesense can't filter by {text:?}, because it has no way to escape its backtick"
        )));
    }

    Ok(format!("`{text}`"))
}

/// Whether `field` holds text, which Typesense can't compare with a range.
fn is_text(index: &Index, field: &str) -> bool {
    index
        .field(field)
        .is_some_and(|field| matches!(field.kind, Kind::Text | Kind::Id))
}

/// The error of a range of text, which Typesense answers with no documents rather than an error.
fn text_range(field: &str) -> crate::Error {
    crate::error::fail(format!(
        "Typesense can't compare the text of `{field}` with `lt`, `le`, `gt`, or `ge`; filter `{field}` with \
         `eq` or `is_in`, or search with another engine"
    ))
}

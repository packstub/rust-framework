//! [Meilisearch](https://www.meilisearch.com/docs/reference/api/overview) indexes.

use serde_json::{Map, Value as Json, json};

use super::{found, meaning, missing, needs_embeddings, segment, semantic_ratio, successful, text_fields, window};
use crate::Result;
use crate::http::client::{self, PendingRequest};
use crate::search::config::{MeilisearchEmbedder, MeilisearchEngine as Settings};
use crate::search::engine::{Engine, Hits, Search};
use crate::search::filter::{Filter, Operator};
use crate::search::index::{Document, EMBEDDING_COLUMN, Field, Index};

pub(crate) struct Meilisearch {
    settings: Settings,
}

impl Meilisearch {
    pub(crate) const fn new(settings: Settings) -> Self {
        Self { settings }
    }

    fn request(&self, request: PendingRequest) -> PendingRequest {
        match &self.settings.key {
            Some(key) => request.token(key),
            None => request,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.settings.host.trim_end_matches('/'))
    }

    fn index_url(&self, name: &str, path: &str) -> String {
        self.url(&format!("/indexes/{}{path}", segment(name)))
    }
}

impl Engine for Meilisearch {
    async fn upsert(&self, index: &Index, documents: &[Document]) -> Result<()> {
        let documents: Vec<Json> = documents
            .iter()
            .map(|document| {
                let mut object = document.fields.clone();
                object.insert(index.key.to_owned(), document.key.clone());
                // Meilisearch reads a userProvided embedder's vectors from `_vectors`, and `null`...
                // for a row without one...
                if index.dimensions.is_some() {
                    let vector = object.remove(EMBEDDING_COLUMN).unwrap_or(Json::Null);
                    object.insert("_vectors".into(), json!({ EMBEDDING_COLUMN: vector }));
                }
                Json::Object(object)
            })
            .collect();
        let request = client::post(self.index_url(&index.name, "/documents"))
            .query([("primaryKey", index.key)])
            .json(documents);
        successful(self.request(request).send().await)?;

        Ok(())
    }

    async fn delete(&self, index: &Index, keys: &[Json]) -> Result<()> {
        let request = client::post(self.index_url(&index.name, "/documents/delete-batch")).json(keys);
        found(self.request(request).send().await)?;

        Ok(())
    }

    async fn search(&self, index: &Index, search: &Search) -> Result<Hits> {
        let (offset, limit) = window(search);
        let mut body = Map::new();
        body.insert("q".into(), json!(search.terms));
        if !search.filters.is_empty() {
            body.insert("filter".into(), json!(expression(&search.filters)?));
        }
        if !search.sort.is_empty() {
            let mut sort: Vec<String> = search
                .sort
                .iter()
                .map(|sort| format!("{}:{}", sort.field, if sort.descending { "desc" } else { "asc" }))
                .collect();
            // Meilisearch lists rows that tie on the order in its own order, so the key breaks the...
            // tie, newest first, as on the `database` engine...
            if !search.sort.iter().any(|sort| sort.field == index.key) {
                sort.push(format!("{}:desc", index.key));
            }
            body.insert("sort".into(), json!(sort));
        }
        self.semantic(index, search, &mut body)?;
        // `page` and `hitsPerPage` make Meilisearch count every match, so `totalHits` is exact...
        if limit > 0 && offset % limit == 0 {
            body.insert("hitsPerPage".into(), json!(limit));
            body.insert("page".into(), json!(offset / limit + 1));
        } else {
            body.insert("offset".into(), json!(offset));
            body.insert("limit".into(), json!(limit));
        }
        body.insert("attributesToRetrieve".into(), json!([index.key]));
        body.extend(search.options.clone());

        let request = client::post(self.index_url(&index.name, "/search")).json(body);
        let Some(response) = found(self.request(request).send().await)? else {
            return Ok(missing());
        };
        let raw: Json = response.json()?;
        let keys = raw["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|hit| hit[index.key].clone())
            .collect();
        let total = raw["totalHits"]
            .as_u64()
            .or_else(|| raw["estimatedTotalHits"].as_u64())
            .unwrap_or_default();

        Ok(Hits::new(keys, total).raw(raw))
    }

    async fn flush(&self, index: &Index) -> Result<()> {
        let request = client::delete(self.index_url(&index.name, "/documents"));
        found(self.request(request).send().await)?;

        Ok(())
    }

    /// Create the index when it's missing, and send the settings the marks derive.
    /// `sort` moves ahead of the index's other ranking rules, so `order_by` decides the order and
    /// relevance only breaks ties. An embedder goes only when it differs from the index's, so
    /// changing only its API key doesn't embed the documents again. The command waits for each
    /// task, so searches after a deploy see the new settings.
    async fn sync_index(&self, index: &Index) -> Result<()> {
        let existing = client::get(self.index_url(&index.name, ""));
        if found(self.request(existing).send().await)?.is_none() {
            let create = client::post(self.url("/indexes")).json(json!({ "uid": index.name, "primaryKey": index.key }));
            let task: Json = successful(self.request(create).send().await)?.json()?;
            // The index exists once Meilisearch runs the task that creates it, and the settings...
            // below are the new index's...
            self.finished(&task["taskUid"], &format!("create index `{}`", index.name))
                .await?;
        }
        let current = client::get(self.index_url(&index.name, "/settings"));
        let current: Json = successful(self.request(current).send().await)?.json()?;

        let rules: Vec<Json> = match current["rankingRules"].as_array() {
            Some(rules) => rules.clone(),
            None => DEFAULT_RULES.iter().map(|rule| json!(rule)).collect(),
        };
        let mut ranking = vec![json!("sort")];
        ranking.extend(rules.into_iter().filter(|rule| rule != "sort"));
        let mut wanted = settings(index, self.settings.embedder.as_ref());
        wanted.insert("rankingRules".into(), json!(ranking));
        // Laravel owns the `laravel` embedder, so it goes once the configuration drops it...
        if current["embedders"].get(LARAVEL_EMBEDDER).is_some() {
            let embedders = wanted.entry("embedders").or_insert_with(|| json!({}));
            if embedders.get(LARAVEL_EMBEDDER).is_none() {
                embedders[LARAVEL_EMBEDDER] = Json::Null;
            }
        }
        if let Some(Json::Object(embedders)) = wanted.get_mut("embedders") {
            embedders.retain(|name, embedder| !same_embedder(embedder, &current["embedders"][name]));
            if embedders.is_empty() {
                wanted.remove("embedders");
            }
        }

        let request = client::patch(self.index_url(&index.name, "/settings")).json(wanted);
        let task: Json = successful(self.request(request).send().await)?.json()?;
        let what = format!("update the settings of index `{}`", index.name);
        self.finished(&task["taskUid"], &what).await
    }

    async fn delete_index(&self, name: &str) -> Result<bool> {
        // Meilisearch accepts the deletion of a missing index as a task that fails later, so ask...
        // first...
        let existing = client::get(self.index_url(name, ""));
        if found(self.request(existing).send().await)?.is_none() {
            return Ok(false);
        }
        let request = client::delete(self.index_url(name, ""));
        found(self.request(request).send().await)?;

        Ok(true)
    }
}

impl Meilisearch {
    /// Add the parameters of a semantic or hybrid search to `body`: the embedder
    /// with its semantic ratio, 1 for a semantic search and the semantic weight's share of both
    /// weights for a hybrid one, the terms' embedding when the application embeds, and the least
    /// similarity, when the search sets one, as the ranking score threshold.
    fn semantic(&self, index: &Index, search: &Search, body: &mut Map<String, Json>) -> Result<()> {
        let Some((vector, min_similarity)) = meaning(search) else {
            return Ok(());
        };
        let embedder = match (index.dimensions, &self.settings.embedder) {
            (Some(_), _) => {
                body.insert("vector".into(), json!(vector));
                EMBEDDING_COLUMN.to_owned()
            }
            (None, Some(MeilisearchEmbedder::Named(name))) => name.clone(),
            (None, Some(MeilisearchEmbedder::HuggingFace { .. } | MeilisearchEmbedder::OpenAi { .. })) => {
                LARAVEL_EMBEDDER.to_owned()
            }
            (None, None) => {
                return Err(needs_embeddings(
                    "Meilisearch",
                    index,
                    "`MEILISEARCH_EMBEDDING_SOURCE` to `huggingFace` or `openAi` so `search:index` sets up an \
                     embedder, or `MEILISEARCH_EMBEDDER` to an embedder in the index's settings",
                ));
            }
        };
        body.insert(
            "hybrid".into(),
            json!({ "embedder": embedder, "semanticRatio": semantic_ratio(search) }),
        );
        if let Some(min_similarity) = min_similarity {
            body.insert("rankingScoreThreshold".into(), json!(min_similarity));
        }

        Ok(())
    }

    /// Wait for the task `uid`, which does `what`, to finish. Another process creating the index
    /// first counts as created.
    async fn finished(&self, uid: &Json, what: &str) -> Result<()> {
        loop {
            let request = client::get(self.url(&format!("/tasks/{uid}")));
            let task: Json = successful(self.request(request).send().await)?.json()?;
            match task["status"].as_str() {
                Some("succeeded") => return Ok(()),
                Some("failed" | "canceled") if task["error"]["code"] == "index_already_exists" => return Ok(()),
                Some(status @ ("failed" | "canceled")) => {
                    return Err(crate::error::fail(format!(
                        "Meilisearch didn't {what}: {}",
                        task["error"]["message"].as_str().unwrap_or(status)
                    )));
                }
                Some("enqueued" | "processing") => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
                _ => {
                    return Err(crate::error::fail(format!(
                        "Meilisearch's answer to `GET /tasks/{uid}` isn't a task: {task}"
                    )));
                }
            }
        }
    }
}

/// Meilisearch's ranking rules before an index's settings change them.
const DEFAULT_RULES: [&str; 6] = ["words", "typo", "proximity", "attribute", "sort", "exactness"];

/// The name of the embedder that `search:index` sets up from `MEILISEARCH_EMBEDDING_SOURCE`.
const LARAVEL_EMBEDDER: &str = "laravel";

/// The settings that the marks derive: the text fields to search, highest weight first, then the
/// key and the fields to filter on, the key and the fields to sort by, and a `userProvided`
/// embedder named `embedding` for a model that declares embeddings. A model without them gets the configured Hugging Face
/// or OpenAI embedder, named `laravel`, which embeds the text fields in field order, joined with
/// blank lines.
fn settings(index: &Index, embedder: Option<&MeilisearchEmbedder>) -> Map<String, Json> {
    let searchable: Vec<&str> = text_fields(index).iter().map(|field| field.name).collect();
    let marked = |role: fn(&Field) -> bool| {
        let mut names = vec![index.key];
        names.extend(
            index
                .fields
                .iter()
                .filter(|field| role(field) && field.name != index.key)
                .map(|field| field.name),
        );
        names
    };

    let mut settings = Map::new();
    settings.insert("searchableAttributes".into(), json!(searchable));
    settings.insert("filterableAttributes".into(), json!(marked(|field| field.filter)));
    settings.insert("sortableAttributes".into(), json!(marked(|field| field.sort)));
    if let Some(dimensions) = index.dimensions {
        settings.insert(
            "embedders".into(),
            json!({ EMBEDDING_COLUMN: { "source": "userProvided", "dimensions": dimensions } }),
        );
    } else if let Some(embedder) = embedder {
        let template = index
            .fields
            .iter()
            .filter(|field| field.text.is_some())
            .map(|field| format!("{{{{doc.{}}}}}", field.name))
            .collect::<Vec<_>>()
            .join("\n\n");
        let native = match embedder {
            MeilisearchEmbedder::HuggingFace { model } => {
                json!({ "source": "huggingFace", "model": model, "documentTemplate": template })
            }
            MeilisearchEmbedder::OpenAi { model, api_key } => {
                json!({ "source": "openAi", "model": model, "apiKey": api_key, "documentTemplate": template })
            }
            MeilisearchEmbedder::Named(_) => return settings,
        };
        settings.insert("embedders".into(), json!({ LARAVEL_EMBEDDER: native }));
    }

    settings
}

/// Whether the index's `current` embedder already is `wanted`. Meilisearch answers with the
/// defaults of the fields Laravel leaves out and its `apiKey` masked, so only the fields Laravel
/// sends are compared, without the key. A removed embedder is `null`, which differs from any.
fn same_embedder(wanted: &Json, current: &Json) -> bool {
    wanted.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(field, value)| field == "apiKey" || current[field] == *value)
    })
}

/// The filters as a Meilisearch filter expression, such as `published = true AND rank > 2`.
fn expression(filters: &[Filter]) -> Result<String> {
    let conditions = filters
        .iter()
        .map(|filter| {
            match (filter.operator, &filter.value) {
                (Operator::Eq, Json::Null) => return Ok(format!("{} IS NULL", filter.field)),
                (Operator::Ne, Json::Null) => return Ok(format!("{} IS NOT NULL", filter.field)),
                _ => {}
            }
            let symbol = match filter.operator {
                Operator::Eq => "=",
                Operator::Ne => "!=",
                Operator::Lt => "<",
                Operator::Le => "<=",
                Operator::Gt => ">",
                Operator::Ge => ">=",
                Operator::In => "IN",
                Operator::NotIn => "NOT IN",
            };
            let value = match &filter.value {
                Json::Array(values) => {
                    format!("[{}]", values.iter().map(value).collect::<Result<Vec<_>>>()?.join(", "))
                }
                other => value(other)?,
            };
            Ok(format!("{} {symbol} {value}", filter.field))
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(conditions.join(" AND "))
}

/// A value in a filter expression. Text is quoted, with `"` and `\` escaped.
fn value(value: &Json) -> Result<String> {
    match value {
        Json::Null => Err(crate::error::fail(
            "Meilisearch can't compare a range or list with null; use `is_null` or `is_not_null` to check for null",
        )),
        Json::String(text) => Ok(format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))),
        other => Ok(other.to_string()),
    }
}

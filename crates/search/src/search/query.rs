//! The search that `Post::search(terms)` starts, and the rules its filters and orders follow on
//! every engine.

use std::collections::HashMap;
use std::fmt;
use std::panic::Location;
use std::sync::Arc;

use futures_util::TryFutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value as Json};

use super::Searchable;
use super::engine::{self, ErasedEngine, Hits, Ranking, Search};
use super::filter::{Filter, Rules, Sort};
use super::index::{Index, key_json};
use super::semantic;
use crate::Result;
use crate::db::{Builder, Condition, Direction, IntoCondition, Order, OrderColumn};
use crate::error::{ErrorInternals as _, returned_here};
use crate::model::{IntoEager, Model};
use crate::pagination::{Paginate, Paginator, SimplePaginator, paginate_with, simple_paginate_with};

/// A search of model `M`'s index, which `Post::search(terms)` starts.
///
/// Narrow it with [`filter`](Self::filter), order it with [`order_by`](Self::order_by), and run it
/// with [`get`](Self::get), [`first`](Self::first), [`keys`](Self::keys),
/// [`paginate`](Self::paginate), or [`simple_paginate`](Self::simple_paginate):
///
/// ```no_run
/// # use laravel::model::model;
/// # use laravel::search::Searchable;
/// # use laravel::time::Timestamp;
/// # #[model(searchable)]
/// # pub struct Post {
/// #     pub id: i64,
/// #     #[search]
/// #     pub title: String,
/// #     #[search(filterable)]
/// #     pub published: bool,
/// #     #[search(filterable, sortable)]
/// #     pub created_at: Timestamp,
/// # }
/// # impl Searchable for Post {}
/// # async fn example() -> laravel::Result<()> {
/// let posts = Post::search("rust")
///     .filter(Post::published.eq(true))
///     .latest(Post::created_at)
///     .limit(20)
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// A search takes the conditions and orders of a model query, but an engine other than a database
/// can't run SQL. So a filter compares a field marked `#[search(filterable)]`, or the key, with a value
/// through `eq`, `ne`, `lt`, `le`, `gt`, `ge`, `is_in`, `is_not_in`, `is_null`, or `is_not_null`,
/// one comparison per [`filter`](Self::filter). An order names a field marked
/// `#[search(sortable)]`. Any other filter or order, such as one combined with `&`, `|`, or `!`, or a
/// `between`, fails when the search runs, on every engine, with an error that names the mark or the
/// condition to change.
///
/// Blank terms match every indexed row that passes the filters, in the order the search asks for.
///
/// [`semantic`](Self::semantic) and [`hybrid`](Self::hybrid) rank the results by meaning instead,
/// so a semantic or hybrid search with an order fails when it runs. So do
/// [`min_similarity`](Self::min_similarity) on a text search and [`weights`](Self::weights) on a
/// search that isn't hybrid.
#[must_use = "a search does nothing until it runs"]
pub struct Query<M: Model> {
    terms: String,
    /// `indexed(M::query())` with the relations that `with` loads, which the results come from.
    base: Builder<M>,
    filters: Vec<Condition>,
    orders: Vec<Order>,
    limit: Option<u64>,
    options: Map<String, Json>,
    mode: Mode,
    min_similarity: Option<f64>,
    weights: Option<(f64, f64)>,
}

/// How a [`Query`] ranks its results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Text,
    Semantic,
    Hybrid,
}

impl Mode {
    /// The name of a search of this mode in messages, such as `semantic search`.
    const fn name(self) -> &'static str {
        match self {
            Self::Text => "text search",
            Self::Semantic => "semantic search",
            Self::Hybrid => "hybrid search",
        }
    }
}

impl<M: Model> Clone for Query<M> {
    fn clone(&self) -> Self {
        Self {
            terms: self.terms.clone(),
            base: self.base.clone(),
            filters: self.filters.clone(),
            orders: self.orders.clone(),
            limit: self.limit,
            options: self.options.clone(),
            mode: self.mode,
            min_similarity: self.min_similarity,
            weights: self.weights,
        }
    }
}

impl<M: Model> fmt::Debug for Query<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Query")
            .field("model", &M::META.name)
            .field("mode", &self.mode.name())
            .field("terms", &self.terms)
            .field("filters", &self.filters)
            .field("orders", &self.orders)
            .field("limit", &self.limit)
            .field("options", &self.options)
            .field("min_similarity", &self.min_similarity)
            .field("weights", &self.weights)
            .finish_non_exhaustive()
    }
}

impl<M: Searchable> Query<M> {
    #[doc(hidden)]
    pub fn __new(terms: impl Into<String>) -> Self {
        Self {
            terms: terms.into(),
            base: M::indexed(crate::model::__query::<M>()),
            filters: Vec::new(),
            orders: Vec::new(),
            limit: None,
            options: Map::new(),
            mode: Mode::Text,
            min_similarity: None,
            weights: None,
        }
    }

    /// Order the results by a field marked `#[search(sortable)]`, such as
    /// `Post::created_at.desc()`. Each call adds to the earlier orders.
    ///
    /// Without an order, the most relevant results come first.
    pub fn order_by(mut self, order: impl Into<Order>) -> Self {
        self.orders.push(order.into());
        self
    }

    /// Order the results by `column`, newest first.
    pub fn latest(self, column: impl OrderColumn<M>) -> Self {
        self.order_by(column.__order(Direction::Desc))
    }

    /// Order the results by `column`, oldest first.
    pub fn oldest(self, column: impl OrderColumn<M>) -> Self {
        self.order_by(column.__order(Direction::Asc))
    }

    /// Rank the results by meaning: by the similarity of each row's embedding to the terms'
    /// embedding, most similar first. A semantic search doesn't match the text fields, so
    /// `"pasta recipes"` finds a post titled "How I make carbonara":
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::search::Searchable;
    /// # #[model(searchable(embedding(dimensions = 1536)))]
    /// # pub struct Post {
    /// #     pub id: i64,
    /// #     #[search]
    /// #     pub title: String,
    /// # }
    /// # impl Searchable for Post {}
    /// # async fn example() -> laravel::Result<()> {
    /// let posts = Post::search("pasta recipes").semantic().min_similarity(0.5).limit(10).get().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// The model needs `#[model(searchable(embedding(dimensions = N)))]`, and the application an
    /// embedder from `app.search().embed_with(..)`, or the engine its own embedding model. On the
    /// `database` engine, the results are the rows whose similarity is at least
    /// [`min_similarity`](Query::min_similarity), 0.4 by default. Meilisearch and Typesense apply
    /// no cutoff without `min_similarity`, and Turbopuffer has none. Similarity is the order, so a
    /// search that already has an order fails when it runs.
    pub const fn semantic(mut self) -> Self {
        self.mode = Mode::Semantic;
        self
    }

    /// Rank the results by both text and meaning, so the rows that both rankings place high come
    /// first, each ranking counting as [`weights`](Query::weights) says. Each engine merges the
    /// two rankings its own way. The `database` engine merges the first 1,000 text matches and
    /// the first 1,000 semantic matches by each row's rank in them, so it has at most 1,000
    /// results.
    ///
    /// It needs what [`semantic`](Self::semantic) needs.
    pub const fn hybrid(mut self) -> Self {
        self.mode = Mode::Hybrid;
        self
    }

    /// Keep the results of a semantic search, or the semantic matches of a hybrid one, whose
    /// cosine similarity to the terms is at least `similarity`, from 0 to 1. It's 0.4 by default
    /// on the `database` engine. Meilisearch takes it as a ranking score threshold, and Typesense
    /// as a distance threshold of `1 - similarity`. Turbopuffer has no similarity cutoff, so a
    /// search there with `min_similarity` fails when it runs.
    pub const fn min_similarity(mut self, similarity: f64) -> Self {
        self.min_similarity = Some(similarity);
        self
    }

    /// Set how much a hybrid search's text ranking and semantic ranking count, each a positive
    /// number. Both count as 1 by default, so `weights(1.0, 2.0)` counts the semantic ranking
    /// twice as much.
    pub const fn weights(mut self, text: f64, semantic: f64) -> Self {
        self.weights = Some((text, semantic));
        self
    }

    /// Keep the results that meet `condition`, a comparison of one field marked
    /// `#[search(filterable)]`, or the key, with `eq`, `ne`, `lt`, `le`, `gt`, `ge`, `is_in`,
    /// `is_not_in`, `is_null`, or `is_not_null`. Each call adds to the earlier conditions with
    /// `and`. A `None` adds no condition. A condition combined with `&`, `|`, or `!`, or one that
    /// only SQL can run, fails when the search runs.
    pub fn filter(mut self, condition: impl IntoCondition) -> Self {
        self.filters.extend(condition.into_condition());
        self
    }

    /// Apply `clauses` when `condition` holds.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::search::Searchable;
    /// # #[model(searchable)]
    /// # pub struct Post { pub id: i64, #[search] pub title: String, #[search(filterable)] pub published: bool }
    /// # impl Searchable for Post {}
    /// # async fn example() -> laravel::Result<()> {
    /// let published_only = true;
    /// let posts = Post::search("rust")
    ///     .when(published_only, |search| search.filter(Post::published.eq(true)))
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn when(self, condition: bool, clauses: impl FnOnce(Self) -> Self) -> Self {
        if condition { clauses(self) } else { self }
    }

    /// Apply `clauses` when `value` is `Some`, passing them the value inside it.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::search::Searchable;
    /// # #[model(searchable)]
    /// # pub struct Post { pub id: i64, #[search] pub title: String, #[search(filterable)] pub category_id: i64 }
    /// # impl Searchable for Post {}
    /// # async fn example() -> laravel::Result<()> {
    /// let category: Option<i64> = Some(3);
    /// let posts = Post::search("rust")
    ///     .when_some(category, |search, category| search.filter(Post::category_id.eq(category)))
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn when_some<V>(self, value: Option<V>, clauses: impl FnOnce(Self, V) -> Self) -> Self {
        match value {
            Some(value) => clauses(self, value),
            None => self,
        }
    }

    /// Load `relations` into each result, as a model query's `with` does. Pass one relation or a
    /// tuple of relations.
    #[track_caller]
    pub fn with(mut self, relations: impl IntoEager<M>) -> Self {
        self.base = self.base.with(relations);
        self
    }

    /// Return at most `limit` results from [`get`](Self::get) and [`keys`](Self::keys).
    pub const fn limit(mut self, limit: u64) -> Self {
        self.limit = Some(limit);
        self
    }

    /// Merge `options` into the request that the engine sends, such as
    /// `json!({ "matchingStrategy": "all" })` for Meilisearch or `json!({ "num_typos": 0 })` for
    /// Typesense. An option replaces Laravel's value of the same name, and each call adds to the
    /// earlier options.
    ///
    /// The search fails on the `database` engine, which runs a query rather than sending a request.
    ///
    /// # Panics
    ///
    /// Panics when `options` isn't a JSON object.
    #[track_caller]
    pub fn options(mut self, options: Json) -> Self {
        let Json::Object(options) = options else {
            panic!("`Query::options` takes a JSON object, such as `json!({{ \"matchingStrategy\": \"all\" }})`");
        };
        self.options.extend(options);
        self
    }

    /// Return the engine's whole response to the search, as JSON, without loading models.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::search::Searchable;
    /// # #[model(searchable)]
    /// # pub struct Post {
    /// #     pub id: i64,
    /// #     #[search]
    /// #     pub title: String,
    /// # }
    /// # impl Searchable for Post {}
    /// # async fn example() -> laravel::Result<()> {
    /// let response = Post::search("pasta").raw().await?;
    ///
    /// // On Meilisearch, the hits...
    /// let hits = &response["hits"];
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails as [`get`](Self::get) does, and on the `database` engine, which runs a query rather
    /// than sending a request.
    #[track_caller]
    pub fn raw(&self) -> BoxFuture<'static, Result<Json>> {
        let search = self.clone();
        Box::pin(returned_here(async move {
            match search.prepare().await? {
                Prepared::Database(_) | Prepared::Fused(_) => Err(crate::error::fail(format!(
                    "the `database` engine runs a search of `{}` as a query, so it has no response for `raw`; use \
                     `get` or `keys`",
                    M::META.name
                ))),
                Prepared::Engine(engine, request) => Ok(engine.search(&Index::of::<M>(), &request).await?.raw),
            }
        }))
    }

    /// Return the results, in the engine's order.
    ///
    /// # Errors
    ///
    /// Fails when the terms are blank, when a filter or an order breaks the rules above, when a
    /// semantic or hybrid search can't run, or when the engine, the embedder, or the database
    /// fails.
    #[track_caller]
    pub fn get(&self) -> BoxFuture<'static, Result<Vec<M>>> {
        let search = self.clone();
        Box::pin(returned_here(async move {
            match search.prepare().await? {
                Prepared::Database(query) => query.get().await,
                Prepared::Fused(rankings) => load(&search.base, rankings.window(0, search.limit).keys).await,
                Prepared::Engine(engine, request) => {
                    let hits = engine.search(&Index::of::<M>(), &request).await?;
                    load(&search.base, hits.keys).await
                }
            }
        }))
    }

    /// Return the first result, or `None` when nothing matches.
    ///
    /// # Errors
    ///
    /// Fails as [`get`](Self::get) does.
    #[track_caller]
    pub fn first(&self) -> BoxFuture<'static, Result<Option<M>>> {
        let results = self.clone().limit(1).get();
        Box::pin(async move { Ok(results.await?.into_iter().next()) })
    }

    /// Return the keys of the results, in the engine's order, without loading the models.
    ///
    /// # Errors
    ///
    /// Fails as [`get`](Self::get) does.
    #[track_caller]
    pub fn keys(&self) -> BoxFuture<'static, Result<Vec<M::Key>>> {
        let search = self.clone();
        Box::pin(returned_here(async move {
            match search.prepare().await? {
                Prepared::Database(query) => query.pluck(M::META.key).await,
                Prepared::Fused(rankings) => decode::<M>(&rankings.window(0, search.limit).keys),
                Prepared::Engine(engine, request) => {
                    decode::<M>(&engine.search(&Index::of::<M>(), &request).await?.keys)
                }
            }
        }))
    }

    /// Return the page of results that the request's `page` query parameter asks for, with
    /// `per_page` results on each page and the total from the engine.
    ///
    /// The page links keep the request's whole query string, so page 2 of `?q=rust` keeps
    /// `q=rust`. The search ignores [`limit`](Self::limit). A hybrid search's pages share its
    /// 1,000 results at most, so a page after them is empty.
    ///
    /// # Errors
    ///
    /// Awaiting the page fails as [`get`](Self::get) does.
    #[track_caller]
    pub fn paginate(&self, per_page: u64) -> Paginate<Paginator<M>> {
        let search = self.unlimited();
        let caller = Location::caller();
        paginate_with(per_page, move |offset, limit| {
            Box::pin(
                async move {
                    match search.prepare().await? {
                        Prepared::Database(query) => {
                            let total = query.count().await?;
                            let items = if offset < total {
                                query.offset(offset).limit(limit).get().await?
                            } else {
                                Vec::new()
                            };
                            Ok((items, total))
                        }
                        Prepared::Fused(rankings) => {
                            let hits = rankings.window(offset, Some(limit));
                            Ok((load(&search.base, hits.keys).await?, hits.total))
                        }
                        Prepared::Engine(engine, request) => {
                            let hits = engine
                                .search(&Index::of::<M>(), &request.window(offset, limit, true))
                                .await?;
                            Ok((load(&search.base, hits.keys).await?, hits.total))
                        }
                    }
                }
                .map_err(move |error: crate::Error| error.returned_at(caller)),
            )
        })
    }

    /// Return a page of results that knows only whether another page follows, as
    /// [`paginate`](Self::paginate) does, without counting every result.
    ///
    /// # Errors
    ///
    /// Awaiting the page fails as [`get`](Self::get) does.
    #[track_caller]
    pub fn simple_paginate(&self, per_page: u64) -> Paginate<SimplePaginator<M>> {
        let search = self.unlimited();
        let caller = Location::caller();
        simple_paginate_with(per_page, move |offset, limit| {
            Box::pin(
                async move {
                    match search.prepare().await? {
                        Prepared::Database(query) => query.offset(offset).limit(limit).get().await,
                        Prepared::Fused(rankings) => {
                            load(&search.base, rankings.window(offset, Some(limit)).keys).await
                        }
                        Prepared::Engine(engine, request) => {
                            let Hits { keys, .. } = engine
                                .search(&Index::of::<M>(), &request.window(offset, limit, false))
                                .await?;
                            load(&search.base, keys).await
                        }
                    }
                }
                .map_err(move |error: crate::Error| error.returned_at(caller)),
            )
        })
    }

    fn unlimited(&self) -> Self {
        Self {
            limit: None,
            ..self.clone()
        }
    }

    /// Check the search against the rules every engine follows, then choose what answers it.
    async fn prepare(&self) -> Result<Prepared<M>> {
        let model = M::META.name;
        // Blank terms match every indexed row in a text search, but there's no meaning...
        // to compare...
        if self.mode != Mode::Text && self.terms.trim().is_empty() {
            return Err(crate::error::fail(format!(
                "a {} of `{model}` compares the meaning of its terms, and they're empty; handle an empty query \
                 before calling `{}`, such as by searching with text alone",
                self.mode.name(),
                if self.mode == Mode::Semantic {
                    "semantic"
                } else {
                    "hybrid"
                }
            )));
        }
        let index = Index::of::<M>();
        let rules = Rules::<M>::new(&index);
        let filters = self
            .filters
            .iter()
            .map(|filter| rules.filter(filter))
            .collect::<Result<Vec<Filter>>>()?;
        let sort: Vec<Sort> = self
            .orders
            .iter()
            .map(|order| rules.order(order))
            .collect::<Result<_>>()?;
        let what = self.mode.name();
        self.check_mode(&sort)?;
        let engine = engine::current().await?;
        if engine.is_none() && self.mode != Mode::Text {
            // The database compares the model's own embeddings. A remote engine may embed the...
            // documents itself, and fails when it doesn't...
            if index.dimensions.is_none() {
                return Err(semantic::no_embedding_field(what, model));
            }
            engine::database::compares_vectors(&self.base, what)?;
        }
        let min_similarity = self.min_similarity;
        let ranking = match self.mode {
            Mode::Text => Ranking::Text,
            Mode::Semantic | Mode::Hybrid => {
                // The `discard` engine finds nothing, so it doesn't embed the terms...
                let vector = match index.dimensions {
                    Some(_) if !engine::discards() => semantic::embed(&index, what, vec![self.terms.clone()], true)
                        .await?
                        .pop(),
                    _ => None,
                };
                let (text_weight, semantic_weight) = self.weights.unwrap_or((1.0, 1.0));
                if self.mode == Mode::Semantic {
                    Ranking::Semantic { vector, min_similarity }
                } else {
                    Ranking::Hybrid {
                        vector,
                        min_similarity,
                        text_weight,
                        semantic_weight,
                    }
                }
            }
        };
        let request = Search {
            terms: self.terms.clone(),
            ranking,
            filters,
            sort,
            offset: 0,
            limit: self.limit,
            count: false,
            options: self.options.clone(),
        };

        let Some(engine) = engine else {
            return self.on_database(&index, request).await;
        };
        Ok(Prepared::Engine(engine, Box::new(request)))
    }

    /// Fail unless the mode, the orders, the similarity, and the weights agree: a text search has
    /// no similarity or weights, a semantic or hybrid search no order and a similarity from 0 to
    /// 1, and only a hybrid search positive weights.
    fn check_mode(&self, sort: &[Sort]) -> Result<()> {
        let (model, what) = (M::META.name, self.mode.name());
        if self.mode == Mode::Text {
            if self.min_similarity.is_some() {
                return Err(crate::error::fail(format!(
                    "`min_similarity` sets the least similarity of a semantic or hybrid search, but the search of \
                     `{model}` is a text search; call `semantic` or `hybrid`, or remove `min_similarity`"
                )));
            }
        } else if let Some(order) = sort.first() {
            return Err(crate::error::fail(format!(
                "a {what} of `{model}` ranks its matches by similarity, so it can't also order them by `{}`; \
                 remove `order_by`, `latest`, or `oldest`, or search with text alone",
                order.field
            )));
        }
        if let Some(similarity) = self.min_similarity
            && !(0.0..=1.0).contains(&similarity)
        {
            return Err(crate::error::fail(format!(
                "`min_similarity` takes a cosine similarity from 0 to 1, but the search of `{model}` passed {similarity}"
            )));
        }
        match self.weights {
            Some(_) if self.mode != Mode::Hybrid => Err(crate::error::fail(format!(
                "`weights` weighs a hybrid search's text and semantic rankings, but the search of `{model}` is a \
                 {what}; call `hybrid`, or remove `weights`"
            ))),
            Some((text, meaning)) if !(text > 0.0 && meaning > 0.0) => Err(crate::error::fail(format!(
                "`weights` takes positive weights, but the search of `{model}` passed {text} and {meaning}"
            ))),
            _ => Ok(()),
        }
    }

    /// What answers `request` on the `database` engine: a model query for a text or a semantic
    /// search, and the fused keys of a hybrid search.
    async fn on_database(&self, index: &Index, request: Search) -> Result<Prepared<M>> {
        if !request.options.is_empty() {
            return Err(crate::error::fail(format!(
                "the `database` engine runs a search of `{}` as a query, so it has no request for `options`; use \
                 `filter` and `limit`, or set `SEARCH_ENGINE` to an engine that keeps an index",
                M::META.name
            )));
        }
        let base = self.base.clone();
        Ok(match &request.ranking {
            Ranking::Semantic {
                vector: Some(vector),
                min_similarity,
            } => Prepared::Database(Box::new(engine::database::semantic(
                base,
                &self.filters,
                vector,
                min_similarity.unwrap_or(semantic::DEFAULT_MIN_SIMILARITY),
                &request,
            ))),
            Ranking::Hybrid {
                vector: Some(vector),
                min_similarity,
                text_weight,
                semantic_weight,
            } => {
                let window = Search {
                    offset: 0,
                    limit: Some(semantic::FUSED as u64),
                    ..request.clone()
                };
                let text = engine::database::query(base.clone(), index, &self.filters, &[], &window)?;
                let min_similarity = min_similarity.unwrap_or(semantic::DEFAULT_MIN_SIMILARITY);
                let meaning = engine::database::semantic(base, &self.filters, vector, min_similarity, &window);
                Prepared::Fused(Rankings {
                    text: keys_of::<M>(&text.pluck(M::META.key).await?)?,
                    text_weight: *text_weight,
                    semantic: keys_of::<M>(&meaning.pluck(M::META.key).await?)?,
                    semantic_weight: *semantic_weight,
                })
            }
            _ => Prepared::Database(Box::new(engine::database::query(
                base,
                index,
                &self.filters,
                &self.orders,
                &request,
            )?)),
        })
    }
}

/// What answers a search: the model query that the `database` engine runs, the two rankings of a
/// hybrid search on the `database` engine, or an engine.
enum Prepared<M> {
    Database(Box<Builder<M>>),
    Fused(Rankings),
    Engine(Arc<dyn ErasedEngine>, Box<Search>),
}

/// A hybrid search's text and semantic keys on the `database` engine, best first, with their
/// weights.
struct Rankings {
    text: Vec<Json>,
    text_weight: f64,
    semantic: Vec<Json>,
    semantic_weight: f64,
}

impl Rankings {
    /// The fused keys of `limit` results after `offset`, and how many fused results there are.
    fn window(&self, offset: u64, limit: Option<u64>) -> Hits {
        semantic::fuse(
            &[(&self.text, self.text_weight), (&self.semantic, self.semantic_weight)],
            offset,
            limit,
        )
    }
}

fn keys_of<M: Model>(keys: &[M::Key]) -> Result<Vec<Json>> {
    keys.iter().map(key_json::<M>).collect()
}

/// Load the models that `keys` name through `base`, in the order of `keys`. A key whose row is
/// gone, or that `indexed` no longer returns, has no model.
async fn load<M: Searchable>(base: &Builder<M>, keys: Vec<Json>) -> Result<Vec<M>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let keys = decode::<M>(&keys)?;
    let order = keys
        .iter()
        .map(|key| Ok(key_json::<M>(key)?.to_string()))
        .collect::<Result<Vec<_>>>()?;
    let models = base.find_many(keys).await?;
    let mut by_key = HashMap::with_capacity(models.len());
    for model in models {
        by_key.insert(key_json::<M>(M::META.key.get(&model))?.to_string(), model);
    }

    Ok(order.iter().filter_map(|key| by_key.remove(key)).collect())
}

/// The model keys that an engine returned. An engine that stores keys as text, such as Typesense,
/// returns `"5"` for the integer key 5.
fn decode<M: Model>(keys: &[Json]) -> Result<Vec<M::Key>> {
    keys.iter().map(decode_key::<M>).collect()
}

fn decode_key<M: Model>(key: &Json) -> Result<M::Key> {
    let error = match serde_json::from_value(key.clone()) {
        Ok(key) => return Ok(key),
        Err(error) => error,
    };

    // Some engines return numeric keys as strings...
    if let Json::String(text) = key
        && let Ok(number @ Json::Number(_)) = serde_json::from_str(text)
    {
        return Ok(serde_json::from_value(number)?);
    }

    Err(error.into())
}

//! Queries that return models, through the methods of `Builder<M>` that run the query.

use std::borrow::Borrow;
use std::panic::Location;
use std::sync::Arc;

use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;

use super::relation::load_all;
use super::{Column, ComparableTo, InlineColumn, Loader, Model, ModelNotFound, QueryTable, Timestamps};
use crate::Result;
use crate::db::{
    Builder, ColumnName, Condition, Decode, Expr, ExprKind, IntoColumn, IntoExpr, MultipleRecordsFound, On,
    RecordNotFound, Row, Source, TransactionObserver, TransactionOutcome, col, read,
};
use crate::error::ErrorInternals as _;
use crate::pagination::{CursorPaginator, Paginate, Paginator, SimplePaginator};

/// Returns a new query of `M` on the model's connection.
#[doc(hidden)]
pub fn __query<M: Model>() -> Builder<M> {
    let mut query = Builder::new(on::<M>(), Source::from(M::META.table));
    query.timestamps = Timestamps::of::<M>();
    query.model_table = Some(M::META.table);
    query
}

/// Returns the connection that queries of `M` run on.
pub(crate) fn on<M: Model>() -> On {
    match M::META.connection {
        Some(name) => On::Named(name.to_owned()),
        None => On::Default,
    }
}

/// The connection a model was read from, and the transaction that last wrote or reloaded it.
///
/// The model's writes and the queries of its relations run on the same connection. `#[model]`
/// adds this value to the struct as a hidden field. It takes no part in comparing, ordering, or
/// hashing models.
#[doc(hidden)]
#[derive(Clone, Debug, Default)]
pub struct __Connection {
    name: Option<Arc<str>>,
    synced_in: Option<TransactionObserver>,
}

impl __Connection {
    #[doc(hidden)]
    pub fn __read_from(name: &Arc<str>) -> Self {
        Self {
            name: Some(Arc::clone(name)),
            synced_in: None,
        }
    }

    /// Returns the name of the connection the model was read from, or `None` when the model came
    /// from the default connection.
    #[doc(hidden)]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Records the transaction or savepoint that wrote or reloaded the model, if any.
    pub(super) fn set_synced_in(&mut self, transaction: Option<TransactionObserver>) {
        self.synced_in = transaction;
    }

    /// Returns whether the model may hold values that a rollback took out of its row.
    pub(super) fn rolled_back(&self) -> bool {
        self.synced_in
            .as_ref()
            .and_then(TransactionObserver::outcome)
            .is_some_and(|outcome| outcome != TransactionOutcome::Committed)
    }

    /// Moves `query`, a query of a related model, onto this connection.
    ///
    /// A query that names its own connection, as a related model's `#[model(connection)]` does,
    /// keeps it.
    pub(crate) fn relate<N>(&self, mut query: Builder<N>) -> Builder<N> {
        if let (Some(name), On::Default) = (&self.name, &query.on) {
            query.on = On::Named(name.to_string());
        }
        query
    }
}

/// Returns whether `model` and `other` are the same row, which means they have the same key and
/// their writes go to the same connection.
#[doc(hidden)]
pub fn __is<M: Model>(model: &M, other: &M) -> bool {
    let left = model.__connection().name().or(M::META.connection);
    let right = other.__connection().name().or(M::META.connection);
    let same_connection = match (left, right) {
        (Some(name), Some(other)) => name == other,
        (None, None) => true,
        // A deserialized model doesn't know its connection, so its writes go to the default...
        (Some(name), None) | (None, Some(name)) => name == crate::db::manager().default_connection_name(),
    };
    same_connection && M::META.key.get(model) == M::META.key.get(other)
}

impl PartialEq for __Connection {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for __Connection {}

impl PartialOrd for __Connection {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for __Connection {
    fn cmp(&self, _other: &Self) -> std::cmp::Ordering {
        std::cmp::Ordering::Equal
    }
}

impl std::hash::Hash for __Connection {
    fn hash<H: std::hash::Hasher>(&self, _state: &mut H) {}
}

/// Returns a `db::table` query of `M`'s table, on `M`'s connection and with its timestamps, for
/// writes of rows that aren't read back as models.
pub(crate) fn table_of<M: Model>() -> Builder {
    let mut table = __query::<M>().retyped::<()>();
    table.timestamps = Timestamps::of::<M>();
    table
}

/// Returns a query of `M` on the connection that `model` was read from, for the model's own writes
/// and reloads.
pub fn query_of<M: Model>(model: &M) -> Builder<M> {
    let mut query = __query::<M>();
    if let Some(name) = &model.__connection().name {
        query.on = On::Named(name.to_string());
    }
    query
}

/// Loads the relations of `loaders` into `models`.
async fn loaded<M>(
    loaders: Vec<Arc<dyn Loader<M>>>,
    mut models: Vec<M>,
    use_write_connection: bool,
    location: &'static Location<'static>,
) -> Result<Vec<M>> {
    load_all(&loaders, &mut models, use_write_connection, location).await?;
    Ok(models)
}

/// Selects each column of another table that `query` orders by under an alias, and orders by the
/// alias instead.
///
/// For example, `authors.name` becomes `authors_name`. Each row then holds the column for the
/// cursor beside the model's own columns, even when one of them has the same name.
fn select_joined_orders<M: Model>(query: &mut Builder<M>) {
    for order in &mut query.select.order_by {
        let ExprKind::Column(column) = &order.expr.0 else {
            continue;
        };
        let (Some(table), ColumnName::Named(name)) = (column.qualifiers.last(), &column.name) else {
            continue;
        };
        if column.qualifiers.join(".") == M::META.table {
            continue;
        }
        let alias = format!("{table}_{name}");
        query.select.columns.push(order.expr.clone().alias(alias.clone()));
        order.expr = col(alias);
    }
}

/// Returns the condition that matches the row with `key`.
pub fn key_is<M: Model>(key: impl IntoExpr) -> Condition {
    M::META.key.expr().eq(key)
}

/// Returns the error for a lookup of `key` that matched no row.
pub(crate) fn missing<M: Model>(key: &impl ComparableTo<M::Key>) -> ModelNotFound {
    match key.__typed() {
        Some(key) => ModelNotFound::new::<M>(&key),
        None => ModelNotFound::first::<M>(),
    }
}

/// Methods that run the query and read its rows into the query's model.
impl<M: Model> Builder<M> {
    /// Runs the query and returns every matching model.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct User { pub id: i64, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let users: Vec<User> = User::query().filter(User::votes.gt(100)).get().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn get(&self) -> impl Future<Output = Result<Vec<M>>> + Send + use<M> {
        let location = self.call_site();
        let query = self.clone();
        async move {
            let (query, plan) = prepared_rows(&query, location)?;
            let (rows, reader) = query.rows().await?;
            plan.many(rows, |row| reader.read(row)).await
        }
    }

    /// Counts the matching models, then fetches the requested page of `per_page` models with the
    /// query's relations loaded.
    ///
    /// The page number comes from the current request's `page` query parameter. A `per_page` of 0
    /// counts as 1. When the page is past the last match, the method only runs the count.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub title: String }
    /// # async fn example() -> laravel::Result<()> {
    /// let posts = Post::query().order_by(Post::id.desc()).paginate(15).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn paginate(&self, per_page: u64) -> Paginate<Paginator<M>> {
        let query = self.clone().called_at(self.call_site());
        crate::pagination::paginate(query, per_page, |page| Box::pin(page.get()))
    }

    /// Fetches the requested page of `per_page` models with the query's relations loaded, without
    /// counting every matching model.
    ///
    /// The method fetches one more model than the page holds, to learn whether another page
    /// follows.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn simple_paginate(&self, per_page: u64) -> Paginate<SimplePaginator<M>> {
        let query = self.clone().called_at(self.call_site());
        crate::pagination::simple_paginate(query, per_page, |page| Box::pin(page.get()))
    }

    /// Fetches the page of `per_page` models that follows the current request's `cursor` query
    /// parameter, with the query's relations loaded.
    ///
    /// A page's cursor holds the values of the ordered columns for the page's last model, so the
    /// next page starts after that model. A query without `order_by` orders by the model's key.
    /// [`Builder::cursor_paginate`](crate::db::Builder::cursor_paginate) describes the cursor in
    /// more detail.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::time::Timestamp;
    /// # #[model] pub struct Post { pub id: i64, pub created_at: Timestamp }
    /// # async fn example() -> laravel::Result<()> {
    /// let posts = Post::query()
    ///     .order_by(Post::created_at.desc())
    ///     .order_by(Post::id.desc())
    ///     .cursor_paginate(15)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error before running any query in these cases:
    ///
    /// - The query has a `union`.
    /// - The query orders by a column of an `Option` type.
    /// - The query orders by an expression that isn't a column or a select alias.
    /// - The query orders by two columns that a row holds under one name, such as `posts.id` and
    ///   `users.id`.
    ///
    /// After the query runs, it returns an error when a row lacks an ordered column or holds NULL
    /// in one. For example, a row lacks a joined table's column when the query doesn't select it.
    /// It also returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn cursor_paginate(&self, per_page: u64) -> Paginate<CursorPaginator<M>> {
        let location = self.call_site();
        let mut query = self.clone().called_at(location);
        if query.select.order_by.is_empty() {
            query.select.order_by.push(M::META.key.asc());
        }
        select_joined_orders::<M>(&mut query);
        let connection = query.connection_name();

        crate::pagination::cursor_paginate(query, per_page, move |page| {
            let (rows, plan) = prepared_rows(&page, location)?;
            let map = move |rows| plan.many(rows, move |row| read(row, connection.as_ref()));

            Ok((rows, map))
        })
    }

    /// Returns the first matching model, or `None` when no row matches.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn first(&self) -> impl Future<Output = Result<Option<M>>> + Send + use<M> {
        self.clone().into_first()
    }

    /// [`Self::first`], taking this query instead of copying it.
    #[track_caller]
    fn into_first(self) -> impl Future<Output = Result<Option<M>>> + Send + use<M> {
        let location = self.call_site();
        async move {
            let (query, plan) = prepared_rows(&self, location)?;
            let Some((row, reader)) = query.first_row().await? else {
                return Ok(None);
            };

            plan.one(&row, reader.read(&row)?).await.map(Some)
        }
    }

    /// Returns the first matching model, or an error when no row matches.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Flight { pub id: i64, pub legs: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let flight = Flight::query().filter(Flight::legs.gt(3)).first_or_fail().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ModelNotFound`], which responds with a `404`, when no row matches. It also returns
    /// an error when the connection can't be resolved, the query fails, or a row can't be read into
    /// the model.
    #[track_caller]
    pub fn first_or_fail(&self) -> impl Future<Output = Result<M>> + Send + use<M> {
        let location = self.call_site();
        let first = self.first();
        async move {
            first
                .await?
                .ok_or_else(|| crate::Error::from(ModelNotFound::first::<M>()).at(location))
        }
    }

    /// Returns the model whose key is `key`, or `None` when no row has the key.
    ///
    /// The key may be any value that the key column's [`eq`](Column::eq) accepts, such as a `&str`
    /// for a `String` key.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct User { pub id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let user: Option<User> = User::query().find(42).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn find<K: ComparableTo<M::Key>>(&self, key: K) -> impl Future<Output = Result<Option<M>>> + Send + use<M, K> {
        self.clone().filter(key_is::<M>(key)).into_first()
    }

    /// Returns the model whose key is `key`, or an error when no row has the key.
    ///
    /// # Errors
    ///
    /// Returns [`ModelNotFound`], which responds with a `404`, when no row has the key. It also
    /// returns an error when the connection can't be resolved, the query fails, or a row can't be
    /// read into the model.
    #[track_caller]
    pub fn find_or_fail<K: ComparableTo<M::Key>>(&self, key: K) -> impl Future<Output = Result<M>> + Send + use<M, K> {
        let location = Location::caller();
        let missing = missing::<M>(&key);
        let found = self.find(key);
        async move { found.await?.ok_or_else(|| crate::Error::from(missing).at(location)) }
    }

    /// Returns the models whose keys are in `keys`, in the order the database returns them.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn find_many<K: IntoIterator<Item: Borrow<M::Key> + IntoExpr>>(
        &self,
        keys: K,
    ) -> impl Future<Output = Result<Vec<M>>> + Send + use<M, K> {
        let keys: Vec<_> = keys.into_iter().map(IntoExpr::into_expr).collect();
        self.clone().filter(M::META.key.expr().is_in(keys)).get()
    }

    /// Returns one column of every matching row, as the column's type.
    ///
    /// An `Option` column returns `None` for each NULL. On a union of model queries, the values come
    /// from the combined rows, after the union's ordering, limit, and offset. A query of a
    /// `#[belongs_to_many]` relation's related models may also pluck a column of the relation's
    /// [`JoinRow`](super::JoinRow), such as `Membership::expires_at`.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub slug: String, pub featured: bool }
    /// # async fn example() -> laravel::Result<()> {
    /// let slugs = Post::query().filter(Post::featured.eq(true)).pluck(Post::slug).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a value can't be
    /// decoded.
    #[track_caller]
    pub fn pluck<C: QueryTable<M>, T: Decode + Send + 'static>(
        &self,
        column: Column<C, T>,
    ) -> BoxFuture<'static, Result<Vec<T>>> {
        self.retyped::<()>().pluck(column)
    }

    /// Returns the first row's value of one column, as the column's type, or `None` when no row
    /// matches.
    ///
    /// An `Option` column returns `Some(None)` when the value is NULL. Like
    /// [`pluck`](Self::pluck), it also accepts a join row's column.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub slug: String }
    /// # async fn example() -> laravel::Result<()> {
    /// let slug = Post::query().filter(Post::id.eq(1)).value(Post::slug).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a value can't be
    /// decoded.
    #[track_caller]
    pub fn value<C: QueryTable<M>, T: Decode + Send + 'static>(
        &self,
        column: Column<C, T>,
    ) -> BoxFuture<'static, Result<Option<T>>> {
        let values = self.clone().limit(1).pluck(column);
        Box::pin(async move { Ok(values.await?.into_iter().next()) })
    }

    /// Returns the only matching model, or an error when no row or several rows match.
    ///
    /// # Errors
    ///
    /// Returns [`RecordNotFound`](crate::db::RecordNotFound), which responds with a `404`, when no
    /// row matches. Returns [`MultipleRecordsFound`](crate::db::MultipleRecordsFound), which
    /// responds with a `500`, when several rows match. It also returns an error when the
    /// connection can't be resolved, the query fails, or a row can't be read into the model.
    #[track_caller]
    pub fn sole(&self) -> impl Future<Output = Result<M>> + Send + use<M> {
        let location = self.call_site();
        let query = self.clone();
        async move {
            let (mut query, plan) = prepared_rows(&query, location)?;
            query.select.limit = Some(query.select.limit.unwrap_or(2).min(2));
            let (rows, reader) = query.rows().await?;

            match rows.as_slice() {
                [] => Err(crate::Error::from(RecordNotFound).at(location)),
                [row] => plan.one(row, reader.read(row)?).await,
                _ => Err(crate::Error::from(MultipleRecordsFound).at(location)),
            }
        }
    }

    /// Selects a single column or aggregate expression from this query, returning a table query
    /// that can be passed to [`Column::is_in`] or any column comparison as a subquery.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let average = Post::query().select_column(Post::votes.avg());
    /// let popular = Post::query().filter(Post::votes.gt(average)).get().await?;
    /// # Ok(()) }
    /// ```
    pub fn select_column(self, column: impl IntoColumn) -> Builder {
        self.retyped::<()>().select([column.into_column()])
    }

    /// Returns the query that reads the models' rows.
    ///
    /// The query selects the model's own columns, unless it selects others, and the columns that
    /// its loaders match by.
    pub(super) fn model_rows(&self) -> Builder {
        with_model_columns::<M>(self.retyped::<()>())
    }
}

/// Selects the model's columns and any aggregates the query can compute inline. The plan
/// reads those aggregates from each row and loads the remaining relations in separate queries.
fn prepared_rows<M: Model>(
    query: &Builder<M>,
    location: &'static Location<'static>,
) -> Result<(Builder, HydratePlan<M>)> {
    let mut rows = query.model_rows().called_at(location);
    let mut inlined = Vec::new();
    let mut loaders = Vec::with_capacity(query.eager.len());
    let mut next_alias = 0usize;
    for loader in &query.eager {
        let alias = loop {
            let candidate = format!("laravel_aggregate_{next_alias}");
            next_alias += 1;
            if !M::META.columns.iter().any(|field| field.name == candidate) {
                break candidate;
            }
        };
        match loader.inline(query, alias, location)? {
            Some(column) => {
                rows.select.columns.push(column.selection.clone());
                inlined.push(column);
            }
            None => loaders.push(Arc::clone(loader)),
        }
    }

    let plan = HydratePlan {
        inlined,
        loaders,
        use_write_connection: query.uses_write_connection(),
        location,
    };
    Ok((rows, plan))
}

struct HydratePlan<M> {
    inlined: Vec<InlineColumn<M>>,
    loaders: Vec<Arc<dyn Loader<M>>>,
    use_write_connection: bool,
    location: &'static Location<'static>,
}

impl<M> HydratePlan<M> {
    async fn one(self, row: &Row, mut model: M) -> Result<M> {
        self.aggregates(row, &mut model)?;
        load_all(
            &self.loaders,
            std::slice::from_mut(&mut model),
            self.use_write_connection,
            self.location,
        )
        .await?;
        Ok(model)
    }

    async fn many(self, rows: Vec<Row>, read: impl Fn(&Row) -> Result<M>) -> Result<Vec<M>> {
        let mut models = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut model = read(row)?;
            self.aggregates(row, &mut model)?;
            models.push(model);
        }

        loaded(self.loaders, models, self.use_write_connection, self.location).await
    }

    fn aggregates(&self, row: &Row, model: &mut M) -> Result<()> {
        for column in &self.inlined {
            (column.put)(model, row).map_err(|error| error.at(self.location))?;
        }
        Ok(())
    }
}

/// Selects `M`'s columns first in `query`.
fn with_model_columns<M: Model>(mut query: Builder) -> Builder {
    // Qualified, because a joined table's columns would replace the model's columns of the same...
    // names, such as `id`. Named rather than `table.*`, so a column that a migration adds while...
    // the application runs doesn't change a statement a connection already prepared, which...
    // PostgreSQL refuses to run ("cached plan must not change result type")...
    let table = M::META.table;
    let columns = M::META
        .columns
        .iter()
        .map(|field| Expr::qualified(table, field.name).into());
    query.select.columns.splice(0..0, columns);
    query
}

impl<M: Model> Builder<M> {
    /// Streams the matching models from one query, without loading them all into memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the query loads relations, because `cursor` reads one row at a time.
    /// Use [`Self::lazy_by_id`] to load relations instead. It also returns the same errors as
    /// [`Builder::cursor`].
    #[track_caller]
    pub fn cursor(&self) -> BoxStream<'static, Result<M>> {
        if !self.eager.is_empty() {
            let message = "`cursor` reads one row at a time, so it can't load relations; use `lazy_by_id` instead";
            let error = crate::error::fail(message).at(Location::caller());
            return Box::pin(futures_util::stream::once(async { Err(error) }));
        }
        self.model_rows().cursor::<M>()
    }

    /// Streams pages of `size` models, fetched with a limit and an offset.
    ///
    /// Like [`Builder::chunk`], the query needs an `order_by`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Builder::chunk`].
    #[track_caller]
    pub fn chunk(&self, size: u64) -> BoxStream<'static, Result<Vec<M>>> {
        self.loading(self.model_rows().chunk::<M>(size))
    }

    /// Streams pages of `size` models ordered by their key, such as an integer, UUID, or ULID.
    ///
    /// Each page starts after the last key of the previous page, so the pages stay correct when
    /// the loop body updates or deletes rows. The method replaces the query's ordering.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct User { pub id: i64, pub active: bool }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::stream::TryStreamExt;
    ///
    /// let mut pages = User::query().filter(User::active.eq(false)).chunk_by_id(100);
    ///
    /// while let Some(users) = pages.try_next().await? {
    ///     for user in users {
    ///         user.delete().await?;
    ///     }
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Builder::chunk_by_id`].
    #[track_caller]
    pub fn chunk_by_id(&self, size: u64) -> BoxStream<'static, Result<Vec<M>>> {
        self.loading(self.model_rows().chunk_by_id::<M>(size, M::META.key.expr()))
    }

    /// Streams pages of `size` models like [`Self::chunk_by_id`], but from the largest key down, so
    /// the newest rows come first.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::chunk_by_id`].
    #[track_caller]
    pub fn chunk_by_id_desc(&self, size: u64) -> BoxStream<'static, Result<Vec<M>>> {
        self.loading(self.model_rows().chunk_by_id::<M>(size, M::META.key.expr().desc()))
    }

    /// Streams models one at a time, fetched in pages of `size` like [`Self::chunk_by_id`].
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::chunk_by_id`].
    #[track_caller]
    pub fn lazy_by_id(&self, size: u64) -> BoxStream<'static, Result<M>> {
        one_at_a_time(self.chunk_by_id(size))
    }

    /// Streams models one at a time from the largest key down, fetched in pages of `size` like
    /// [`Self::chunk_by_id_desc`].
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub title: String }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::stream::TryStreamExt;
    ///
    /// let mut newest_first = Post::query().lazy_by_id_desc(500);
    ///
    /// while let Some(post) = newest_first.try_next().await? {
    ///     println!("{}", post.title);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::chunk_by_id`].
    #[track_caller]
    pub fn lazy_by_id_desc(&self, size: u64) -> BoxStream<'static, Result<M>> {
        one_at_a_time(self.chunk_by_id_desc(size))
    }

    /// Loads the query's relations into each page of `pages`.
    #[track_caller]
    fn loading(&self, pages: BoxStream<'static, Result<Vec<M>>>) -> BoxStream<'static, Result<Vec<M>>> {
        let loaders = self.eager.clone();
        let use_write_connection = self.uses_write_connection();
        let location = self.call_site();
        Box::pin(pages.and_then(move |models| loaded(loaders.clone(), models, use_write_connection, location)))
    }
}

/// Flattens `pages` into a stream of models, one at a time.
fn one_at_a_time<M: Send + 'static>(mut pages: BoxStream<'static, Result<Vec<M>>>) -> BoxStream<'static, Result<M>> {
    Box::pin(async_stream::try_stream! {
        while let Some(page) = pages.try_next().await? {
            for model in page {
                yield model;
            }
        }
    })
}

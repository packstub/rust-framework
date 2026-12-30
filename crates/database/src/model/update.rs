//! Updating models.
//!
//! This module holds the builders that `#[model]` wraps, one for a single model and one for the
//! rows a query matches. It also writes a model's changed columns.

use std::ops::{Add, Sub};
use std::panic::Location;

use futures_util::future::BoxFuture;

use super::lifecycle::{Changes, Draft, Updated, fire};
use super::loaded::Slot;
use super::morph::{IntoMorph, MorphField, MorphSlot};
use super::query::{key_is, query_of};
use super::write::{Assignments, FillValue, key_of};
use super::{Column, ColumnsOf, Fill, ForeignKey, Model};
use crate::Result;
use crate::db::{Builder, Condition, Expr, IntoExpr, Source, Value, Values, col};

/// The builder that the setters of `#[model]`'s update builders write into.
///
/// The builder is either an update of one model or a mass update of the rows a query matches.
#[doc(hidden)]
pub trait Updates<M: Model>: Sized {
    #[must_use]
    fn __set<C: ColumnsOf<M>, V: FillValue<C::Value>>(self, column: C, value: V) -> Self;

    #[must_use]
    fn __increment<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Add<Output = T> + IntoExpr + Clone + Send + Sync + 'static;

    #[must_use]
    fn __decrement<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Sub<Output = T> + IntoExpr + Clone + Send + Sync + 'static;
}

/// The changes to make to a model, and how to write them.
///
/// `#[model]` wraps this builder in the model's update builder, such as `PostUpdate`, which adds
/// a setter for each column.
#[doc(hidden)]
#[must_use = "an update does nothing until it's awaited"]
pub struct UpdateBuilder<'a, M: Model> {
    model: &'a mut M,
    values: Assignments<M>,
    /// The columns that the database adds to or subtracts from after the update sets the values.
    arithmetic: Vec<(&'static str, ApplyArithmetic<M>)>,
    /// The `#[belongs_to]` relations that receive the parent models the update refers to.
    parents: Vec<SetParent<M>>,
    quietly: bool,
    location: &'static Location<'static>,
}

/// Applies an addition or a subtraction to the model's field and to the column's expression so
/// far.
type ApplyArithmetic<M> = Box<dyn FnOnce(&mut M, Expr) -> Arithmetic + Send>;

type SetParent<M> = Box<dyn FnOnce(&mut M) -> Result<()> + Send>;

/// A column that an update adds to or subtracts from in the database, with the value that the
/// update gave the model's field.
#[derive(Debug)]
pub struct Arithmetic {
    column: &'static str,
    expr: Expr,
    value: Value<'static>,
}

impl<'a, M: Model> UpdateBuilder<'a, M> {
    #[track_caller]
    pub fn new(model: &'a mut M) -> Self {
        Self::at(model, Assignments::default(), Location::caller())
    }

    pub(super) fn at(model: &'a mut M, values: Assignments<M>, location: &'static Location<'static>) -> Self {
        Self {
            model,
            values,
            arithmetic: Vec::new(),
            parents: Vec::new(),
            quietly: false,
            location,
        }
    }

    /// Sets `column` to `value`. The column is either one column or each column of a
    /// [`db::Embed`](crate::db::Embed) field.
    pub fn set<C: ColumnsOf<M>, V: FillValue<C::Value>>(mut self, column: C, value: V) -> Self {
        self.values.__set(column, value);
        self
    }

    /// Sets the values of `input`.
    ///
    /// Pass `&input` to keep using `input` afterward. The builder then clones the filled fields.
    pub fn fill(mut self, input: impl Fill<M>) -> Self {
        input.__fill(&mut self.values);
        self
    }

    /// Sets `foreign`, the column of a `#[belongs_to]` relation, to the key of `parent`, and puts
    /// `parent` into the relation's `field`.
    pub fn belongs_to<N, K, F, S>(
        mut self,
        foreign: Column<M, F>,
        owner: Column<N, K>,
        parent: &N,
        field: fn(&mut M) -> &mut S,
        relation: &'static str,
    ) -> Self
    where
        N: Model,
        K: Clone + Send + Sync + 'static,
        F: ForeignKey<K> + IntoExpr + Clone + Send + Sync + 'static,
        S: Slot<N, Join = ()>,
    {
        let loaded = parent.clone();
        self.parents
            .push(Box::new(move |model| field(model).fill(vec![(loaded, ())], relation)));
        self.set(foreign, F::__from_key(owner.get(parent).clone()))
    }

    /// Sets the type and key columns of the `#[morph_to]` relation `K` to those of `value`, and
    /// puts `value` into the relation's field.
    pub fn morph_to<K: MorphField<Parent = M>>(mut self, value: impl IntoMorph<K::Enum>) -> Self {
        let value = value.__morph();
        let (morph, key) = super::morph::columns::<K>(&value);
        self.parents.push(Box::new(move |model| {
            MorphSlot::fill(K::field(model), Some(value), K::NAME)
        }));
        self.set(K::TYPE, morph).set(K::ID, key)
    }

    /// Adds `amount` to `column`, both in the database as `column = column + amount` and on the
    /// model.
    pub fn increment<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Add<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.arithmetic(
            column,
            |value, amount| value + amount,
            |expr, amount| expr + amount,
            amount,
        )
    }

    /// Subtracts `amount` from `column`, both in the database as `column = column - amount` and
    /// on the model.
    pub fn decrement<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Sub<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.arithmetic(
            column,
            |value, amount| value - amount,
            |expr, amount| expr - amount,
            amount,
        )
    }

    fn arithmetic<T>(
        mut self,
        column: Column<M, T>,
        apply: fn(T, T) -> T,
        write: fn(Expr, T) -> Expr,
        amount: T,
    ) -> Self
    where
        T: IntoExpr + Clone + Send + Sync + 'static,
    {
        let step = Box::new(move |model: &mut M, current: Expr| {
            let field = column.__get_mut(model);
            *field = apply(field.clone(), amount.clone());
            Arithmetic {
                column: column.name(),
                expr: write(current, amount),
                value: column_value(model, column.name()),
            }
        });
        self.arithmetic.push((column.name(), step));
        self
    }

    /// Runs the update without dispatching `Updated`, like
    /// [`without_events`](super::without_events). The `updating` hook still runs.
    pub fn quietly(mut self) -> Self {
        self.quietly = true;
        self
    }
}

impl<M: Model> Updates<M> for UpdateBuilder<'_, M> {
    fn __set<C: ColumnsOf<M>, V: FillValue<C::Value>>(self, column: C, value: V) -> Self {
        self.set(column, value)
    }

    fn __increment<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Add<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.increment(column, amount)
    }

    fn __decrement<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Sub<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.decrement(column, amount)
    }
}

impl<'a, M: Model> IntoFuture for UpdateBuilder<'a, M> {
    type Output = Result<()>;
    type IntoFuture = BoxFuture<'a, Result<()>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            model,
            values,
            arithmetic,
            parents,
            quietly,
            location,
        } = self;
        let update = async move {
            if model.__connection().rolled_back() {
                model.__refresh().await?;
            }
            let key = key_of(model);
            let mut updated = model.clone();
            let mut set = Vec::new();
            let track_columns = !arithmetic.is_empty() || M::META.updated_at.is_some();
            for value in values.resolve().await? {
                if track_columns {
                    value.columns(&mut set);
                }
                value.apply(&mut updated);
            }
            let updated_at_set = M::META.updated_at.is_some_and(|stamp| set.contains(&stamp.name));
            for parent in parents {
                parent(&mut updated)?;
            }
            let mut applied: Vec<Arithmetic> = Vec::new();
            for (column, apply) in arithmetic {
                let current = match applied.iter().position(|earlier| earlier.column == column) {
                    Some(earlier) => applied.remove(earlier).expr,
                    None => col(column),
                };
                applied.push(apply(&mut updated, current));
            }
            applied.retain(|arithmetic| !set.contains(&arithmetic.column));

            let before = model.__without_relations();
            let event = write_changes(&mut updated, key, before, applied, updated_at_set, location).await?;
            *model = updated;
            dispatch_updated(event).await
        };
        if quietly {
            Box::pin(super::without_events(update))
        } else {
            Box::pin(update)
        }
    }
}

impl<M: Model> std::fmt::Debug for UpdateBuilder<'_, M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpdateBuilder")
            .field("model", &M::META.name)
            .field("values", &self.values)
            .field("arithmetic", &self.arithmetic.len())
            .field("parents", &self.parents.len())
            .field("quietly", &self.quietly)
            .finish()
    }
}

/// The columns to set on every row that a model query matches, without loading the rows.
///
/// `#[model]` wraps this builder in the model's mass update builder, such as `PostMassUpdate`,
/// which adds a setter for each column.
#[doc(hidden)]
#[must_use = "an update does nothing until it's awaited"]
pub struct MassUpdateBuilder<M: Model> {
    query: Builder<M>,
    values: Assignments<M>,
    /// The columns that the database adds to or subtracts from after the update sets the values,
    /// with the operator and the amount for each.
    arithmetic: Vec<(&'static str, Operator, Expr)>,
}

/// Adds an amount to a column's expression or subtracts it.
type Operator = fn(Expr, Expr) -> Expr;

impl<M: Model> MassUpdateBuilder<M> {
    pub(super) fn new(query: Builder<M>) -> Self {
        Self {
            query,
            values: Assignments::default(),
            arithmetic: Vec::new(),
        }
    }

    /// Sets `column` to `value`. The column is either one column or each column of a
    /// [`db::Embed`](crate::db::Embed) field.
    pub fn set<C: ColumnsOf<M>, V: FillValue<C::Value>>(mut self, column: C, value: V) -> Self {
        self.values.__set(column, value);
        self
    }

    /// Sets the values of `input`.
    ///
    /// Pass `&input` to keep using `input` afterward. The builder then clones the filled fields.
    pub fn fill(mut self, input: impl Fill<M>) -> Self {
        input.__fill(&mut self.values);
        self
    }

    /// Sets `foreign`, the column of a `#[belongs_to]` relation, to the key of `parent`.
    pub fn belongs_to<N, K, F, S>(
        self,
        foreign: Column<M, F>,
        owner: Column<N, K>,
        parent: &N,
        _field: fn(&mut M) -> &mut S,
        _relation: &'static str,
    ) -> Self
    where
        N: Model,
        K: Clone + Send + Sync + 'static,
        F: ForeignKey<K> + IntoExpr + Clone + Send + Sync + 'static,
        S: Slot<N, Join = ()>,
    {
        self.set(foreign, F::__from_key(owner.get(parent).clone()))
    }

    /// Sets the type and key columns of the `#[morph_to]` relation `K` to those of `value`.
    pub fn morph_to<K: MorphField<Parent = M>>(self, value: impl IntoMorph<K::Enum>) -> Self {
        let (morph, key) = super::morph::columns::<K>(&value.__morph());
        self.set(K::TYPE, morph).set(K::ID, key)
    }

    /// Adds `amount` to `column` in the database as `column = column + amount`. When a setter
    /// also sets the column, it adds `amount` to that value instead.
    pub fn increment<T: Add<Output = T> + IntoExpr>(mut self, column: Column<M, T>, amount: T) -> Self {
        self.arithmetic
            .push((column.name(), |value, amount| value + amount, amount.into_expr()));
        self
    }

    /// Subtracts `amount` from `column` in the database as `column = column - amount`. When a
    /// setter also sets the column, it subtracts `amount` from that value instead.
    pub fn decrement<T: Sub<Output = T> + IntoExpr>(mut self, column: Column<M, T>, amount: T) -> Self {
        self.arithmetic
            .push((column.name(), |value, amount| value - amount, amount.into_expr()));
        self
    }
}

impl<M: Model> Updates<M> for MassUpdateBuilder<M> {
    fn __set<C: ColumnsOf<M>, V: FillValue<C::Value>>(self, column: C, value: V) -> Self {
        self.set(column, value)
    }

    fn __increment<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Add<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.increment(column, amount)
    }

    fn __decrement<T>(self, column: Column<M, T>, amount: T) -> Self
    where
        T: Sub<Output = T> + IntoExpr + Clone + Send + Sync + 'static,
    {
        self.decrement(column, amount)
    }
}

impl<M: Model> IntoFuture for MassUpdateBuilder<M> {
    type Output = Result<u64>;
    type IntoFuture = BoxFuture<'static, Result<u64>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            query,
            values,
            arithmetic,
        } = self;
        let query = single_table(query);
        Box::pin(async move {
            let mut draft = Draft::default();
            for value in values.resolve().await? {
                value.put(&mut draft);
            }
            let mut values = draft.values();
            for (column, apply, amount) in arithmetic {
                let current = values.get(column).cloned().unwrap_or_else(|| col(column));
                values = values.set(column, apply(current, amount));
            }
            if values.0.is_empty() {
                return Ok(0);
            }

            query.update_rows(values).await
        })
    }
}

impl<M: Model> std::fmt::Debug for MassUpdateBuilder<M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MassUpdateBuilder")
            .field("query", &self.query)
            .field("values", &self.values)
            .field("arithmetic", &self.arithmetic.len())
            .finish()
    }
}

/// Returns a query that an update or a delete can run against one table.
///
/// A plain `query` comes back unchanged. When it joins other tables, filters with a subquery,
/// orders, or limits, the result instead matches the rows whose keys `query` selects. An update
/// changes the filtered rows of one table, so a join, such as to the join table of a
/// `#[belongs_to_many]` relation's query, an ordering, a limit, and an offset move into the
/// subquery.
///
/// The subquery reads the keys through a derived table. MySQL can't update a table that a
/// subquery reads directly, as a self-relation's `has` does, and it rejects a `LIMIT` directly
/// inside `IN`.
fn single_table<M: Model>(query: Builder<M>) -> Builder<M> {
    let select = &query.select;
    let filters_its_table = select.joins.is_empty()
        && !select.filter.iter().any(Condition::has_subquery)
        && select.order_by.is_empty()
        && select.limit.is_none()
        && select.offset.is_none();
    if filters_its_table {
        return query;
    }
    let key = format!("{}.{}", M::META.table, M::META.key.name());
    let mut keys = query.retyped::<()>();
    keys.select.columns = vec![col(key.as_str()).alias("laravel_key")];
    let keys = keys.wrapped("laravel_keys").select(["laravel_key"]);
    query.reading(M::META.table).filter(col(key).is_in(keys))
}

/// Writes the model's columns whose values differ from `before`, then dispatches `Updated`.
///
/// The `updating` hook runs first. The write also sets `updated_at`, unless the update or the
/// hook already set it. A column in `arithmetic` is written as its expression, such as
/// `votes = votes + 1`, unless the hook changed the column's value.
///
/// # Errors
///
/// Returns an error when the `updating` hook, the `UPDATE` query, or an `Updated` listener fails.
pub async fn save<M: Model>(
    model: &mut M,
    key: M::Key,
    before: M,
    arithmetic: Vec<Arithmetic>,
    location: &'static Location<'static>,
) -> Result<()> {
    let event = write_changes(model, key, before, arithmetic, false, location).await?;
    dispatch_updated(event).await
}

async fn write_changes<M: Model>(
    model: &mut M,
    key: M::Key,
    before: M,
    arithmetic: Vec<Arithmetic>,
    updated_at_set: bool,
    location: &'static Location<'static>,
) -> Result<Option<Updated<M>>> {
    (M::META.keep_ciphertexts)(model, &before);
    let changes = Changes::between(before, model.clone());
    if changes.is_empty() {
        return Ok(None);
    }
    model.updating(&changes).await?;
    if changes.undone_by(model) {
        return Ok(None);
    }

    let query = query_of(model).called_at(location);
    let stamp = match M::META
        .updated_at
        .filter(|stamp| !changes.changed_by(model, stamp.name))
    {
        Some(stamp) if updated_at_set => Some((stamp.name, column_value(model, stamp.name))),
        Some(stamp) => {
            // The model holds the time the database stores, so it equals its fresh copy...
            let precision = query.on.connection()?.configuration().time_precision;
            let now = crate::db::truncate_timestamp(crate::now().timestamp(), precision);
            (stamp.set)(model, now);
            Some((stamp.name, Value::Timestamp(Some(now))))
        }
        None => None,
    };
    let changes = changes.to(model.clone());
    let mut values = changes.values();
    if let Some((column, value)) = stamp {
        values = values.set(column, value);
    }
    for arithmetic in arithmetic {
        let unchanged_by_hook = changes
            .iter()
            .any(|change| change.column == arithmetic.column && change.new == arithmetic.value);
        if unchanged_by_hook {
            values = values.set(arithmetic.column, arithmetic.expr);
        }
    }
    let transaction = query.on.connection()?.observe_transaction();
    query.filter(key_is::<M>(key)).update_rows(values).await?;
    model.__connection_mut().set_synced_in(transaction);

    Ok(Some(Updated {
        model: model.clone(),
        changes,
    }))
}

async fn dispatch_updated<M: Model>(event: Option<Updated<M>>) -> Result<()> {
    if let Some(event) = event {
        fire(event).await?;
    }
    Ok(())
}

fn column_value<M: Model>(model: &M, column: &'static str) -> Value<'static> {
    M::META
        .columns
        .iter()
        .find(|field| field.name == column)
        .map(|field| (field.value)(model).into_owned())
        .expect("a model's column is in its `META`")
}

/// Updates `model`'s row with `values`, like a query's `update_values`.
#[doc(hidden)]
#[track_caller]
pub fn __update_values<M: Model>(model: &M, values: Values) -> impl Future<Output = Result<u64>> + use<M> {
    query_of(model)
        .called_at(Location::caller())
        .filter(key_is::<M>(key_of(model)))
        .update_values(values)
}

/// Methods that update every row a model query matches.
impl<M: Model> Builder<M> {
    /// Starts an update of every row that the query matches, without loading the rows.
    ///
    /// Set the columns with the model's setters, then await the update to get the number of rows
    /// it changed. The update also sets `updated_at`, unless a setter does. It runs no hooks and
    /// dispatches no events. [`update!`](super::update) builds the same update from a struct
    /// literal.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub featured: bool, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let featured: u64 = Post::query()
    ///     .filter(Post::votes.gt(100))
    ///     .update()
    ///     .featured(true)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// When the query joins other tables, such as a `#[belongs_to_many]` relation's query, or
    /// orders, limits, or offsets, the update changes the rows whose keys the query selects.
    ///
    /// # Errors
    ///
    /// Returns an error when the query has a `having` or a union, or when the query fails. A
    /// setter's value fails the same way it does in a model's update, such as a password that
    /// can't be hashed.
    #[track_caller]
    pub fn update(&self) -> M::MassUpdate {
        MassUpdateBuilder::new(self.clone().called_at(self.call_site())).into()
    }

    /// Updates every row that the query matches with `values`, and returns the number of rows it
    /// changed.
    ///
    /// The compiler doesn't check the columns and values in `values`. Use this method for writes
    /// that the model's setters can't express, such as one key of a JSON column or a value that
    /// SQL computes. It sets `updated_at` unless `values` does. It runs no hooks and dispatches no
    /// events, and it handles joins and subqueries like [`update`](Self::update). Empty `values`
    /// run no query.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # use laravel::db::Json;
    /// # #[model] pub struct Post { pub id: i64, pub votes: i64, pub score: i64, pub options: Json<serde_json::Value> }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{col, values};
    ///
    /// Post::query()
    ///     .filter(Post::votes.gt(100))
    ///     .update_values(values! { "options->theme": "dark", score: col("votes") * 2 })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`update`](Self::update), and an error when the database
    /// rejects a column or a value.
    #[track_caller]
    pub fn update_values(&self, values: Values) -> impl Future<Output = Result<u64>> + use<M> {
        let query = single_table(self.clone().called_at(self.call_site()));
        async move {
            if values.0.is_empty() {
                return Ok(0);
            }
            query.update_rows(values).await
        }
    }

    /// Updates every row that the query matches with values from the rows of `source`, and returns
    /// the number of rows it changed.
    ///
    /// `source` may be a table, a subquery from [`db::sub`](crate::db::sub), or raw SQL. `on` pairs
    /// its rows with the model's rows, and rows without a pair don't change. When several rows of
    /// `source` match one row, the database picks which of them to use. Otherwise it works like
    /// [`update_values`](Self::update_values).
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Product { pub id: i64, pub stock: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col, values};
    ///
    /// let returned = db::table("returns")
    ///     .select(("product_id", col("quantity").sum().alias("quantity")))
    ///     .group_by(["product_id"]);
    ///
    /// Product::query()
    ///     .update_from(
    ///         db::sub(returned, "returned"),
    ///         col("returned.product_id").eq(Product::id),
    ///         values! { stock: col("products.stock") + col("returned.quantity") },
    ///     )
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`update_values`](Self::update_values).
    #[track_caller]
    pub fn update_from<S, C>(
        &self,
        source: S,
        on: C,
        values: Values,
    ) -> impl Future<Output = Result<u64>> + use<M, S, C>
    where
        S: Into<Source>,
        C: Into<Condition>,
    {
        let query = single_table(self.clone().called_at(self.call_site()));
        let (source, on) = (source.into(), on.into());
        async move {
            if values.0.is_empty() {
                return Ok(0);
            }
            query.update_rows_from(&source, &on, values).await
        }
    }

    /// Deletes every row that the query matches, without loading the rows, and returns the number
    /// of deleted rows.
    ///
    /// The delete runs no hooks and dispatches no events. When the query joins other tables,
    /// filters with a subquery, orders, limits, or offsets, it deletes the rows whose keys the
    /// query selects, like [`update`](Self::update). Examples include a `#[belongs_to_many]`
    /// relation's query and `Post::query().oldest(Post::created_at).limit(1000)`.
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
    /// # async fn example(user: User) -> laravel::Result<()> {
    /// let deleted: u64 = user.posts().filter(Post::votes.lt(-10)).delete().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the query has a `having` or a union, or when the query fails.
    #[track_caller]
    pub fn delete(&self) -> impl Future<Output = Result<u64>> + use<M> {
        single_table(self.clone().called_at(self.call_site())).delete_rows()
    }

    /// Starts an update that adds `amount` to `column` in every row the query matches, as
    /// `column = column + amount`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`update`](Self::update).
    #[track_caller]
    pub fn increment<T: Add<Output = T> + IntoExpr>(&self, column: Column<M, T>, amount: T) -> M::MassUpdate {
        MassUpdateBuilder::new(self.clone().called_at(self.call_site()))
            .increment(column, amount)
            .into()
    }

    /// Starts an update that subtracts `amount` from `column` in every row the query matches, as
    /// `column = column - amount`.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`update`](Self::update).
    #[track_caller]
    pub fn decrement<T: Sub<Output = T> + IntoExpr>(&self, column: Column<M, T>, amount: T) -> M::MassUpdate {
        MassUpdateBuilder::new(self.clone().called_at(self.call_site()))
            .decrement(column, amount)
            .into()
    }
}

//! Join rows, which hold the columns of a `#[belongs_to_many]` relation's join table.
//!
//! A query that loads the related models also loads their join rows beside them.

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::panic::Location;
use std::sync::Arc;

use futures_util::TryStreamExt;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};

use super::Loader;
use super::query::{key_is, missing};
use super::relation::load_all;
use super::{Column, ComparableTo, Model, ModelNotFound};
use crate::Result;
use crate::db::{Builder, Expr, FromRow, IntoExpr, Row, Selection, Values, col};
use crate::error::ErrorInternals as _;
use crate::pagination::{Paginate, Paginator, SimplePaginator};
use crate::time::{Timestamp, ZonedDateTime};
use crate::validation::Sometimes;

/// The columns of a join table that a `#[belongs_to_many]` relation reads with its related
/// models, such as when a user's role expires.
///
/// Mark a struct that has a field for each column with [`#[join_row]`](crate::model::join_row),
/// and name the struct as the relation field's second type parameter:
///
/// ```no_run
/// use laravel::model::{BelongsToMany, join_row, model};
/// use laravel::time::Timestamp;
///
/// #[join_row(table = "role_user")]
/// pub struct Membership {
///     pub expires_at: Option<Timestamp>,
///     pub created_at: Timestamp,
///     pub updated_at: Timestamp,
/// }
///
/// #[model]
/// pub struct User {
///     pub id: i64,
///     #[belongs_to_many]
///     pub roles: BelongsToMany<Role, Membership>,
/// }
///
/// #[model]
/// pub struct Role {
///     pub id: i64,
///     pub name: String,
/// }
///
/// # async fn example() -> laravel::Result<()> {
/// let user = User::query().with(User::roles).find_or_fail(1).await?;
///
/// for role in &user.roles {
///     println!("{} until {:?}", role.name, role.join.expires_at);
/// }
/// # Ok(()) }
/// ```
///
/// The table name defaults to the struct's name in snake case, such as `role_user` for
/// `RoleUser`. `#[join_row(table = "..")]` sets a different one. `#[column("..")]` reads a field
/// from a column with another name, and `#[default]` marks a column that has a database default.
///
/// Like `#[model]`, the attribute derives `Clone`, `Debug`, and serde's `Serialize`. It also adds
/// a typed [`Column`](super::Column) constant for each field, such as `Membership::expires_at`.
/// These columns filter and order the queries that join the table: the relation's own query, the
/// clauses of an eager load, `has_where`, and `with_count`.
///
/// Writes take the row's values from [`joined!`](crate::model::joined), or from the builder that
/// the attribute's `values()` method starts, such as `Membership::values()`. When Laravel inserts
/// a join row, a `created_at` or `updated_at` field gets `laravel::now()`. When Laravel updates
/// a join row, `updated_at` gets a new value. In both cases,
/// a value that the write sets itself takes precedence.
///
/// `attach` returns an error before running the query when a join row lacks a required column. A
/// column is required unless it's an `Option`, `#[default]`, a timestamp, or an `id` that the
/// database generates.
pub trait JoinRow: Clone + Send + Sync + 'static {
    /// The name of the join table.
    const TABLE: &'static str;

    #[doc(hidden)]
    const __COLUMNS: &'static [JoinColumn];

    #[doc(hidden)]
    const __CREATED_AT: Option<&'static str>;

    #[doc(hidden)]
    const __UPDATED_AT: Option<&'static str>;

    #[doc(hidden)]
    fn __from_row(row: &Row) -> Result<Self>;
}

/// A column of a [`JoinRow`].
#[doc(hidden)]
#[derive(Debug)]
pub struct JoinColumn {
    pub name: &'static str,
    /// The alias that a query selects the column under, so it can't clash with a related model's
    /// column of the same name.
    pub selected: &'static str,
    /// Whether an insert must set the column.
    pub required: bool,
}

/// A related model with the join table row that links it to its parent, as a
/// `BelongsToMany<Role, Membership>` holds them.
///
/// The value derefs to the model, and the `join` field holds the row. It serializes as the
/// model's fields, with the row under `join`.
///
/// When the join table links a model to the parent twice, the model appears twice, each time with
/// its own row. The relation's writes that take the model, such as `detach` and
/// `update_join_row`, change both rows, because they find rows by the model's key.
///
/// ```no_run
/// # use laravel::model::{BelongsToMany, Joined, join_row, model};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp> }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64, pub name: String }
/// # fn example(user: User) {
/// let role: &Joined<Role, Membership> = &user.roles[0];
/// let name: &str = &role.name;
/// let expires_at = role.join.expires_at;
///
/// let Joined { model: role, join } = role.clone();
/// # }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Joined<N, J> {
    /// The related model.
    #[serde(flatten)]
    pub model: N,
    /// The row of the join table.
    pub join: J,
}

impl<N, J> Deref for Joined<N, J> {
    type Target = N;

    fn deref(&self) -> &N {
        &self.model
    }
}

/// Converts a joined model into mail recipients through the model's own `Address` conversion.
impl<'a, N, J> crate::mail::address::Recipients for &'a Joined<N, J>
where
    &'a N: Into<crate::mail::address::Address>,
{
    fn into_addresses(self) -> Vec<crate::mail::address::Address> {
        vec![(&self.model).into()]
    }
}

/// Converts a joined model into notifiables through the related model.
impl<'a, N, J> crate::notification::Notifiables<'a, N> for &'a Joined<N, J> {
    fn into_notifiables(self) -> Vec<&'a N> {
        vec![&self.model]
    }
}

/// The item that a `BelongsToMany` field holds for each related model.
///
/// For `()`, the item is the model alone. For a [`JoinRow`], it's the model with its join row.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a join row",
    label = "expected a struct marked `#[join_row]`",
    note = "mark a struct of the join table's columns `#[join_row]`, or leave out the second type parameter"
)]
pub trait JoinItem<N>: Clone + Send + Sync + 'static {
    /// The item the field holds for each related model.
    type Item: Send + Sync + 'static;

    /// The values that the relation's writes accept for a join row. They're [`Values`] without a
    /// join row, or the [`JoinValues`] of the join row.
    type Values: Clone + Send + Sync + 'static;

    /// Returns the columns that `values` set.
    fn __values(values: Self::Values) -> Values;

    /// Adds the join row's columns to a query of the related models.
    fn __select(columns: &mut Vec<Selection>);

    fn __decode(row: &Row) -> Result<Self>;

    fn __item(model: N, join: Self) -> Self::Item;

    fn __model_mut(item: &mut Self::Item) -> &mut N;

    /// Returns the join row of a model that a create wrote, when the join row has no columns to
    /// read.
    fn __unwritten() -> Option<Self>;
}

impl<N: Model> JoinItem<N> for () {
    type Item = N;
    type Values = Values;

    fn __values(values: Values) -> Values {
        values
    }

    fn __select(_: &mut Vec<Selection>) {}

    fn __decode(_: &Row) -> Result<Self> {
        Ok(())
    }

    fn __item(model: N, (): Self) -> N {
        model
    }

    fn __model_mut(item: &mut N) -> &mut N {
        item
    }

    fn __unwritten() -> Option<Self> {
        Some(())
    }
}

impl<N: Model, J: JoinRow> JoinItem<N> for J {
    type Item = Joined<N, J>;
    type Values = JoinValues<J>;

    fn __values(values: JoinValues<J>) -> Values {
        values.into_values()
    }

    fn __select(columns: &mut Vec<Selection>) {
        columns.extend(
            J::__COLUMNS
                .iter()
                .map(|column| col(format!("{}.{}", J::TABLE, column.name)).alias(column.selected)),
        );
    }

    fn __decode(row: &Row) -> Result<Self> {
        J::__from_row(row)
    }

    fn __item(model: N, join: Self) -> Joined<N, J> {
        Joined { model, join }
    }

    fn __model_mut(item: &mut Joined<N, J>) -> &mut N {
        &mut item.model
    }

    fn __unwritten() -> Option<Self> {
        None
    }
}

/// Values for the columns of a join row `J`, for the writes of a relation whose join row is `J`.
///
/// [`joined!`](crate::model::joined) builds these values. The writes also accept the builder that
/// `Membership::values()` returns.
#[must_use = "join-row values do nothing until a write takes them"]
pub struct JoinValues<J> {
    values: Values,
    row: PhantomData<fn() -> J>,
}

impl<J> JoinValues<J> {
    #[doc(hidden)]
    pub fn __new() -> Self {
        Self {
            values: Values::new(),
            row: PhantomData,
        }
    }

    #[doc(hidden)]
    pub fn __with(self, column: &'static str, value: Expr) -> Self {
        Self {
            values: self.values.set(column, value),
            row: PhantomData,
        }
    }

    /// Sets `column` to `value`, for a [`Fill`](super::Fill) struct's field.
    #[doc(hidden)]
    pub fn __set<T>(&mut self, column: Column<J, T>, value: impl IntoJoinValue<T>) {
        self.values = std::mem::take(&mut self.values).set(column.name(), value.__value());
    }

    /// Sets `column` to the value of a [`Sometimes`] field when the request sent the field, and
    /// leaves the column unchanged when the request left the field out.
    #[doc(hidden)]
    pub fn __sometimes<T, V: IntoJoinValue<T>>(&mut self, column: Column<J, T>, value: Sometimes<V>) {
        if let Sometimes::Present(value) = value {
            self.__set(column, value);
        }
    }

    pub(super) fn into_values(self) -> Values {
        self.values
    }
}

impl<J> Clone for JoinValues<J> {
    fn clone(&self) -> Self {
        Self {
            values: self.values.clone(),
            row: PhantomData,
        }
    }
}

impl<J> fmt::Debug for JoinValues<J> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("JoinValues").field(&self.values).finish()
    }
}

/// Builds the [`JoinValues`] of a join row from `column: value` pairs.
///
/// Use the values in the writes of a `#[belongs_to_many]` relation with that join row: `attach`,
/// `attach_missing`, `sync`, `toggle`, `update_join_row`, and a factory's `has`. The compiler checks each column's
/// name and the type of its value, and a relation only accepts the values of its own join row. As
/// in a struct literal, a variable with the same name as its column may stand alone, as `level`
/// does here:
///
/// ```no_run
/// # use laravel::model::{BelongsToMany, join_row, model};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub level: String, pub expires_at: Option<Timestamp> }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64 }
/// # async fn example(user: User, role: Role, level: String) -> laravel::Result<()> {
/// use laravel::model::joined;
///
/// user.roles()
///     .attach((&role, joined!(Membership { level, expires_at: laravel::now() })))
///     .await?;
///
/// user.roles()
///     .update_join_row(&role, joined!(Membership { expires_at: None }))
///     .await?;
/// # Ok(()) }
/// ```
///
/// End the literal with `..input` to fill the columns from a [`Fill`](super::Fill) struct for the
/// join row, such as one that `#[laravel::input(fills = Membership)]` declares. A [`Sometimes`]
/// field fills its column only when the request sent it, and the columns listed before `..input`
/// replace its values.
///
/// To build the values in steps, call `Membership::values()`. It returns a builder with a setter
/// for each column and a `fill` method, and the writes accept it the same way they accept
/// `joined!`:
///
/// ```no_run
/// # use laravel::model::{BelongsToMany, join_row, model};
/// # use laravel::time::Timestamp;
/// # use laravel::validation::Sometimes;
/// # #[join_row(table = "role_user")] pub struct Membership { pub level: String, pub expires_at: Option<Timestamp> }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64 }
/// # async fn example(user: User, role: Role) -> laravel::Result<()> {
/// use laravel::model::joined;
///
/// #[laravel::input(fills = Membership)]
/// #[validate(anyone)]
/// pub struct EditMembership {
///     pub level: Sometimes<String>,
///     pub expires_at: Sometimes<Option<Timestamp>>,
/// }
///
/// # let input = EditMembership { level: Sometimes::Missing, expires_at: Sometimes::Present(None) };
/// user.roles()
///     .update_join_row(&role, joined!(Membership { ..&input }))
///     .await?;
///
/// user.roles()
///     .update_join_row(&role, Membership::values().fill(input).level("owner"))
///     .await?;
/// # Ok(()) }
/// ```
///
/// Naming a column that the join row doesn't have fails to compile:
///
/// ```compile_fail
/// # use laravel::model::{join_row, joined};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp> }
/// let values = joined!(Membership { expires_on: None });
/// ```
///
/// So does passing a value of another type:
///
/// ```compile_fail
/// # use laravel::model::{join_row, joined};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp> }
/// let values = joined!(Membership { expires_at: "tomorrow" });
/// ```
///
/// A relation with a join row doesn't accept untyped values:
///
/// ```compile_fail
/// # use laravel::model::{BelongsToMany, join_row, model};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub level: String }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64 }
/// # async fn example(user: User, role: Role) -> laravel::Result<()> {
/// user.roles().attach((&role, laravel::db::values! { level: "member" })).await?;
/// # Ok(()) }
/// ```
///
/// A relation without a join row doesn't accept a join row's values:
///
/// ```compile_fail
/// # use laravel::model::{BelongsToMany, join_row, joined, model};
/// # #[join_row(table = "role_user")] pub struct Membership { pub level: String }
/// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
/// # #[model] pub struct Tag { pub id: i64 }
/// # async fn example(post: Post, tag: Tag) -> laravel::Result<()> {
/// post.tags().update_join_row(&tag, joined!(Membership { level: "member" })).await?;
/// # Ok(()) }
/// ```
///
/// A relation also doesn't accept the values of another join row:
///
/// ```compile_fail
/// # use laravel::model::{BelongsToMany, join_row, joined, model};
/// # #[join_row(table = "role_user")] pub struct Membership { pub level: String }
/// # #[join_row(table = "post_tag")] pub struct PostTag { pub pinned: bool }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64 }
/// # async fn example(user: User, role: Role) -> laravel::Result<()> {
/// user.roles().attach((&role, joined!(PostTag { pinned: true }))).await?;
/// # Ok(()) }
/// ```
#[macro_export]
#[doc(hidden)]
macro_rules! __model_joined {
    (@value $column:ident : $value:expr) => {
        $value
    };
    (@value $column:ident) => {
        $column
    };
    ($row:path { $($column:ident $(: $value:expr)?),* $(,)? }) => {
        $crate::model::JoinValues::<$row>::from(
            <$row>::values() $(.$column($crate::__model_joined!(@value $column $(: $value)?)))*
        )
    };
    ($row:path { $($column:ident $(: $value:expr)?,)* ..$input:expr }) => {
        $crate::model::JoinValues::<$row>::from(
            <$row>::values().fill($input) $(.$column($crate::__model_joined!(@value $column $(: $value)?)))*
        )
    };
}

/// A value for a join row's column of type `T`, which [`joined!`](crate::model::joined) accepts.
///
/// Every column accepts a `T` or a reference to one. A `String` column also accepts a `&str`, and
/// a `Timestamp` column also accepts a `ZonedDateTime`. An `Option` column accepts any of these,
/// or `None`.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` can't fill a `{T}` column",
    label = "expected a value of the column's type",
    note = "a column takes its own type or a reference to it, `&str` for `String`, or `ZonedDateTime` for `Timestamp`; an `Option` column also takes these"
)]
pub trait IntoJoinValue<T> {
    #[doc(hidden)]
    fn __value(self) -> Expr;
}

impl<T: IntoExpr> IntoJoinValue<T> for T {
    fn __value(self) -> Expr {
        self.into_expr()
    }
}

impl<T: IntoExpr + Clone> IntoJoinValue<T> for &T {
    fn __value(self) -> Expr {
        self.clone().into_expr()
    }
}

impl<T: IntoExpr> IntoJoinValue<Option<T>> for T {
    fn __value(self) -> Expr {
        self.into_expr()
    }
}

impl<T: IntoExpr + Clone> IntoJoinValue<Option<T>> for &T {
    fn __value(self) -> Expr {
        self.clone().into_expr()
    }
}

impl IntoJoinValue<String> for &str {
    fn __value(self) -> Expr {
        self.into_expr()
    }
}

impl IntoJoinValue<Option<String>> for &str {
    fn __value(self) -> Expr {
        self.into_expr()
    }
}

impl IntoJoinValue<Timestamp> for ZonedDateTime {
    fn __value(self) -> Expr {
        self.timestamp().into_expr()
    }
}

impl IntoJoinValue<Timestamp> for &ZonedDateTime {
    fn __value(self) -> Expr {
        self.timestamp().into_expr()
    }
}

impl IntoJoinValue<Option<Timestamp>> for ZonedDateTime {
    fn __value(self) -> Expr {
        self.timestamp().into_expr()
    }
}

impl IntoJoinValue<Option<Timestamp>> for &ZonedDateTime {
    fn __value(self) -> Expr {
        self.timestamp().into_expr()
    }
}

/// One parent's related models with their join rows, which
/// [`ManyToMany::joined`](super::ManyToMany::joined) returns.
///
/// ```no_run
/// # use laravel::model::{BelongsToMany, join_row, model};
/// # use laravel::time::Timestamp;
/// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp>, pub created_at: Timestamp }
/// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
/// # #[model] pub struct Role { pub id: i64, pub name: String }
/// # async fn example(user: User) -> laravel::Result<()> {
/// let roles = user
///     .roles()
///     .joined()
///     .query(|roles| {
///         roles
///             .filter(!Membership::expires_at.is_null())
///             .order_by(Membership::created_at.desc())
///     })
///     .paginate(15)
///     .await?;
/// # Ok(()) }
/// ```
#[must_use = "a query does nothing until it runs"]
pub struct JoinedQuery<N: Model, J> {
    query: Builder<N>,
    join: PhantomData<fn() -> J>,
}

impl<N: Model, J> Clone for JoinedQuery<N, J> {
    fn clone(&self) -> Self {
        Self {
            query: self.query.clone(),
            join: PhantomData,
        }
    }
}

impl<N: Model, J> fmt::Debug for JoinedQuery<N, J> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("JoinedQuery").field(&self.query).finish()
    }
}

impl<N: Model, J: JoinRow> JoinedQuery<N, J> {
    pub(super) const fn new(query: Builder<N>) -> Self {
        Self {
            query,
            join: PhantomData,
        }
    }

    /// Adds clauses to the query of the related models, such as filters, an ordering, a limit, and
    /// relations to load into the models.
    pub fn query(mut self, clauses: impl FnOnce(Builder<N>) -> Builder<N>) -> Self {
        self.query = clauses(self.query);
        self
    }

    /// Runs the query and returns every related model with its join row.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn get(&self) -> impl Future<Output = Result<Vec<Joined<N, J>>>> + Send + use<N, J> {
        let location = self.query.call_site();
        let loaders = self.query.eager.clone();
        let use_write_connection = self.query.uses_write_connection();
        let rows = self.rows().get::<Decoded<N, J>>();
        async move { loaded(loaders, rows.await?, use_write_connection, location).await }
    }

    /// Returns the first related model with its join row, or `None` when the query matches none.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn first(&self) -> impl Future<Output = Result<Option<Joined<N, J>>>> + Send + use<N, J> {
        let location = self.query.call_site();
        let loaders = self.query.eager.clone();
        let use_write_connection = self.query.uses_write_connection();
        let row = self.rows().first::<Decoded<N, J>>();
        async move {
            let rows = row.await?.into_iter().collect();
            Ok(loaded(loaders, rows, use_write_connection, location).await?.pop())
        }
    }

    /// Returns the first related model with its join row, or an error when the query matches
    /// none.
    ///
    /// # Errors
    ///
    /// Returns [`ModelNotFound`], which responds with a `404`, when the parent is linked to no
    /// model that the query matches. It also returns an error when the connection can't be
    /// resolved, the query fails, or a row can't be read into the model.
    #[track_caller]
    pub fn first_or_fail(&self) -> impl Future<Output = Result<Joined<N, J>>> + Send + use<N, J> {
        let location = self.query.call_site();
        let first = self.first();
        async move {
            first
                .await?
                .ok_or_else(|| crate::Error::from(ModelNotFound::first::<N>()).at(location))
        }
    }

    /// Returns the related model whose key is `key`, with its join row, or `None` when the parent
    /// isn't linked to that model.
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, join_row, model};
    /// # use laravel::time::Timestamp;
    /// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp> }
    /// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
    /// # #[model] pub struct Role { pub id: i64 }
    /// # async fn example(user: User, role: Role) -> laravel::Result<()> {
    /// let expires_at = user
    ///     .roles()
    ///     .joined()
    ///     .find(role.id)
    ///     .await?
    ///     .and_then(|role| role.join.expires_at);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn find<K: ComparableTo<N::Key>>(
        &self,
        key: K,
    ) -> impl Future<Output = Result<Option<Joined<N, J>>>> + Send + use<N, J, K> {
        Self::new(self.query.clone().filter(key_is::<N>(key))).first()
    }

    /// Returns the related model whose key is `key`, with its join row, or an error when the
    /// parent isn't linked to that model.
    ///
    /// # Errors
    ///
    /// Returns [`ModelNotFound`], which responds with a `404`, when the parent isn't linked to the
    /// model. It also returns an error when the connection can't be resolved, the query fails, or
    /// a row can't be read into the model.
    #[track_caller]
    pub fn find_or_fail<K: ComparableTo<N::Key>>(
        &self,
        key: K,
    ) -> impl Future<Output = Result<Joined<N, J>>> + Send + use<N, J, K> {
        let location = Location::caller();
        let missing = missing::<N>(&key);
        let found = self.find(key);
        async move { found.await?.ok_or_else(|| crate::Error::from(missing).at(location)) }
    }

    /// Counts the related models, then fetches the requested page of `per_page` of them with
    /// their join rows, like [`Builder::paginate`].
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn paginate(&self, per_page: u64) -> Paginate<Paginator<Joined<N, J>>> {
        let query = self.query.clone().called_at(self.query.call_site());
        crate::pagination::paginate(query, per_page, |page| Box::pin(Self::new(page).get()))
    }

    /// Fetches the requested page of `per_page` related models with their join rows, without
    /// counting them, like [`Builder::simple_paginate`].
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn simple_paginate(&self, per_page: u64) -> Paginate<SimplePaginator<Joined<N, J>>> {
        let query = self.query.clone().called_at(self.query.call_site());
        crate::pagination::simple_paginate(query, per_page, |page| Box::pin(Self::new(page).get()))
    }

    /// Streams the related models with their join rows from one query, without loading them all
    /// into memory.
    ///
    /// # Errors
    ///
    /// Returns an error when the query loads relations, like [`Builder::cursor`].
    #[track_caller]
    pub fn cursor(&self) -> BoxStream<'static, Result<Joined<N, J>>> {
        if !self.query.eager.is_empty() {
            let message =
                "`cursor` reads one row at a time, so it can't load relations; use `get` or `paginate` instead";
            let error = crate::error::fail(message).at(Location::caller());
            return Box::pin(futures_util::stream::once(async { Err(error) }));
        }
        Box::pin(
            self.rows()
                .cursor::<Decoded<N, J>>()
                .map_ok(|Decoded(model, join)| Joined { model, join }),
        )
    }

    /// Returns the query of the related rows with the join row's columns.
    fn rows(&self) -> Builder {
        let mut rows = self.query.model_rows();
        <J as JoinItem<N>>::__select(&mut rows.select.columns);
        rows
    }
}

/// A related model and its join row, as one row holds them.
struct Decoded<N, J>(N, J);

impl<N: Model, J: JoinRow> FromRow for Decoded<N, J> {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self(N::from_row(row)?, J::__from_row(row)?))
    }

    fn __read_from(&mut self, connection: &Arc<str>) {
        self.0.__read_from(connection);
    }
}

/// Reads `rows` as joined models and loads the relations of `loaders` into the models.
async fn loaded<N: Model, J>(
    loaders: Vec<Arc<dyn Loader<N>>>,
    rows: Vec<Decoded<N, J>>,
    use_write_connection: bool,
    location: &'static Location<'static>,
) -> Result<Vec<Joined<N, J>>> {
    let (mut models, joins): (Vec<N>, Vec<J>) = rows.into_iter().map(|Decoded(model, join)| (model, join)).unzip();
    load_all(&loaders, &mut models, use_write_connection, location).await?;
    Ok(models
        .into_iter()
        .zip(joins)
        .map(|(model, join)| Joined { model, join })
        .collect())
}

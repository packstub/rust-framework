//! Writes to a many-to-many relation's join rows.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::panic::Location;

use futures_util::future::BoxFuture;

use super::join_row::{JoinItem, JoinRow, JoinValues, Joined, JoinedQuery};
use super::relation::{AnyRelation, JoinMorph, JoinTable};
use super::{__create_many, CreateBuilder, CreateMany, IntoCreate, Model, Timestamps};
use crate::Result;
use crate::db::{Builder, Condition, Source, Values, col, exists};
use crate::error::ErrorInternals as _;
use crate::str::Str;

/// The related models of one parent through a `#[belongs_to_many]` relation, such as
/// `post.tags()`.
///
/// The value queries the related models and writes to the join table that links them. It derefs
/// to the query, so `post.tags().get()` and `post.tags().count()` work. Call
/// [`query`](Self::query) to add clauses.
///
/// ```no_run
/// use laravel::model::{BelongsToMany, model};
///
/// #[model]
/// pub struct Post {
///     pub id: i64,
///     #[belongs_to_many]
///     pub tags: BelongsToMany<Tag>,
/// }
///
/// #[model]
/// pub struct Tag {
///     pub id: i64,
///     pub name: String,
/// }
///
/// # async fn example(post: Post) -> laravel::Result<()> {
/// post.tags().attach([1, 2]).await?;
///
/// let changes = post.tags().sync([2, 3]).await?;
/// assert_eq!((changes.attached, changes.detached), (vec![3], vec![1]));
///
/// let tags: Vec<Tag> = post.tags().query().order_by(Tag::name).get().await?;
/// # Ok(()) }
/// ```
///
/// The third type parameter is the relation's [`JoinRow`], or `()` when the relation has none.
/// With a join row, [`joined`](Self::joined) queries the related models together with their join
/// rows.
pub struct ManyToMany<P: Model, N: Model, J = ()> {
    table: &'static JoinTable,
    parent: P::Key,
    query: Builder<N>,
    /// The condition of the relation's `filter` option.
    filter: Option<Condition>,
    /// The join-row columns that the `filter` compares with values. Each inserted join row gets
    /// these values.
    join_values: Values,
    join: PhantomData<fn() -> J>,
}

/// The keys that [`ManyToMany::sync`], [`ManyToMany::attach_missing`], or
/// [`ManyToMany::toggle`] attached, detached, or updated.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncChanges<K> {
    /// The keys that gained a join row, in the order the call gave them.
    pub attached: Vec<K>,
    /// The keys that lost their join row.
    pub detached: Vec<K>,
    /// The keys whose existing join rows received new values.
    pub updated: Vec<K>,
}

impl<P: Model, N: Model, J: JoinItem<N>> ManyToMany<P, N, J> {
    #[doc(hidden)]
    pub fn __new(relation: &'static dyn AnyRelation<P, N>, parent: &P) -> Self {
        let table = relation
            .join_table()
            .expect("`#[model]` gives a `#[belongs_to_many]` relation a join table");

        let filter = relation.condition();
        let join_values = filter
            .as_ref()
            .map_or_else(Values::new, |filter| join_values(filter, table));

        Self {
            table,
            parent: P::META.key.get(parent).clone(),
            query: relation.query(parent),
            filter,
            join_values,
            join: PhantomData,
        }
    }

    /// Returns the query of the related models, so you can add clauses to it.
    pub fn query(self) -> Builder<N> {
        self.query
    }

    /// Starts a create of a related row, like [`Builder::create`], and attaches the row after
    /// inserting it.
    ///
    /// The insert and the attach run in one transaction.
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, model};
    /// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
    /// # #[model] pub struct Tag { pub id: i64, pub name: String }
    /// # async fn example(post: Post) -> laravel::Result<()> {
    /// let tag = post.tags().create().name("Rust").await?;
    /// # Ok(()) }
    /// ```
    #[track_caller]
    pub fn create(&self) -> N::Create {
        self.attaching(CreateBuilder::new()).into()
    }

    /// Creates a related row from each of `creates` and attaches each one, like [`Self::create`],
    /// in one transaction.
    ///
    /// # Errors
    ///
    /// Returns the same errors as a create and [`Self::attach`]. An error rolls back every row.
    #[track_caller]
    pub fn create_many<V: IntoCreate<N>>(&self, creates: impl IntoIterator<Item = V>) -> CreateMany<N> {
        __create_many(creates).through(|create| self.attaching(create))
    }

    /// Returns `create` with a join row for the new model, inserted after the model.
    pub(super) fn attaching(&self, create: CreateBuilder<N>) -> CreateBuilder<N> {
        self.attaching_with(create, None)
    }

    /// Returns `create` with a join row for the new model that also has `values`, inserted after
    /// the model.
    pub(super) fn attaching_with(&self, create: CreateBuilder<N>, values: Option<Values>) -> CreateBuilder<N> {
        let relation = self.clone();
        let location = create.location();
        let create = create.through_query(self.query.clone());
        create.after(move |model| {
            let key = N::META.key.get(model).clone();
            Box::pin(relation.insert_rows(vec![(key, values)], location))
        })
    }

    /// Inserts a join row for each of `related`, without checking for existing rows.
    ///
    /// A pair of related models and [`Values`] also sets the values on their join rows:
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, model};
    /// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
    /// # #[model] pub struct Tag { pub id: i64 }
    /// # async fn example(post: Post, rust: Tag, laravel: Tag) -> laravel::Result<()> {
    /// use laravel::db;
    ///
    /// post.tags().attach((&rust, db::values! { pinned: true })).await?;
    ///
    /// post.tags()
    ///     .attach([
    ///         (&rust, db::values! { pinned: true }),
    ///         (&laravel, db::values! { pinned: false }),
    ///     ])
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails, such as when a unique index on the join table
    /// already has the row.
    #[track_caller]
    pub fn attach<K: IntoKeys<N, J::Values>>(
        &self,
        related: K,
    ) -> impl Future<Output = Result<()>> + Send + use<P, N, J, K> {
        self.insert_rows(join_rows(related).0, Location::caller())
    }

    /// Inserts a join row for each key, with its values and timestamps. Rows with the same columns
    /// go into one statement.
    pub(super) fn insert_rows(
        &self,
        rows: Vec<(N::Key, Option<Values>)>,
        location: &'static Location<'static>,
    ) -> impl Future<Output = Result<()>> + Send + use<P, N, J> {
        let mut rows: Vec<Values> = rows
            .into_iter()
            .map(|(key, values)| self.row(key, values.as_ref()))
            .collect();
        self.timestamps().inserting(&mut rows);
        let missing = self.missing(&rows, location);
        let table = self.table(location);
        async move {
            if let Some(error) = missing {
                return Err(error);
            }
            for rows in super::write::runs(rows) {
                table.insert(rows).await?;
            }
            Ok(())
        }
    }

    /// Returns the error for the first of `rows` that lacks a column the join row requires.
    fn missing(&self, rows: &[Values], location: &'static Location<'static>) -> Option<crate::Error> {
        let missing: Vec<&str> = rows.iter().find_map(|row| {
            let missing: Vec<&str> = self
                .table
                .columns
                .iter()
                .filter(|column| column.required && row.get(column.name).is_none())
                .map(|column| column.name)
                .collect();
            (!missing.is_empty()).then_some(missing)
        })?;
        let join_row = std::any::type_name::<J>().rsplit("::").next().unwrap_or_default();
        let named: Vec<String> = missing.iter().map(|column| format!("`{column}`")).collect();
        let values: Vec<String> = missing.iter().map(|column| format!("{column}: ..")).collect();
        let message = format!(
            "can't insert a `{}` row without {}; pass it with `joined!`, as in `attach((&{}, joined!({join_row} {{ {} }})))`",
            self.table.table,
            named.join(", "),
            N::META.name.snake(),
            values.join(", "),
        );
        Some(crate::error::fail(message).at(location))
    }

    /// Returns the join row's timestamp columns, which inserts and updates set when the values
    /// don't.
    const fn timestamps(&self) -> Timestamps {
        Timestamps::new(self.table.created_at, self.table.updated_at)
    }

    /// Deletes the join rows of `related` and returns the number of deleted rows.
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails.
    #[track_caller]
    pub fn detach<K: IntoKeys<N, J::Values>>(
        &self,
        related: K,
    ) -> impl Future<Output = Result<u64>> + Send + use<P, N, J, K> {
        let location = Location::caller();
        let keys = self.in_relation(join_rows(related).keys(), location);
        let relation = self.clone();
        async move {
            let keys = keys.await?;
            if keys.is_empty() {
                return Ok(0);
            }
            relation.rows_of(&keys, location).delete().await
        }
    }

    /// Links the parent to exactly `related`, and returns the keys it attached, detached, and
    /// updated.
    ///
    /// The method attaches the models in `related` that aren't linked yet, and detaches the linked
    /// models that aren't in `related`. When two syncs of one parent run at the same time, both
    /// can attach the same key.
    ///
    /// A pair of related models and [`Values`] sets the values on their join rows. The method sets
    /// them on the rows it attaches and on the rows that were already linked, which it lists in
    /// `updated`.
    ///
    /// # Errors
    ///
    /// Returns an error when a query fails. Writes made before the error remain in the database.
    #[track_caller]
    pub fn sync<K: IntoKeys<N, J::Values>>(
        &self,
        related: K,
    ) -> impl Future<Output = Result<SyncChanges<N::Key>>> + Send + use<P, N, J, K> {
        self.sync_rows(join_rows(related), true)
    }

    /// Attaches only the models in `related` that aren't linked yet, keeping all existing links.
    ///
    /// Like [`sync`](Self::sync), this method writes any join row values you pass on both new
    /// and existing links. It returns the attached and updated keys. `detached` is always empty.
    /// Concurrent calls can both attach the same key.
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, model};
    /// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
    /// # #[model] pub struct Tag { pub id: i64 }
    /// # async fn example(post: Post) -> laravel::Result<()> {
    /// post.tags().sync([1, 2]).await?;
    /// let changes = post.tags().attach_missing([2, 3]).await?;
    /// assert_eq!(changes.attached, [3]);
    /// assert!(changes.detached.is_empty());
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when a query fails. Writes made before the error remain in the database.
    #[track_caller]
    pub fn attach_missing<K: IntoKeys<N, J::Values>>(
        &self,
        related: K,
    ) -> impl Future<Output = Result<SyncChanges<N::Key>>> + Send + use<P, N, J, K> {
        self.sync_rows(join_rows(related), false)
    }

    #[track_caller]
    fn sync_rows(
        &self,
        rows: JoinRows<N>,
        detach_missing: bool,
    ) -> impl Future<Output = Result<SyncChanges<N::Key>>> + Send + use<P, N, J> {
        self.change(rows.distinct(), move |wanted, linked| {
            let detached = if detach_missing {
                let keep: HashSet<&N::Key> = wanted.iter().map(|(key, _)| key).collect();
                linked.iter().filter(|key| !keep.contains(key)).cloned().collect()
            } else {
                Vec::new()
            };

            let linked: HashSet<N::Key> = linked.into_iter().collect();
            let (mut attached, mut updated) = (Vec::new(), Vec::new());
            for (key, values) in wanted {
                if !linked.contains(key) {
                    attached.push(key.clone());
                } else if values.as_ref().is_some_and(|values| values.len() > 0) {
                    updated.push(key.clone());
                }
            }

            SyncChanges {
                attached,
                detached,
                updated,
            }
        })
    }

    /// Detaches the models in `related` that are linked, attaches the others, and returns the keys
    /// of each.
    ///
    /// A pair of related models and [`Values`] sets the values on the join rows that it attaches.
    ///
    /// # Errors
    ///
    /// Returns an error when a query fails. Writes made before the error remain in the database.
    #[track_caller]
    pub fn toggle<K: IntoKeys<N, J::Values>>(
        &self,
        related: K,
    ) -> impl Future<Output = Result<SyncChanges<N::Key>>> + Send + use<P, N, J, K> {
        let wanted = join_rows(related).distinct();
        self.change(wanted, |wanted, linked| {
            let linked: HashSet<N::Key> = linked.into_iter().collect();
            let (detached, attached) = wanted
                .iter()
                .map(|(key, _)| key.clone())
                .partition(|key| linked.contains(key));
            SyncChanges {
                attached,
                detached,
                updated: Vec::new(),
            }
        })
    }

    /// Sets `values` on the join row of `related`, and returns the number of rows it changed.
    ///
    /// When `related` is a list, the method sets the values on the join row of each model. Values
    /// that set no column, such as a fill struct whose `Sometimes` fields the request all left
    /// out, run no query, leave `updated_at` unchanged, and return 0.
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, model};
    /// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
    /// # #[model] pub struct Tag { pub id: i64 }
    /// # async fn example(post: Post, tag: Tag) -> laravel::Result<()> {
    /// post.tags().update_join_row(&tag, laravel::db::values! { pinned: true }).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails.
    #[track_caller]
    pub fn update_join_row<K: IntoKeys<N, J::Values>, V: Into<J::Values>>(
        &self,
        related: K,
        values: V,
    ) -> impl Future<Output = Result<u64>> + Send + use<P, N, J, K, V> {
        let location = Location::caller();
        let values = J::__values(values.into());
        let keys = (values.len() > 0).then(|| self.in_relation(join_rows(related).keys(), location));
        let relation = self.clone();
        async move {
            let Some(keys) = keys else { return Ok(0) };
            let keys = keys.await?;
            if keys.is_empty() {
                return Ok(0);
            }
            relation.rows_of(&keys, location).update(values).await
        }
    }

    /// Returns the keys of the related models that the relation links, in order. When the
    /// relation has a `filter`, it returns only the keys of models that meet it.
    /// Read from the writer because a replica may still have old links or filter values.
    fn linked(&self, location: &'static Location<'static>) -> BoxFuture<'static, Result<Vec<N::Key>>> {
        match self.filter {
            Some(_) => self
                .query
                .clone()
                .called_at(location)
                .use_write_connection()
                .order_by(N::META.key)
                .pluck(N::META.key),
            None => self
                .table(location)
                .use_write_connection()
                .order_by(self.table.related_column)
                .pluck::<N::Key>(self.table.related_column),
        }
    }

    /// Returns `keys` without the ones that the relation's `filter` leaves out, so a write to a
    /// filtered relation never touches another join row of the parent.
    fn in_relation(
        &self,
        keys: Vec<N::Key>,
        location: &'static Location<'static>,
    ) -> impl Future<Output = Result<Vec<N::Key>>> + Send + use<P, N, J> {
        let linked = (self.filter.is_some() && !keys.is_empty()).then(|| self.linked(location));
        async move {
            let Some(linked) = linked else { return Ok(keys) };
            let linked: HashSet<N::Key> = linked.await?.into_iter().collect();
            Ok(keys.into_iter().filter(|key| linked.contains(key)).collect())
        }
    }

    /// Reads the linked keys in order, lets `decide` choose the changes to make for `wanted`, and
    /// then writes them.
    ///
    /// The write deletes the detached rows, inserts the attached rows with their values, and sets
    /// the values of the updated rows.
    #[track_caller]
    fn change<D>(
        &self,
        wanted: Vec<(N::Key, Option<Values>)>,
        decide: D,
    ) -> impl Future<Output = Result<SyncChanges<N::Key>>> + Send + use<P, N, J, D>
    where
        D: FnOnce(&[(N::Key, Option<Values>)], Vec<N::Key>) -> SyncChanges<N::Key> + Send + 'static,
    {
        let location = Location::caller();
        let linked = self.linked(location);
        let relation = self.clone();
        async move {
            let changes = decide(&wanted, linked.await?);
            if !changes.detached.is_empty() {
                relation.rows_of(&changes.detached, location).delete().await?;
            }
            let mut values: HashMap<N::Key, Option<Values>> = wanted.into_iter().collect();
            let attached = changes
                .attached
                .iter()
                .map(|key| (key.clone(), values.remove(key).flatten()))
                .collect();
            relation.insert_rows(attached, location).await?;
            for key in &changes.updated {
                if let Some(Some(values)) = values.remove(key) {
                    relation
                        .rows_of(std::slice::from_ref(key), location)
                        .update(values)
                        .await?;
                }
            }

            Ok(changes)
        }
    }

    /// Returns a query of the parent's join rows, whose updates set the join row's `updated_at`.
    fn table(&self, location: &'static Location<'static>) -> Builder {
        let JoinTable {
            table,
            parent_column,
            morph,
            ..
        } = self.table;
        let mut query = Builder::new(self.query.on.clone(), Source::from(*table))
            .called_at(location)
            .filter(col(format!("{table}.{parent_column}")).eq(self.parent.clone()));
        if let Some(JoinMorph { column, name }) = morph {
            query = query.filter(col(format!("{table}.{column}")).eq(*name));
        }
        query.timestamps = self.timestamps();
        query
    }

    /// Returns a query of the parent's join rows for `keys`, keeping only rows that satisfy the
    /// relation's `filter` when it has one.
    fn rows_of(&self, keys: &[N::Key], location: &'static Location<'static>) -> Builder {
        let column = col(format!("{}.{}", self.table.table, self.table.related_column));
        let query = self.table(location).filter(column.clone().is_in(keys.iter().cloned()));
        match &self.filter {
            Some(filter) => {
                let related: Builder = Builder::new(self.query.on.clone(), Source::from(N::META.table))
                    .filter(N::META.key.expr().eq(column))
                    .filter(filter.clone());
                query.filter(exists(related))
            }
            None => query,
        }
    }

    /// Returns a new join row for `key`, with `values`.
    fn row(&self, key: N::Key, values: Option<&Values>) -> Values {
        let mut row = Values::new()
            .set(self.table.parent_column, self.parent.clone())
            .set(self.table.related_column, key);
        if let Some(JoinMorph { column, name }) = &self.table.morph {
            row = row.set(*column, *name);
        }
        if let Some(values) = values {
            row.merge(values);
        }
        row.merge(&self.join_values);
        row
    }
}

impl<P: Model, N: Model, J: JoinRow> ManyToMany<P, N, J> {
    /// Returns a query of the related models with their join rows, which returns
    /// [`Joined`](super::Joined) items.
    ///
    /// Add clauses with [`JoinedQuery::query`]:
    ///
    /// ```no_run
    /// # use laravel::model::{BelongsToMany, Joined, join_row, model};
    /// # use laravel::time::Timestamp;
    /// # #[join_row(table = "role_user")] pub struct Membership { pub expires_at: Option<Timestamp> }
    /// # #[model] pub struct User { pub id: i64, #[belongs_to_many] pub roles: BelongsToMany<Role, Membership> }
    /// # #[model] pub struct Role { pub id: i64, pub name: String }
    /// # async fn example(user: User) -> laravel::Result<()> {
    /// let roles: Vec<Joined<Role, Membership>> = user
    ///     .roles()
    ///     .joined()
    ///     .query(|roles| roles.order_by(Role::name))
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn joined(self) -> JoinedQuery<N, J> {
        JoinedQuery::new(self.query)
    }
}

impl<P: Model, N: Model, J> Clone for ManyToMany<P, N, J> {
    fn clone(&self) -> Self {
        Self {
            table: self.table,
            parent: self.parent.clone(),
            query: self.query.clone(),
            filter: self.filter.clone(),
            join_values: self.join_values.clone(),
            join: PhantomData,
        }
    }
}

impl<P: Model, N: Model, J> fmt::Debug for ManyToMany<P, N, J> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ManyToMany")
            .field("table", &self.table)
            .field("parent", &self.parent)
            .field("query", &self.query)
            .finish()
    }
}

impl<P: Model, N: Model, J> Deref for ManyToMany<P, N, J> {
    type Target = Builder<N>;

    fn deref(&self) -> &Builder<N> {
        &self.query
    }
}

/// Related models of `N`, or their keys, which the writes of [`ManyToMany`] accept.
///
/// The writes accept a model, a key, a reference to either, or an array, `Vec`, or slice of them.
/// `#[model]` implements this trait for the model, its key, and references to them.
///
/// `attach`, `attach_missing`, `sync`, and `toggle` accept pairs of related models or keys and join row
/// values of type `V`. For a relation without a join row, they're [`Values`] from
/// `db::values!`. For a relation with a join row, they're the relation's
/// [`JoinValues`](super::JoinValues) from [`joined!`](super::joined). A list of pairs gives each
/// join row its own values:
///
/// ```no_run
/// # use laravel::model::{BelongsToMany, model};
/// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
/// # #[model] pub struct Tag { pub id: i64 }
/// # async fn example(post: Post, laravel: Tag, rust: Tag, tags: Vec<Tag>) -> laravel::Result<()> {
/// use laravel::db;
///
/// post.tags().attach([&laravel, &rust]).await?;
/// post.tags().attach([1, 2]).await?;
/// post.tags().detach(laravel.id).await?;
/// post.tags().sync(&tags).await?;
/// post.tags().sync((&tags, db::values! { pinned: false })).await?;
///
/// post.tags()
///     .attach([
///         (&rust, db::values! { pinned: true }),
///         (&laravel, db::values! { pinned: false }),
///     ])
///     .await?;
/// # Ok(()) }
/// ```
///
/// Passing a model of another type doesn't compile:
///
/// ```compile_fail
/// # use laravel::model::{BelongsToMany, model};
/// # #[model] pub struct Post { pub id: i64, #[belongs_to_many] pub tags: BelongsToMany<Tag> }
/// # #[model] pub struct Tag { pub id: i64 }
/// # async fn example(post: Post, other: Post) -> laravel::Result<()> {
/// post.tags().attach(&other).await?;
/// # Ok(()) }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a `{N}`, a key of `{N}`, or a list of them, alone or paired with `{V}`",
    label = "expected a `{N}`, its key, or an array, `Vec`, or slice of them, alone or paired with `{V}`",
    note = "pass a `{N}` or its key, by value or by reference, alone or in an array, `Vec`, or slice; collect an iterator into a `Vec` first",
    note = "a relation with a join row, such as `BelongsToMany<Role, Membership>`, takes `joined!(Membership {{ .. }})`; other relations take `db::values! {{ .. }}`"
)]
pub trait IntoKeys<N: Model, V = Values> {
    #[doc(hidden)]
    fn __push_keys(self, rows: &mut JoinRows<N>);
}

/// Returns the `column = value` pairs of `table`'s columns that `filter` joins with AND at its top
/// level.
fn join_values(filter: &Condition, table: &JoinTable) -> Values {
    filter
        .equalities()
        .into_iter()
        .filter(|equality| equality.qualifiers.join(".") == table.table)
        .fold(Values::new(), |values, equality| {
            values.set(equality.column, equality.value)
        })
}

/// The keys of related models, each with the values for its join row, which [`IntoKeys`]
/// collects.
#[doc(hidden)]
pub struct JoinRows<N: Model>(Vec<(N::Key, Option<Values>)>);

impl<N: Model> fmt::Debug for JoinRows<N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("JoinRows").field(&self.0.len()).finish()
    }
}

impl<N: Model> JoinRows<N> {
    /// Adds `key` with no values of its own.
    pub fn push(&mut self, key: N::Key) {
        self.0.push((key, None));
    }

    /// Adds the keys of `related`, with `values` on each.
    fn push_with_values<V>(&mut self, related: impl IntoKeys<N, V>, values: &Values) {
        let start = self.0.len();
        related.__push_keys(self);
        for (_, row) in &mut self.0[start..] {
            row.get_or_insert_with(Values::new).merge(values);
        }
    }

    fn keys(self) -> Vec<N::Key> {
        self.0.into_iter().map(|(key, _)| key).collect()
    }

    /// Returns the rows without repeated keys. Each key keeps its first position and its last
    /// values.
    fn distinct(self) -> Vec<(N::Key, Option<Values>)> {
        let mut rows: Vec<(N::Key, Option<Values>)> = Vec::new();
        let mut places = HashMap::new();
        for (key, values) in self.0 {
            match places.get(&key) {
                Some(&place) => rows[place] = (key, values),
                None => {
                    places.insert(key.clone(), rows.len());
                    rows.push((key, values));
                }
            }
        }
        rows
    }
}

impl<N: Model, V, T: IntoKeys<N, V>, const LEN: usize> IntoKeys<N, V> for [T; LEN] {
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        self.into_iter().for_each(|item| item.__push_keys(rows));
    }
}

impl<N: Model, V, T: IntoKeys<N, V>> IntoKeys<N, V> for Vec<T> {
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        self.into_iter().for_each(|item| item.__push_keys(rows));
    }
}

impl<'a, N: Model, V, T> IntoKeys<N, V> for &'a [T]
where
    &'a T: IntoKeys<N, V>,
{
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        self.iter().for_each(|item| item.__push_keys(rows));
    }
}

impl<'a, N: Model, V, T, const LEN: usize> IntoKeys<N, V> for &'a [T; LEN]
where
    &'a T: IntoKeys<N, V>,
{
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        self.as_slice().__push_keys(rows);
    }
}

impl<'a, N: Model, V, T> IntoKeys<N, V> for &'a Vec<T>
where
    &'a T: IntoKeys<N, V>,
{
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        self.as_slice().__push_keys(rows);
    }
}

/// Related models with the values of their join rows, through a relation without a join row.
impl<N: Model, T: IntoKeys<N, Values>> IntoKeys<N, Values> for (T, Values) {
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        let (related, values) = self;
        rows.push_with_values(related, &values);
    }
}

/// Related models with the values of their join rows, through a relation with the join row `J`.
///
/// The values come from `joined!` or from the builder that the join row's `values()` starts. When
/// `W` is neither, the compiler error names `IntoKeys` instead of `From`, whose implementations
/// point at the join row's derive.
#[diagnostic::do_not_recommend]
impl<N, J, T, W> IntoKeys<N, JoinValues<J>> for (T, W)
where
    N: Model,
    J: JoinRow,
    T: IntoKeys<N, JoinValues<J>>,
    W: Into<JoinValues<J>>,
{
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        let (related, values) = self;
        rows.push_with_values(related, &values.into().into_values());
    }
}

/// A related model that a query loaded with its join row.
impl<N: Model, J: JoinRow, V> IntoKeys<N, V> for Joined<N, J> {
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        rows.push(N::META.key.get(&self.model).clone());
    }
}

impl<N: Model, J: JoinRow, V> IntoKeys<N, V> for &Joined<N, J> {
    fn __push_keys(self, rows: &mut JoinRows<N>) {
        rows.push(N::META.key.get(&self.model).clone());
    }
}

/// Returns the keys of `related` with their values, in order.
fn join_rows<N: Model, V>(related: impl IntoKeys<N, V>) -> JoinRows<N> {
    let mut rows = JoinRows(Vec::new());
    related.__push_keys(&mut rows);
    rows
}

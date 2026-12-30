//! Polymorphic relations.
//!
//! A `#[morph_to]` field holds one of the models that a `#[morph]` enum lists. The
//! `#[morph_one]` and `#[morph_many]` relations point back to it.

use std::any::{Any, TypeId, type_name};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::Loader;
use super::join_row::JoinRow;
use super::loaded::{Aggregates, RelationKeys, deserialize_entries, not_loaded, serialize_entries};
use super::query::{__Connection, __query};
use super::relation::{
    __RelationMethod, CHUNK, IntoEager, IntoHas, RelatedQuery, add, correlated, load_all, load_missing,
};
use super::{Column, ForeignKey, Model, ModelKey};
use crate::Result;
use crate::db::{Builder, Condition, Decode, IntoCondition, IntoExpr, Nullable, Row, Value};
use crate::error::ErrorInternals as _;

/// An enum of the models that a `#[morph_to]` relation may hold, such as the posts and videos
/// that a comment belongs to.
///
/// [`#[morph]`](crate::model::morph) implements this trait. The enum is the relation's morph map.
/// A `MorphType` column only reads the morph names of the enum's variants, and each variant holds
/// a model whose key has the enum's key type.
pub trait Morph: Clone + fmt::Debug + Serialize + Send + Sync + Sized + 'static {
    /// The key type that every variant's model shares.
    type Key: ModelKey;

    #[doc(hidden)]
    const __VARIANTS: &'static [&'static dyn __MorphVariant<Self>];

    /// Returns the morph name of the model this value holds, such as `post`.
    fn morph(&self) -> MorphType<Self>;

    /// Returns the key of the model this value holds.
    fn key(&self) -> &Self::Key;
}

/// Marks a `#[morph]` enum that lists the model `N`. `#[morph]` implements this trait.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` doesn't list `{N}`",
    label = "`{N}` isn't a variant of this `#[morph]` enum",
    note = "add a variant that holds a `{N}` to the enum"
)]
pub trait Variant<N>: From<N> {}

/// The value of a polymorphic relation's type column, such as `commentable_type`.
///
/// The value is the morph name of one of the models that the `#[morph]` enum `E` lists. A model's
/// morph name defaults to its struct's name in snake case, such as `blog_post` for `BlogPost`.
/// `#[model(morph = "..")]` sets a different one. When a query reads a name that no variant of
/// `E` has, the query fails, so the column never holds a model that the enum doesn't list.
///
/// ```no_run
/// # use laravel::model::{MorphTo, MorphType, model, morph};
/// # #[morph] pub enum Commentable { Post(Post) }
/// # #[model] pub struct Post { pub id: i64 }
/// # #[model] pub struct Comment { pub id: i64, pub commentable_type: MorphType<Commentable>, pub commentable_id: i64, #[morph_to] pub commentable: MorphTo<Commentable> }
/// # async fn example() -> laravel::Result<()> {
/// let comments = Comment::query()
///     .filter(Comment::commentable_type.eq(MorphType::of::<Post>()))
///     .get()
///     .await?;
///
/// assert!(comments.iter().all(|comment| comment.commentable_type.is::<Post>()));
/// # Ok(()) }
/// ```
pub struct MorphType<E> {
    name: &'static str,
    morph: PhantomData<fn() -> E>,
}

impl<E> MorphType<E> {
    const fn named(name: &'static str) -> Self {
        Self {
            name,
            morph: PhantomData,
        }
    }

    /// Returns the morph type of `N`.
    #[must_use]
    pub const fn of<N: Model>() -> Self
    where
        E: Variant<N>,
    {
        Self::named(N::META.morph)
    }

    /// Returns the morph name, such as `post`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.name
    }

    /// Returns whether this is the morph name of `N`.
    #[must_use]
    pub fn is<N: Model>(self) -> bool
    where
        E: Variant<N>,
    {
        self.name == N::META.morph
    }
}

impl<E: Morph> MorphType<E> {
    /// Returns the morph type for `name`, or `None` when `E` lists no model with that name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        E::__VARIANTS
            .iter()
            .find(|variant| variant.morph_name() == name)
            .map(|variant| Self::named(variant.morph_name()))
    }
}

impl<E> Clone for MorphType<E> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<E> Copy for MorphType<E> {}

impl<E> PartialEq for MorphType<E> {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl<E> Eq for MorphType<E> {}

impl<E> Hash for MorphType<E> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl<E> fmt::Debug for MorphType<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(formatter)
    }
}

impl<E> fmt::Display for MorphType<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name)
    }
}

impl<E> Serialize for MorphType<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name)
    }
}

impl<'de, E: Morph> Deserialize<'de> for MorphType<E> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        Self::parse(&name).ok_or_else(|| serde::de::Error::custom(unknown::<E>(&name)))
    }
}

fn unknown<E: Morph>(name: &str) -> String {
    let names: Vec<String> = E::__VARIANTS
        .iter()
        .map(|variant| format!("`{}`", variant.morph_name()))
        .collect();
    format!(
        "`{name}` isn't a morph name of `{}`, which lists {}",
        short_name::<E>(),
        names.join(", ")
    )
}

fn short_name<T>() -> &'static str {
    let name = type_name::<T>();
    name.rsplit("::").next().unwrap_or(name)
}

impl<E: Morph> Decode for MorphType<E> {
    fn decode(row: &Row, index: usize) -> Result<Self> {
        let name = String::decode(row, index)?;
        Self::parse(&name).ok_or_else(|| crate::Error::msg(unknown::<E>(&name)))
    }
}

impl<E> From<MorphType<E>> for Value<'_> {
    fn from(value: MorphType<E>) -> Self {
        Value::Text(Some(Cow::Borrowed(value.name)))
    }
}

impl<E> From<&MorphType<E>> for Value<'_> {
    fn from(value: &MorphType<E>) -> Self {
        Value::Text(Some(Cow::Borrowed(value.name)))
    }
}

impl<E> From<&&MorphType<E>> for Value<'_> {
    fn from(value: &&MorphType<E>) -> Self {
        Value::Text(Some(Cow::Borrowed(value.name)))
    }
}

impl<E> Nullable for MorphType<E> {
    fn null() -> Value<'static> {
        Value::Text(None)
    }
}

/// One `#[morph_to]` field, as the hidden marker type that `#[model]` generates for it.
///
/// The marker type carries the relation's columns and field.
#[doc(hidden)]
pub trait MorphField: Copy + Send + Sync + 'static {
    type Parent: Model;
    type Enum: Morph;
    /// The type column's field type, which is `MorphType<Enum>` or an `Option` of it.
    type Type: ForeignKey<MorphType<Self::Enum>> + IntoExpr + Clone + Send + Sync + 'static;
    /// The key column's field type, which is the enum's key or an `Option` of it.
    type Id: ForeignKey<<Self::Enum as Morph>::Key> + IntoExpr + Clone + Send + Sync + 'static;
    type Slot: MorphSlot<Self::Enum>;

    /// The relation's name, such as `Comment::commentable`.
    const NAME: &'static str;
    const TYPE: Column<Self::Parent, Self::Type>;
    const ID: Column<Self::Parent, Self::Id>;

    fn field(parent: &mut Self::Parent) -> &mut Self::Slot;
}

/// The morph type and key of the model that a `#[morph_to]` relation `K` refers to.
type Target<K> = (
    MorphType<<K as MorphField>::Enum>,
    <<K as MorphField>::Enum as Morph>::Key,
);

/// Returns the morph type and key of a parent's `#[morph_to]` relation, or `None` when its
/// columns are NULL.
fn target<K: MorphField>(parent: &K::Parent) -> Option<Target<K>> {
    let morph = *K::TYPE.get(parent).key()?;
    let key = K::ID.get(parent).key()?.clone();
    Some((morph, key))
}

/// A model of one variant of a `#[morph]` enum, which loads and filters the variant's model.
#[doc(hidden)]
pub trait __MorphVariant<E: Morph>: Send + Sync {
    /// Returns the model's morph name.
    fn morph_name(&self) -> &'static str;

    /// Returns the model's type.
    fn model(&self) -> TypeId;

    /// Loads the models whose keys are `keys` through `query`, a `RelatedQuery` of the model, and
    /// returns them as variants of `E`.
    ///
    /// The query runs on the connection that the parents referring to the models were read from.
    fn load<'a>(
        &'a self,
        keys: Vec<E::Key>,
        query: Option<&'a (dyn Any + Send + Sync)>,
        parents: &'a __Connection,
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<Vec<E>>>;

    /// Loads the relations of `query` into the related models that hold this variant and don't
    /// hold those relations yet.
    fn load_missing<'a>(
        &'a self,
        related: Vec<&'a mut E>,
        query: &'a (dyn Any + Send + Sync),
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// Merges `earlier` and `later`, both `RelatedQuery`s of the model, into one query that loads
    /// what both of them load.
    fn merge(&self, earlier: &(dyn Any + Send + Sync), later: &(dyn Any + Send + Sync)) -> Arc<dyn Any + Send + Sync>;

    /// Returns the condition that a row of `parent_table` refers to a row of this model through
    /// `id_column`.
    fn exists(&self, parent_table: &'static str, id_column: crate::db::Expr) -> Condition;
}

/// The variant of `E` that holds an `N`.
#[doc(hidden)]
pub struct __Variant<E, N> {
    wrap: fn(N) -> E,
    unwrap: fn(&mut E) -> Option<&mut N>,
}

impl<E, N> __Variant<E, N> {
    pub const fn new(wrap: fn(N) -> E, unwrap: fn(&mut E) -> Option<&mut N>) -> Self {
        Self { wrap, unwrap }
    }
}

impl<E: Morph, N: Model<Key = E::Key>> __MorphVariant<E> for __Variant<E, N> {
    fn morph_name(&self) -> &'static str {
        N::META.morph
    }

    fn model(&self) -> TypeId {
        TypeId::of::<N>()
    }

    fn load<'a>(
        &'a self,
        keys: Vec<E::Key>,
        query: Option<&'a (dyn Any + Send + Sync)>,
        parents: &'a __Connection,
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<Vec<E>>> {
        Box::pin(async move {
            let mut query = query.map_or_else(__query::<N>, |query| related_query::<N>(query).query.clone());
            if use_write_connection {
                query = query.use_write_connection();
            }
            let query = parents.relate(query);
            let use_write_connection = query.uses_write_connection();
            let loaders = query.eager.clone();
            let rows = query.model_rows().called_at(location);
            let mut models = Vec::new();
            for keys in keys.chunks(CHUNK) {
                let chunk = rows.clone().filter(N::META.key.expr().is_in(keys.iter().cloned()));
                models.extend(chunk.get::<N>().await?);
            }
            load_all(&loaders, &mut models, use_write_connection, location).await?;
            Ok(models.into_iter().map(self.wrap).collect())
        })
    }

    fn load_missing<'a>(
        &'a self,
        related: Vec<&'a mut E>,
        query: &'a (dyn Any + Send + Sync),
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let loaders = &related_query::<N>(query).query.eager;
            let models = related.into_iter().filter_map(self.unwrap).collect();
            load_missing(loaders, models, location).await
        })
    }

    fn merge(&self, earlier: &(dyn Any + Send + Sync), later: &(dyn Any + Send + Sync)) -> Arc<dyn Any + Send + Sync> {
        Arc::new(related_query::<N>(earlier).merge(related_query(later)))
    }

    fn exists(&self, parent_table: &'static str, id_column: crate::db::Expr) -> Condition {
        correlated(__query::<N>(), N::META.key.expr(), parent_table, id_column)
    }
}

/// Reads `query`, one of a [`MorphEager`]'s variant queries, as the `RelatedQuery` of its model `N`.
fn related_query<N: Model>(query: &(dyn Any + Send + Sync)) -> &RelatedQuery<N> {
    query
        .downcast_ref()
        .expect("`MorphEager` keys each variant's query by the variant's model")
}

/// Returns the condition that a row's `#[morph_to]` relation `K` refers to an `N` that `query`
/// returns.
fn exists_of<K: MorphField, N: Model>(query: Builder<N>) -> Condition {
    K::TYPE.expr().eq(N::META.morph) & refers_to::<K, N>(query)
}

/// Returns the condition that a row's `#[morph_to]` relation `K` holds the key of a row that
/// `query` returns, whatever the row's type.
fn refers_to<K: MorphField, N: Model>(query: Builder<N>) -> Condition {
    correlated(
        query,
        N::META.key.expr(),
        <K::Parent as Model>::META.table,
        K::ID.expr(),
    )
}

/// A model that a `#[morph_to]` relation refers to, such as the post or video that a comment
/// belongs to.
///
/// Declare it with `#[morph_to]`, as `MorphTo<Commentable>` with a
/// [`#[morph]`](crate::model::morph) enum. When the relation's columns are nullable, use
/// `MorphTo<Option<Commentable>>`.
///
/// The field holds the enum once `with` or `load` loads it, and derefs to it. Dereferencing the
/// field before then panics, while [`try_loaded`](Self::try_loaded) returns `None`. Loading a
/// `MorphTo<Commentable>` fails when the row it refers to no longer exists.
///
/// The relation refers to one row, so `with_count` doesn't accept it. Filter with `has` instead:
///
/// ```compile_fail
/// # use laravel::model::{MorphTo, MorphType, model, morph};
/// # #[morph] pub enum Commentable { Post(Post) }
/// # #[model] pub struct Post { pub id: i64 }
/// # #[model] pub struct Comment { pub id: i64, pub commentable_type: MorphType<Commentable>, pub commentable_id: i64, #[morph_to] pub commentable: MorphTo<Commentable> }
/// # async fn example() -> laravel::Result<()> {
/// let comments = Comment::query().with_count(Comment::commentable).get().await?;
/// # Ok(()) }
/// ```
pub struct MorphTo<T> {
    value: Option<Box<T>>,
    relation: &'static str,
}

// SAFETY: a `Morph` is `Send + Sync`, and so is the relation's name...
unsafe impl<T: Morph> Send for MorphTo<T> {}
unsafe impl<T: Morph> Sync for MorphTo<T> {}
unsafe impl<T: Morph> Send for MorphTo<Option<T>> {}
unsafe impl<T: Morph> Sync for MorphTo<Option<T>> {}

impl<T> MorphTo<T> {
    #[doc(hidden)]
    #[must_use]
    pub const fn __named(relation: &'static str) -> Self {
        Self { value: None, relation }
    }

    /// Returns the loaded value, or `None` when the relation isn't loaded.
    pub fn try_loaded(&self) -> Option<&T> {
        self.value.as_deref()
    }

    /// Returns whether the relation is loaded.
    pub const fn is_loaded(&self) -> bool {
        self.value.is_some()
    }

    #[doc(hidden)]
    pub fn __serialize<S: Serializer>(
        &self,
        keys: &'static RelationKeys,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        T: Serialize,
    {
        serialize_entries(serializer, keys, self.value.as_deref(), &Aggregates::NONE)
    }

    #[doc(hidden)]
    pub fn __deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
        relation: &'static str,
        keys: &'static RelationKeys,
    ) -> std::result::Result<Self, D::Error>
    where
        T: Deserialize<'de>,
    {
        let (value, _) = deserialize_entries::<D, T>(deserializer, keys)?;
        Ok(Self {
            value: value.map(Box::new),
            relation,
        })
    }
}

/// Reads the loaded value.
///
/// # Panics
///
/// Panics when the relation isn't loaded, with a message that names the `with` call that loads it.
impl<T> Deref for MorphTo<T> {
    type Target = T;

    #[track_caller]
    fn deref(&self) -> &T {
        match &self.value {
            Some(value) => value,
            None => not_loaded(self.relation, type_name::<Self>()),
        }
    }
}

/// Gives mutable access to the loaded value, such as to load its own relations.
///
/// # Panics
///
/// Panics when the relation isn't loaded, the same way reading the relation does.
impl<T> DerefMut for MorphTo<T> {
    #[track_caller]
    fn deref_mut(&mut self) -> &mut T {
        match &mut self.value {
            Some(value) => value,
            None => not_loaded(self.relation, type_name::<Self>()),
        }
    }
}

impl<T> Default for MorphTo<T> {
    fn default() -> Self {
        Self::__named("")
    }
}

impl<T: Clone> Clone for MorphTo<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            relation: self.relation,
        }
    }
}

impl<T: PartialEq> PartialEq for MorphTo<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: fmt::Debug> fmt::Debug for MorphTo<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.value {
            Some(value) => value.fmt(formatter),
            None => formatter.write_str("NotLoaded"),
        }
    }
}

/// A `#[morph_to]` field type, `MorphTo<E>` or `MorphTo<Option<E>>`, which loading the relation
/// fills with the model it found.
#[doc(hidden)]
pub trait MorphSlot<E>: Send + Sync + 'static {
    /// Fills the field with `value`, the model the relation found, or `None` when it found none.
    ///
    /// # Errors
    ///
    /// Returns an error when a relation that must have a row found none.
    fn fill(&mut self, value: Option<E>, relation: &'static str) -> Result<()>;

    /// Returns the model the field holds, or `None` when the relation isn't loaded or holds no
    /// model.
    fn loaded_mut(&mut self) -> Option<&mut E>;

    fn is_loaded(&self) -> bool;
}

impl<E: Morph> MorphSlot<E> for MorphTo<E> {
    fn fill(&mut self, value: Option<E>, relation: &'static str) -> Result<()> {
        let Some(value) = value else {
            return Err(crate::error::fail(format!(
                "{relation} found no row; declare the field `MorphTo<Option<{}>>` if it can be empty",
                short_name::<E>(),
            )));
        };
        self.value = Some(Box::new(value));
        Ok(())
    }

    fn loaded_mut(&mut self) -> Option<&mut E> {
        self.value.as_deref_mut()
    }

    fn is_loaded(&self) -> bool {
        self.value.is_some()
    }
}

impl<E: Morph> MorphSlot<E> for MorphTo<Option<E>> {
    fn fill(&mut self, value: Option<E>, _relation: &'static str) -> Result<()> {
        self.value = Some(Box::new(value));
        Ok(())
    }

    fn loaded_mut(&mut self) -> Option<&mut E> {
        self.value.as_deref_mut().and_then(Option::as_mut)
    }

    fn is_loaded(&self) -> bool {
        self.value.is_some()
    }
}

/// The query that a `#[morph_to]` relation method returns, such as `comment.commentable()`.
///
/// Call [`first`](Self::first) to read the model that the relation refers to.
#[must_use = "a relation query does nothing until it's awaited"]
pub struct MorphQuery<K: MorphField> {
    target: Option<Target<K>>,
    connection: __Connection,
}

impl<K: MorphField> MorphQuery<K> {
    #[doc(hidden)]
    pub fn __new(parent: &K::Parent) -> Self {
        Self {
            target: target::<K>(parent),
            connection: parent.__connection().clone(),
        }
    }

    /// Returns the model the relation refers to, or `None` when the row no longer exists or the
    /// relation's columns are NULL.
    ///
    /// # Errors
    ///
    /// Returns an error when the connection can't be resolved, the query fails, or a row
    /// can't be read into the model.
    #[track_caller]
    pub fn first(self) -> impl Future<Output = Result<Option<K::Enum>>> + Send {
        let location = Location::caller();
        async move {
            let Some((morph, key)) = self.target else {
                return Ok(None);
            };
            find(morph, key, &self.connection, location).await
        }
    }
}

/// Finds the model of `E` that `morph` and `key` name, for a `#[morph]` enum's `find`.
#[doc(hidden)]
#[track_caller]
pub fn __find<E: Morph>(morph: MorphType<E>, key: E::Key) -> impl Future<Output = Result<Option<E>>> + Send {
    let location = Location::caller();
    async move { find(morph, key, &__Connection::default(), location).await }
}

/// Loads the model of `E` that `morph` and `key` name, on `connection`.
async fn find<E: Morph>(
    morph: MorphType<E>,
    key: E::Key,
    connection: &__Connection,
    location: &'static Location<'static>,
) -> Result<Option<E>> {
    let variant = E::__VARIANTS
        .iter()
        .find(|variant| variant.morph_name() == morph.name())
        .expect("a `MorphType` holds a morph name that its enum lists");
    Ok(variant
        .load(vec![key], None, connection, false, location)
        .await?
        .into_iter()
        .next())
}

/// The methods of a `#[morph_to]` relation method used as a value, such as
/// `Comment::commentable`.
///
/// Pass the relation to `with` and `has`, or call this trait's methods to load each variant's own
/// relations and to filter by the model the relation refers to:
///
/// ```no_run
/// # use laravel::model::{BelongsTo, MorphMany, MorphRelation, MorphTo, MorphType, model, morph};
/// # #[morph] pub enum Commentable { Post(Post), Video(Video) }
/// # #[model] pub struct User { pub id: i64 }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub title: String, #[belongs_to] pub user: BelongsTo<User> }
/// # #[model] pub struct Video { pub id: i64, pub name: String }
/// # #[model] pub struct Comment { pub id: i64, pub commentable_type: MorphType<Commentable>, pub commentable_id: i64, #[morph_to] pub commentable: MorphTo<Commentable> }
/// # async fn example(post: Post) -> laravel::Result<()> {
/// let comments = Comment::query()
///     .with(Comment::commentable.morph_with(Post::user))
///     .has_where(Comment::commentable.of::<Post>(), Post::title.starts_with("Laravel"))
///     .get()
///     .await?;
///
/// let on_post = Comment::query().filter(Comment::commentable.is(&post)).get().await?;
/// # Ok(()) }
/// ```
///
/// The `laravel::prelude` module brings the trait into scope.
pub trait MorphRelation<M: Model>: Copy + Send + Sync + 'static {
    #[doc(hidden)]
    type Field: MorphField<Parent = M>;

    /// Loads this relation, and loads `relations` into each model of the variant that holds an
    /// `N`.
    ///
    /// The `relations` are one relation of `N` or a tuple of them, such as `Post::user` or
    /// `(Post::user, Post::tags)`. Chain calls to load relations for other variants.
    fn morph_with<N, R>(self, relations: R) -> MorphEager<Self::Field>
    where
        N: Model,
        R: IntoEager<N>,
        <Self::Field as MorphField>::Enum: Variant<N>,
    {
        MorphEager::new().morph_with(relations)
    }

    /// Loads this relation with clauses for the query of the variant that holds an `N`, such as
    /// `Comment::commentable.query::<Post>(|posts| posts.with(Post::user))`.
    fn query<N>(self, clauses: impl FnOnce(Builder<N>) -> Builder<N>) -> MorphEager<Self::Field>
    where
        N: Model,
        <Self::Field as MorphField>::Enum: Variant<N>,
    {
        MorphEager::new().query(clauses)
    }

    /// Returns this relation narrowed to an `N`, which `has`, `has_where`, `doesnt_have`, and
    /// `doesnt_have_where` accept.
    ///
    /// `doesnt_have` keeps the rows whose type column names `N` and whose `N` no longer exists. It
    /// doesn't keep the rows that refer to another model.
    fn of<N>(self) -> MorphOf<Self::Field, N>
    where
        N: Model,
        <Self::Field as MorphField>::Enum: Variant<N>,
    {
        MorphOf(PhantomData)
    }

    /// Returns the condition that the relation refers to `model`, which means its type column
    /// holds the model's morph name and its key column holds the model's key.
    fn is<N>(self, model: &N) -> Condition
    where
        N: Model,
        <Self::Field as MorphField>::Enum: Variant<N>,
    {
        let field = Self::Field::TYPE.expr().eq(N::META.morph);
        field & Self::Field::ID.expr().eq(N::META.key.get(model).clone())
    }

    /// Returns the condition that the relation refers to an existing row of any of the enum's
    /// models.
    fn exists(self) -> Condition {
        exists_any::<Self::Field>()
    }
}

impl<M, K, F> MorphRelation<M> for F
where
    M: Model,
    K: MorphField<Parent = M>,
    F: Fn(&M) -> MorphQuery<K> + Copy + Send + Sync + 'static,
{
    type Field = K;
}

fn exists_any<K: MorphField>() -> Condition {
    <K::Enum as Morph>::__VARIANTS
        .iter()
        .map(|variant| {
            K::TYPE.expr().eq(variant.morph_name()) & variant.exists(<K::Parent as Model>::META.table, K::ID.expr())
        })
        .reduce(|any, variant| any | variant)
        .unwrap_or_else(Condition::never)
}

/// A `#[morph_to]` relation narrowed to an `N`, such as `Comment::commentable.of::<Post>()`.
///
/// `has`, `has_where`, `doesnt_have`, and `doesnt_have_where` accept it. `doesnt_have` keeps the
/// rows whose type column names `N` and whose `N` no longer exists.
pub struct MorphOf<K, N>(PhantomData<fn() -> (K, N)>);

impl<K, N> Clone for MorphOf<K, N> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K, N> Copy for MorphOf<K, N> {}

impl<K: MorphField, N: Model> MorphOf<K, N> {
    /// Returns the condition that the relation refers to an existing `N`.
    #[must_use]
    pub fn exists(self) -> Condition {
        exists_of::<K, N>(__query::<N>())
    }

    /// Returns the condition that the relation refers to an `N` that meets `condition`.
    #[must_use]
    pub fn exists_where(self, condition: impl IntoCondition) -> Condition {
        exists_of::<K, N>(__query::<N>().filter(condition))
    }
}

impl<K, N> IntoHas<K::Parent> for MorphOf<K, N>
where
    K: MorphField,
    N: Model,
    K::Enum: Variant<N>,
{
    type Related = N;

    fn __exists(self, condition: Option<Condition>) -> Condition {
        exists_of::<K, N>(__query::<N>().filter(condition))
    }

    /// Returns the condition for rows that refer to an `N` that no longer exists or doesn't meet
    /// `condition`. Rows that refer to another type don't match.
    fn __missing(self, condition: Option<Condition>) -> Condition {
        K::TYPE.expr().eq(N::META.morph) & !refers_to::<K, N>(__query::<N>().filter(condition))
    }
}

impl<K: MorphField> __RelationMethod<K::Parent> for MorphQuery<K> {
    type Related = K::Enum;

    fn __with<F: 'static>(query: Builder<K::Parent>) -> Builder<K::Parent> {
        MorphEager::<K>::new().__with(query)
    }

    /// Returns the condition that the relation refers to an existing row. Only `has` and
    /// `doesnt_have` call it, with no condition, because `has_where` and `doesnt_have_where`
    /// require a related model.
    fn __exists<F: 'static>(_condition: Option<Condition>) -> Condition {
        exists_any::<K>()
    }
}

/// A `#[morph_to]` relation to load, with clauses and relations for the queries of its variants.
///
/// Build one with [`MorphRelation::morph_with`] or [`MorphRelation::query`].
#[must_use = "an eager load does nothing until a query takes it"]
pub struct MorphEager<K: MorphField> {
    /// Each variant's `RelatedQuery`, keyed by the variant's model.
    variants: Vec<(TypeId, Arc<dyn Any + Send + Sync>)>,
    field: PhantomData<fn() -> K>,
}

impl<K: MorphField> MorphEager<K> {
    pub(super) const fn new() -> Self {
        Self {
            variants: Vec::new(),
            field: PhantomData,
        }
    }

    /// Also loads `relations` into each model of the variant that holds an `N`.
    #[track_caller]
    pub fn morph_with<N, R>(self, relations: R) -> Self
    where
        N: Model,
        R: IntoEager<N>,
        K::Enum: Variant<N>,
    {
        self.variant(RelatedQuery {
            query: __query::<N>().with(relations),
            has_clauses: false,
        })
    }

    /// Adds clauses to the query of the variant that holds an `N`.
    pub fn query<N>(self, clauses: impl FnOnce(Builder<N>) -> Builder<N>) -> Self
    where
        N: Model,
        K::Enum: Variant<N>,
    {
        self.variant(RelatedQuery {
            query: clauses(__query::<N>()),
            has_clauses: true,
        })
    }

    fn variant<N: Model>(mut self, query: RelatedQuery<N>) -> Self {
        self.add(TypeId::of::<N>(), Arc::new(query));
        self
    }

    /// Adds `query`, the `RelatedQuery` of `model`, merging it into an earlier query of the model.
    fn add(&mut self, model: TypeId, query: Arc<dyn Any + Send + Sync>) {
        match self.variants.iter_mut().find(|(id, _)| *id == model) {
            Some((_, earlier)) => *earlier = Self::variant_of(model).merge(&**earlier, &*query),
            None => self.variants.push((model, query)),
        }
    }

    fn variant_of(model: TypeId) -> &'static dyn __MorphVariant<K::Enum> {
        <K::Enum as Morph>::__VARIANTS
            .iter()
            .copied()
            .find(|variant| variant.model() == model)
            .expect("`Variant<N>` holds only for the enum's models")
    }

    fn query_of(&self, model: TypeId) -> Option<&(dyn Any + Send + Sync)> {
        self.variants
            .iter()
            .find(|(id, _)| *id == model)
            .map(|(_, query)| &**query)
    }

    /// Loads the relation into `parents`, with one query for each variant that a parent refers
    /// to.
    async fn load_into(
        &self,
        parents: &mut [&mut K::Parent],
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> Result<()> {
        let mut keys: HashMap<&'static str, Vec<<K::Enum as Morph>::Key>> = HashMap::new();
        let mut seen = HashSet::new();
        for (morph, key) in parents.iter().filter_map(|parent| target::<K>(parent)) {
            if seen.insert((morph, key.clone())) {
                keys.entry(morph.name()).or_default().push(key);
            }
        }

        let connection = parents
            .first()
            .map(|parent| parent.__connection().clone())
            .unwrap_or_default();
        let mut found = HashMap::new();
        for variant in <K::Enum as Morph>::__VARIANTS {
            let Some(keys) = keys.remove(variant.morph_name()) else {
                continue;
            };
            let query = self.query_of(variant.model());
            for model in variant
                .load(keys, query, &connection, use_write_connection, location)
                .await?
            {
                found.insert((variant.morph_name(), Morph::key(&model).clone()), model);
            }
        }

        for parent in parents {
            let model = target::<K>(parent).and_then(|(morph, key)| found.get(&(morph.name(), key)).cloned());
            MorphSlot::fill(K::field(parent), model, K::NAME).map_err(|error| error.at(location))?;
        }

        Ok(())
    }
}

impl<K: MorphField> IntoEager<K::Parent> for MorphEager<K> {
    fn __with(self, mut query: Builder<K::Parent>) -> Builder<K::Parent> {
        add(&mut query.eager, Arc::new(self));
        query
    }
}

impl<K: MorphField> Loader<K::Parent> for MorphEager<K> {
    fn load<'a>(
        &'a self,
        models: &'a mut [&mut K::Parent],
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.load_into(models, use_write_connection, location))
    }

    fn load_missing<'a>(
        &'a self,
        models: &'a mut [&mut K::Parent],
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut missing: Vec<&mut K::Parent> = models
                .iter_mut()
                .filter_map(|parent| (!K::field(parent).is_loaded()).then_some(&mut **parent))
                .collect();
            self.load_into(&mut missing, false, location).await?;

            // The variants' relations load into the models that were already loaded too...
            for (model, query) in &self.variants {
                let variant = Self::variant_of(*model);
                let related: Vec<&mut K::Enum> = models
                    .iter_mut()
                    .filter_map(|parent| K::field(parent).loaded_mut())
                    .collect();
                variant.load_missing(related, &**query, location).await?;
            }

            Ok(())
        })
    }

    fn merge(&self, later: &dyn Loader<K::Parent>) -> Option<Arc<dyn Loader<K::Parent>>> {
        let later = later.as_any().downcast_ref::<Self>()?;
        let mut merged = Self {
            variants: self.variants.clone(),
            field: PhantomData,
        };
        for (model, query) in &later.variants {
            merged.add(*model, Arc::clone(query));
        }
        Some(Arc::new(merged))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A model that a `#[morph_to]` relation's setter accepts, such as `&post` in
/// `create!(Comment { commentable: &post, .. })`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a model that `{E}` lists",
    label = "expected a reference to a model of the `#[morph]` enum",
    note = "pass a reference to one of the enum's models, such as `&post`"
)]
pub trait IntoMorph<E: Morph> {
    #[doc(hidden)]
    fn __morph(self) -> E;
}

impl<E: Morph + Variant<N>, N: Model> IntoMorph<E> for &N {
    fn __morph(self) -> E {
        E::from(self.clone())
    }
}

/// A value that a create builder's `#[morph_to]` setter accepts.
///
/// The value is a reference to a model that the `#[morph]` enum lists, a create builder for one,
/// or a factory for one, as in `create!(Comment { commentable: Post::factory(), .. })`. The create
/// creates a parent from a builder or a factory first.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a model that `{E}` lists",
    label = "expected a reference to a model of the `#[morph]` enum, a create builder of one, or a factory of one",
    note = "pass one of the enum's models, such as `&post`, a builder such as `Post::create()`, or `Post::factory()`"
)]
pub trait IntoMorphParent<E: Morph>: Send {
    #[doc(hidden)]
    fn __morph_parent(self) -> MorphParent<E>;
}

/// The model of a `#[morph_to]` relation that a create sets, which is either a model or the future
/// that creates one, with its morph name.
#[doc(hidden)]
pub enum MorphParent<E: Morph> {
    Model(E),
    Later(MorphType<E>, BoxFuture<'static, Result<E>>),
}

impl<E: Morph> fmt::Debug for MorphParent<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Model(_) => formatter.write_str("MorphParent::Model"),
            Self::Later(morph, _) => write!(formatter, "MorphParent::Later({morph})"),
        }
    }
}

impl<E: Morph> MorphParent<E> {
    /// Converts the parent of a `#[belongs_to]` relation into one of `E`'s models.
    pub fn __of<N: Model>(parent: super::Parent<N>) -> Self
    where
        E: Variant<N>,
    {
        match parent {
            super::Parent::Model(model) => Self::Model(E::from(model)),
            super::Parent::Later(model) => {
                Self::Later(MorphType::of::<N>(), Box::pin(async move { Ok(E::from(model.await?)) }))
            }
        }
    }
}

impl<E: Morph> IntoMorphParent<E> for MorphParent<E> {
    fn __morph_parent(self) -> MorphParent<E> {
        self
    }
}

impl<E: Morph + Variant<N>, N: Model> IntoMorphParent<E> for &N {
    fn __morph_parent(self) -> MorphParent<E> {
        MorphParent::Model(E::from(self.clone()))
    }
}

impl<E: Morph + Variant<N>, N: Model> IntoMorphParent<E> for super::Factory<N> {
    fn __morph_parent(self) -> MorphParent<E> {
        MorphParent::__of(self.__parent())
    }
}

/// The type and key columns of a `#[morph_to]` relation of `N`, with the function that puts a `P`
/// into the relation's field.
///
/// `#[morph_one]` and `#[morph_many]` on `P` read these columns from the relation's method, such
/// as `Comment::commentable`.
#[doc(hidden)]
pub struct MorphPair<N, P, E, T, F> {
    pub type_column: Column<N, T>,
    pub id_column: Column<N, F>,
    pub hold: fn(&mut N, P) -> Result<()>,
    pub morph: PhantomData<fn() -> E>,
}

/// The query that a `#[morph_one]` or `#[morph_many]` relation's attribute names, such as
/// `Comment::commentable`.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "this relation returns `{Self}`, not the query of a `#[morph_to]` relation",
    label = "expected a `#[morph_to]` relation method",
    note = "`#[morph_one]` and `#[morph_many]` name the related model's `#[morph_to]` relation, such as `Comment::commentable`"
)]
pub trait IsMorphQuery {
    type Field: MorphField;
}

impl<K: MorphField> IsMorphQuery for MorphQuery<K> {
    type Field = K;
}

/// A `#[morph_to]` relation method of `M`.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a `#[morph_to]` relation of `{M}`",
    label = "expected a `#[morph_to]` relation method of `{M}`",
    note = "`#[morph_one]` and `#[morph_many]` name the related model's `#[morph_to]` relation, such as `Comment::commentable`"
)]
pub trait MorphToRelation<M> {
    type Field: MorphField<Parent = M>;
}

impl<M: Model, Q: IsMorphQuery<Field: MorphField<Parent = M>>, F: Fn(&M) -> Q> MorphToRelation<M> for F {
    type Field = Q::Field;
}

type FieldOf<N, R> = <R as MorphToRelation<N>>::Field;

type PairOf<N, P, R> = MorphPair<
    N,
    P,
    <FieldOf<N, R> as MorphField>::Enum,
    <FieldOf<N, R> as MorphField>::Type,
    <FieldOf<N, R> as MorphField>::Id,
>;

/// Returns the columns of `relation`, a `#[morph_to]` relation method of `N` whose enum lists
/// `P`, as `#[morph_many(Comment::commentable)]` on `P` names it.
#[doc(hidden)]
pub const fn __morph_pair<N, P, R>(relation: R) -> PairOf<N, P, R>
where
    N: Model,
    P: Model,
    R: MorphToRelation<N>,
    <FieldOf<N, R> as MorphField>::Enum: Variant<P>,
{
    std::mem::forget(relation);
    MorphPair {
        type_column: <FieldOf<N, R> as MorphField>::TYPE,
        id_column: <FieldOf<N, R> as MorphField>::ID,
        hold: hold::<FieldOf<N, R>, P>,
        morph: PhantomData,
    }
}

/// Puts `parent` into the `#[morph_to]` field `K` of `child`.
fn hold<K: MorphField, P>(child: &mut K::Parent, parent: P) -> Result<()>
where
    K::Enum: Variant<P>,
{
    K::field(child).fill(Some(parent.into()), K::NAME)
}

/// Puts the morph name of `P` into the type column of a row of `N`, as the column's type.
pub(super) fn fill_morph<P, N, E, T>(entries: &mut super::Entries<N>, column: &'static str)
where
    P: Model,
    N: Model,
    E: 'static,
    T: ForeignKey<MorphType<E>> + IntoExpr + Clone + Send + Sync + 'static,
{
    entries.put(column, T::__from_key(MorphType::<E>::named(P::META.morph)));
}

/// Returns the type and key of `value`, which a create or an update sets for a `#[morph_to]`
/// relation.
pub(super) fn columns<K: MorphField>(value: &K::Enum) -> (K::Type, K::Id) {
    (
        K::Type::__from_key(Morph::morph(value)),
        K::Id::__from_key(Morph::key(value).clone()),
    )
}

/// Returns the key of `model`, for a `#[morph]` enum's `key`.
#[doc(hidden)]
pub fn __key<M: Model>(model: &M) -> &M::Key {
    M::META.key.get(model)
}

/// Fails to compile when two of a `#[morph]` enum's models share a morph name, because the type
/// column couldn't tell them apart.
///
/// # Panics
///
/// Panics, at compile time, when two of `names` are equal.
#[doc(hidden)]
pub const fn __distinct_morphs(names: &[&str]) {
    let mut first = 0;
    while first < names.len() {
        let mut second = first + 1;
        while second < names.len() {
            assert!(
                !same(names[first].as_bytes(), names[second].as_bytes()),
                "two models of a `#[morph]` enum share a morph name; give one another name with `#[model(morph = \"..\")]`"
            );
            second += 1;
        }
        first += 1;
    }
}

const fn same(first: &[u8], second: &[u8]) -> bool {
    if first.len() != second.len() {
        return false;
    }
    let mut index = 0;
    while index < first.len() {
        if first[index] != second[index] {
            return false;
        }
        index += 1;
    }
    true
}

impl<E, N> fmt::Debug for __Variant<E, N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Variant").field(&short_name::<N>()).finish()
    }
}

impl<K: MorphField> fmt::Debug for MorphQuery<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("MorphQuery").field(&K::NAME).finish()
    }
}

impl<K: MorphField, N: Model> fmt::Debug for MorphOf<K, N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("MorphOf")
            .field(&K::NAME)
            .field(&N::META.name)
            .finish()
    }
}

impl<K: MorphField> fmt::Debug for MorphEager<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("MorphEager").field(&K::NAME).finish()
    }
}

impl<N, P, E, T, F> Clone for MorphPair<N, P, E, T, F> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<N, P, E, T, F> Copy for MorphPair<N, P, E, T, F> {}

impl<N, P, E, T, F> fmt::Debug for MorphPair<N, P, E, T, F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MorphPair")
            .field("type_column", &self.type_column.name())
            .field("id_column", &self.id_column.name())
            .finish()
    }
}

/// The type and key of the model that a join table's row links, such as a `taggables` row's
/// `taggable_type` and `taggable_id`.
///
/// A [`#[join_row]`](crate::model::join_row) field of this type names the pair of columns that
/// `#[morph_to_many]` and `#[morphed_by_many]` relations read:
///
/// ```no_run
/// use laravel::model::{MorphKey, MorphToMany, MorphType, MorphedByMany, join_row, model, morph};
///
/// #[morph]
/// pub enum Taggable {
///     Post(Post),
///     Video(Video),
/// }
///
/// #[join_row(table = "taggables")]
/// pub struct Tagging {
///     pub taggable: MorphKey<Taggable>,
/// }
///
/// #[model]
/// pub struct Post {
///     pub id: i64,
///     #[morph_to_many(Tagging::taggable)]
///     pub tags: MorphToMany<Tag>,
/// }
///
/// #[model]
/// pub struct Video {
///     pub id: i64,
///     #[morph_to_many(Tagging::taggable)]
///     pub tags: MorphToMany<Tag, Tagging>,
/// }
///
/// #[model]
/// pub struct Tag {
///     pub id: i64,
///     #[morphed_by_many(Tagging::taggable)]
///     pub posts: MorphedByMany<Post>,
///     #[morphed_by_many(Tagging::taggable)]
///     pub videos: MorphedByMany<Video>,
/// }
/// ```
///
/// The field reads the columns named after it, such as `taggable_type` and `taggable_id`. The
/// relations write both columns themselves, so `joined!` and the values builder have no setter
/// for the field.
pub struct MorphKey<E: Morph> {
    morph: MorphType<E>,
    key: E::Key,
}

impl<E: Morph> MorphKey<E> {
    /// Returns the morph name of the model the row links, such as `post`.
    #[must_use]
    pub const fn morph(&self) -> MorphType<E> {
        self.morph
    }

    /// Returns the key of the model the row links.
    #[must_use]
    pub const fn key(&self) -> &E::Key {
        &self.key
    }

    /// Reads the pair from the columns that a query selected as `type_column` and `id_column`.
    #[doc(hidden)]
    pub fn __decode(row: &Row, type_column: &str, id_column: &str) -> Result<Self> {
        Ok(Self {
            morph: row.try_get(type_column)?,
            key: row.try_get(id_column)?,
        })
    }
}

impl<E: Morph> Clone for MorphKey<E> {
    fn clone(&self) -> Self {
        Self {
            morph: self.morph,
            key: self.key.clone(),
        }
    }
}

impl<E: Morph> PartialEq for MorphKey<E> {
    fn eq(&self, other: &Self) -> bool {
        self.morph == other.morph && self.key == other.key
    }
}

impl<E: Morph> fmt::Debug for MorphKey<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MorphKey")
            .field("type", &self.morph)
            .field("id", &self.key)
            .finish()
    }
}

/// The pair's serialized form, such as `{"type": "post", "id": 1}`.
#[derive(Serialize, Deserialize)]
#[serde(bound(
    serialize = "T: Serialize, K: Serialize",
    deserialize = "T: Deserialize<'de>, K: Deserialize<'de>"
))]
struct MorphKeyJson<T, K> {
    #[serde(rename = "type")]
    morph: T,
    id: K,
}

impl<E: Morph> Serialize for MorphKey<E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        MorphKeyJson {
            morph: self.morph,
            id: &self.key,
        }
        .serialize(serializer)
    }
}

impl<'de, E: Morph> Deserialize<'de> for MorphKey<E> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let MorphKeyJson { morph, id } = MorphKeyJson::<MorphType<E>, E::Key>::deserialize(deserializer)?;
        Ok(Self { morph, key: id })
    }
}

/// One [`MorphKey`] field of a join row, as the hidden marker type that `#[join_row]` generates
/// for it.
///
/// The marker type carries the join table and the pair's columns.
#[doc(hidden)]
pub trait JoinMorphField: 'static {
    type Row: JoinRow;
    type Enum;
    const TYPE: &'static str;
    const ID: &'static str;
}

/// A join row's [`MorphKey`] field used as a value, such as `Tagging::taggable`, which
/// `#[morph_to_many]` and `#[morphed_by_many]` name.
///
/// `#[join_row]` adds this value for each `MorphKey` field.
pub struct JoinMorphColumns<K>(PhantomData<fn() -> K>);

impl<K> JoinMorphColumns<K> {
    #[doc(hidden)]
    #[must_use]
    pub const fn __new() -> Self {
        Self(PhantomData)
    }
}

impl<K> Clone for JoinMorphColumns<K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K> Copy for JoinMorphColumns<K> {}

impl<K: JoinMorphField> fmt::Debug for JoinMorphColumns<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JoinMorphColumns")
            .field("table", &K::Row::TABLE)
            .field("type_column", &K::TYPE)
            .field("id_column", &K::ID)
            .finish()
    }
}

/// A join row's [`MorphKey`] field, which a `#[morph_to_many]` or `#[morphed_by_many]` attribute
/// names.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a `MorphKey` field of a join row",
    label = "expected a join row's `MorphKey` field, such as `Tagging::taggable`",
    note = "`#[morph_to_many]` and `#[morphed_by_many]` name a `MorphKey<..>` field of a `#[join_row]`"
)]
pub trait JoinMorphPath {
    type Row: JoinRow;
    type Enum;
    const TYPE: &'static str;
    const ID: &'static str;
}

impl<K: JoinMorphField> JoinMorphPath for JoinMorphColumns<K> {
    type Row = K::Row;
    type Enum = K::Enum;
    const TYPE: &'static str = K::TYPE;
    const ID: &'static str = K::ID;
}

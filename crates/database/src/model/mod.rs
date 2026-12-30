//! Models, which map the rows of a table to Rust structs.
//!
//! The `laravel::model` module in the `laravel-rust` package documents them.

mod aggregate;
mod column;
mod create;
pub(crate) mod embed;
mod factory;
mod faker;
mod join_row;
#[doc(hidden)]
pub mod lifecycle;
mod loaded;
mod many_to_many;
mod morph;
#[doc(hidden)]
pub mod query;
mod queued;
mod relation;
mod update;
#[doc(hidden)]
pub mod write;

use std::any::{Any, TypeId};
use std::fmt;
use std::hash::Hash;

use serde::Serialize;
use serde::de::DeserializeOwned;

pub(crate) use crate::db::{Creates, Entries, InlineColumn, Loader, Timestamps};
use crate::db::{Decode, FromRow, IntoExpr, Value};
use crate::time::Timestamp;

pub use self::aggregate::{Numeric, Ordered, RelationAggregate};
#[doc(hidden)]
pub use self::column::{__Date, __Json, __Text, __Time, __Vector, QueryTable};
pub use self::column::{Column, ComparableList, ComparableTo};
#[doc(hidden)]
pub use self::create::{__Related, __create_many, __require_columns, CreateBuilder, Parent};
pub use self::create::{CreateMany, IntoCreate, IntoParent, IntoRow, Replica};
#[doc(hidden)]
pub use self::embed::{
    __Embed, __Embedded, __concat_fields, __prefixed_bytes, __prefixed_len, __prefixed_names, ColumnsOf, Embed,
};
#[doc(hidden)]
pub use self::factory::Factories;
#[doc(hidden)]
pub use self::factory::{__for_morph, Children, MorphShared, ParentQuery, Scope, Shared};
pub use self::factory::{ChildrenQuery, Factory, ForMorph, ForParent, IntoChildren, IntoModels, Many};
pub use self::faker::{FakeInteger, Faker, Unique};
pub use self::join_row::{IntoJoinValue, JoinRow, JoinValues, Joined, JoinedQuery};
#[doc(hidden)]
pub use self::join_row::{JoinColumn, JoinItem};
pub use self::lifecycle::{Change, Changes, Created, Deleted, Draft, Hooks, Updated, without_events};
pub use self::loaded::{
    BelongsTo, BelongsToMany, HasMany, HasManyThrough, HasOne, HasOneThrough, MorphMany, MorphOne, MorphToMany,
    MorphedByMany,
};
#[doc(hidden)]
pub use self::loaded::{RelationKeys, SerdeRename, Slot};
#[doc(hidden)]
pub use self::many_to_many::JoinRows;
pub use self::many_to_many::{IntoKeys, ManyToMany, SyncChanges};
#[doc(hidden)]
pub use self::morph::{
    __MorphVariant, __Variant, __distinct_morphs, __find, __key, __morph_pair, IsMorphQuery, JoinMorphField,
    JoinMorphPath, MorphField, MorphPair, MorphParent, MorphSlot, MorphToRelation, Variant,
};
pub use self::morph::{
    IntoMorph, IntoMorphParent, JoinMorphColumns, Morph, MorphEager, MorphKey, MorphOf, MorphQuery, MorphRelation,
    MorphTo, MorphType,
};
#[doc(hidden)]
pub use self::query::{__Connection, __is, __query};
#[doc(hidden)]
pub use self::queued::{__Models, QueuedKey};
#[doc(hidden)]
pub use self::relation::__Counts;
#[doc(hidden)]
pub use self::relation::{
    __BelongsTo, __Has, __HasMany, __PicksOrOwns, __Reaches, __ReachesRows, __RelationMethod, __hop, __load,
    __method_id, AnyRelation, Definition, Hop, Inverse, JoinMorph, JoinTable, OfMany,
};
pub use self::relation::{
    Eager, ForeignKey, IntoAggregate, IntoCount, IntoEager, IntoHas, ModelList, Relation, RelationQuery,
};
#[doc(hidden)]
pub use self::update::save;
#[doc(hidden)]
pub use self::update::{__update_values, MassUpdateBuilder, UpdateBuilder, Updates};
#[doc(hidden)]
pub use self::write::{
    __delete, __destroy, __first_or_create, __fresh, __insert, __refresh, __update_or_create, __upsert, Assignments,
    Decrement, Increment, Null,
};
pub use self::write::{Columns, Fill, FillValue, FindOrCreate, FoundOrCreated, UpdateValue};
#[doc(hidden)]
pub use self::write::{FillRef, FillTarget};
pub use crate::__model_joined as joined;

#[doc(hidden)]
pub use serde as __serde;

/// A struct whose values are rows of a table.
///
/// The [`#[model]`](model) attribute implements this trait.
pub trait Model:
    Hooks + FromRow + FillTarget<Values = Assignments<Self>> + Clone + Send + Sync + Sized + 'static
{
    /// The type of the model's key.
    type Key: ModelKey;

    /// The model's table, key, and columns.
    const META: Meta<Self>;

    /// The builder that `create` returns, such as `PostCreate`, which has a setter for each column.
    type Create: From<CreateBuilder<Self>> + Into<CreateBuilder<Self>> + IntoFuture<Output = crate::Result<Self>> + Send;

    /// The builder that a model query's `update` returns, such as `PostMassUpdate`, which has a
    /// setter for each column.
    type MassUpdate: From<MassUpdateBuilder<Self>> + IntoFuture<Output = crate::Result<u64>> + Send;

    /// Returns the relation whose method has the type `method`, as a
    /// `&'static dyn AnyRelation<Self, N>`.
    #[doc(hidden)]
    fn __relation(_method: TypeId) -> Option<&'static dyn Any> {
        None
    }

    /// Returns the `#[belongs_to]` relation to the `parent` model through the foreign key
    /// `column`, as a `&'static dyn AnyRelation<Self, P>`.
    #[doc(hidden)]
    fn __inverse(_parent: TypeId, _column: &str) -> Option<&'static dyn Any> {
        None
    }

    /// Returns the connection the model was read from.
    #[doc(hidden)]
    fn __connection(&self) -> &__Connection;

    #[doc(hidden)]
    fn __connection_mut(&mut self) -> &mut __Connection;

    /// Calls the model's `refresh`, for code that only knows `M: Model`.
    #[doc(hidden)]
    fn __refresh(&mut self) -> impl Future<Output = crate::Result<()>> + Send;

    /// Calls the model's `without_relations`, for code that only knows `M: Model`.
    #[doc(hidden)]
    #[must_use]
    fn __without_relations(&self) -> Self;

    /// Sets each column in `values` to a clone of the model's value for [`Replica`], except the
    /// key, the timestamps, and the columns that `except` names.
    #[doc(hidden)]
    fn __replicate(&self, values: &mut Assignments<Self>, except: &[&str]);
}

/// What a query needs to know about a [`Model`].
pub struct Meta<M: Model> {
    /// The struct's name, which error messages use.
    pub name: &'static str,
    /// The name of the model's table.
    pub table: &'static str,
    /// The name that a polymorphic relation's type column stores for the model, such as `post`.
    ///
    /// The name defaults to the struct's name in snake case. `#[model(morph = "..")]` sets a
    /// different one.
    pub morph: &'static str,
    /// The connection the model's queries run on, or `None` for the default connection.
    pub connection: Option<&'static str>,
    /// The model's key column.
    pub key: Column<M, M::Key>,
    /// The column that route model binding finds the model by.
    pub route_key: &'static str,
    /// Every column of the model, in field order.
    pub columns: &'static [Field<M>],
    /// The column that holds when the row was created, if the model has one.
    pub created_at: Option<Stamp<M>>,
    /// The column that holds when the row last changed, if the model has one.
    pub updated_at: Option<Stamp<M>>,
    /// Restores the previous ciphertext of each [`Encrypted`](crate::crypt::Encrypted) column
    /// whose update set the same value it already encrypted.
    pub keep_ciphertexts: fn(&mut M, &M),
}

/// A column of a [`Meta`], with a function that reads the column's value from a model.
pub struct Field<M> {
    /// The column's name.
    pub name: &'static str,
    /// The name of the struct's field that holds the column.
    pub field: &'static str,
    /// Reads the model's value for the column.
    pub value: for<'a> fn(&'a M) -> Value<'a>,
    /// Whether a create must set the column.
    ///
    /// A create must set every column except `Option` columns, `#[default]` columns, the key, and
    /// the timestamps.
    pub required: bool,
    /// The `#[belongs_to]` relations that set the column. The error for a missing column names
    /// them.
    pub relations: &'static [&'static str],
}

/// A timestamp column of a [`Meta`], with a function that sets the column's value on a model.
pub struct Stamp<M> {
    /// The column's name.
    pub name: &'static str,
    /// Sets the model's field to a time.
    pub set: fn(&mut M, Timestamp),
}

impl Timestamps {
    /// Returns the timestamp columns of a model's table.
    pub(crate) fn of<M: Model>() -> Self {
        Self::new(
            M::META.created_at.map(|stamp| stamp.name),
            M::META.updated_at.map(|stamp| stamp.name),
        )
    }
}

impl<M: Model> fmt::Debug for Meta<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Meta")
            .field("name", &self.name)
            .field("table", &self.table)
            .field("connection", &self.connection)
            .field("key", &self.key)
            .field("route_key", &self.route_key)
            .field("columns", &self.columns)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl<M> fmt::Debug for Field<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Field").field(&self.name).finish()
    }
}

impl<M> fmt::Debug for Stamp<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Stamp").field(&self.name).finish()
    }
}

#[doc(hidden)]
pub fn __value<'a, T>(value: &'a T) -> Value<'a>
where
    &'a T: Into<Value<'a>>,
{
    value.into()
}

#[doc(hidden)]
pub fn __stamp<T: From<Timestamp>>(now: Timestamp) -> T {
    T::from(now)
}

/// A type that can be a model's key.
///
/// The database assigns integer keys. When a create doesn't set the key, it generates a version 7
/// [`Uuid`](uuid::Uuid) or a [`Ulid`](crate::str::Ulid). A create must always set a `String` key.
///
/// A `Newtype` over one of these types can also be a key, and gets
/// its value the same way as the type it wraps. The newtype must also implement `Eq`, `Hash`,
/// `Display`, and `Deserialize`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be a model key",
    label = "expected an integer, `Uuid`, `Ulid`, or `String` key",
    note = "a `Newtype` over one of these is a key when it also implements `Eq`, `Hash`, `Display`, and `Deserialize`; implement `laravel::model::ModelKey` for another key type"
)]
pub trait ModelKey:
    Clone + Eq + Hash + fmt::Debug + fmt::Display + Decode + IntoExpr + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// Whether every database's `max` and `min` accept the key.
    ///
    /// A relation that picks one of many rows by key, such as `#[has_one(latest_of_many)]`,
    /// groups by `max` or `min` when they do, and ranks every related row when they don't.
    /// PostgreSQL's `uuid` type has neither, so `Uuid` sets this to `false`.
    const AGGREGATES: bool = true;

    /// Returns where `create` gets a new row's key when the create doesn't set one.
    fn source() -> KeySource<Self>;
}

/// Where `create` gets a new row's key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource<K> {
    /// The database assigns the key, such as an auto-incrementing integer.
    Database,
    /// The application generates the key, such as a new UUID.
    Generated(K),
    /// The create must set the key.
    Input,
}

macro_rules! database_keys {
    ($($key:ty),*) => { $(
        impl ModelKey for $key {
            fn source() -> KeySource<Self> {
                KeySource::Database
            }
        }
    )* };
}

database_keys!(i16, i32, i64, u16, u32, u64);

/// A version 7 UUID, which sorts by creation time.
impl ModelKey for uuid::Uuid {
    const AGGREGATES: bool = false;

    fn source() -> KeySource<Self> {
        KeySource::Generated(crate::str::uuid7())
    }
}

impl ModelKey for crate::str::Ulid {
    fn source() -> KeySource<Self> {
        KeySource::Generated(crate::str::ulid())
    }
}

impl ModelKey for String {
    fn source() -> KeySource<Self> {
        KeySource::Input
    }
}

/// The error when no row matches a lookup that requires one, such as `User::find_or_fail` or a
/// query's `first_or_fail`.
///
/// The error responds with a `404`. A JSON response's message names the model, and also the key
/// when the lookup was by key. An HTML error page says "Not Found".
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, crate::errors::Status)]
#[status(404)]
pub struct ModelNotFound {
    /// The model's name, such as `User`.
    pub model: &'static str,
    /// The key that matched no row, or `None` when the lookup was a query's `first_or_fail`.
    pub key: Option<String>,
}

impl ModelNotFound {
    pub(crate) fn new<M: Model>(key: &M::Key) -> Self {
        Self {
            model: M::META.name,
            key: Some(key.to_string()),
        }
    }

    pub(crate) fn first<M: Model>() -> Self {
        Self {
            model: M::META.name,
            key: None,
        }
    }
}

impl fmt::Display for ModelNotFound {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            Some(key) => write!(
                formatter,
                "No query results for model `{}` with the key `{key}`.",
                self.model
            ),
            None => write!(formatter, "No query results for model `{}`.", self.model),
        }
    }
}

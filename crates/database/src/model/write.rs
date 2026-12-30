//! Writing models.
//!
//! This module holds the values that creates and updates set, `delete`, and the methods that find
//! a row or create it.

use std::borrow::{Borrow, Cow};
use std::marker::PhantomData;
use std::panic::Location;

use futures_util::future::BoxFuture;

use super::Entries;
use super::create::{CreateBuilder, IntoCreate, IntoRow, PASS_PARENTS};
use super::lifecycle::{Deleted, Draft, fire};
use super::query::{__query, key_is, query_of, table_of};
use super::update::Updates;
use super::{Column, ColumnsOf, Model};
use crate::Result;
use crate::auth::RememberToken;
use crate::db::{Builder, Condition, IntoExpr, Json, Values};
use crate::hash::{Password, PasswordHash};
use crate::numeric::Decimal;
use crate::time::{Timestamp, ZonedDateTime};
use crate::validation::Sometimes;

/// A type that a [`Fill`] struct fills.
///
/// The type is either a model, whose creates and updates hold [`Assignments`], or a
/// [`JoinRow`](super::JoinRow), whose writes hold [`JoinValues`](super::JoinValues). `#[model]`
/// and `#[join_row]` implement it.
#[doc(hidden)]
pub trait FillTarget {
    /// The values that a fill sets.
    type Values;
}

/// A struct whose fields hold column values for model `M`, which the `fill` method of a create or
/// an update sets.
///
/// `M` may also be a [`JoinRow`](super::JoinRow), whose values `joined!(Membership { ..input })`
/// fills. Derive the trait with [`#[derive(Fill)]`](macro@super::Fill).
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't fill a `{M}`",
    label = "expected a struct that derives `Fill`",
    note = "derive `Fill` with `#[fills({M})]`"
)]
pub trait Fill<M: FillTarget>: Send {
    /// Sets each field's value on its column.
    #[doc(hidden)]
    fn __fill(self, values: &mut M::Values);
}

/// A struct that fills column values for model `M` from a reference, with clones of its fields, so
/// the struct stays usable.
///
/// `#[derive(Fill)]` implements this trait when every filled field is `Clone`. A reference to such
/// a struct implements [`Fill`].
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "a reference to `{Self}` can't fill a `{M}`",
    label = "expected a struct that derives `Fill` and whose filled fields are `Clone`",
    note = "filling from a reference clones each filled field, so each field's type must implement `Clone`"
)]
pub trait FillRef<M: FillTarget> {
    /// Sets a clone of each field's value on its column.
    fn __fill_ref(&self, values: &mut M::Values);
}

impl<M: FillTarget, T: FillRef<M> + Sync> Fill<M> for &T {
    fn __fill(self, values: &mut M::Values) {
        self.__fill_ref(values);
    }
}

/// A value for a column of type `T`, which a create's setters and [`Fill`] fields accept.
///
/// Every column accepts a `T` or a reference to one. Some column types accept other values too:
///
/// - A `String` column accepts a `&str` or a `Cow<str>`, and a `Vec<u8>` column accepts a `&[u8]`.
/// - A `Timestamp` column accepts a `ZonedDateTime`, such as `laravel::now()`, or a
///   `&ZonedDateTime`.
/// - A [`PasswordHash`] column accepts a `String`, `&str`, `&String`, [`Password`], or `&Password`,
///   and stores its hash.
/// - A [`RememberToken`] column accepts a `String`, `&str`, or `&String`.
/// - An [`Encrypted`](crate::crypt::Encrypted) column accepts the plain value or a reference to
///   one, and stores its ciphertext. An `Encrypted<String>` column also accepts a `&str`.
/// - A [`Json<T>`](crate::db::Json) column accepts the `T` it wraps or a reference to one, so a
///   fill struct's `Vec<String>` fills a `Json<Vec<String>>` column. An `Option<Json<T>>` column
///   also accepts an `Option<T>` or `Option<&T>`.
///
/// An `Option<T>` column accepts each of these. It also accepts an `Option` of a reference to a
/// `T`, a `&str`, a `&[u8]`, or a `ZonedDateTime`, such as `profile.nickname.as_deref()` or
/// `verified.then(laravel::now)`. Because of these choices, a bare `None` needs its type, as in
/// `None::<Timestamp>`. In `create!` and `update!`, the macro gives `None` the column's type.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` can't fill a `{T}` column",
    label = "expected a value of the column's type",
    note = "a column takes its own type or a reference to it, `&str` or `Cow<str>` for `String`, `&[u8]` for `Vec<u8>`, `ZonedDateTime` or `&ZonedDateTime` for `Timestamp`, a `String` or `Password` for `PasswordHash`, a `String` for `RememberToken`, the plain value for `Encrypted<T>`, or the value a `Json<T>` wraps; an `Option` column also takes these, or an `Option` of a reference, `&str`, `&[u8]`, or `ZonedDateTime`"
)]
pub trait FillValue<T>: Send {
    /// Resolves the column's value.
    ///
    /// # Errors
    ///
    /// Returns an error when the value can't be prepared, such as when hashing a password fails.
    fn fill(self) -> impl Future<Output = Result<T>> + Send + 'static;
}

impl<T: Send + 'static> FillValue<T> for T {
    async fn fill(self) -> Result<T> {
        Ok(self)
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<T> for &T {
    fn fill(self) -> impl Future<Output = Result<T>> + Send + 'static {
        FillValue::<T>::fill(self.clone())
    }
}

impl<T: Send + 'static> FillValue<Option<T>> for T {
    async fn fill(self) -> Result<Option<T>> {
        Ok(Some(self))
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<Option<T>> for &T {
    fn fill(self) -> impl Future<Output = Result<Option<T>>> + Send + 'static {
        FillValue::<Option<T>>::fill(self.clone())
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<Option<T>> for Option<&T> {
    fn fill(self) -> impl Future<Output = Result<Option<T>>> + Send + 'static {
        FillValue::<Option<T>>::fill(self.cloned())
    }
}

/// A JSON column accepts the value it wraps or a reference to one, so a form's `Vec<String>` or
/// `BTreeMap` fills a `Json<Vec<String>>` or `Json<BTreeMap<..>>` column through a fill struct.
impl<T: Send + 'static> FillValue<Json<T>> for T {
    async fn fill(self) -> Result<Json<T>> {
        Ok(Json(self))
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<Json<T>> for &T {
    fn fill(self) -> impl Future<Output = Result<Json<T>>> + Send + 'static {
        FillValue::<Json<T>>::fill(self.clone())
    }
}

/// An `Option` JSON column accepts the value it wraps, a reference to one, and an `Option` of
/// either.
impl<T: Send + 'static> FillValue<Option<Json<T>>> for T {
    async fn fill(self) -> Result<Option<Json<T>>> {
        Ok(Some(Json(self)))
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<Option<Json<T>>> for &T {
    fn fill(self) -> impl Future<Output = Result<Option<Json<T>>>> + Send + 'static {
        FillValue::<Option<Json<T>>>::fill(self.clone())
    }
}

impl<T: Send + 'static> FillValue<Option<Json<T>>> for Option<T> {
    async fn fill(self) -> Result<Option<Json<T>>> {
        Ok(self.map(Json))
    }
}

impl<T: Clone + Send + Sync + 'static> FillValue<Option<Json<T>>> for Option<&T> {
    fn fill(self) -> impl Future<Output = Result<Option<Json<T>>>> + Send + 'static {
        FillValue::<Option<Json<T>>>::fill(self.cloned())
    }
}

/// A literal `None` in `create!` or `update!`, which clears an `Option` column.
///
/// A bare `None` can't infer its type, because an `Option` column also accepts an `Option` of a
/// reference or a `&str`.
#[doc(hidden)]
#[derive(Debug)]
pub struct Null<T>(pub PhantomData<fn() -> T>);

impl<T: Send + 'static> FillValue<Option<T>> for Null<T> {
    async fn fill(self) -> Result<Option<T>> {
        Ok(None)
    }
}

/// Lets a borrowed form, such as `&str`, fill a column of its owned type or an `Option` of that
/// type, and lets an `Option` of the borrowed form fill the `Option` column.
macro_rules! borrowed_values {
    ($($borrowed:ty => $owned:ty),*) => { $(
        impl FillValue<$owned> for &$borrowed {
            fn fill(self) -> impl Future<Output = Result<$owned>> + Send + 'static {
                FillValue::<$owned>::fill(self.to_owned())
            }
        }

        impl FillValue<Option<$owned>> for &$borrowed {
            fn fill(self) -> impl Future<Output = Result<Option<$owned>>> + Send + 'static {
                FillValue::<Option<$owned>>::fill(self.to_owned())
            }
        }

        impl FillValue<Option<$owned>> for Option<&$borrowed> {
            fn fill(self) -> impl Future<Output = Result<Option<$owned>>> + Send + 'static {
                FillValue::<Option<$owned>>::fill(self.map(ToOwned::to_owned))
            }
        }
    )* };
}

borrowed_values!(str => String, [u8] => Vec<u8>);

impl FillValue<String> for Cow<'_, str> {
    fn fill(self) -> impl Future<Output = Result<String>> + Send + 'static {
        FillValue::<String>::fill(self.into_owned())
    }
}

impl FillValue<Option<String>> for Cow<'_, str> {
    fn fill(self) -> impl Future<Output = Result<Option<String>>> + Send + 'static {
        FillValue::<Option<String>>::fill(self.into_owned())
    }
}

/// Lets a password, as text or a form's [`Password`], fill a [`PasswordHash`] column or an
/// `Option` of one with the password's hash.
macro_rules! password_values {
    ($($password:ty),*) => { $(
        impl FillValue<PasswordHash> for $password {
            fn fill(self) -> impl Future<Output = Result<PasswordHash>> + Send + 'static {
                super::factory::hash(AsRef::<str>::as_ref(&self).to_owned())
            }
        }

        impl FillValue<Option<PasswordHash>> for $password {
            fn fill(self) -> impl Future<Output = Result<Option<PasswordHash>>> + Send + 'static {
                let hash = FillValue::<PasswordHash>::fill(self);

                async move { hash.await.map(Some) }
            }
        }
    )* };
}

password_values!(String, &str, &String, Password, &Password);

/// Lets a `String`, `&str`, or `&String` fill a [`RememberToken`] column or an `Option` of one.
macro_rules! token_values {
    ($($text:ty),*) => { $(
        impl FillValue<RememberToken> for $text {
            fn fill(self) -> impl Future<Output = Result<RememberToken>> + Send + 'static {
                FillValue::<RememberToken>::fill(RememberToken::from(String::from(self)))
            }
        }

        impl FillValue<Option<RememberToken>> for $text {
            fn fill(self) -> impl Future<Output = Result<Option<RememberToken>>> + Send + 'static {
                FillValue::<Option<RememberToken>>::fill(RememberToken::from(String::from(self)))
            }
        }
    )* };
}

token_values!(String, &str, &String);

/// Lets a `ZonedDateTime`, such as `laravel::now()`, fill a `Timestamp` column or an `Option` of
/// one with its instant.
macro_rules! zoned_values {
    ($($zoned:ty),*) => { $(
        impl FillValue<Timestamp> for $zoned {
            fn fill(self) -> impl Future<Output = Result<Timestamp>> + Send + 'static {
                FillValue::<Timestamp>::fill(self.timestamp())
            }
        }

        impl FillValue<Option<Timestamp>> for $zoned {
            fn fill(self) -> impl Future<Output = Result<Option<Timestamp>>> + Send + 'static {
                FillValue::<Option<Timestamp>>::fill(self.timestamp())
            }
        }
    )* };
}

zoned_values!(ZonedDateTime, &ZonedDateTime);

impl FillValue<Option<Timestamp>> for Option<ZonedDateTime> {
    fn fill(self) -> impl Future<Output = Result<Option<Timestamp>>> + Send + 'static {
        FillValue::<Option<Timestamp>>::fill(self.map(|zoned| zoned.timestamp()))
    }
}

/// A value for a column of type `T`, which an update's setters accept.
///
/// An update accepts every value that [`FillValue`] accepts. In `update!`, it also accepts `+=`
/// and `-=` on a number, or on a `Newtype` that implements `Add`
/// and `Sub`.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` can't update a `{T}` column",
    label = "expected a value of the column's type",
    note = "a column takes its own type or a reference to it, `&str` or `Cow<str>` for `String`, `&[u8]` for `Vec<u8>`, `ZonedDateTime` or `&ZonedDateTime` for `Timestamp`, a `String` or `Password` for `PasswordHash`, a `String` for `RememberToken`, the plain value for `Encrypted<T>`, or the value a `Json<T>` wraps; an `Option` column also takes these, or an `Option` of a reference, `&str`, `&[u8]`, or `ZonedDateTime`; `+=` and `-=` take a number, or a `Newtype` that implements `Add` and `Sub`"
)]
pub trait UpdateValue<T>: Send {
    #[doc(hidden)]
    fn __update<M: Model, U: Updates<M>>(self, column: Column<M, T>, update: U) -> U
    where
        T: IntoExpr + Clone + Send + Sync + 'static;
}

impl<T, V: FillValue<T>> UpdateValue<T> for V {
    fn __update<M: Model, U: Updates<M>>(self, column: Column<M, T>, update: U) -> U
    where
        T: IntoExpr + Clone + Send + Sync + 'static,
    {
        update.__set(column, self)
    }
}

/// The `+=` operator in `update!`, which adds the amount to the column in the database.
#[doc(hidden)]
#[derive(Debug)]
pub struct Increment<T>(pub T);

/// The `-=` operator in `update!`, which subtracts the amount from the column in the database.
#[doc(hidden)]
#[derive(Debug)]
pub struct Decrement<T>(pub T);

macro_rules! arithmetic_values {
    ($($column:ty),*) => { $(
        impl UpdateValue<$column> for Increment<$column> {
            fn __update<M: Model, U: Updates<M>>(self, column: Column<M, $column>, update: U) -> U {
                update.__increment(column, self.0)
            }
        }

        impl UpdateValue<$column> for Decrement<$column> {
            fn __update<M: Model, U: Updates<M>>(self, column: Column<M, $column>, update: U) -> U {
                update.__decrement(column, self.0)
            }
        }
    )* };
}

arithmetic_values!(i16, i32, i64, u16, u32, u64, f32, f64, Decimal);

/// A column's value before it resolves.
struct Value<M> {
    column: &'static str,
    /// Whether resolving the value creates a row, such as a `#[belongs_to]` parent.
    creates_row: bool,
    value: BoxFuture<'static, Result<Box<dyn Assign<M>>>>,
}

/// The column values that a create or an update sets, in the order the code set them.
///
/// A later value for a column replaces an earlier one.
#[doc(hidden)]
pub struct Assignments<M> {
    /// Each column's value, which resolves when the write runs.
    ///
    /// When a later value replaces an earlier one, the earlier value is dropped without resolving,
    /// so it creates no parent and hashes no password.
    pending: Vec<Value<M>>,
    /// The columns of the [`Sometimes`] fields that the request left out. A create names them in
    /// its error when it lacks a required column.
    pub(super) left_out: Vec<&'static str>,
}

/// A column's value, ready to insert into a draft or set on a model.
pub(super) trait Assign<M>: Send {
    fn column(&self) -> &'static str;

    fn columns(&self, columns: &mut Vec<&'static str>);

    fn duplicate(&self) -> Box<dyn Assign<M>>;

    fn put(self: Box<Self>, draft: &mut Draft<M>);

    fn apply(self: Box<Self>, model: &mut M);
}

struct Assigned<M, C: ColumnsOf<M>> {
    columns: C,
    value: C::Value,
}

impl<M: 'static, C: ColumnsOf<M>> Assign<M> for Assigned<M, C> {
    fn column(&self) -> &'static str {
        self.columns.__name()
    }

    fn columns(&self, columns: &mut Vec<&'static str>) {
        self.columns.__names(columns);
    }

    fn duplicate(&self) -> Box<dyn Assign<M>> {
        Box::new(Self {
            columns: self.columns,
            value: self.value.clone(),
        })
    }

    fn put(self: Box<Self>, draft: &mut Draft<M>) {
        self.columns.__put(self.value, draft);
    }

    fn apply(self: Box<Self>, model: &mut M) {
        self.columns.__apply(self.value, model);
    }
}

impl<M: Model> Assignments<M> {
    /// Sets `column` to `value`, which is either one column or each column of a
    /// [`db::Columns`](crate::db::Columns) field.
    pub fn __set<C: ColumnsOf<M>, V: FillValue<C::Value>>(&mut self, column: C, value: V) {
        self.push(column, value.fill(), false);
    }

    /// Sets `column` to the value of a [`Sometimes`] field when the request sent the field, and
    /// leaves the column unchanged when the request left the field out.
    pub fn __sometimes<C: ColumnsOf<M>, V: FillValue<C::Value>>(&mut self, column: C, value: Sometimes<V>) {
        match value {
            Sometimes::Missing => column.__names(&mut self.left_out),
            Sometimes::Present(value) => self.__set(column, value),
        }
    }

    /// Sets `column` to the value that `value` resolves to.
    ///
    /// The `creates_row` flag says whether resolving the value creates a row, such as a
    /// `#[belongs_to]` parent.
    pub(super) fn push<C: ColumnsOf<M>>(
        &mut self,
        column: C,
        value: impl Future<Output = Result<C::Value>> + Send + 'static,
        creates_row: bool,
    ) {
        let name = column.__name();
        self.forget(&|replaced| replaced == name);
        self.pending.push(Value {
            column: name,
            creates_row,
            value: Box::pin(async move {
                let value = value.await?;
                Ok(Box::new(Assigned { columns: column, value }) as Box<dyn Assign<M>>)
            }),
        });
    }

    /// Drops the values of the columns that `replaced` names without resolving them.
    pub(super) fn forget(&mut self, replaced: &dyn Fn(&str) -> bool) {
        self.pending.retain(|value| !replaced(value.column));
    }

    /// Returns whether resolving any value creates a row, ignoring the columns that `replaced`
    /// names.
    pub(super) fn creates_rows(&self, replaced: impl Fn(&str) -> bool) -> bool {
        self.pending
            .iter()
            .any(|value| value.creates_row && !replaced(value.column))
    }

    /// Resolves each value in order.
    pub(super) async fn resolve(self) -> Result<Vec<Box<dyn Assign<M>>>> {
        let mut resolved = Vec::with_capacity(self.pending.len());
        for value in self.pending {
            resolved.push(value.value.await?);
        }

        Ok(resolved)
    }

    /// Wraps values that `resolve` already resolved.
    pub(super) fn resolved(values: Vec<Box<dyn Assign<M>>>) -> Self {
        Self {
            pending: values
                .into_iter()
                .map(|value| Value {
                    column: value.column(),
                    creates_row: false,
                    value: Box::pin(async { Ok(value) }),
                })
                .collect(),
            left_out: Vec::new(),
        }
    }
}

impl<M> Default for Assignments<M> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            left_out: Vec::new(),
        }
    }
}

impl<M> std::fmt::Debug for Assignments<M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Assignments")
            .field("values", &self.pending.len())
            .finish()
    }
}

/// Columns of model `M`, which a model's `upsert` accepts for `unique_by` and `updates`.
///
/// The columns are either an array of columns of one type, or a tuple of up to six columns, such
/// as `(User::email, User::votes)`.
pub trait Columns<M> {
    /// Returns the columns' names.
    fn names(self) -> Vec<&'static str>;
}

impl<M, T, const N: usize> Columns<M> for [Column<M, T>; N] {
    fn names(self) -> Vec<&'static str> {
        self.iter().map(Column::name).collect()
    }
}

macro_rules! column_tuples {
    ($(($($item:ident $index:tt),+)),+) => { $(
        impl<M, $($item),+> Columns<M> for ($(Column<M, $item>,)+) {
            fn names(self) -> Vec<&'static str> {
                vec![$(self.$index.name()),+]
            }
        }
    )+ };
}

column_tuples!(
    (A 0),
    (A 0, B 1),
    (A 0, B 1, C 2),
    (A 0, B 1, C 2, D 3),
    (A 0, B 1, C 2, D 3, E 4),
    (A 0, B 1, C 2, D 3, E 4, F 5)
);

#[doc(hidden)]
#[track_caller]
pub fn __delete<M: Model>(model: M) -> impl Future<Output = Result<()>> + Send {
    let location = Location::caller();
    async move {
        delete(model, location).await?;
        Ok(())
    }
}

/// Deletes the model's row after the `deleting` hook, dispatches `Deleted`, and returns the number
/// of deleted rows.
async fn delete<M: Model>(model: M, location: &'static Location<'static>) -> Result<u64> {
    model.deleting().await?;
    let deleted = query_of(&model)
        .called_at(location)
        .filter(key_is::<M>(key_of(&model)))
        .delete()
        .await?;
    fire(Deleted { model }).await?;

    Ok(deleted)
}

#[doc(hidden)]
#[track_caller]
pub fn __destroy<M: Model>(
    keys: impl IntoIterator<Item: Borrow<M::Key> + IntoExpr>,
) -> impl Future<Output = Result<u64>> + Send {
    let location = Location::caller();
    let models = __query::<M>().find_many(keys);
    async move {
        let mut deleted = 0;
        for model in models.await? {
            deleted += delete(model, location).await?;
        }

        Ok(deleted)
    }
}

/// Reads `model`'s row from the writer, as `__refresh` also does, so a lagging replica can't
/// return an old row.
#[doc(hidden)]
#[track_caller]
pub fn __fresh<M: Model>(model: &M) -> impl Future<Output = Result<Option<M>>> + Send + use<M> {
    query_of(model).use_write_connection().find(key_of(model))
}

#[doc(hidden)]
#[track_caller]
pub fn __refresh<M: Model>(
    model: &M,
    relations: &dyn Fn(Builder<M>) -> Builder<M>,
) -> impl Future<Output = Result<M>> + Send + use<M> {
    let query = relations(query_of(model).called_at(Location::caller()).use_write_connection());
    let connection = query.on.connection();
    let fresh = query.find_or_fail(key_of(model));
    async move {
        let transaction = connection?.observe_transaction();
        let mut fresh = fresh.await?;
        fresh.__connection_mut().set_synced_in(transaction);
        Ok(fresh)
    }
}

#[doc(hidden)]
#[track_caller]
pub fn __first_or_create<M: Model>(condition: impl Into<Condition>, values: impl IntoCreate<M>) -> FindOrCreate<M> {
    let (create, query) = find_or_create(condition.into(), values, Location::caller());
    let existing = query.first();
    FindOrCreate(Box::pin(async move {
        match existing.await? {
            Some(model) => Ok(FoundOrCreated::Found(model)),
            None => insert_or_first(create, query).await,
        }
    }))
}

#[doc(hidden)]
#[track_caller]
pub fn __update_or_create<M: Model>(condition: impl Into<Condition>, values: impl IntoCreate<M>) -> FindOrCreate<M> {
    let (create, query) = find_or_create(condition.into(), values, Location::caller());
    let existing = query.first();
    FindOrCreate(Box::pin(async move {
        if let Some(mut model) = existing.await? {
            create.into_update(&mut model, "update_or_create")?.await?;
            return Ok(FoundOrCreated::Found(model));
        }
        let (create, update) = create.with_update().await?;
        let Some(update) = update else {
            return create.await.map(FoundOrCreated::Created);
        };
        match insert_or_first(create, query).await? {
            FoundOrCreated::Found(mut model) => {
                update.into_update(&mut model, "update_or_create")?.await?;
                Ok(FoundOrCreated::Found(model))
            }
            created => Ok(created),
        }
    }))
}

/// Returns the create that a find-or-create runs when `condition` matches no row, starting from
/// the condition's equalities, and the query that looks the row up on the writer connection.
fn find_or_create<M: Model>(
    condition: Condition,
    values: impl IntoCreate<M>,
    location: &'static Location<'static>,
) -> (CreateBuilder<M>, Builder<M>) {
    let create = values
        .__into_create(location)
        .with_attributes(attributes(Some(&condition)));
    let query = __query::<M>()
        .called_at(location)
        .use_write_connection()
        .filter(condition);

    (create, query)
}

/// A pending `first_or_create` or `update_or_create` call on a model.
///
/// Await it to get the model, or call [`found_or_created`](Self::found_or_created) to also learn
/// whether the call inserted the row.
///
/// Both methods require a lookup condition, so passing an optional condition doesn't compile:
///
/// ```compile_fail,E0277
/// # use laravel::model::{create, model};
/// # #[model] pub struct User { pub id: i64, pub name: String }
/// # async fn example(id: Option<i64>, name: String) -> laravel::Result<()> {
/// let _ = User::update_or_create(id.map(|id| User::id.eq(id)), create!(User { name })).await?;
/// # Ok(()) }
/// ```
///
/// ```compile_fail,E0277
/// # use laravel::model::{create, model};
/// # #[model] pub struct User { pub id: i64, pub name: String }
/// # async fn example(id: Option<i64>, name: String) -> laravel::Result<()> {
/// let _ = User::first_or_create(id.map(|id| User::id.eq(id)), create!(User { name })).await?;
/// # Ok(()) }
/// ```
#[must_use = "a find-or-create does nothing until it's awaited"]
pub struct FindOrCreate<M>(BoxFuture<'static, Result<FoundOrCreated<M>>>);

impl<M> FindOrCreate<M> {
    /// Returns the model with whether the call inserted its row.
    ///
    /// The result is [`FoundOrCreated::Created`] when the call inserted the row, or
    /// [`FoundOrCreated::Found`] when the row already existed. `update_or_create` updates a row
    /// that it found.
    ///
    /// ```no_run
    /// # use laravel::model::{create, model};
    /// # #[model] pub struct User { pub id: i64, pub github_id: i64, pub name: String }
    /// # async fn example(github_id: i64, name: String) -> laravel::Result<()> {
    /// use laravel::model::FoundOrCreated;
    ///
    /// let user = User::update_or_create(User::github_id.eq(github_id), create!(User { name, .. }))
    ///     .found_or_created()
    ///     .await?;
    ///
    /// if let FoundOrCreated::Created(user) = &user {
    ///     println!("Welcome, {}!", user.name);
    /// }
    ///
    /// let user = user.into_model();
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as awaiting the find-or-create.
    pub fn found_or_created(self) -> BoxFuture<'static, Result<FoundOrCreated<M>>> {
        self.0
    }
}

impl<M: Send + 'static> IntoFuture for FindOrCreate<M> {
    type Output = Result<M>;
    type IntoFuture = BoxFuture<'static, Result<M>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move { self.0.await.map(FoundOrCreated::into_model) })
    }
}

impl<M> std::fmt::Debug for FindOrCreate<M> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("FindOrCreate").finish_non_exhaustive()
    }
}

/// The model that a [`FindOrCreate`] returns, with whether its row already existed or the call
/// inserted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FoundOrCreated<M> {
    /// The row already existed. If the call was `update_or_create`, it updated the row.
    Found(M),
    /// The call inserted the row.
    Created(M),
}

impl<M> FoundOrCreated<M> {
    /// Returns whether the call inserted the row.
    #[must_use]
    pub const fn was_created(&self) -> bool {
        matches!(self, Self::Created(_))
    }

    /// Returns a reference to the model.
    #[must_use]
    pub const fn model(&self) -> &M {
        match self {
            Self::Found(model) | Self::Created(model) => model,
        }
    }

    /// Returns the model, discarding whether the call inserted it.
    #[must_use]
    pub fn into_model(self) -> M {
        match self {
            Self::Found(model) | Self::Created(model) => model,
        }
    }
}

/// Inserts the row of `create`. When the insert violates a unique index, it returns the first row
/// that `query` finds on the writer connection instead.
async fn insert_or_first<M: Model>(create: CreateBuilder<M>, query: Builder<M>) -> Result<FoundOrCreated<M>> {
    let connection = create.connection()?;
    // A failed statement aborts a PostgreSQL transaction, so inside one the insert gets a savepoint...
    let created = if connection.in_transaction() {
        connection.transaction(async move |_| create.await).await
    } else {
        create.await
    };
    match created {
        Ok(model) => Ok(FoundOrCreated::Created(model)),
        Err(error) if crate::db::is_unique_violation(&error) => {
            // A MySQL transaction reads from its snapshot, which predates the row that won the...
            // race, so a locking read sees the latest committed row...
            let existing = query.shared_lock().first().await?;
            existing.map(FoundOrCreated::Found).ok_or(error)
        }
        Err(error) => Err(error),
    }
}

/// Returns the `column = value` pairs for the model's own columns that `condition` joins with AND
/// at its top level.
///
/// A find-or-create's create starts from these values, and a create through a relation with a
/// `filter` sets them.
pub(super) fn attributes<M: Model>(condition: Option<&Condition>) -> Entries<M> {
    let mut attributes = Entries::default();
    for equality in condition.map(Condition::equalities).unwrap_or_default() {
        let own_table = equality.qualifiers.is_empty() || equality.qualifiers.join(".") == M::META.table;
        if let Some(field) = M::META.columns.iter().find(|field| field.name == equality.column)
            && own_table
        {
            attributes.put_expr(field.name, equality.value, equality.typed);
        }
    }

    attributes
}

#[doc(hidden)]
#[track_caller]
pub fn __insert<M: Model, V: IntoRow<M>>(
    rows: impl IntoIterator<Item = V>,
) -> impl Future<Output = Result<u64>> + Send {
    let location = Location::caller();
    let rows = rows_of(rows, location);
    async move {
        let rows = values_of(rows, "insert").await?;
        in_runs(table_of::<M>().called_at(location), rows, |table, rows| {
            table.insert(rows)
        })
        .await
    }
}

#[doc(hidden)]
#[track_caller]
pub fn __upsert<M: Model, V: IntoRow<M>>(
    rows: impl IntoIterator<Item = V>,
    unique_by: impl Columns<M>,
    updates: impl Columns<M>,
) -> impl Future<Output = Result<u64>> + Send {
    let location = Location::caller();
    let rows = rows_of(rows, location);
    let unique_by = unique_by.names();
    let updates = updates.names();
    async move {
        let rows = values_of(rows, "upsert").await?;
        in_runs(table_of::<M>().called_at(location), rows, |table, rows| {
            table.upsert(rows, unique_by.clone(), updates.clone())
        })
        .await
    }
}

/// Writes each run of consecutive rows that set the same columns with one statement, so a column
/// that a row leaves out gets its database default, which SQLite's multi-row `VALUES` can't ask
/// for with `DEFAULT`. Several runs share a transaction, so the rows still insert all or none.
async fn in_runs<W, F>(table: Builder, rows: Vec<Values>, write: W) -> Result<u64>
where
    W: Fn(&Builder, Vec<Values>) -> F + Send,
    F: Future<Output = Result<u64>> + Send,
{
    let mut runs = runs(rows);
    if runs.len() <= 1 {
        return write(&table, runs.pop().unwrap_or_default()).await;
    }
    let connection = table.on.connection()?;
    connection
        .transaction(async move |_| {
            let mut written = 0;
            for run in runs {
                written += write(&table, run).await?;
            }
            Ok(written)
        })
        .await
}

fn rows_of<M: Model, V: IntoRow<M>>(
    rows: impl IntoIterator<Item = V>,
    location: &'static Location<'static>,
) -> Vec<CreateBuilder<M>> {
    rows.into_iter().map(|row| row.__into_row(location)).collect()
}

/// Returns the values of `rows` for `writer`, with their timestamps and generated keys.
async fn values_of<M: Model>(rows: Vec<CreateBuilder<M>>, writer: &str) -> Result<Vec<Values>> {
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        values.push(row.into_row(writer, PASS_PARENTS).await?);
    }
    Ok(values)
}

/// Splits `rows` into runs of rows with the same columns, so one insert can write each run.
pub(super) fn runs(rows: Vec<Values>) -> Vec<Vec<Values>> {
    let mut runs: Vec<Vec<Values>> = Vec::new();
    for row in rows {
        match runs.last_mut() {
            Some(run) if run[0].same_columns(&row) => run.push(row),
            _ => runs.push(vec![row]),
        }
    }
    runs
}

pub fn key_of<M: Model>(model: &M) -> M::Key {
    M::META.key.get(model).clone()
}

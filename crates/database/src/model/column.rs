//! Typed columns, such as `User::email` as a `Column<User, String>`.

use std::borrow::Borrow;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use super::Model;
use crate::db::{
    Builder, Condition, Decode, Direction, Expr, InOrderOfColumn, IntoColumn, IntoExpr, IntoVector, Json, JsonElement,
    Order, OrderColumn, Selection, Value, Vector, borrowed_exprs, col,
};
use crate::time::{Timestamp, ZonedDateTime, civil};

/// A column of model `M` whose values have type `T`, such as `User::email`.
///
/// `#[model]` adds a column for each field. A column works wherever a query takes a column, such
/// as `order_by`, `add_select`, and `pluck`, and the query qualifies it with the model's table.
/// Its comparisons only accept values of the column's type:
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::model::model;
/// use laravel::time::Timestamp;
///
/// #[model]
/// pub struct Post {
///     pub id: i64,
///     pub title: String,
///     pub votes: i64,
///     pub published_at: Option<Timestamp>,
///     pub created_at: Timestamp,
///     pub updated_at: Timestamp,
/// }
///
/// let posts = Post::query()
///     .filter(Post::title.starts_with("Laravel") & Post::votes.ge(10))
///     .filter(!Post::published_at.is_null() & Post::updated_at.gt(Post::created_at))
///     .order_by(Post::votes.desc())
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// Comparing with a value of another type doesn't compile:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64 }
/// let condition = User::id.eq("x");
/// ```
///
/// A comparison or `is_in` also accepts a single-column subquery, such as a model query narrowed
/// with [`Builder::select_column`](crate::db::Builder::select_column) or a `db::table` query:
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub active: bool }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
/// let active = User::query().filter(User::active.eq(true)).select_column(User::id);
/// let average = Post::query().select_column(Post::votes.avg());
///
/// let posts = Post::query()
///     .filter(Post::user_id.is_in(active) & Post::votes.gt(average))
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// A model query selects every column, so it isn't a subquery:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64 }
/// let condition = User::id.is_in(User::query());
/// ```
///
/// A list of another type doesn't compile either:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64 }
/// let condition = User::id.is_in(["x"]);
/// ```
///
/// Only a column of an `Option` type has `is_null`:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub name: String }
/// let condition = User::name.is_null();
/// ```
///
/// Only a text column has `like`, `starts_with`, `ends_with`, and `contains`:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub votes: i64 }
/// let condition = User::votes.contains("1");
/// ```
pub struct Column<M, T> {
    table: &'static str,
    name: &'static str,
    get: fn(&M) -> &T,
    get_mut: fn(&mut M) -> &mut T,
    model: PhantomData<fn() -> (M, T)>,
}

impl<M, T> Clone for Column<M, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<M, T> Copy for Column<M, T> {}

impl<M, T> fmt::Debug for Column<M, T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_tuple("Column").field(&self.name).finish()
    }
}

impl<M, T> Column<M, T> {
    #[doc(hidden)]
    pub const fn __new(
        table: &'static str,
        name: &'static str,
        get: fn(&M) -> &T,
        get_mut: fn(&mut M) -> &mut T,
    ) -> Self {
        Self {
            table,
            name,
            get,
            get_mut,
            model: PhantomData,
        }
    }

    /// Returns the column's name, without the table.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Returns the model's value for this column.
    #[doc(hidden)]
    pub fn get<'a>(&self, model: &'a M) -> &'a T {
        (self.get)(model)
    }

    #[doc(hidden)]
    pub fn __get_mut<'a>(&self, model: &'a mut M) -> &'a mut T {
        (self.get_mut)(model)
    }
}

impl<M, T> Column<M, T> {
    /// Matches rows where the column equals `value`.
    ///
    /// On a column of an `Option` type, `eq(None)` matches rows where the column is NULL.
    pub fn eq(self, value: impl ComparableTo<T>) -> Condition
    where
        T: Send + Sync + 'static,
    {
        let typed = value.__typed();
        let condition = self.expr().eq(value.into_expr());
        match typed {
            Some(typed) => condition.typed(Arc::new(typed)),
            None => condition,
        }
    }

    /// Matches the supplied value with [`eq`](Self::eq), or skips the filter for `None`.
    ///
    /// ```
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub published: bool }
    /// let posts = Post::query().filter(Post::published.eq_if_some(Some(false)));
    /// ```
    pub fn eq_if_some(self, value: Option<impl ComparableTo<T>>) -> Option<Condition>
    where
        T: Send + Sync + 'static,
    {
        value.map(|value| self.eq(value))
    }

    /// Matches rows where the column doesn't equal `value`.
    ///
    /// On a column of an `Option` type, `ne(None)` matches rows where the column isn't NULL.
    pub fn ne(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().ne(value.into_expr())
    }

    /// Matches rows where the column differs from `value`, treating NULL as a value of its own.
    ///
    /// Unlike [`Self::ne`], a NULL column matches when `value` isn't NULL. Negate the condition
    /// with `!` for a null-safe equality check where NULL matches NULL.
    pub fn is_distinct_from(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().is_distinct_from(value.into_expr())
    }

    /// Matches rows where the column is less than `value`.
    pub fn lt(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().lt(value.into_expr())
    }

    /// Matches rows where the column is less than or equal to `value`.
    pub fn le(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().le(value.into_expr())
    }

    /// Matches rows where the column is greater than `value`.
    pub fn gt(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().gt(value.into_expr())
    }

    /// Matches rows where the column is greater than or equal to `value`.
    pub fn ge(self, value: impl ComparableTo<T>) -> Condition {
        self.expr().ge(value.into_expr())
    }

    /// Matches rows where the column equals one of `values`, or one of the rows of a `db::table`
    /// subquery. An empty list matches no rows.
    pub fn is_in(self, values: impl ComparableList<T>) -> Condition {
        values.__in(self.expr())
    }

    /// Matches rows where the column doesn't equal any of `values`, or any of the rows of a
    /// `db::table` subquery. An empty list matches every row.
    pub fn is_not_in(self, values: impl ComparableList<T>) -> Condition {
        !self.is_in(values)
    }

    /// Matches rows where the column is between `low` and `high`, including both ends.
    pub fn between(self, low: impl ComparableTo<T>, high: impl ComparableTo<T>) -> Condition {
        self.expr().between(low.into_expr(), high.into_expr())
    }

    /// Orders by this column, smallest first.
    pub fn asc(self) -> Order
    where
        T: Decode,
    {
        self.order(Direction::Asc)
    }

    /// Orders by this column, largest first.
    pub fn desc(self) -> Order
    where
        T: Decode,
    {
        self.order(Direction::Desc)
    }

    fn order(self, direction: Direction) -> Order
    where
        T: Decode,
    {
        Order {
            nullable: T::NULLABLE,
            ..self.expr().order(direction)
        }
    }

    /// Returns the column as an expression qualified with its table, such as `"users"."email"`.
    pub fn expr(self) -> Expr {
        Expr::qualified(self.table, self.name)
    }

    /// Counts rows with a non-null value in this column (`COUNT(column)`).
    pub fn count(self) -> Expr {
        self.expr().count()
    }

    /// Counts distinct non-null values in this column (`COUNT(DISTINCT column)`).
    pub fn count_distinct(self) -> Expr {
        self.expr().count_distinct()
    }

    /// Sums the values of this column (`SUM(column)`).
    pub fn sum(self) -> Expr {
        self.expr().sum()
    }

    /// Averages the values of this column (`AVG(column)`).
    pub fn avg(self) -> Expr {
        self.expr().avg()
    }

    /// Returns the smallest value of this column (`MIN(column)`).
    pub fn min(self) -> Expr {
        self.expr().min()
    }

    /// Returns the largest value of this column (`MAX(column)`).
    pub fn max(self) -> Expr {
        self.expr().max()
    }
}

impl<M, T> Column<M, Option<T>> {
    /// Matches rows where the column is NULL. Use [`is_not_null`](Self::is_not_null) or negate the
    /// condition with `!` to match rows where the column isn't NULL.
    pub fn is_null(self) -> Condition {
        self.expr().is_null()
    }

    /// Matches rows where the column isn't NULL.
    pub fn is_not_null(self) -> Condition {
        self.expr().is_not_null()
    }
}

/// Conditions that compare a `Timestamp` or `Option<Timestamp>` column with
/// [`laravel::now()`](crate::now).
///
/// Each method reads the application's clock when you call it, so a test that
/// [travels](crate::Application::travel) in time changes the result. A NULL value meets neither a
/// condition nor its negation.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::model::model;
/// use laravel::time::Timestamp;
///
/// #[model]
/// pub struct Invoice {
///     pub id: i64,
///     pub paid_at: Option<Timestamp>,
///     pub due_at: Timestamp,
/// }
///
/// let overdue = Invoice::query()
///     .filter(Invoice::due_at.is_past() & Invoice::paid_at.is_null())
///     .get()
///     .await?;
///
/// let due_today = Invoice::query().filter(Invoice::due_at.is_today()).get().await?;
///
/// let due_later = Invoice::query()
///     .filter(!Invoice::due_at.is_before_today())
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// A column of another type doesn't have these methods:
///
/// ```compile_fail
/// # use laravel::model::model;
/// # #[model] pub struct User { pub id: i64, pub name: String }
/// let condition = User::name.is_past();
/// ```
impl<M, T> Column<M, T>
where
    ZonedDateTime: ComparableTo<T>,
{
    /// Matches rows where the column is earlier than now. Negate the condition with `!` to match
    /// now or later.
    ///
    /// The condition is the same as [`Expr::is_past`].
    #[track_caller]
    pub fn is_past(self) -> Condition {
        self.expr().is_past()
    }

    /// Matches rows where the column is later than now. Negate the condition with `!` to match
    /// now or earlier.
    ///
    /// The condition is the same as [`Expr::is_future`].
    #[track_caller]
    pub fn is_future(self) -> Condition {
        self.expr().is_future()
    }

    /// Matches rows where the column falls on today's date in UTC.
    ///
    /// The condition is the same as [`Expr::is_today`].
    #[track_caller]
    pub fn is_today(self) -> Condition {
        self.expr().is_today()
    }

    /// Matches rows where the column falls on a date before today in UTC. Negate the condition
    /// with `!` to match today or later.
    #[track_caller]
    pub fn is_before_today(self) -> Condition {
        self.expr().is_before_today()
    }

    /// Matches rows where the column falls on a date after today in UTC. Negate the condition
    /// with `!` to match today or earlier.
    #[track_caller]
    pub fn is_after_today(self) -> Condition {
        self.expr().is_after_today()
    }
}

/// A column type that `like` and the other text conditions match as text.
///
/// A `String`, a `Newtype` over one, and an `Option` of either
/// implement it.
#[doc(hidden)]
pub trait __Text {}

impl __Text for String {}

impl<T: __Text> __Text for Option<T> {}

impl<M, T: __Text> Column<M, T> {
    /// Matches rows where the column matches `pattern`, in which `%` matches any text and `_`
    /// matches one character.
    ///
    /// PostgreSQL ignores case. MySQL and SQLite also ignore case with their default collations,
    /// but SQLite only ignores the case of ASCII letters.
    pub fn like(self, pattern: impl AsRef<str>) -> Condition {
        self.expr().like(pattern.as_ref().to_owned())
    }

    /// Matches rows where the column matches `pattern`, treating upper and lower case as
    /// different on every database.
    ///
    /// The condition is the same as [`Expr::like_case_sensitive`].
    pub fn like_case_sensitive(self, pattern: impl AsRef<str>) -> Condition {
        self.expr().like_case_sensitive(pattern.as_ref().to_owned())
    }

    /// Matches rows where the column starts with `text`.
    ///
    /// The `%` and `_` characters in `text` match only themselves. Each database ignores case the
    /// same way it does for [`Self::like`].
    pub fn starts_with(self, text: impl AsRef<str>) -> Condition {
        self.expr().like_text("", text.as_ref(), "%")
    }

    /// Matches rows where the column ends with `text`.
    ///
    /// As with [`Self::starts_with`], the `%` and `_` characters in `text` match only themselves.
    pub fn ends_with(self, text: impl AsRef<str>) -> Condition {
        self.expr().like_text("%", text.as_ref(), "")
    }

    /// Matches rows where the column contains `text`.
    ///
    /// As with [`Self::starts_with`], the `%` and `_` characters in `text` match only themselves.
    pub fn contains(self, text: impl AsRef<str>) -> Condition {
        self.expr().like_text("%", text.as_ref(), "%")
    }

    /// Matches literal text with [`contains`](Self::contains) when supplied, or skips the filter for `None`.
    ///
    /// ```
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub title: String }
    /// let search = Some(String::from("100%"));
    /// let posts = Post::query().filter(Post::title.contains_if_some(&search));
    /// ```
    pub fn contains_if_some<S: AsRef<str>>(self, text: impl Borrow<Option<S>>) -> Option<Condition> {
        self.expr().contains_if_some(text)
    }
}

/// A column type that has a calendar date (`date`, `year`, `month`, and `day`).
#[doc(hidden)]
pub trait __Date {}

impl __Date for Timestamp {}
impl __Date for ZonedDateTime {}
impl __Date for civil::Date {}
impl __Date for civil::DateTime {}
impl<T: __Date> __Date for Option<T> {}

impl<M, T: __Date> Column<M, T> {
    /// Returns the date part of this column, as [`Expr::date`].
    #[must_use]
    pub fn date(self) -> Expr {
        self.expr().date()
    }

    /// Returns the year of this column as an integer, as [`Expr::year`].
    #[must_use]
    pub fn year(self) -> Expr {
        self.expr().year()
    }

    /// Returns the month of this column as an integer from 1 to 12, as [`Expr::month`].
    #[must_use]
    pub fn month(self) -> Expr {
        self.expr().month()
    }

    /// Returns the day of the month of this column as an integer from 1 to 31, as [`Expr::day`].
    #[must_use]
    pub fn day(self) -> Expr {
        self.expr().day()
    }
}

/// A column type that has a time of day (`time`).
#[doc(hidden)]
pub trait __Time {}

impl __Time for Timestamp {}
impl __Time for ZonedDateTime {}
impl __Time for civil::DateTime {}
impl __Time for civil::Time {}
impl<T: __Time> __Time for Option<T> {}

impl<M, T: __Time> Column<M, T> {
    /// Returns the time part of this column, as [`Expr::time`].
    #[must_use]
    pub fn time(self) -> Expr {
        self.expr().time()
    }
}

/// A column type stored as JSON, supporting [`Column::path`], [`Column::json_contains`], and
/// [`Column::json_length`].
#[doc(hidden)]
pub trait __Json {}

impl __Json for serde_json::Value {}
impl __Json for serde_json::Map<String, serde_json::Value> {}
impl<T> __Json for Json<T> {}
impl<T: JsonElement> __Json for Vec<T> {}
impl<T: __Json> __Json for Option<T> {}

impl<M, T: __Json> Column<M, T> {
    /// Returns an expression for the JSON value at `path` inside this column, qualified with the
    /// model's table.
    ///
    /// Separate nested object keys with `->` and index arrays with `[n]`, such as
    /// `User::preferences.path("theme")`, `User::preferences.path("notifications->email")`, or
    /// `User::preferences.path("languages[0]")`.
    #[must_use]
    pub fn path(self, path: impl AsRef<str>) -> Expr {
        let path = path.as_ref().trim_start_matches("->");
        col(format!("{}.{}->{path}", self.table, self.name))
    }

    /// Matches rows where this JSON column contains `value`, as [`Expr::json_contains`].
    pub fn json_contains<'a>(self, value: impl Into<Value<'a>>) -> Condition {
        self.expr().json_contains(value)
    }

    /// Returns the number of elements in this JSON array column, as [`Expr::json_length`].
    #[must_use]
    pub fn json_length(self) -> Expr {
        self.expr().json_length()
    }
}

/// A vector column type, supporting [`Column::cosine_distance`].
#[doc(hidden)]
pub trait __Vector {}

impl __Vector for Vector {}
impl<T: __Vector> __Vector for Option<T> {}

impl<M, T: __Vector> Column<M, T> {
    /// Returns the cosine distance between this vector column and `embedding`, as
    /// [`Expr::cosine_distance`].
    #[must_use]
    pub fn cosine_distance(self, embedding: impl IntoVector) -> Expr {
        self.expr().cosine_distance(embedding)
    }
}

impl<M, T> IntoExpr for Column<M, T> {
    fn into_expr(self) -> Expr {
        self.expr()
    }
}

borrowed_exprs!([M, T] Column<M, T>);

impl<M, T> IntoColumn for Column<M, T> {
    fn into_column(self) -> Expr {
        self.expr()
    }
}

impl<M, T, V: ComparableTo<T>> InOrderOfColumn<V> for Column<M, T> {
    fn __into_column(self) -> Expr {
        self.expr()
    }
}

/// A type whose columns a query of model `M` can name.
///
/// The type is either `M` itself or a [`JoinRow`](super::JoinRow), whose table a relation's query
/// joins.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "a column of `{Self}` isn't a column of a `{M}` query",
    label = "expected a column of `{M}`, or of a join row",
    note = "pass a column of the query's model, or of the join row of the relation whose related models it queries"
)]
pub trait QueryTable<M> {}

impl<M: Model> QueryTable<M> for M {}

impl<M: Model, C: QueryTable<M>, T: Decode> OrderColumn<M> for Column<C, T> {
    fn __order(self, direction: Direction) -> Order {
        self.order(direction)
    }
}

impl<M, T> From<Column<M, T>> for Expr {
    fn from(column: Column<M, T>) -> Self {
        column.expr()
    }
}

impl<M, T: Decode> From<Column<M, T>> for Order {
    fn from(column: Column<M, T>) -> Self {
        column.asc()
    }
}

impl<M, T> From<Column<M, T>> for Selection {
    fn from(column: Column<M, T>) -> Self {
        column.expr().into()
    }
}

/// A value that a column of type `T` can be compared with.
///
/// Every column compares with a `T`, a reference to a `T`, another column of type `T`, or a
/// `db::table` query that selects one column. A
/// column of `Option<T>` also compares with a `T` and with `None`. Text columns accept `&str`,
/// integer columns accept any integer type, and `Timestamp` columns accept a `ZonedDateTime`,
/// such as `laravel::now()`.
#[diagnostic::on_unimplemented(
    message = "a `{T}` column can't be compared with `{Self}`",
    label = "expected a value of the column's type",
    note = "compare a column with a value of its own type, or use `col(..)` for an untyped comparison"
)]
pub trait ComparableTo<T>: IntoExpr {
    /// Returns the value as the column's type, when it has that type. A find-or-create's create
    /// reads it.
    #[doc(hidden)]
    fn __typed(&self) -> Option<T> {
        None
    }
}

// `Decode` holds for every column type and not for `Builder`, which lets a subquery compare...
// with every column...
impl<T: IntoExpr + Clone + Decode> ComparableTo<T> for T {
    fn __typed(&self) -> Option<T> {
        Some(self.clone())
    }
}

impl<'a, T: Clone> ComparableTo<T> for &'a T
where
    &'a T: IntoExpr,
{
    fn __typed(&self) -> Option<T> {
        Some((*self).clone())
    }
}

impl<T: IntoExpr + Clone + Decode> ComparableTo<Option<T>> for T {
    fn __typed(&self) -> Option<Option<T>> {
        Some(Some(self.clone()))
    }
}

impl<'a, T: Clone> ComparableTo<Option<T>> for &'a T
where
    &'a T: IntoExpr,
{
    fn __typed(&self) -> Option<Option<T>> {
        Some(Some((*self).clone()))
    }
}

impl ComparableTo<String> for &str {
    fn __typed(&self) -> Option<String> {
        Some((*self).to_owned())
    }
}

impl ComparableTo<Option<String>> for &str {
    fn __typed(&self) -> Option<Option<String>> {
        Some(Some((*self).to_owned()))
    }
}

/// What a column's [`is_in`](Column::is_in) accepts: a list of values that the column can be
/// [compared with](ComparableTo), or a `db::table` query that selects one column.
#[diagnostic::on_unimplemented(
    message = "a `{T}` column's `is_in` can't take `{Self}`",
    label = "expected a list of values of the column's type, or a `db::table` query",
    note = "pass an array, a `Vec`, or another iterator of the column's values, or a `db::table` query that selects one column"
)]
pub trait ComparableList<T> {
    #[doc(hidden)]
    fn __in(self, column: Expr) -> Condition;
}

impl<T, I: IntoIterator<Item: ComparableTo<T>>> ComparableList<T> for I {
    fn __in(self, column: Expr) -> Condition {
        let values: Vec<Expr> = self.into_iter().map(IntoExpr::into_expr).collect();
        column.is_in(values)
    }
}

impl<T> ComparableList<T> for Builder {
    fn __in(self, column: Expr) -> Condition {
        column.is_in(self)
    }
}

/// Lets a `ZonedDateTime`, such as `laravel::now()`, compare with a `Timestamp` column as an
/// instant.
macro_rules! comparable_zoned {
    ($($zoned:ty),*) => { $(
        impl ComparableTo<Timestamp> for $zoned {
            fn __typed(&self) -> Option<Timestamp> {
                Some(self.timestamp())
            }
        }

        impl ComparableTo<Option<Timestamp>> for $zoned {
            fn __typed(&self) -> Option<Option<Timestamp>> {
                Some(Some(self.timestamp()))
            }
        }
    )* };
}

comparable_zoned!(ZonedDateTime, &ZonedDateTime);

impl<N, T> ComparableTo<T> for Column<N, T> {}

/// A `db::table` query that selects one column, as a subquery. The database, not the compiler,
/// checks the column's type.
impl<T> ComparableTo<T> for Builder {}

impl<N, T> ComparableTo<Option<T>> for Column<N, T> {}

impl<N, T> ComparableTo<T> for Column<N, Option<T>> {}

macro_rules! comparable_integers {
    ($($column:ty: $($value:ty),*;)*) => { $( $(
        impl ComparableTo<$column> for $value {
            fn __typed(&self) -> Option<$column> {
                <$column>::try_from(*self).ok()
            }
        }
        impl ComparableTo<Option<$column>> for $value {
            fn __typed(&self) -> Option<Option<$column>> {
                <$column>::try_from(*self).ok().map(Some)
            }
        }
    )* )* };
}

comparable_integers! {
    i16: i8, i32, i64, u8, u16, u32, u64;
    i32: i8, i16, i64, u8, u16, u32, u64;
    i64: i8, i16, i32, u8, u16, u32, u64;
    u16: i8, i16, i32, i64, u8, u32, u64;
    u32: i8, i16, i32, i64, u8, u16, u64;
    u64: i8, i16, i32, i64, u8, u16, u32;
}

impl ComparableTo<f32> for f64 {}
impl ComparableTo<Option<f32>> for f64 {}
impl ComparableTo<f64> for f32 {
    fn __typed(&self) -> Option<f64> {
        Some(f64::from(*self))
    }
}
impl ComparableTo<Option<f64>> for f32 {
    fn __typed(&self) -> Option<Option<f64>> {
        Some(Some(f64::from(*self)))
    }
}

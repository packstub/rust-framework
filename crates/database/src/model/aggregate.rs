//! Aggregates of a model's related rows.
//!
//! A relation's count, sum, minimum, maximum, or average can filter and order a query. The
//! `with_count` method and its relatives load the same values into a relation field.

use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::ComparableTo;
use super::loaded::Aggregates;
use crate::Result;
use crate::db::{Condition, Decode, Direction, Expr, IntoExpr, Order, Row};
use crate::numeric::Decimal;
use crate::time::Timestamp;
use crate::time::civil::{Date, DateTime, Time};

/// The alias of the computed value in the query that `with_count` and its relatives run.
pub(super) const AGGREGATE: &str = "laravel_aggregate";

/// A value computed over a model's related rows, such as `User::posts.count()` or
/// `User::posts.sum(Post::votes)`, which a query computes for each row it reads.
///
/// Compare it with a value of type `T` to filter a query by it, or call `asc` or `desc` to order
/// by it:
///
/// ```no_run
/// # use laravel::model::{HasMany, Relation, model};
/// # #[model] pub struct User { pub id: i64, pub admin: bool, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
/// # async fn example() -> laravel::Result<()> {
/// let prolific = User::query().filter(User::posts.count().ge(3)).get().await?;
///
/// let popular = User::query()
///     .filter(User::posts.count_where(Post::votes.gt(10)).ge(3) | User::admin.eq(true))
///     .order_by(User::posts.sum(Post::votes).desc())
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// A comparison only accepts a value of the aggregate's type, such as a whole number for a count:
///
/// ```compile_fail
/// # use laravel::model::{HasMany, Relation, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
/// let condition = User::posts.count().ge("3");
/// ```
///
/// A minimum, maximum, or average is NULL for a model without related values. NULL meets no
/// comparison, and the database decides whether it sorts first or last.
#[derive(Clone, Debug)]
#[must_use = "an aggregate does nothing until a query compares or orders by it"]
pub struct RelationAggregate<T> {
    subquery: Expr,
    value: PhantomData<fn() -> T>,
}

impl<T> RelationAggregate<T> {
    pub(super) const fn new(subquery: Expr) -> Self {
        Self {
            subquery,
            value: PhantomData,
        }
    }

    /// Matches rows whose aggregate equals `value`.
    pub fn eq(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.eq(value.into_expr())
    }

    /// Matches rows whose aggregate doesn't equal `value`.
    pub fn ne(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.ne(value.into_expr())
    }

    /// Matches rows whose aggregate is less than `value`.
    pub fn lt(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.lt(value.into_expr())
    }

    /// Matches rows whose aggregate is less than or equal to `value`.
    pub fn le(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.le(value.into_expr())
    }

    /// Matches rows whose aggregate is greater than `value`.
    pub fn gt(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.gt(value.into_expr())
    }

    /// Matches rows whose aggregate is greater than or equal to `value`.
    pub fn ge(self, value: impl ComparableTo<T>) -> Condition {
        self.subquery.ge(value.into_expr())
    }

    /// Matches rows whose aggregate is between `low` and `high`, including both ends.
    pub fn between(self, low: impl ComparableTo<T>, high: impl ComparableTo<T>) -> Condition {
        self.subquery.between(low.into_expr(), high.into_expr())
    }

    /// Orders by the aggregate, smallest first.
    pub fn asc(self) -> Order {
        self.subquery.order(Direction::Asc)
    }

    /// Orders by the aggregate, largest first.
    pub fn desc(self) -> Order {
        self.subquery.order(Direction::Desc)
    }
}

impl<T> IntoExpr for RelationAggregate<T> {
    fn into_expr(self) -> Expr {
        self.subquery
    }
}

impl<T> IntoExpr for &RelationAggregate<T> {
    fn into_expr(self) -> Expr {
        self.subquery.clone()
    }
}

impl<T> From<RelationAggregate<T>> for Order {
    fn from(aggregate: RelationAggregate<T>) -> Self {
        aggregate.asc()
    }
}

/// A column type that `sum` and `with_sum` add up, and `avg` and `with_avg` average.
///
/// Integers, floats, and `Decimal` implement it, as do a `Newtype`
/// over one of them and an `Option` of any of these.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` column can't be summed or averaged",
    label = "expected a column of numbers",
    note = "sum and average a column of integers, floats, or `Decimal`s"
)]
pub trait Numeric {
    /// The type of the sum: an `i64` for integers, an `f64` for floats, a `Decimal` for decimals,
    /// and the wrapped type's sum for a newtype.
    type Sum: Decode + Serialize + DeserializeOwned + Default + Send + 'static;
}

/// A column type that `max`, `min`, `with_max`, and `with_min` pick a value from.
///
/// Numbers, text, dates, and times implement it, as do a `Newtype`
/// over one of them and an `Option` of any of these.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` column has no largest or smallest value",
    label = "expected a column of numbers, text, dates, or times",
    note = "pick the largest or smallest value of a column of numbers, text, dates, or times"
)]
pub trait Ordered {
    /// The column's type, without its `Option`.
    type Value: Decode + Serialize + DeserializeOwned + Send + 'static;
}

macro_rules! numeric {
    ($($column:ty => $sum:ty;)*) => { $(
        impl Numeric for $column {
            type Sum = $sum;
        }
    )* };
}

impl<T: Numeric> Numeric for Option<T> {
    type Sum = T::Sum;
}

numeric! {
    i8 => i64;
    i16 => i64;
    i32 => i64;
    i64 => i64;
    u8 => i64;
    u16 => i64;
    u32 => i64;
    u64 => i64;
    f32 => f64;
    f64 => f64;
    Decimal => Decimal;
}

macro_rules! ordered {
    ($($column:ty),*) => { $(
        impl Ordered for $column {
            type Value = $column;
        }
    )* };
}

impl<T: Ordered> Ordered for Option<T> {
    type Value = T::Value;
}

ordered!(
    i8, i16, i32, i64, u8, u16, u32, u64, f32, f64, Decimal, String, Timestamp, Date, DateTime, Time
);

/// An aggregate function that `with_sum`, `with_max`, `with_min`, and `with_avg` compute over a
/// column of the related rows.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Function {
    Sum,
    Max,
    Min,
    Avg,
}

impl Function {
    pub(super) const ALL: [Self; 4] = [Self::Sum, Self::Max, Self::Min, Self::Avg];

    /// Returns the function's name in SQL. The key a model serializes the value under, such as
    /// `posts_sum_votes`, also contains it.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Sum => "sum",
            Self::Max => "max",
            Self::Min => "min",
            Self::Avg => "avg",
        }
    }

    /// Returns the name of the method that computes the function, for error messages.
    pub(super) const fn method(self) -> &'static str {
        match self {
            Self::Sum => "with_sum",
            Self::Max => "with_max",
            Self::Min => "with_min",
            Self::Avg => "with_avg",
        }
    }
}

/// The value that one call to `with_count`, `with_exists`, `with_sum`, `with_max`, `with_min`,
/// or `with_avg` computes for each parent from its related rows.
#[doc(hidden)]
#[derive(Clone, Debug)]
pub enum Aggregate {
    Count,
    Exists,
    Column {
        function: Function,
        /// The column's name, without its table.
        name: &'static str,
        column: Expr,
        /// Decodes the value from a parent's aggregate row under the given alias, or from `None`
        /// when the parent has no related rows.
        decode: fn(Option<&Row>, &str) -> Result<serde_json::Value>,
    },
}

impl Aggregate {
    pub(super) fn sum<T: Numeric>(name: &'static str, column: Expr) -> Self {
        Self::Column {
            function: Function::Sum,
            name,
            column,
            decode: decode_sum::<T::Sum>,
        }
    }

    /// Returns an average. The query builder computes it as a float on every database.
    pub(super) fn avg(name: &'static str, column: Expr) -> Self {
        Self::Column {
            function: Function::Avg,
            name,
            column,
            decode: decode_value::<f64>,
        }
    }

    pub(super) fn extreme<T: Ordered>(function: Function, name: &'static str, column: Expr) -> Self {
        Self::Column {
            function,
            name,
            column,
            decode: decode_value::<T::Value>,
        }
    }

    /// Returns the aggregate expression computed over a parent's related rows.
    pub(super) fn expr(&self) -> Expr {
        match self {
            Self::Count => crate::db::col("*").count(),
            Self::Exists => crate::db::col("*").count().gt(0).into_expr(),
            Self::Column { function, column, .. } => match function {
                Function::Sum => column.clone().sum(),
                Function::Max => column.clone().max(),
                Function::Min => column.clone().min(),
                Function::Avg => column.clone().avg(),
            },
        }
    }

    /// Returns the value to select from each parent's related rows, under the alias
    /// [`AGGREGATE`].
    pub(super) fn select(&self) -> crate::db::Selection {
        self.expr().alias(AGGREGATE)
    }

    /// Returns the column that the aggregate reads, or `None` when it only counts rows.
    pub(super) const fn column_mut(&mut self) -> Option<&mut Expr> {
        match self {
            Self::Count | Self::Exists => None,
            Self::Column { column, .. } => Some(column),
        }
    }

    /// Returns the column and ordering direction for a `max` or `min` aggregate, or `None` for any
    /// other aggregate.
    pub(super) fn extreme_column(&self) -> Option<(&Expr, Direction)> {
        match self {
            Self::Column {
                function: Function::Max,
                column,
                ..
            } => Some((column, Direction::Desc)),
            Self::Column {
                function: Function::Min,
                column,
                ..
            } => Some((column, Direction::Asc)),
            _ => None,
        }
    }

    /// Returns whether `aggregates` already hold the value that this aggregate computes.
    pub(super) fn held_by(&self, aggregates: &Aggregates) -> bool {
        match self {
            Self::Count => aggregates.count.is_some(),
            Self::Exists => aggregates.exists.is_some(),
            Self::Column { function, name, .. } => aggregates.value(*function, name).is_some(),
        }
    }

    /// Returns whether `self` and `other` populate the same aggregate slot on a relation field.
    pub(super) fn same_slot(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Count, Self::Count) | (Self::Exists, Self::Exists) => true,
            (
                Self::Column {
                    function: a, name: an, ..
                },
                Self::Column {
                    function: b, name: bn, ..
                },
            ) => a == b && an == bn,
            _ => false,
        }
    }

    /// Reads the aggregate under `alias`, using its default when the parent has no related rows.
    pub(super) fn put_from(&self, aggregates: &mut Aggregates, row: Option<&Row>, alias: &str) -> Result<()> {
        match self {
            Self::Count => aggregates.count = Some(row.map_or(Ok(0), |row| row.try_get(alias))?),
            Self::Exists => aggregates.exists = Some(row.map_or(Ok(false), |row| row.try_get(alias))?),
            Self::Column {
                function, name, decode, ..
            } => aggregates.set_value(*function, name, decode(row, alias)?),
        }

        Ok(())
    }
}

/// Decodes a sum. The sum is 0 when no row has a value, rather than SQL's NULL.
fn decode_sum<S: Decode + Serialize + Default>(row: Option<&Row>, alias: &str) -> Result<serde_json::Value> {
    let sum = match row {
        Some(row) => row.try_get::<Option<S>>(alias)?.unwrap_or_default(),
        None => S::default(),
    };
    Ok(serde_json::to_value(sum)?)
}

/// Decodes a maximum, minimum, or average. The value is null when no row has a value.
fn decode_value<V: Decode + Serialize>(row: Option<&Row>, alias: &str) -> Result<serde_json::Value> {
    let value = match row {
        Some(row) => row.try_get::<Option<V>>(alias)?,
        None => None,
    };
    Ok(serde_json::to_value(value)?)
}

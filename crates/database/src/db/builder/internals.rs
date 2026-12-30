//! What the framework's search crate reads from conditions, orders, and model queries, to filter
//! and order a search on an engine that isn't SQL. `laravel` doesn't export these traits.

use super::expr::{ConditionKind, ExprKind, List, Operator};
use super::{Builder, Condition, Direction, Expr, Order, Values};
use crate::Result;
use crate::db::{Driver, FromRow, Value};

/// A condition on one column, such as `Post::published.eq(true)`.
#[derive(Debug, Clone)]
pub struct ColumnTest<'a> {
    /// The schema and table before the column's name, if any.
    pub qualifiers: &'a [String],
    /// The column's name.
    pub column: &'a str,
    /// What the condition tests.
    pub test: Test<'a>,
}

/// What a [`ColumnTest`] tests.
#[derive(Debug, Clone)]
pub enum Test<'a> {
    /// `column operator value`.
    Compare(Operator, &'a Value<'static>),
    /// The column is NULL, which `eq(None)` builds, or isn't, which `ne(None)` builds.
    Null {
        /// Whether the column isn't NULL.
        negated: bool,
    },
    /// The column equals one of the values, or none of them when `negated`.
    In {
        /// The values of the list.
        values: Vec<&'a Value<'static>>,
        /// Whether the column equals none of them, as `is_not_in` builds.
        negated: bool,
    },
}

/// Reads a [`Condition`] on one column.
pub trait ConditionInternals {
    /// The condition as a test of one column against values, or `None` for any other
    /// condition, such as `like`, `has`, `db::raw!`, or a combination with `&`, `|`, or `!`.
    fn column_test(&self) -> Option<ColumnTest<'_>>;
}

/// Builds the text matches of an [`Expr`].
pub trait ExprInternals: Sized {
    /// A `like` match of `prefix`, `text`, and `suffix`, where `%` and `_` in `text` match only
    /// themselves, as a text column's `contains` and `starts_with` build.
    fn like_text(self, prefix: &str, text: &str, suffix: &str) -> Condition;
}

/// Reads an [`Order`] by one column.
pub trait OrderInternals {
    /// The qualifiers and name of the column the order sorts by, or `None` for an order by
    /// another expression, with its direction.
    fn column(&self) -> (Option<(&[String], &str)>, Direction);
}

/// Reads a query's clauses without building SQL from it.
pub trait BuilderInternals {
    /// The conditions of the query's `where` clause, which it ANDs together.
    fn filters(&self) -> &[Condition];

    /// The driver of the connection the query would run on now.
    ///
    /// # Errors
    ///
    /// Fails when the connection isn't configured.
    fn driver(&self) -> Result<Driver>;

    /// Update matching rows and return the first updated row as `T`, or `None` when no row
    /// matched. Only PostgreSQL and SQLite support `UPDATE ... RETURNING`.
    ///
    /// # Errors
    ///
    /// Fails when the driver doesn't support `UPDATE ... RETURNING`, when the query fails, or when
    /// the returned row doesn't map into `T`.
    fn update_returning_first<T: FromRow>(&self, values: Values) -> impl Future<Output = Result<Option<T>>> + Send;

    /// The same query as an untyped row query, dropping model eager loads so a subsystem can
    /// project columns for a subquery.
    fn untyped(&self) -> Builder;
}

impl ConditionInternals for Condition {
    fn column_test(&self) -> Option<ColumnTest<'_>> {
        let (condition, negated) = match &self.0 {
            ConditionKind::Not(condition) => (&**condition, true),
            _ => (self, false),
        };
        let (column, test) = match &condition.0 {
            ConditionKind::Typed(condition, _) if !negated => return condition.column_test(),
            ConditionKind::Compare(column, operator, Expr(ExprKind::Value(value))) if !negated => {
                (column, Test::Compare(*operator, value))
            }
            ConditionKind::Null(column) => (column, Test::Null { negated }),
            ConditionKind::In(column, List::Items(items)) => (
                column,
                Test::In {
                    values: values(items)?,
                    negated,
                },
            ),
            _ => return None,
        };
        let (qualifiers, column) = named(column)?;

        Some(ColumnTest {
            qualifiers,
            column,
            test,
        })
    }
}

impl ExprInternals for Expr {
    fn like_text(self, prefix: &str, text: &str, suffix: &str) -> Condition {
        Self::like_text(self, prefix, text, suffix)
    }
}

impl OrderInternals for Order {
    fn column(&self) -> (Option<(&[String], &str)>, Direction) {
        (named(&self.expr), self.direction)
    }
}

impl<M> BuilderInternals for Builder<M> {
    fn filters(&self) -> &[Condition] {
        &self.select.filter
    }

    fn driver(&self) -> Result<Driver> {
        Ok(self.on.connection()?.driver())
    }

    #[track_caller]
    fn update_returning_first<T: FromRow>(&self, values: Values) -> impl Future<Output = Result<Option<T>>> + Send {
        Builder::update_returning_first(self, values)
    }

    fn untyped(&self) -> Builder {
        self.retyped::<()>()
    }
}

/// The qualifiers and name of `expr`, when it names a column.
fn named(expr: &Expr) -> Option<(&[String], &str)> {
    match &expr.0 {
        ExprKind::Column(column) => Some((&column.qualifiers, column.named()?)),
        _ => None,
    }
}

/// The values of a list, or `None` when an item isn't a value.
fn values(items: &[Expr]) -> Option<Vec<&Value<'static>>> {
    items
        .iter()
        .map(|item| match &item.0 {
            ExprKind::Value(value) => Some(value),
            _ => None,
        })
        .collect()
}

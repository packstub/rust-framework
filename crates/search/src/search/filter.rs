//! The filters and orders of a search, as every engine receives them, and the rules that turn a
//! model query's conditions and orders into them.

use std::marker::PhantomData;

use serde_json::Value as Json;

use super::Searchable;
use super::index::{Index, json};
use crate::Result;
use crate::db::{
    ColumnTest, Condition, ConditionInternals as _, Direction, Operator as DbOperator, Order, OrderInternals as _, Test,
};

/// A search's filter on one field of its index, which an engine translates into its own syntax. A
/// search keeps the documents that pass every one of its filters.
///
/// The field is a column name, such as `published`, or the model's key column. The value is JSON
/// as the index stores it: times are Unix seconds, and UUIDs and ULIDs are text. For
/// [`Operator::In`] and [`Operator::NotIn`], it's an array of values. An engine receives each
/// value as the application passed it, including `null` for `eq(None)` and `ne(None)`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Filter {
    /// The field's column name.
    pub field: String,
    /// How the field compares with the value.
    pub operator: Operator,
    /// The value, or the array of values for `In` and `NotIn`.
    pub value: Json,
}

/// The operator of a [`Filter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operator {
    /// `=`
    Eq,
    /// `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// The field equals one of the values.
    In,
    /// The field equals none of the values.
    NotIn,
}

/// A search's order by a field marked `#[search(sortable)]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sort {
    /// The field's column name.
    pub field: String,
    /// Whether the largest values come first.
    pub descending: bool,
}

/// The filters and orders that every engine can run: comparisons of marked fields with values,
/// and orders by fields marked `sort`.
pub(crate) struct Rules<'a, M> {
    index: &'a Index,
    model: PhantomData<M>,
}

impl<'a, M: Searchable> Rules<'a, M> {
    pub(crate) const fn new(index: &'a Index) -> Self {
        Self {
            index,
            model: PhantomData,
        }
    }

    /// Check `condition`, a typed column's comparison, and translate it.
    pub(crate) fn filter(&self, condition: &Condition) -> Result<Filter> {
        let Some(ColumnTest {
            qualifiers,
            column,
            test,
        }) = condition.column_test()
        else {
            return Err(crate::error::fail(format!(
                "a search of `{}` filters on one field per `filter`, with `eq`, `ne`, `lt`, `le`, `gt`, `ge`, \
                 `is_in`, or `is_not_in` and a value; call `filter` once for each condition, put a condition that \
                 only SQL can run, such as `like`, a relationship's `has`, or `db::raw!`, in `indexed`, or, on \
                 Meilisearch, Typesense, or Turbopuffer, pass the engine's own filter to `options`",
                M::META.name
            )));
        };
        let name = self.own(qualifiers, column)?;
        if name != self.index.key && !self.index.field(name).is_some_and(|field| field.filter) {
            return Err(self.unmarked(name, "filter on", "filterable"));
        }
        let (operator, value) = match test {
            Test::Compare(operator, value) => (operator.into(), json(value)),
            Test::Null { negated } => (if negated { Operator::Ne } else { Operator::Eq }, Json::Null),
            Test::In { values, negated } => (
                if negated { Operator::NotIn } else { Operator::In },
                Json::Array(values.into_iter().map(json).collect()),
            ),
        };

        Ok(Filter {
            field: name.to_owned(),
            operator,
            value,
        })
    }

    /// Check `order` and translate it.
    pub(crate) fn order(&self, order: &Order) -> Result<Sort> {
        let (column, direction) = order.column();
        let Some((qualifiers, column)) = column else {
            return Err(crate::error::fail(format!(
                "a search of `{}` can't order by an expression; order by a field marked `#[search(sortable)]`",
                M::META.name
            )));
        };
        // The database engine, Meilisearch, and blank-terms Turbopuffer searches order by the...
        // key without a mark; Typesense refuses it...
        let name = self.own(qualifiers, column)?;
        if name != self.index.key && !self.index.field(name).is_some_and(|field| field.sort) {
            return Err(self.unmarked(name, "order by", "sortable"));
        }

        Ok(Sort {
            field: name.to_owned(),
            descending: direction == Direction::Desc,
        })
    }

    /// The error of a search that does `what` with the field `name`, which lacks the `mark`. A
    /// model with a search document takes the marks on the document's fields.
    fn unmarked(&self, name: &str, what: &str, mark: &str) -> crate::Error {
        let model = M::META.name;
        let fix = if let Some(document) = M::__DOCUMENT {
            format!(
                "add `{mark}` to the `#[search(..)]` of `{document}`'s `{name}` field, adding the field when it's \
                 missing"
            )
        } else {
            format!("add `{mark}` to the `#[search(..)]` of `{model}`'s `{name}` field")
        };

        crate::error::fail(format!(
            "a search of `{model}` can't {what} `{name}`, which isn't marked `#[search({mark})]`; {fix}"
        ))
    }

    /// The name of a column of the model's own table.
    fn own<'n>(&self, qualifiers: &[String], name: &'n str) -> Result<&'n str> {
        match qualifiers {
            [] => Ok(name),
            [table] if table == M::META.table => Ok(name),
            _ => Err(crate::error::fail(format!(
                "a search of `{}` can only use the columns of `{}`, not `{}.{name}`",
                M::META.name,
                M::META.table,
                qualifiers.join(".")
            ))),
        }
    }
}

impl From<DbOperator> for Operator {
    fn from(operator: DbOperator) -> Self {
        match operator {
            DbOperator::Eq => Self::Eq,
            DbOperator::Ne => Self::Ne,
            DbOperator::Lt => Self::Lt,
            DbOperator::Le => Self::Le,
            DbOperator::Gt => Self::Gt,
            DbOperator::Ge => Self::Ge,
        }
    }
}

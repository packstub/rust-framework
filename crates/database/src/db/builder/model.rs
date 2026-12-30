//! The parts of a query that only a model's query has. These are the relations it loads into the
//! models it returns, the columns that a create through it sets, and the timestamp columns that
//! its writes set. The model layer fills them in, and a query from
//! [`db::table`](crate::db::table) leaves them empty.

use std::any::Any;
use std::fmt;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::{Builder, Expr, IntoExpr, Selection};
use crate::Result;
use crate::db::{Row, Values};
use crate::error::ErrorInternals as _;

/// Decoder that reads an inlined aggregate column from a row and stores it on a model.
pub(crate) type InlinePut<M> = Box<dyn Fn(&mut M, &Row) -> Result<()> + Send + Sync>;

/// A column folded into a model query's `SELECT` list, with the decoder that stores its value on
/// each hydrated model.
pub struct InlineColumn<M> {
    pub(crate) selection: Selection,
    pub(crate) put: InlinePut<M>,
}

impl<M> fmt::Debug for InlineColumn<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InlineColumn")
            .field("selection", &self.selection)
            .finish_non_exhaustive()
    }
}

/// Puts what one `with` or `with_count` asked for into the models a query returned.
pub(crate) trait Loader<M>: Send + Sync {
    fn load<'a>(
        &'a self,
        models: &'a mut [&mut M],
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// What `load` puts into the models, put only into the models that don't hold it yet.
    fn load_missing<'a>(
        &'a self,
        models: &'a mut [&mut M],
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// One loader that does what this loader and `later` do, when both load the same relation.
    fn merge(&self, later: &dyn Loader<M>) -> Option<Arc<dyn Loader<M>>>;

    /// Returns a `SELECT` expression and decoder to compute this loader inline on `query`, or
    /// `None` when it must run as a separate query after the models are fetched.
    fn inline(
        &self,
        _query: &Builder<M>,
        _alias: String,
        _location: &'static Location<'static>,
    ) -> Result<Option<InlineColumn<M>>> {
        Ok(None)
    }

    fn as_any(&self) -> &dyn Any;
}

/// Values for columns, by name, such as the foreign key that `create` through a relation sets.
pub(crate) struct Entries<M>(Vec<Entry<M>>);

struct Entry<M> {
    column: &'static str,
    /// The Rust value, which `Draft::get` reads, or `()` when only the expression is known.
    value: Arc<dyn Any + Send + Sync>,
    expr: Expr,
    model: PhantomData<fn() -> M>,
}

impl<M> Entries<M> {
    pub(crate) fn put<T: IntoExpr + Clone + Send + Sync + 'static>(&mut self, column: &'static str, value: T) {
        self.insert(Entry {
            column,
            expr: value.clone().into_expr(),
            value: Arc::new(value),
            model: PhantomData,
        });
    }

    /// Set `column` to `expr`, with `value`, its Rust value, when it's known.
    pub(crate) fn put_expr(&mut self, column: &'static str, expr: Expr, value: Option<Arc<dyn Any + Send + Sync>>) {
        self.insert(Entry {
            column,
            value: value.unwrap_or_else(|| Arc::new(())),
            expr,
            model: PhantomData,
        });
    }

    /// Set each column of `entries`, replacing a column these entries already have.
    pub(crate) fn extend(&mut self, entries: Self) {
        for entry in entries.0 {
            self.insert(entry);
        }
    }

    /// Whether these entries set `column`.
    pub(crate) fn has(&self, column: &str) -> bool {
        self.find(column).is_some()
    }

    /// The Rust value these entries give `column`, when they set it and its type is `T`.
    pub(crate) fn value<T: 'static>(&self, column: &str) -> Option<&T> {
        self.find(column).and_then(|entry| entry.value.downcast_ref())
    }

    /// The entries as the values of an insert.
    pub(crate) fn values(&self) -> Values {
        self.0.iter().fold(Values::new(), |values, entry| {
            values.set(entry.column, entry.expr.clone())
        })
    }

    fn find(&self, column: &str) -> Option<&Entry<M>> {
        self.0.iter().find(|entry| entry.column == column)
    }

    fn insert(&mut self, entry: Entry<M>) {
        match self.0.iter_mut().find(|existing| existing.column == entry.column) {
            Some(existing) => *existing = entry,
            None => self.0.push(entry),
        }
    }
}

impl<M> Default for Entries<M> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<M> Clone for Entries<M> {
    fn clone(&self) -> Self {
        Self(
            self.0
                .iter()
                .map(|entry| Entry {
                    column: entry.column,
                    value: Arc::clone(&entry.value),
                    expr: entry.expr.clone(),
                    model: PhantomData,
                })
                .collect(),
        )
    }
}

impl<M> fmt::Debug for Entries<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_list()
            .entries(self.0.iter().map(|entry| entry.column))
            .finish()
    }
}

/// What a create through a query sets: the columns of the relation the query belongs to, such as
/// its foreign key, or nothing, because the query is a through relation's, which only reads.
pub(crate) enum Creates<M> {
    Sets(Entries<M>),
    /// The query of `relation`, a `#[has_many_through]` or `#[has_one_through]` relation, whose
    /// rows a create through `create_through`, the intermediate model's relation, sets up.
    ReadOnly {
        relation: &'static str,
        create_through: &'static str,
    },
}

impl<M> Creates<M> {
    /// Add what `other` sets, replacing a column these already set. A through relation's query
    /// can't create, whatever else it sets.
    pub(crate) fn extend(&mut self, other: Self) {
        match other {
            Self::Sets(other) => {
                if let Self::Sets(entries) = self {
                    entries.extend(other);
                }
            }
            read_only @ Self::ReadOnly { .. } => *self = read_only,
        }
    }

    /// Whether a create through the query sets `column`.
    pub(crate) fn has(&self, column: &str) -> bool {
        matches!(self, Self::Sets(entries) if entries.has(column))
    }

    /// The columns to set.
    ///
    /// # Errors
    /// Fails for a through relation's query, naming the relation that creates its rows.
    pub(crate) fn columns(self, location: &'static Location<'static>) -> crate::Result<Entries<M>> {
        match self {
            Self::Sets(entries) => Ok(entries),
            Self::ReadOnly {
                relation,
                create_through,
            } => {
                let message = format!("`{relation}` only reads, so it can't create; create through `{create_through}`");
                Err(crate::error::fail(message).at(location))
            }
        }
    }
}

impl<M> Default for Creates<M> {
    fn default() -> Self {
        Self::Sets(Entries::default())
    }
}

impl<M> Clone for Creates<M> {
    fn clone(&self) -> Self {
        match self {
            Self::Sets(entries) => Self::Sets(entries.clone()),
            Self::ReadOnly {
                relation,
                create_through,
            } => Self::ReadOnly {
                relation,
                create_through,
            },
        }
    }
}

impl<M> fmt::Debug for Creates<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sets(entries) => entries.fmt(formatter),
            Self::ReadOnly { relation, .. } => formatter.debug_tuple("ReadOnly").field(relation).finish(),
        }
    }
}

/// The timestamp columns of a model's table, which inserts and the model's query writes set. A query without a
/// model has none.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Timestamps {
    created_at: Option<&'static str>,
    updated_at: Option<&'static str>,
}

impl Timestamps {
    pub(crate) const fn new(created_at: Option<&'static str>, updated_at: Option<&'static str>) -> Self {
        Self { created_at, updated_at }
    }

    /// Set each timestamp of each row to now, unless the row sets it.
    pub(crate) fn inserting(self, rows: &mut [Values]) {
        let columns = [self.created_at, self.updated_at];
        if columns.iter().all(Option::is_none) {
            return;
        }

        let now = crate::now().timestamp();
        for row in rows {
            for column in columns.into_iter().flatten() {
                row.set_if_missing(column, || now);
            }
        }
    }

    /// Set `updated_at` to now, unless `values` sets it.
    pub(crate) fn updating(self, values: &mut Values) {
        if let Some(column) = self.updated_at {
            values.set_if_missing(column, || crate::now().timestamp());
        }
    }

    /// Set `updated_at` to the inserted row's value when an upsert updates a row, unless `updates`
    /// sets it.
    pub(crate) fn upserting(self, updates: &mut Values) {
        if let Some(column) = self.updated_at {
            updates.set_if_missing(column, || super::excluded(column));
        }
    }
}

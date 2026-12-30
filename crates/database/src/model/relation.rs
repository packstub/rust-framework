//! Relations between models.
//!
//! This module defines relations, loads them eagerly, and builds the conditions that filter a
//! query by its related rows.

use std::any::{Any, TypeId, type_name};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::Hash;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::future::BoxFuture;

use super::aggregate::{AGGREGATE, Aggregate, Function, Numeric, Ordered, RelationAggregate};
use super::join_row::{JoinColumn, JoinItem, JoinRow};
use super::loaded::Slot;
use super::morph::{JoinMorphPath, MorphPair, MorphType, Variant, fill_morph};
use super::query::__query;
use super::write::attributes;
use super::{
    Column, CreateBuilder, Creates, Entries, InlineColumn, Loader, ManyToMany, Model, ModelKey, Parent, QueryTable,
};
use crate::Result;
use crate::db::identifier::TableName;
use crate::db::{
    Builder, Condition, Decode, Driver, Expr, FromRow, IntoCondition, IntoExpr, On, Requalify, Row, RowReader, Select,
    Selection, Source,
};
use crate::db::{Direction, SourceKind, col, exists, row_number, sub};
use crate::error::ErrorInternals as _;

/// The most keys that one eager-loading query binds. Larger key lists run as several queries, so
/// no query exceeds a database's limit on bound parameters.
pub(super) const CHUNK: usize = 1000;

const THROUGH: &str = "laravel_through_key";
const ROW: &str = "laravel_row";
const RANKED: &str = "laravel_ranked";
const DISTINCT: &str = "laravel_distinct";
const VALUE: &str = "laravel_value";
const PARTITION: &str = "laravel_partition";
const EXTREME: &str = "laravel_extreme";
/// The alias of a through relation's intermediate table when the parent or related model reads
/// the same table.
const INTERMEDIATE: &str = "laravel_through";

/// A relation method used as a value, such as `User::posts`, which names the relation in `with`,
/// `has`, and `with_count`.
///
/// `#[model]` generates a method for each relation field, and that method is the relation. A
/// relation method of `User` takes `&User`, so a `User` query only accepts relations of `User`:
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::model::{HasMany, Relation, model};
///
/// #[model]
/// pub struct User {
///     pub id: i64,
///     #[has_many]
///     pub posts: HasMany<Post>,
/// }
///
/// #[model]
/// pub struct Post {
///     pub id: i64,
///     pub user_id: i64,
///     pub votes: i64,
///     #[has_many]
///     pub comments: HasMany<Comment>,
/// }
///
/// #[model]
/// pub struct Comment {
///     pub id: i64,
///     pub post_id: i64,
/// }
///
/// let users = User::query()
///     .filter(User::posts.exists() | User::id.eq(1))
///     .with(User::posts.with(Post::comments))
///     .with(User::posts.query(|posts| posts.filter(Post::votes.gt(10)).limit(3)))
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
///
/// Passing a relation of another model doesn't compile:
///
/// ```compile_fail
/// # use laravel::model::{HasMany, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, #[has_many] pub comments: HasMany<Comment> }
/// # #[model] pub struct Comment { pub id: i64, pub post_id: i64 }
/// let query = User::query().with(Post::comments);
/// ```
///
/// ```compile_fail
/// # use laravel::model::{HasMany, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, #[has_many] pub comments: HasMany<Comment> }
/// # #[model] pub struct Comment { pub id: i64, pub post_id: i64 }
/// let query = User::query().has(Post::comments);
/// ```
///
/// ```compile_fail
/// # use laravel::model::{HasMany, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64, #[has_many] pub comments: HasMany<Comment> }
/// # #[model] pub struct Comment { pub id: i64, pub post_id: i64 }
/// let query = User::query().with((User::posts, Post::comments));
/// ```
///
/// A nested relation must belong to the related model:
///
/// ```compile_fail
/// # use laravel::model::{HasMany, Relation, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
/// let query = User::query().with(User::posts.with(User::posts));
/// ```
///
/// Calling the trait's methods requires the trait in scope, which `laravel::prelude` provides.
///
/// Every function from `&M` to a model query implements the trait, so the compiler checks the
/// parent and related models. A function that `#[model]` didn't generate for a relation field
/// panics when a query uses it.
pub trait Relation<M: Model>: Copy + Send + Sync + 'static {
    /// The model the relation returns.
    type Related: Model;

    /// Loads this relation, and loads `relations` into each related model.
    ///
    /// The `relations` are one relation or a tuple of them, such as
    /// `Post::comments.with((Comment::author, Comment::likes))`.
    ///
    /// # Panics
    ///
    /// Panics when `self`, or one of `relations`, isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn with(self, relations: impl IntoEager<Self::Related>) -> Eager<M, Self::Related> {
        Eager::of::<Self>().with(relations)
    }

    /// Loads this relation with clauses for the related query, such as filters, an ordering, and
    /// a limit.
    ///
    /// A limit and an offset apply to each parent's models separately, in the query's order or
    /// by key when the query has no order. They use the `row_number()` window function, which
    /// needs SQLite 3.25, MySQL 8.0, or MariaDB 10.2 or later.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn query(self, clauses: impl FnOnce(Builder<Self::Related>) -> Builder<Self::Related>) -> Eager<M, Self::Related> {
        Eager::of::<Self>().query(clauses)
    }

    /// Returns the condition that a model has at least one related row, as a correlated `exists`
    /// subquery.
    ///
    /// Combine the condition with `|`, or nest it in [`Builder::has_where`].
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn exists(self) -> Condition {
        self.__relation().exists(__query::<Self::Related>())
    }

    /// Returns the condition that a model has at least one related row that meets `condition`,
    /// such as `User::posts.exists_where(Post::votes.gt(10))`.
    ///
    /// [`Builder::has_where`] adds the same condition to a query.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn exists_where(self, condition: impl IntoCondition) -> Condition {
        let query = __query::<Self::Related>().filter(condition);
        self.__relation().exists(query)
    }

    /// Returns the number of a model's related rows, as a correlated subquery.
    ///
    /// Compare the count with a number, such as `User::posts.count().ge(3)`, or order by it. The
    /// comparison is a condition, so it combines with `|` and nests in [`Builder::has_where`].
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn count(self) -> RelationAggregate<u64> {
        let query = __query::<Self::Related>();
        RelationAggregate::new(self.__relation().aggregate_subquery(query, col("*").count()))
    }

    /// Returns the number of a model's related rows that meet `condition`, like
    /// [`count`](Self::count), such as `User::posts.count_where(Post::votes.gt(10)).ge(3)`.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn count_where(self, condition: impl IntoCondition) -> RelationAggregate<u64> {
        let query = __query::<Self::Related>().filter(condition);
        RelationAggregate::new(self.__relation().aggregate_subquery(query, col("*").count()))
    }

    /// Returns the sum of `column` over a model's related rows, as a correlated subquery.
    ///
    /// Order by the sum, such as `order_by(User::posts.sum(Post::votes).desc())`, or compare it
    /// with a number. The sum is 0 for a model without related rows, like the one that
    /// [`Builder::with_sum`] loads.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn sum<C, T>(self, column: Column<C, T>) -> RelationAggregate<T::Sum>
    where
        C: QueryTable<Self::Related>,
        T: Numeric,
    {
        let query = __query::<Self::Related>();
        RelationAggregate::new(self.__relation().aggregate_subquery(query, column.expr().sum_or_zero()))
    }

    /// Returns the smallest value of `column` among a model's related rows, as a correlated
    /// subquery that orders and filters like [`sum`](Self::sum).
    ///
    /// The smallest value is NULL for a model whose related rows have no value.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn min<C, T>(self, column: Column<C, T>) -> RelationAggregate<T::Value>
    where
        C: QueryTable<Self::Related>,
        T: Ordered,
    {
        let query = __query::<Self::Related>();
        RelationAggregate::new(self.__relation().aggregate_subquery(query, column.min()))
    }

    /// Returns the largest value of `column` among a model's related rows, as a correlated
    /// subquery that orders and filters like [`sum`](Self::sum).
    ///
    /// The largest value is NULL for a model whose related rows have no value.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn max<C, T>(self, column: Column<C, T>) -> RelationAggregate<T::Value>
    where
        C: QueryTable<Self::Related>,
        T: Ordered,
    {
        let query = __query::<Self::Related>();
        RelationAggregate::new(self.__relation().aggregate_subquery(query, column.max()))
    }

    /// Returns the average of `column` over a model's related rows, as a correlated
    /// subquery that orders and filters like [`sum`](Self::sum).
    ///
    /// The average is NULL for a model whose related rows have no value.
    ///
    /// # Panics
    ///
    /// Panics when `self` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn avg<C, T>(self, column: Column<C, T>) -> RelationAggregate<f64>
    where
        C: QueryTable<Self::Related>,
        T: Numeric,
    {
        let query = __query::<Self::Related>();
        RelationAggregate::new(self.__relation().aggregate_subquery(query, column.avg()))
    }

    #[doc(hidden)]
    #[track_caller]
    fn __relation(self) -> &'static dyn AnyRelation<M, Self::Related> {
        relation_of::<M, Self::Related, Self>()
    }
}

/// Returns the relation of `M` whose method has the type `F`.
#[track_caller]
fn relation_of<M: Model, N: Model, F: 'static>() -> &'static dyn AnyRelation<M, N> {
    let relation =
        M::__relation(TypeId::of::<F>()).and_then(|relation| relation.downcast_ref::<&'static dyn AnyRelation<M, N>>());
    let Some(relation) = relation else {
        panic!(
            "`{}` isn't a relation of `{}`; pass a method that `#[model]` generates for a relation field",
            type_name::<F>(),
            M::META.name,
        );
    };
    *relation
}

/// The type that a relation method returns, which decides what `with`, `with_count`, `has`, and
/// `doesnt_have` do with the method `F`.
///
/// The type is a model query, a [`ManyToMany`], or a `#[morph_to]` relation's `MorphQuery`.
#[doc(hidden)]
pub trait __RelationMethod<M: Model> {
    /// The model that the relation returns, or a `#[morph]` enum.
    type Related;

    fn __with<F: 'static>(query: Builder<M>) -> Builder<M>;

    /// Returns the condition that a model has a related row that meets `condition`.
    fn __exists<F: 'static>(condition: Option<Condition>) -> Condition;
}

impl<M: Model, Q: RelationQuery> __RelationMethod<M> for Q {
    type Related = Q::Related;

    #[track_caller]
    fn __with<F: 'static>(query: Builder<M>) -> Builder<M> {
        Eager::<M, Q::Related>::of::<F>().__with(query)
    }

    #[track_caller]
    fn __exists<F: 'static>(condition: Option<Condition>) -> Condition {
        relation_of::<M, Q::Related, F>().exists(__query::<Q::Related>().filter(condition))
    }
}

/// The relations that [`Builder::has`], [`Builder::has_where`], [`Builder::doesnt_have`], and
/// [`Builder::doesnt_have_where`] accept.
///
/// The relation is a relation method, such as `User::posts`, or a `#[morph_to]` relation narrowed
/// to one model, such as `Comment::commentable.of::<Post>()`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a relation of `{M}`",
    label = "expected a relation of `{M}`",
    note = "pass a relation method of `{M}`, such as `{M}::posts`"
)]
pub trait IntoHas<M: Model> {
    /// The model that the relation returns, or the `#[morph]` enum of a `#[morph_to]` relation.
    type Related;

    /// Returns the condition that a model has a related row that meets `condition`.
    #[doc(hidden)]
    fn __exists(self, condition: Option<Condition>) -> Condition;

    /// Returns the condition that a model has no related row that meets `condition`.
    #[doc(hidden)]
    fn __missing(self, condition: Option<Condition>) -> Condition
    where
        Self: Sized,
    {
        !self.__exists(condition)
    }
}

impl<M: Model, Q: __RelationMethod<M>, F: Fn(&M) -> Q + Copy + Send + Sync + 'static> IntoHas<M> for F {
    type Related = Q::Related;

    #[track_caller]
    fn __exists(self, condition: Option<Condition>) -> Condition {
        Q::__exists::<F>(condition)
    }
}

impl<M: Model, Q: RelationQuery, F: Fn(&M) -> Q + Copy + Send + Sync + 'static> Relation<M> for F {
    type Related = Q::Related;
}

/// Marks a model with a `#[belongs_to]` relation to `N`, which
/// [`Factory::for_`](super::Factory::for_) requires. `#[model]` implements this trait.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no `#[belongs_to]` relation to `{N}`",
    label = "expected a `#[belongs_to]` relation",
    note = "`for_` sets a `#[belongs_to]` or `#[morph_to]` parent; create other related models with `has`"
)]
pub trait __BelongsTo<N> {}

/// Marks a model with a `#[has_one]` or `#[has_many]` relation to `N`, which
/// [`Factory::has`](super::Factory::has) requires for a factory of `N`. `#[model]` implements
/// this trait.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no `#[has_one]`, `#[has_many]`, or `#[belongs_to_many]` relation to `{N}`",
    label = "expected a relation that creates related models",
    note = "`has` creates the models of a `#[has_one]`, `#[has_many]`, or `#[belongs_to_many]` relation; give a `#[belongs_to]` parent with `for_`"
)]
pub trait __Has<N> {}

/// Marks a model with a `#[has_many]` relation to `N`, which
/// [`Factory::has`](super::Factory::has) requires for `count` of a factory of `N`. `#[model]`
/// implements this trait.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no `#[has_many]` relation to `{N}`",
    label = "expected a `#[has_many]` relation",
    note = "through a `#[has_one]` relation, `has` takes one factory, not `count(..)` of one"
)]
pub trait __HasMany<N> {}

/// The query that a relation method returns, which is a model query, or a [`ManyToMany`] for a
/// `#[belongs_to_many]` relation.
pub trait RelationQuery {
    /// The model that the query returns.
    type Related: Model;

    /// Returns `create` with the columns that creating through the relation sets, such as its
    /// foreign key.
    #[doc(hidden)]
    fn __through(self, create: CreateBuilder<Self::Related>) -> CreateBuilder<Self::Related>;
}

/// The query of a relation whose related rows `with_count` counts.
///
/// Every relation's query implements this trait, except a `#[morph_to]` relation's query, which
/// refers to one row.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`with_count` can't count a `#[morph_to]` relation, which refers to one row",
    label = "a `#[morph_to]` relation",
    note = "filter with `has` instead, such as `has(Comment::commentable)`"
)]
pub trait __Counts: RelationQuery {}

impl<N: Model> __Counts for Builder<N> {}

impl<P: Model, N: Model, J: JoinItem<N>> __Counts for ManyToMany<P, N, J> {}

impl<N: Model> RelationQuery for Builder<N> {
    type Related = N;

    fn __through(self, create: CreateBuilder<N>) -> CreateBuilder<N> {
        create.through_query(self)
    }
}

impl<P: Model, N: Model, J: JoinItem<N>> RelationQuery for ManyToMany<P, N, J> {
    type Related = N;

    fn __through(self, create: CreateBuilder<N>) -> CreateBuilder<N> {
        self.attaching(create)
    }
}

/// A relation to load into the models of a query, with the clauses of its own query.
///
/// Build one with [`Relation::with`] or [`Relation::query`]. When `with` or `load` names one
/// relation more than once, one query loads it. That query loads the nested relations of every
/// mention, and uses the clauses of the last mention that has clauses.
#[must_use = "an eager load does nothing until a query takes it"]
pub struct Eager<M: Model, N: Model> {
    relation: &'static dyn AnyRelation<M, N>,
    related: RelatedQuery<N>,
}

impl<M: Model, N: Model> Eager<M, N> {
    /// Returns the eager load of the relation whose method has the type `F`.
    #[track_caller]
    fn of<F: 'static>() -> Self {
        Self {
            relation: relation_of::<M, N, F>(),
            related: RelatedQuery {
                query: __query::<N>(),
                has_clauses: false,
            },
        }
    }

    /// Also loads `relations`, one relation or a tuple of them, into each related model.
    ///
    /// # Panics
    ///
    /// Panics when one of `relations` isn't a relation method that `#[model]` generated.
    #[track_caller]
    pub fn with(mut self, relations: impl IntoEager<N>) -> Self {
        self.related.query = self.related.query.with(relations);
        self
    }

    /// Adds clauses to the related query, like [`Relation::query`].
    pub fn query(mut self, clauses: impl FnOnce(Builder<N>) -> Builder<N>) -> Self {
        self.related.query = clauses(self.related.query);
        self.related.has_clauses = true;
        self
    }
}

/// The query that loads a relation's rows, and whether it has clauses from [`Relation::query`].
///
/// A later load of the same relation keeps these clauses unless it has clauses of its own.
#[derive(Clone)]
pub(super) struct RelatedQuery<N> {
    pub(super) query: Builder<N>,
    pub(super) has_clauses: bool,
}

impl<N> RelatedQuery<N> {
    /// Merges this query and `later` into one query that loads the nested relations of both. When
    /// both have clauses, the merged query uses the clauses of `later`.
    pub(super) fn merge(&self, later: &Self) -> Self {
        let clauses = if later.has_clauses || !self.has_clauses {
            later
        } else {
            self
        };
        let mut query = clauses.query.clone();
        query.eager.clone_from(&self.query.eager);
        for nested in &later.query.eager {
            add(&mut query.eager, Arc::clone(nested));
        }

        Self {
            query,
            has_clauses: self.has_clauses || later.has_clauses,
        }
    }
}

/// The relations that [`Builder::with`] and `load` accept.
///
/// The relations are a relation method such as `User::posts`, an [`Eager`] built from one, or a
/// tuple of up to eight of them, such as `(Post::user, Post::comments)`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a relation of `{M}`",
    label = "expected a relation of `{M}`",
    note = "pass a relation method of `{M}`, such as `{M}::posts`, one with `.with(..)` or `.query(..)`, or a tuple of them"
)]
pub trait IntoEager<M: Model> {
    /// Returns `query` with these relations added to the relations it loads.
    #[doc(hidden)]
    fn __with(self, query: Builder<M>) -> Builder<M>;
}

/// The relations that [`Builder::with_count`] counts and [`Builder::with_exists`] checks.
///
/// The relations are a relation method such as `User::posts`, an [`Eager`] built from one, or a
/// tuple of up to eight of them. A `#[morph_to]` relation refers to one row, so it has nothing to
/// count.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a relation of `{M}` that `with_count` can count",
    label = "expected a relation of `{M}` that refers to rows it can count",
    note = "pass a relation method of `{M}`, such as `{M}::posts`, or a tuple of them; a `#[morph_to]` relation refers to one row, so filter with `has` instead"
)]
pub trait IntoCount<M: Model> {
    /// Returns `query`, which also computes `aggregate` from the related rows of these relations.
    #[doc(hidden)]
    fn __aggregate(self, query: Builder<M>, aggregate: &Aggregate) -> Builder<M>;
}

/// The relation whose rows [`Builder::with_sum`], [`Builder::with_max`], [`Builder::with_min`],
/// and [`Builder::with_avg`] compute over.
///
/// The relation is a relation method such as `User::posts`, or an [`Eager`] built from one with
/// `query`. A `#[morph_to]` relation refers to one row, so it has nothing to compute over.
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't a relation of `{M}` whose rows a query can sum, average, or pick from",
    label = "expected a relation of `{M}` that refers to rows",
    note = "pass a relation method of `{M}`, such as `{M}::posts`, or one with `.query(..)`; a `#[morph_to]` relation refers to one row"
)]
pub trait IntoAggregate<M: Model> {
    /// The model the relation returns.
    type Related: Model;

    #[doc(hidden)]
    fn __eager(self) -> Eager<M, Self::Related>;
}

impl<M: Model, N: Model> IntoAggregate<M> for Eager<M, N> {
    type Related = N;

    fn __eager(self) -> Self {
        self
    }
}

impl<M: Model, Q: __Counts, F: Fn(&M) -> Q + Copy + Send + Sync + 'static> IntoAggregate<M> for F {
    type Related = Q::Related;

    #[track_caller]
    fn __eager(self) -> Eager<M, Q::Related> {
        Eager::of::<F>()
    }
}

impl<M: Model, N: Model> IntoEager<M> for Eager<M, N> {
    fn __with(self, mut query: Builder<M>) -> Builder<M> {
        add(&mut query.eager, Arc::new(self));
        query
    }
}

impl<M: Model, N: Model> IntoCount<M> for Eager<M, N> {
    fn __aggregate(self, mut query: Builder<M>, aggregate: &Aggregate) -> Builder<M> {
        add(
            &mut query.eager,
            Arc::new(Aggregated {
                eager: self,
                aggregate: aggregate.clone(),
            }),
        );
        query
    }
}

impl<M: Model, Q: __Counts, F: Fn(&M) -> Q + Copy + Send + Sync + 'static> IntoCount<M> for F {
    #[track_caller]
    fn __aggregate(self, query: Builder<M>, aggregate: &Aggregate) -> Builder<M> {
        self.__eager().__aggregate(query, aggregate)
    }
}

impl<M: Model, Q: __RelationMethod<M>, F: Fn(&M) -> Q + Copy + Send + Sync + 'static> IntoEager<M> for F {
    #[track_caller]
    fn __with(self, query: Builder<M>) -> Builder<M> {
        Q::__with::<F>(query)
    }
}

macro_rules! tuple_eager {
    ($($relation:ident $value:ident),+) => {
        impl<M: Model, $($relation: IntoEager<M>),+> IntoEager<M> for ($($relation,)+) {
            #[track_caller]
            fn __with(self, query: Builder<M>) -> Builder<M> {
                let ($($value,)+) = self;
                $(let query = $value.__with(query);)+
                query
            }
        }

        impl<M: Model, $($relation: IntoCount<M>),+> IntoCount<M> for ($($relation,)+) {
            #[track_caller]
            fn __aggregate(self, query: Builder<M>, aggregate: &Aggregate) -> Builder<M> {
                let ($($value,)+) = self;
                $(let query = $value.__aggregate(query, aggregate);)+
                query
            }
        }
    };
}

tuple_eager!(A a, B b);
tuple_eager!(A a, B b, C c);
tuple_eager!(A a, B b, C c, D d);
tuple_eager!(A a, B b, C c, D d, E e);
tuple_eager!(A a, B b, C c, D d, E e, F f);
tuple_eager!(A a, B b, C c, D d, E e, F f, G g);
tuple_eager!(A a, B b, C c, D d, E e, F f, G g, H h);

/// Adds `loader` to `loaders`, merging it into an earlier loader of the same relation.
pub(super) fn add<M>(loaders: &mut Vec<Arc<dyn Loader<M>>>, loader: Arc<dyn Loader<M>>) {
    for earlier in loaders.iter_mut() {
        if let Some(merged) = earlier.merge(&*loader) {
            *earlier = merged;
            return;
        }
    }
    loaders.push(loader);
}

impl<M: Model, N: Model> Loader<M> for Eager<M, N> {
    fn load<'a>(
        &'a self,
        models: &'a mut [&mut M],
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        let mut query = self.related.query.clone();
        if use_write_connection {
            query = query.use_write_connection();
        }
        self.relation.load(models, query, location)
    }

    fn load_missing<'a>(
        &'a self,
        models: &'a mut [&mut M],
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        self.relation.load_missing(models, self.related.query.clone(), location)
    }

    /// Merges this loader and `later` into one loader, like [`RelatedQuery::merge`].
    fn merge(&self, later: &dyn Loader<M>) -> Option<Arc<dyn Loader<M>>> {
        let later = later.as_any().downcast_ref::<Self>()?;
        if later.relation.name() != self.relation.name() {
            return None;
        }

        Some(Arc::new(Self {
            relation: self.relation,
            related: self.related.merge(&later.related),
        }))
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A loader that computes an aggregate of a relation's rows, such as their count.
struct Aggregated<M: Model, N: Model> {
    eager: Eager<M, N>,
    aggregate: Aggregate,
}

impl<M: Model, N: Model> Loader<M> for Aggregated<M, N> {
    fn load<'a>(
        &'a self,
        models: &'a mut [&mut M],
        use_write_connection: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        let mut query = self.eager.related.query.clone();
        if use_write_connection {
            query = query.use_write_connection();
        }
        self.eager
            .relation
            .aggregate(models, query, &self.aggregate, false, location)
    }

    fn load_missing<'a>(
        &'a self,
        models: &'a mut [&mut M],
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        let query = self.eager.related.query.clone();
        self.eager
            .relation
            .aggregate(models, query, &self.aggregate, true, location)
    }

    fn merge(&self, later: &dyn Loader<M>) -> Option<Arc<dyn Loader<M>>> {
        let later = later.as_any().downcast_ref::<Self>()?;
        if later.eager.relation.name() != self.eager.relation.name() || !self.aggregate.same_slot(&later.aggregate) {
            return None;
        }

        Some(Arc::new(Self {
            eager: Eager {
                relation: later.eager.relation,
                related: later.eager.related.clone(),
            },
            aggregate: later.aggregate.clone(),
        }))
    }

    fn inline(
        &self,
        query: &Builder<M>,
        alias: String,
        location: &'static Location<'static>,
    ) -> Result<Option<InlineColumn<M>>> {
        self.eager.relation.inline_aggregate(
            query,
            self.eager.related.query.clone(),
            &self.aggregate,
            alias,
            location,
        )
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Methods that load and filter by a model's relations.
impl<M: Model> Builder<M> {
    /// Loads `relations` into the models that the query returns, with one query for each level
    /// of each relation.
    ///
    /// Pass a relation method, such as `User::posts`, an [`Eager`] built from one, or a tuple of
    /// them, such as `(User::posts, User::roles)`:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post>, #[has_many] pub roles: HasMany<Role> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub title: String }
    /// # #[model] pub struct Role { pub id: i64, pub user_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let users = User::query().with((User::posts, User::roles)).get().await?;
    ///
    /// let titles: Vec<&str> = users[0].posts.iter().map(|post| post.title.as_str()).collect();
    /// # Ok(()) }
    /// ```
    #[track_caller]
    pub fn with(self, relations: impl IntoEager<M>) -> Self {
        relations.__with(self)
    }

    /// Loads only related rows that meet `condition`, keeping parents even when no rows match.
    /// Use [`Self::with_required_where`] to omit those parents.
    ///
    /// # Panics
    ///
    /// Panics when `relation` isn't a relation method that `#[model]` generated.
    #[track_caller]
    pub fn with_where(self, relation: impl Relation<M>, condition: impl IntoCondition) -> Self {
        self.with(relation.query(|query| query.filter(condition)))
    }

    /// Keeps parents with at least one related row and loads the relation, as in
    /// `User::query().with_required(User::posts)`.
    ///
    /// # Panics
    ///
    /// Panics when `relation` isn't a relation method that `#[model]` generated.
    #[track_caller]
    pub fn with_required(self, relation: impl IntoHas<M> + IntoEager<M> + Copy) -> Self {
        self.has(relation).with(relation)
    }

    /// Keeps parents with at least one related row that meets `condition` and loads only matching rows.
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let authors = User::query()
    ///     .with_required_where(User::posts, Post::votes.gt(10))
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Panics
    ///
    /// Panics when `relation` isn't a relation method that `#[model]` generated.
    #[track_caller]
    pub fn with_required_where(self, relation: impl Relation<M>, condition: impl IntoCondition) -> Self {
        let condition = condition.into_condition();
        self.filter(relation.exists_where(condition.clone()))
            .with_where(relation, condition)
    }

    /// Counts the related rows of a relation, or of each relation in a tuple, without loading
    /// them.
    ///
    /// The relation field's `count()` returns the number, which is 0 or 1 for `BelongsTo` and
    /// `HasOne`:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let user = User::query().with_count(User::posts).find_or_fail(1).await?;
    /// let posts: u64 = user.posts.count();
    /// # Ok(()) }
    /// ```
    #[track_caller]
    pub fn with_count(self, relations: impl IntoCount<M>) -> Self {
        relations.__aggregate(self, &Aggregate::Count)
    }

    /// Counts related rows that meet `condition` without loading them, as in
    /// `User::query().with_count_where(User::posts, Post::votes.gt(10))`.
    ///
    /// # Panics
    ///
    /// Panics when `relation` isn't a relation method that `#[model]` generated.
    #[track_caller]
    pub fn with_count_where(self, relation: impl Relation<M>, condition: impl IntoCondition) -> Self {
        self.with_count(relation.query(|query| query.filter(condition)))
    }

    /// Checks whether each model has related rows of a relation, or of each relation in a tuple,
    /// without loading them.
    ///
    /// The relation field's `exists()` returns the answer:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let user = User::query().with_exists(User::posts).find_or_fail(1).await?;
    /// let has_posts: bool = user.posts.exists();
    /// # Ok(()) }
    /// ```
    #[track_caller]
    pub fn with_exists(self, relations: impl IntoCount<M>) -> Self {
        relations.__aggregate(self, &Aggregate::Exists)
    }

    /// Adds up `column` over each model's related rows, without loading them.
    ///
    /// The relation field's `sum(column)` returns the total, which is 0 when the model has no
    /// related rows. Integers add up to an `i64`, floats to an `f64`, and decimals to a
    /// `Decimal`:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let user = User::query().with_sum(User::posts, Post::votes).find_or_fail(1).await?;
    /// let votes: i64 = user.posts.sum(Post::votes);
    /// # Ok(()) }
    /// ```
    ///
    /// A constrained relation, such as `User::posts.query(|posts| ..)`, adds up only the rows
    /// that its clauses keep. For a `#[belongs_to_many]` relation with a join row, the column may
    /// also be a column of the join row.
    ///
    /// The column must be a numeric column of the related model:
    ///
    /// ```compile_fail
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub title: String }
    /// let query = User::query().with_sum(User::posts, Post::title);
    /// ```
    ///
    /// ```compile_fail
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, pub votes: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
    /// let query = User::query().with_sum(User::posts, User::votes);
    /// ```
    #[track_caller]
    pub fn with_sum<R, C, T>(self, relation: R, column: Column<C, T>) -> Self
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric,
    {
        relation
            .__eager()
            .__aggregate(self, &Aggregate::sum::<T>(column.name(), column.expr()))
    }

    /// Picks the largest value of `column` among each model's related rows, without loading
    /// them.
    ///
    /// The relation field's `max(column)` returns the value, or `None` when no related row has a
    /// value:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # use laravel::time::Timestamp;
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub created_at: Timestamp }
    /// # async fn example() -> laravel::Result<()> {
    /// let user = User::query()
    ///     .with_max(User::posts, Post::created_at)
    ///     .find_or_fail(1)
    ///     .await?;
    ///
    /// let latest: Option<Timestamp> = user.posts.max(Post::created_at);
    /// # Ok(()) }
    /// ```
    #[track_caller]
    pub fn with_max<R, C, T>(self, relation: R, column: Column<C, T>) -> Self
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered,
    {
        let aggregate = Aggregate::extreme::<T>(Function::Max, column.name(), column.expr());
        relation.__eager().__aggregate(self, &aggregate)
    }

    /// Picks the smallest value of `column` among each model's related rows, without loading
    /// them.
    ///
    /// The relation field's `min(column)` returns the value, or `None` when no related row has a
    /// value. It works like [`with_max`](Self::with_max).
    #[track_caller]
    pub fn with_min<R, C, T>(self, relation: R, column: Column<C, T>) -> Self
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered,
    {
        let aggregate = Aggregate::extreme::<T>(Function::Min, column.name(), column.expr());
        relation.__eager().__aggregate(self, &aggregate)
    }

    /// Averages `column` over each model's related rows, without loading them.
    ///
    /// The relation field's `avg(column)` returns the average as an `f64`, like [`Builder::avg`],
    /// or `None` when no related row has a value.
    #[track_caller]
    pub fn with_avg<R, C, T>(self, relation: R, column: Column<C, T>) -> Self
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric,
    {
        relation
            .__eager()
            .__aggregate(self, &Aggregate::avg(column.name(), column.expr()))
    }

    /// Keeps the models that have at least one related row.
    ///
    /// A `#[morph_to]` relation, such as `Comment::commentable`, has a related row when the row it
    /// refers to exists. `Comment::commentable.of::<Post>()` has one only when that row is a post.
    #[track_caller]
    pub fn has<R: IntoHas<M>>(self, relation: R) -> Self {
        self.filter(relation.__exists(None))
    }

    /// Keeps the models that have at least one related row that meets `condition`:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, Relation, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64, #[has_many] pub comments: HasMany<Comment> }
    /// # #[model] pub struct Comment { pub id: i64, pub post_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let users = User::query()
    ///     .has_where(User::posts, Post::votes.gt(10) & Post::comments.exists())
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// A `#[morph_to]` relation accepts the condition through one of the models it may refer to, as
    /// in `has_where(Comment::commentable.of::<Post>(), ..)`.
    #[track_caller]
    pub fn has_where<R: IntoHas<M, Related: Model>>(self, relation: R, condition: impl IntoCondition) -> Self {
        self.filter(relation.__exists(condition.into_condition()))
    }

    /// Keeps the models that have no related row.
    #[track_caller]
    pub fn doesnt_have<R: IntoHas<M>>(self, relation: R) -> Self {
        self.filter(relation.__missing(None))
    }

    /// Keeps the models that have no related row that meets `condition`. A model with no related
    /// rows at all also stays in the results:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, pub votes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// let unpopular = User::query()
    ///     .doesnt_have_where(User::posts, Post::votes.gt(10))
    ///     .get()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// A `#[morph_to]` relation accepts the condition through one of the models it may refer to, as
    /// in `doesnt_have_where(Comment::commentable.of::<Post>(), ..)`. That query keeps the
    /// comments on a post that doesn't meet the condition or no longer exists, and skips the
    /// comments on other models.
    #[track_caller]
    pub fn doesnt_have_where<R: IntoHas<M, Related: Model>>(self, relation: R, condition: impl IntoCondition) -> Self {
        self.filter(relation.__missing(condition.into_condition()))
    }
}

/// Runs each loader over `models`.
pub(super) async fn load_all<M>(
    loaders: &[Arc<dyn Loader<M>>],
    models: &mut [M],
    use_write_connection: bool,
    location: &'static Location<'static>,
) -> Result<()> {
    if models.is_empty() {
        return Ok(());
    }
    let mut models: Vec<&mut M> = models.iter_mut().collect();
    for loader in loaders {
        loader.load(&mut models, use_write_connection, location).await?;
    }

    Ok(())
}

#[doc(hidden)]
#[track_caller]
pub fn __load<M: Model>(models: &mut [M], relations: impl IntoEager<M>) -> BoxFuture<'_, Result<()>> {
    load_list(models, relations.__with(__query::<M>()))
}

#[track_caller]
fn load_list<M: Model>(models: &mut [M], query: Builder<M>) -> BoxFuture<'_, Result<()>> {
    let location = Location::caller();
    let use_write_connection = query.uses_write_connection();
    let loaders = query.eager;
    Box::pin(async move {
        let mut parents: Vec<_> = models.iter_mut().collect();
        for group in by_connection(&mut parents) {
            for loader in &loaders {
                loader.load(group, use_write_connection, location).await?;
            }
        }
        Ok(())
    })
}

pub(super) async fn load_missing<M: Model>(
    loaders: &[Arc<dyn Loader<M>>],
    mut models: Vec<&mut M>,
    location: &'static Location<'static>,
) -> Result<()> {
    for group in by_connection(&mut models) {
        for loader in loaders {
            loader.load_missing(group, location).await?;
        }
    }

    Ok(())
}

/// A list or a nested load can combine models from several connections. Group references
/// without changing the order of the models in the caller's list.
fn by_connection<'a, 'b, M: Model>(models: &'a mut [&'b mut M]) -> impl Iterator<Item = &'a mut [&'b mut M]> {
    models.sort_by(|a, b| a.__connection().name().cmp(&b.__connection().name()));
    models.chunk_by_mut(|a, b| a.__connection().name() == b.__connection().name())
}

/// Methods on a list of models, such as the `Vec` that a query returns, which read the models'
/// keys and load relations into them.
///
/// ```no_run
/// # use laravel::model::{HasMany, model};
/// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post>, #[has_many] pub roles: HasMany<Role> }
/// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
/// # #[model] pub struct Role { pub id: i64, pub user_id: i64 }
/// # async fn example() -> laravel::Result<()> {
/// use laravel::model::ModelList;
///
/// let mut users = User::all().await?;
/// users.load((User::posts, User::roles)).await?;
/// # Ok(()) }
/// ```
pub trait ModelList<M: Model> {
    /// Returns the key of each model in the list's order, whatever the key column's name.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct User { pub id: i64, pub banned: bool }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::ModelList;
    ///
    /// let banned = User::query().filter(User::banned.eq(true)).get().await?;
    ///
    /// let posts = Post::query().filter(Post::user_id.is_in(banned.keys())).get().await?;
    /// # Ok(()) }
    /// ```
    fn keys(&self) -> Vec<M::Key>;

    /// Loads `relations`, one relation or a tuple of them, into every model.
    ///
    /// Each level of each relation runs one query.
    ///
    /// # Errors
    ///
    /// Returns an error when a query fails or a row can't be read into the model. It also
    /// returns an error when a relation that isn't an `Option` finds no row, such as a
    /// `BelongsTo<User>` whose user was deleted.
    fn load(&mut self, relations: impl IntoEager<M>) -> BoxFuture<'_, Result<()>>;

    /// Loads only related rows that meet `condition` into each model in the list.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::load`], including when no row matches a required relation.
    ///
    /// # Panics
    ///
    /// Panics when `relation` isn't a relation method that `#[model]` generated.
    #[track_caller]
    fn load_where(&mut self, relation: impl Relation<M>, condition: impl IntoCondition) -> BoxFuture<'_, Result<()>> {
        self.load(relation.query(|query| query.filter(condition)))
    }

    /// Loads `relations` into the models that don't hold them yet, like `load`, and leaves the
    /// models that already hold them unchanged.
    ///
    /// A model that holds only a count from `with_count` doesn't count as holding its relation. A
    /// nested relation loads the same way into every related model, including related models
    /// that were already loaded. The clauses of [`Relation::query`] apply only to the models that
    /// the method loads into. A level where every model already holds the relation runs no query.
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, Relation, model};
    /// # #[model] pub struct User { pub id: i64, #[has_many] pub posts: HasMany<Post> }
    /// # #[model] pub struct Post { pub id: i64, pub user_id: i64, #[has_many] pub comments: HasMany<Comment> }
    /// # #[model] pub struct Comment { pub id: i64, pub post_id: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::ModelList;
    ///
    /// let mut users = User::query().with(User::posts).limit(10).get().await?;
    /// users.extend(User::query().filter(User::id.gt(100)).get().await?);
    ///
    /// users.load_missing(User::posts.with(Post::comments)).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the same errors as `load`.
    fn load_missing(&mut self, relations: impl IntoEager<M>) -> BoxFuture<'_, Result<()>>;

    /// Counts the related rows of `relations` for every model, like [`Builder::with_count`], with
    /// one query for each relation.
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, model};
    /// # #[model] pub struct Post { pub id: i64, #[has_many] pub comments: HasMany<Comment> }
    /// # #[model] pub struct Comment { pub id: i64, pub post_id: i64, pub likes: i64 }
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::ModelList;
    ///
    /// let mut posts = Post::all().await?;
    /// posts.load_count(Post::comments).await?;
    /// posts.load_sum(Post::comments, Comment::likes).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_count(&mut self, relations: impl IntoCount<M>) -> BoxFuture<'_, Result<()>>;

    /// Checks whether every model has related rows of `relations`, like
    /// [`Builder::with_exists`].
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_exists(&mut self, relations: impl IntoCount<M>) -> BoxFuture<'_, Result<()>>;

    /// Adds up `column` over every model's related rows, like [`Builder::with_sum`].
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_sum<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric;

    /// Picks the largest value of `column` among every model's related rows, like
    /// [`Builder::with_max`].
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_max<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered;

    /// Picks the smallest value of `column` among every model's related rows, like
    /// [`Builder::with_min`].
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_min<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered;

    /// Averages `column` over every model's related rows, like [`Builder::with_avg`].
    ///
    /// # Errors
    ///
    /// Returns an error when the query fails or a value can't be decoded.
    fn load_avg<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric;
}

impl<M: Model> ModelList<M> for [M] {
    fn keys(&self) -> Vec<M::Key> {
        self.iter().map(super::write::key_of).collect()
    }

    #[track_caller]
    fn load(&mut self, relations: impl IntoEager<M>) -> BoxFuture<'_, Result<()>> {
        __load(self, relations)
    }

    #[track_caller]
    fn load_missing(&mut self, relations: impl IntoEager<M>) -> BoxFuture<'_, Result<()>> {
        let location = Location::caller();
        let loaders = relations.__with(__query::<M>()).eager;
        Box::pin(async move { load_missing(&loaders, self.iter_mut().collect(), location).await })
    }

    #[track_caller]
    fn load_count(&mut self, relations: impl IntoCount<M>) -> BoxFuture<'_, Result<()>> {
        load_list(self, __query::<M>().with_count(relations))
    }

    #[track_caller]
    fn load_exists(&mut self, relations: impl IntoCount<M>) -> BoxFuture<'_, Result<()>> {
        load_list(self, __query::<M>().with_exists(relations))
    }

    #[track_caller]
    fn load_sum<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric,
    {
        load_list(self, __query::<M>().with_sum(relation, column))
    }

    #[track_caller]
    fn load_max<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered,
    {
        load_list(self, __query::<M>().with_max(relation, column))
    }

    #[track_caller]
    fn load_min<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Ordered,
    {
        load_list(self, __query::<M>().with_min(relation, column))
    }

    #[track_caller]
    fn load_avg<R, C, T>(&mut self, relation: R, column: Column<C, T>) -> BoxFuture<'_, Result<()>>
    where
        R: IntoAggregate<M>,
        C: QueryTable<R::Related>,
        T: Numeric,
    {
        load_list(self, __query::<M>().with_avg(relation, column))
    }
}

/// The type of a relation method, which matches a method with its relation.
#[doc(hidden)]
pub fn __method_id<F: 'static>(_: &F) -> TypeId {
    TypeId::of::<F>()
}

/// A relation of `P` to `N` that knows only the parent's and the related model's types.
#[doc(hidden)]
pub trait AnyRelation<P: Model, N: Model>: Send + Sync + 'static {
    /// Returns the relation's name, such as `User::posts`.
    fn name(&self) -> &'static str;

    /// Returns a query of the related rows of one parent.
    fn query(&self, parent: &P) -> Builder<N>;

    fn load<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        query: Builder<N>,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// Computes `aggregate` from the related rows of `parents`. When `missing` is set, it only
    /// computes it for the parents that don't hold it yet.
    fn aggregate<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        query: Builder<N>,
        aggregate: &'a Aggregate,
        missing: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// Returns a `SELECT` expression and decoder to fold `aggregate` into `parent_query`, or
    /// `None` when it should run via [`Self::aggregate`] after the parents are fetched.
    fn inline_aggregate(
        &self,
        parent_query: &Builder<P>,
        query: Builder<N>,
        aggregate: &Aggregate,
        alias: String,
        location: &'static Location<'static>,
    ) -> Result<Option<InlineColumn<P>>>;

    /// Returns `aggregate` computed over the related rows that `query` returns for the parent row
    /// of an outer query, as a correlated subquery.
    fn aggregate_subquery(&self, query: Builder<N>, aggregate: Expr) -> Expr;

    /// Loads `load` into the parents that don't hold the relation, then loads the query's own
    /// relations into every related model that doesn't hold them.
    fn load_missing<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        query: Builder<N>,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>>;

    /// Returns the condition that a parent has a related row that `query` returns.
    fn exists(&self, query: Builder<N>) -> Condition;

    /// Returns the join table of a `#[belongs_to_many]` relation.
    fn join_table(&self) -> Option<&JoinTable>;

    /// Returns the condition of the relation's `filter` option, which every related row meets.
    fn condition(&self) -> Option<Condition>;

    /// Puts `related`, the models that a create of `parent` wrote, into the relation's field.
    ///
    /// # Errors
    ///
    /// Returns an error when a relation that must have a row received none.
    fn put(&self, parent: &mut P, related: Vec<N>) -> Result<()>;

    /// Returns the function that sets `parent` on a create of `P`, for a `#[belongs_to]`
    /// relation, or `None` for another kind of relation.
    fn parent_setter(&self) -> Option<SetParent<P, N>>;

    /// Returns whether the relation's field holds one model, as `#[belongs_to]` and `#[has_one]`
    /// do.
    fn holds_one(&self) -> bool;

    /// Returns how the related model holds `P` back, if it does.
    ///
    /// For a `#[has_one]` or `#[has_many]` relation, the related model holds the parent through
    /// its `#[belongs_to]` relation with the same foreign key, when it declares one. For a
    /// `#[morph_one]` or `#[morph_many]` relation, it holds the parent through the `#[morph_to]`
    /// relation that the attribute names.
    fn inverse(&self) -> Option<Inverse<N, P>>;

    /// Returns `query` joined to the parent's table under `parent`, which is the table's name or
    /// an alias, when this relation is the second relation of a through relation.
    ///
    /// # Panics
    ///
    /// Panics unless the relation is a `#[has_one]`, `#[has_many]`, `#[morph_one]`, or
    /// `#[morph_many]` relation without `of_many`. A through relation reaches its rows only
    /// through those relations.
    fn join_parent(&self, query: Builder, parent: &str, through: &'static str) -> Builder;
}

/// Sets a `#[belongs_to]` relation's parent `N` on a create of `P`, like the create builder's
/// setter.
type SetParent<P, N> = fn(CreateBuilder<P>, Parent<N>) -> CreateBuilder<P>;

/// How a related model `N` holds its parent `P`, which [`AnyRelation::inverse`] returns.
#[doc(hidden)]
pub enum Inverse<N: Model, P: Model> {
    BelongsTo(&'static dyn AnyRelation<N, P>),
    MorphTo(fn(&mut N, P) -> Result<()>),
}

impl<N: Model, P: Model> Inverse<N, P> {
    /// Puts `parent` into `child`'s field.
    ///
    /// # Errors
    ///
    /// Returns the same errors as the field's `fill`.
    pub(super) fn hold(self, child: &mut N, parent: P) -> Result<()> {
        match self {
            Self::BelongsTo(relation) => relation.put(child, vec![parent]),
            Self::MorphTo(hold) => hold(child, parent),
        }
    }
}

impl<N: Model, P: Model> Clone for Inverse<N, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<N: Model, P: Model> Copy for Inverse<N, P> {}

impl<N: Model, P: Model> fmt::Debug for Inverse<N, P> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BelongsTo(relation) => formatter.debug_tuple("BelongsTo").field(&relation.name()).finish(),
            Self::MorphTo(_) => formatter.write_str("MorphTo"),
        }
    }
}

/// How a relation's parent and related rows share a key.
enum Kind<P: Model, N: Model, K> {
    /// The related table's column holds the parent's key.
    ///
    /// `fill` puts the key into the values of a related row, as the column's type. The related
    /// table of a `#[morph_one]` or `#[morph_many]` relation also has a type column, `morph`.
    Has {
        fill: fn(&mut Entries<N>, &'static str, K),
        morph: Option<MorphColumn<P, N>>,
    },
    /// The parent's column holds the related row's key. The function sets the parent on a
    /// create.
    BelongsTo(SetParent<P, N>),
    /// A join table's rows hold both keys.
    BelongsToMany(JoinTable),
    /// An intermediate table's column holds the parent's key, and the related rows belong to the
    /// intermediate rows through a second relation.
    Through(Through<N>),
}

impl<P: Model, N: Model, K> fmt::Debug for Kind<P, N, K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Has { .. } => formatter.write_str("Has"),
            Self::BelongsTo(_) => formatter.write_str("BelongsTo"),
            Self::BelongsToMany(table) => formatter.debug_tuple("BelongsToMany").field(table).finish(),
            Self::Through(through) => formatter.debug_tuple("Through").field(&through.second.name()).finish(),
        }
    }
}

/// How a `#[has_one_through]` or `#[has_many_through]` relation reaches its rows from the
/// intermediate table.
struct Through<N: Model> {
    /// The intermediate model's relation to the related rows, such as `Environment::deployments`.
    second: &'static dyn Hop<N>,
    /// The intermediate table's type column, when the first relation is a `#[morph_one]` or
    /// `#[morph_many]`, which holds the parent's morph name.
    morph: Option<&'static str>,
    /// The first relation's `filter`, which names the intermediate model's columns.
    filter: Option<Filter>,
}

/// Non-generic view of [`Hop`] used by [`Plan`] so through-relation SQL building compiles once
/// inside `laravel-rust-database`.
#[doc(hidden)]
pub trait UntypedHop: Send + Sync + 'static {
    /// Returns the intermediate model's table.
    fn table(&self) -> &'static str;

    /// Returns `query` joined to the intermediate table under `intermediate`, like
    /// [`AnyRelation::join_parent`]. Error messages name the through relation as `through`.
    fn join(&self, query: Builder, intermediate: &str, through: &'static str) -> Builder;
}

/// The second relation of a through relation, seen from an intermediate model whose type it
/// doesn't name.
#[doc(hidden)]
pub trait Hop<N: Model>: UntypedHop {
    /// Returns the relation's name, such as `Environment::deployments`.
    fn name(&self) -> &'static str;
}

/// The relation method `F` of the intermediate model `I`, as a [`Hop`].
struct Second<I, N, F>(PhantomData<fn(&I, F) -> N>);

impl<I: Model, N: Model, F: 'static> UntypedHop for Second<I, N, F> {
    fn table(&self) -> &'static str {
        I::META.table
    }

    fn join(&self, query: Builder, intermediate: &str, through: &'static str) -> Builder {
        relation_of::<I, N, F>().join_parent(query, intermediate, through)
    }
}

impl<I: Model, N: Model, F: 'static> Hop<N> for Second<I, N, F> {
    fn name(&self) -> &'static str {
        relation_of::<I, N, F>().name()
    }
}

/// Returns `relation`, a relation method of `I` that returns a query of `N`, as the second
/// relation of a through relation, as
/// `#[has_many_through(Project::environments, Environment::deployments)]` names it.
#[doc(hidden)]
pub const fn __hop<I, N, F, H>(relation: F, kind: H) -> &'static dyn Hop<N>
where
    I: Model,
    N: Model,
    F: Fn(&I) -> Builder<N> + Copy + Send + Sync + 'static,
    H: __Reaches + Copy,
{
    let _ = relation;
    let _ = kind;
    &Second::<I, N, F>(PhantomData)
}

/// Marks a `#[has_one]`, `#[has_many]`, `#[morph_one]`, or `#[morph_many]` relation that doesn't
/// pick one of many rows, which a through relation may name second. `#[model]` applies it.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct __ReachesRows;

/// Marks every other relation, which a through relation can't name second. `#[model]` applies
/// it to a `#[belongs_to]` relation, which owns no rows, and to a relation that picks one of many
/// rows.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct __PicksOrOwns;

/// The relations that a through relation may name second.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "a through relation reaches its rows through a `#[has_one]`, `#[has_many]`, `#[morph_one]`, or `#[morph_many]` relation without `of_many`",
    label = "this relation is a `#[belongs_to]`, or picks one of many rows",
    note = "to pick one row of many through another model, give the through attribute the option, as in `#[has_one_through(Project::environments, Environment::deployments, latest_of_many)]`"
)]
pub trait __Reaches {}

impl __Reaches for __ReachesRows {}

/// How a `#[has_one]`, `#[morph_one]`, or `#[has_one_through]` relation with `latest_of_many`,
/// `oldest_of_many`, or `of_many` picks one row of many.
///
/// The relation picks the row with the largest or smallest value of a column, and breaks ties by
/// the key in the same direction. It never picks a row whose column is NULL, just as SQL's `max`
/// and `min` skip them.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub struct OfMany {
    column: &'static str,
    direction: Direction,
}

impl OfMany {
    /// The row with the largest value of `column`.
    pub const fn max<N, T>(column: Column<N, T>) -> Self {
        Self {
            column: column.name(),
            direction: Direction::Desc,
        }
    }

    /// The row with the smallest value of `column`.
    pub const fn min<N, T>(column: Column<N, T>) -> Self {
        Self {
            column: column.name(),
            direction: Direction::Asc,
        }
    }
}

/// The related rows that an `of_many` relation picks from, read under aliases, with their key,
/// the column that holds their parent's key, and the column the relation picks by.
struct Candidates {
    query: Builder,
    key: Expr,
    partition: Expr,
    column: Expr,
}

/// Returns a new alias for a table that a subquery reads again, so its columns don't clash with
/// the outer query's columns.
fn reserved_alias() -> String {
    static ALIASES: AtomicU64 = AtomicU64::new(0);
    format!("laravel_reserved_{}", ALIASES.fetch_add(1, Ordering::Relaxed))
}

fn fill_foreign_key<N, K, F>(entries: &mut Entries<N>, column: &'static str, key: K)
where
    F: ForeignKey<K> + IntoExpr + Clone + Send + Sync + 'static,
{
    entries.put(column, F::__from_key(key));
}

/// The table that links the rows of a `#[belongs_to_many]` relation.
#[doc(hidden)]
#[derive(Debug)]
pub struct JoinTable {
    pub table: &'static str,
    /// The column that holds the parent's key.
    pub parent_column: &'static str,
    /// The column that holds the related model's key.
    pub related_column: &'static str,
    /// The columns of the relation's [`JoinRow`](super::JoinRow), or none.
    pub columns: &'static [JoinColumn],
    /// The join row's column that holds when the row was inserted, if it has one.
    pub created_at: Option<&'static str>,
    /// The join row's column that holds when the row last changed, if it has one.
    pub updated_at: Option<&'static str>,
    /// The type column of a `#[morph_to_many]` or `#[morphed_by_many]` relation's join table, with
    /// the morph name that the relation's rows hold in it.
    pub morph: Option<JoinMorph>,
}

impl JoinTable {
    /// Returns the join table `table` of a `#[belongs_to_many]` relation without a join row.
    pub const fn new(table: &'static str, parent_column: &'static str, related_column: &'static str) -> Self {
        Self {
            table,
            parent_column,
            related_column,
            columns: &[],
            created_at: None,
            updated_at: None,
            morph: None,
        }
    }

    /// Returns the table of the join row `J`, for a `#[belongs_to_many]` relation that reads it.
    pub const fn of<J: JoinRow>(parent_column: &'static str, related_column: &'static str) -> Self {
        Self {
            table: J::TABLE,
            parent_column,
            related_column,
            columns: J::__COLUMNS,
            created_at: J::__CREATED_AT,
            updated_at: J::__UPDATED_AT,
            morph: None,
        }
    }

    /// Returns the table of the join row `J` whose `MorphKey` field `path` names, for
    /// `#[morph_to_many(Tagging::taggable)]`. The field holds the parent's morph name and key.
    ///
    /// The field's `#[morph]` enum must list the parent `M`. A relation whose field reads a join
    /// row, as `MorphToMany<Tag, Tagging>` does, passes that row as `J`, which must be the row of
    /// `path`.
    pub const fn morph_to_many<J, M, C>(path: C, related_column: &'static str) -> Self
    where
        J: JoinRow,
        M: Model,
        C: JoinMorphPath<Row = J>,
        C::Enum: Variant<M>,
    {
        Self::morph::<J, M, C>(path, C::ID, related_column)
    }

    /// Returns the table of the join row `J` whose `MorphKey` field `path` names, for
    /// `#[morphed_by_many(Tagging::taggable)]`. The field holds the related model's morph name and
    /// key.
    ///
    /// The field's `#[morph]` enum must list the related model `M`. `J` works the same way as in
    /// [`morph_to_many`](Self::morph_to_many).
    pub const fn morphed_by_many<J, M, C>(path: C, parent_column: &'static str) -> Self
    where
        J: JoinRow,
        M: Model,
        C: JoinMorphPath<Row = J>,
        C::Enum: Variant<M>,
    {
        Self::morph::<J, M, C>(path, parent_column, C::ID)
    }

    const fn morph<J, M, C>(path: C, parent_column: &'static str, related_column: &'static str) -> Self
    where
        J: JoinRow,
        M: Model,
        C: JoinMorphPath<Row = J>,
    {
        std::mem::forget(path);
        Self {
            morph: Some(JoinMorph {
                column: C::TYPE,
                name: M::META.morph,
            }),
            ..Self::of::<J>(parent_column, related_column)
        }
    }
}

/// A join table's type column, such as `taggable_type`, with the morph name that one relation's
/// rows hold in it, such as `post`.
#[doc(hidden)]
#[derive(Debug)]
pub struct JoinMorph {
    pub column: &'static str,
    pub name: &'static str,
}

/// A relation field, as `#[model]` declares it.
///
/// `K` is the type of the key that the parent and related rows share, and `S` is the field's
/// type.
#[doc(hidden)]
pub struct Definition<P: Model, N: Model, K, S> {
    name: &'static str,
    kind: Kind<P, N, K>,
    /// The column of the parent's table that holds the shared key.
    parent_column: &'static str,
    parent_key: fn(&P) -> Option<&K>,
    /// The column of the related table that holds the shared key, or that the join table refers to.
    related_column: &'static str,
    field: fn(&mut P) -> &mut S,
    /// How a relation that holds one model picks it from many related rows.
    of_many: Option<OfMany>,
    /// The condition that every related row meets, from the attribute's `filter` option.
    filter: Option<Filter>,
    related: PhantomData<fn() -> N>,
}

/// A relation's `filter` option, such as `filter = !Post::published_at.is_null()`. It builds its
/// condition each time a query needs it.
type Filter = fn() -> Option<Condition>;

/// The type column of a `#[morph_one]` or `#[morph_many]` relation's related table, which holds
/// the parent's morph name.
///
/// It also holds the function that puts the name into a related row's values, and the function
/// that puts the parent into the related model's `#[morph_to]` field.
struct MorphColumn<P: Model, N: Model> {
    name: &'static str,
    fill: fn(&mut Entries<N>, &'static str),
    hold: fn(&mut N, P) -> Result<()>,
}

impl<P: Model, N: Model, K, S> fmt::Debug for Definition<P, N, K, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Definition")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("parent_column", &self.parent_column)
            .field("related_column", &self.related_column)
            .finish()
    }
}

impl<M: Model, N: Model> fmt::Debug for Eager<M, N> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Eager")
            .field("relation", &self.relation.name())
            .field("query", &self.related.query)
            .finish()
    }
}

impl<P: Model, N: Model, K, S> Definition<P, N, K, S> {
    /// Declares a `#[has_one]` or `#[has_many]` relation, where `foreign`, a column of the related
    /// model, holds the key in the parent's `local` column.
    pub const fn has<F>(
        name: &'static str,
        local: &'static str,
        parent_key: fn(&P) -> Option<&K>,
        foreign: Column<N, F>,
        field: fn(&mut P) -> &mut S,
    ) -> Self
    where
        F: ForeignKey<K> + IntoExpr + Clone + Send + Sync + 'static,
    {
        Self {
            name,
            kind: Kind::Has {
                fill: fill_foreign_key::<N, K, F>,
                morph: None,
            },
            parent_column: local,
            parent_key,
            related_column: foreign.name(),
            field,
            of_many: None,
            filter: None,
            related: PhantomData,
        }
    }

    /// Declares a `#[morph_one]` or `#[morph_many]` relation, where `pair`, the columns of a
    /// `#[morph_to]` relation of the related model, holds the parent's morph name and the key in
    /// the parent's `local` column.
    pub const fn morph<E, T, F>(
        name: &'static str,
        local: &'static str,
        parent_key: fn(&P) -> Option<&K>,
        pair: MorphPair<N, P, E, T, F>,
        field: fn(&mut P) -> &mut S,
    ) -> Self
    where
        E: 'static,
        T: ForeignKey<MorphType<E>> + IntoExpr + Clone + Send + Sync + 'static,
        F: ForeignKey<K> + IntoExpr + Clone + Send + Sync + 'static,
    {
        Self {
            name,
            kind: Kind::Has {
                fill: fill_foreign_key::<N, K, F>,
                morph: Some(MorphColumn {
                    name: pair.type_column.name(),
                    fill: fill_morph::<P, N, E, T>,
                    hold: pair.hold,
                }),
            },
            parent_column: local,
            parent_key,
            related_column: pair.id_column.name(),
            field,
            of_many: None,
            filter: None,
            related: PhantomData,
        }
    }

    /// Declares a `#[belongs_to]` relation, where the parent's `foreign` column holds the key in
    /// `owner`, a column of the related model.
    ///
    /// `set` sets the related model on a create, like the create builder's setter.
    pub const fn belongs_to(
        name: &'static str,
        foreign: &'static str,
        parent_key: fn(&P) -> Option<&K>,
        owner: Column<N, K>,
        field: fn(&mut P) -> &mut S,
        set: SetParent<P, N>,
    ) -> Self {
        Self {
            name,
            kind: Kind::BelongsTo(set),
            parent_column: foreign,
            parent_key,
            related_column: owner.name(),
            field,
            of_many: None,
            filter: None,
            related: PhantomData,
        }
    }

    /// Declares a `#[belongs_to_many]` relation, where the rows of `join` link the parent's
    /// `parent` column to the related model's `related` column.
    pub const fn belongs_to_many(
        name: &'static str,
        join: JoinTable,
        parent: &'static str,
        parent_key: fn(&P) -> Option<&K>,
        related: &'static str,
        field: fn(&mut P) -> &mut S,
    ) -> Self {
        Self {
            name,
            kind: Kind::BelongsToMany(join),
            parent_column: parent,
            parent_key,
            related_column: related,
            field,
            of_many: None,
            filter: None,
            related: PhantomData,
        }
    }

    /// Declares a `#[has_one_through]` or `#[has_many_through]` relation.
    ///
    /// `first`, a `#[has_one]`, `#[has_many]`, `#[morph_one]`, or `#[morph_many]` relation of the
    /// parent, finds the intermediate rows. `second`, a relation of the intermediate model, finds
    /// the related rows of each intermediate row.
    pub const fn through<I: Model, S1>(
        name: &'static str,
        first: &Definition<P, I, K, S1>,
        second: &'static dyn Hop<N>,
        field: fn(&mut P) -> &mut S,
    ) -> Self {
        let morph = match &first.kind {
            Kind::Has { morph: Some(morph), .. } => Some(morph.name),
            _ => None,
        };
        Self {
            name,
            kind: Kind::Through(Through {
                second,
                morph,
                filter: first.filter,
            }),
            parent_column: first.parent_column,
            parent_key: first.parent_key,
            related_column: first.related_column,
            field,
            of_many: None,
            filter: None,
            related: PhantomData,
        }
    }

    /// Returns the relation, which holds the one related row that `of_many` picks for each
    /// parent.
    #[must_use]
    pub const fn of_many(mut self, of_many: OfMany) -> Self {
        self.of_many = Some(of_many);
        self
    }

    /// Returns the relation, which reads only the related rows that meet `filter`'s condition.
    #[must_use]
    pub const fn filter(mut self, filter: Filter) -> Self {
        self.filter = Some(filter);
        self
    }
}

/// Non-generic descriptor of a relation's tables, columns, joins, and pick/filter rules, so all
/// relation SQL building and query execution compiles once in `laravel-rust-database` instead of
/// once per `(P, N, K, S)` instantiation of [`Definition`].
#[derive(Clone, Copy)]
struct Plan<'a> {
    name: &'static str,
    parent_table: &'static str,
    parent_key_name: &'static str,
    parent_morph: &'static str,
    parent_column: &'static str,
    related_table: &'static str,
    related_key_name: &'static str,
    related_key_aggregates: bool,
    related_column: &'static str,
    related_connection: Option<&'static str>,
    kind: PlanKind<'a>,
    of_many: Option<OfMany>,
    filter: Option<Filter>,
}

#[derive(Clone, Copy)]
enum PlanKind<'a> {
    Has {
        morph: Option<&'static str>,
    },
    BelongsTo,
    BelongsToMany(&'a JoinTable),
    Through {
        second: &'static dyn UntypedHop,
        morph: Option<&'static str>,
        filter: Option<Filter>,
    },
}

enum AggregateOutcome {
    Exists(bool),
    Single(Option<Row>),
    Rows(Vec<Row>),
}

impl Plan<'_> {
    fn condition(&self) -> Option<Condition> {
        self.filter.and_then(|filter| filter())
    }

    /// Returns the parent's column that holds the shared key.
    fn parent_column(&self) -> Expr {
        col(format!("{}.{}", self.parent_table, self.parent_column))
    }

    /// Returns the related-side column that holds the parent's key.
    fn through_column(&self) -> Expr {
        self.through_on(self.intermediate())
    }

    /// Returns [`Self::through_column`], with a through relation's intermediate table named
    /// `intermediate`.
    fn through_on(&self, intermediate: &str) -> Expr {
        match self.kind {
            PlanKind::Has { .. } | PlanKind::BelongsTo => {
                col(format!("{}.{}", self.related_table, self.related_column))
            }
            PlanKind::BelongsToMany(JoinTable {
                table, parent_column, ..
            }) => col(format!("{table}.{parent_column}")),
            PlanKind::Through { .. } => col(format!("{intermediate}.{}", self.related_column)),
        }
    }

    /// Returns the name that a through relation's queries give its intermediate table.
    ///
    /// The name is the table's own name, or an alias when the parent or related model reads the
    /// same table. Other relations have no intermediate table, so they get an empty name that
    /// they never read.
    fn intermediate(&self) -> &'static str {
        let PlanKind::Through { second, .. } = self.kind else {
            return "";
        };
        let table = second.table();
        if table == self.related_table || table == self.parent_table {
            INTERMEDIATE
        } else {
            table
        }
    }

    /// Returns `query` with the joins and conditions that reach the related rows from the parent.
    /// For a relation with `of_many`, the query keeps only the row it picks for each parent.
    fn related(&self, query: Builder) -> Builder {
        self.apply_pick(self.joined(query, self.intermediate()), None)
    }

    /// Returns `query` joined to the table that links it to the parent.
    ///
    /// A `#[belongs_to_many]` relation joins the join table, and a through relation joins the
    /// intermediate table, named `intermediate`. A `#[morph_one]` or `#[morph_many]` relation
    /// filters to the parent's morph name instead.
    ///
    /// A relation with a `filter` also keeps only the rows that meet it. A through relation keeps
    /// only the intermediate rows that meet its first relation's `filter`.
    fn joined(&self, query: Builder, intermediate: &str) -> Builder {
        let query = query.filter(self.condition());
        match self.kind {
            PlanKind::Has { morph: Some(morph) } => {
                query.filter(col(format!("{}.{}", self.related_table, morph)).eq(self.parent_morph))
            }
            PlanKind::Has { morph: None } | PlanKind::BelongsTo => query,
            PlanKind::BelongsToMany(JoinTable {
                table,
                related_column,
                morph,
                ..
            }) => {
                let on = col(format!("{table}.{related_column}"))
                    .eq(col(format!("{}.{}", self.related_table, self.related_column)));
                let query = query.join(*table, on);
                match morph {
                    Some(JoinMorph { column, name }) => query.filter(col(format!("{table}.{column}")).eq(*name)),
                    None => query,
                }
            }
            PlanKind::Through { second, morph, filter } => {
                let query = second.join(query, intermediate, self.name);
                let query = match morph {
                    Some(column) => query.filter(col(format!("{intermediate}.{column}")).eq(self.parent_morph)),
                    None => query,
                };
                let Some(mut condition) = filter.and_then(|filter| filter()) else {
                    return query;
                };
                if intermediate != second.table() {
                    let table: Vec<String> = second.table().split('.').map(str::to_owned).collect();
                    Requalify {
                        table: &table,
                        alias: intermediate,
                    }
                    .condition(&mut condition);
                }
                query.filter(condition)
            }
        }
    }

    /// Restricts `query`, a query of the related rows, to the single row that `of_many` picks for
    /// each parent, or returns `query` unchanged for a relation without `of_many`.
    ///
    /// With `keys`, the pick reads only the related rows of the parents with those keys. Without
    /// them, as in `has`, it reads every parent's related rows. Either way the subquery doesn't
    /// correlate with the outer query, so a database runs it once.
    ///
    /// A grouped subquery finds each parent's largest or smallest value of the column, which an
    /// index answers without reading every row, and `max` and `min` skip NULLs. A second grouped
    /// subquery breaks ties by key. Keys without `max` and `min`, such as PostgreSQL's `uuid`, rank
    /// the tied rows with `row_number()` instead. Conditions that a caller adds apply after the pick.
    fn apply_pick(&self, query: Builder, keys: Option<&[Expr]>) -> Builder {
        let Some(of_many) = self.of_many else {
            return query;
        };
        let only_keys = |query: Builder, partition: &Expr| match keys {
            Some(keys) => query.filter(partition.clone().is_in(keys.iter().cloned())),
            None => query,
        };
        let extreme = |mut grouped: Builder, partition: &Expr, value: Expr| {
            let value = match of_many.direction {
                Direction::Desc => value.max(),
                Direction::Asc => value.min(),
            };
            grouped.select.columns = vec![partition.clone().alias(PARTITION), value.alias(EXTREME)];
            grouped.select.group_by = vec![partition.clone()];
            only_keys(grouped, partition)
        };

        let by_key = of_many.column == self.related_key_name;
        let mut candidates = self.candidates(of_many);
        if !by_key {
            let values = self.candidates(of_many);
            let values = extreme(
                values.query.filter(!values.column.clone().is_null()),
                &values.partition,
                values.column,
            );
            let alias = reserved_alias();
            let on = col(format!("{alias}.{PARTITION}")).eq(candidates.partition.clone())
                & col(format!("{alias}.{EXTREME}")).eq(candidates.column.clone());
            candidates.query = candidates.query.join(sub(values, &alias), on);
        }
        let Candidates {
            query: tied,
            key,
            partition,
            column,
        } = candidates;
        let target_key = col(format!("{}.{}", self.related_table, self.related_key_name));

        if self.related_key_aggregates {
            let picked = extreme(tied, &partition, key);
            let alias = reserved_alias();
            let on = col(format!("{alias}.{PARTITION}")).eq(self.through_column())
                & col(format!("{alias}.{EXTREME}")).eq(target_key);
            return query.join(sub(picked, &alias), on);
        }

        let mut order = vec![key.clone().order(of_many.direction)];
        if !by_key {
            order.insert(0, column.order(of_many.direction));
        }
        let mut ranked = only_keys(tied, &partition);
        ranked.select.columns = vec![key.into(), row_number(vec![partition], order).alias(ROW)];
        let mut first = ranked.wrapped(RANKED).filter(col(format!("{RANKED}.{ROW}")).eq(1));
        first.select.columns = vec![col(format!("{RANKED}.{}", self.related_key_name)).into()];

        query.filter(target_key.is_in(first))
    }

    /// Returns the related rows that `of_many` picks from, under aliases so they don't clash with
    /// an outer query's tables.
    fn candidates(&self, of_many: OfMany) -> Candidates {
        let intermediate = reserved_alias();
        let on = match self.related_connection {
            Some(name) => On::Named(name.to_owned()),
            None => On::Default,
        };
        let mut query = self.joined(Builder::new(on, Source::from(self.related_table)), &intermediate);
        let mut partition = self.through_on(&intermediate);
        let alias = alias_query(&mut query, self.related_table, &mut partition);

        Candidates {
            query,
            key: col(format!("{alias}.{}", self.related_key_name)),
            partition,
            column: col(format!("{alias}.{}", of_many.column)),
        }
    }

    /// Prepares `query` to aggregate its related rows, dropping ordering, limit, and offset.
    fn aggregate_query(&self, query: Builder) -> Builder {
        self.joined(query, self.intermediate())
            .unordered()
            .without_limit()
            .without_offset()
    }

    /// Returns `related` reduced to `aggregate` over the rows of the one parent that a caller
    /// narrows it to, or `None` when grouping every parent's rows beats a query per parent.
    ///
    /// `exists` stops at the first matching row. `max` and `min` on an unjoined `#[has_one]`,
    /// `#[has_many]`, `#[morph_one]`, or `#[morph_many]` relation let a composite index on
    /// `(foreign_key, column)` answer each parent in one probe. A `#[belongs_to]` relation and an
    /// `of_many` relation already read at most one related row per key, so they always group.
    fn per_parent(
        &self,
        related: &Builder,
        through: &Expr,
        aggregate: &Aggregate,
        location: &'static Location<'static>,
    ) -> Result<Option<Builder>> {
        if self.of_many.is_some() || matches!(self.kind, PlanKind::BelongsTo) {
            return Ok(None);
        }
        let mut query = related.clone();
        if matches!(aggregate, Aggregate::Exists) {
            if !query.select.group_by.is_empty() && query.select.columns.is_empty() {
                query.select.columns = query.select.group_by.iter().cloned().map(Selection::from).collect();
            }
            return Ok(Some(query));
        }

        let Some((column, direction)) = aggregate.extreme_column() else {
            return Ok(None);
        };
        if !matches!(self.kind, PlanKind::Has { .. })
            || !query.select.joins.is_empty()
            || !query.select.group_by.is_empty()
            || !query.select.having.is_empty()
        {
            return Ok(None);
        }
        let driver = query.on.connection().map_err(|error| error.at(location))?.driver();
        query.select.distinct = false;
        // MySQL and MariaDB don't apply their min/max index optimization inside correlated...
        // subqueries, so the query reads the first row in the column's order instead...
        if matches!(driver, Driver::MySql | Driver::MariaDb) {
            query.select.columns = vec![column.clone().alias(AGGREGATE)];
            query = query
                .filter(column.clone().is_not_null())
                .order_by(through.clone().order(direction))
                .order_by(column.clone().order(direction))
                .limit(1);
        } else {
            query.select.columns = vec![aggregate.select()];
        }

        Ok(Some(query))
    }

    /// Returns [`per_parent`](Self::per_parent)'s query correlated to the parent row of an outer
    /// query on `parent_on`, or `None` when the parent's aggregate needs a grouped query.
    fn correlated_aggregate(
        &self,
        related: &Builder,
        parent_on: &On,
        through: &Expr,
        aggregate: &Aggregate,
        location: &'static Location<'static>,
    ) -> Result<Option<Expr>> {
        if !same_connection(&related.on, parent_on) {
            return Ok(None);
        }
        let Some(query) = self.per_parent(related, through, aggregate, location)? else {
            return Ok(None);
        };
        let query = correlate(query, through.clone(), self.parent_table, self.parent_column());

        Ok(Some(match aggregate {
            Aggregate::Exists => exists(query).into_expr(),
            _ => query.into_expr(),
        }))
    }

    fn inline_aggregate_selection(
        &self,
        parent_select: &Select,
        parent_on: &On,
        mut query: Builder,
        aggregate: &Aggregate,
        alias: &str,
        location: &'static Location<'static>,
    ) -> Result<Option<Selection>> {
        let parent_table = TableName::parse(self.parent_table);
        let plain_parent = matches!(
            &parent_select.from.0,
            SourceKind::Table { name, alias: None } if *name == parent_table
        ) && !parent_select.distinct
            && parent_select.joins.is_empty()
            && parent_select.group_by.is_empty()
            && parent_select.having.is_empty()
            && parent_select.lock.is_none();
        if !plain_parent {
            return Ok(None);
        }

        if matches!(query.on, On::Default) {
            query.on = parent_on.clone();
        }
        let related = self.aggregate_query(query);
        let through = self.through_column();
        let Some(value) = self.correlated_aggregate(&related, parent_on, &through, aggregate, location)? else {
            return Ok(None);
        };
        Ok(Some(value.alias(alias)))
    }

    fn aggregate_subquery(&self, query: Builder, aggregate: Expr) -> Expr {
        let mut related = self.related(query);
        related.select.columns = vec![aggregate.into()];
        correlate(related, self.through_column(), self.parent_table, self.parent_column()).into_expr()
    }

    fn exists(&self, query: Builder) -> Condition {
        correlated(
            self.related(query),
            self.through_column(),
            self.parent_table,
            self.parent_column(),
        )
    }

    fn join_parent(&self, query: Builder, parent: &str, through: &'static str) -> Builder {
        let (PlanKind::Has { morph }, None) = (self.kind, self.of_many) else {
            panic!(
                "{through} reaches its rows through {}, which must be a `#[has_one]`, `#[has_many]`, `#[morph_one]`, \
                 or `#[morph_many]` relation without `of_many`",
                self.name
            );
        };
        let source = if parent == self.parent_table {
            Source::from(parent)
        } else {
            Source::from(format!("{} as {parent}", self.parent_table))
        };
        let on = col(format!("{parent}.{}", self.parent_column))
            .eq(col(format!("{}.{}", self.related_table, self.related_column)));
        let query = query.join(source, on).filter(self.condition());
        query.filter(morph.map(|column| col(format!("{}.{}", self.related_table, column)).eq(self.parent_morph)))
    }

    async fn fetch_related_rows(
        &self,
        rows: Builder,
        keys: &[Expr],
        per_parent: bool,
    ) -> Result<Vec<(Vec<Row>, RowReader)>> {
        let through = self.through_column();
        let mut batches = Vec::new();
        for chunk_keys in keys.chunks(CHUNK) {
            let chunk = self.apply_pick(
                rows.clone().filter(through.clone().is_in(chunk_keys.iter().cloned())),
                Some(chunk_keys),
            );
            let chunk = if per_parent {
                ranked(chunk, through.clone(), self.related_table, self.related_key_name)
            } else {
                chunk
            };
            batches.push(chunk.rows().await?);
        }
        Ok(batches)
    }

    /// Runs `aggregate` over `keys`: a single-parent query when [`per_parent`](Self::per_parent)
    /// has one, or chunked correlated/grouped queries otherwise.
    ///
    /// The `identity` columns tell one related row from another when the query is `distinct`.
    async fn run_aggregate(
        &self,
        owners: Builder,
        related: Builder,
        identity: Vec<Selection>,
        keys: &[Expr],
        aggregate: &Aggregate,
        location: &'static Location<'static>,
    ) -> Result<AggregateOutcome> {
        let through = self.through_column();
        let related = self.aggregate_query(related);

        if let [key] = keys
            && let Some(single) = self.per_parent(&related, &through, aggregate, location)?
        {
            let single = single.filter(through.eq(key.clone())).called_at(location);
            if matches!(aggregate, Aggregate::Exists) {
                return Ok(AggregateOutcome::Exists(single.exists().await?));
            }
            let row = single.into_query().select().await?.into_iter().next();
            return Ok(AggregateOutcome::Single(row));
        }

        let mut all_rows = Vec::new();
        let mut owners = owners.called_at(location);
        if related.uses_write_connection() {
            owners = owners.use_write_connection();
        }
        if let Some(value) = self.correlated_aggregate(&related, &owners.on, &through, aggregate, location)? {
            if self.parent_column != self.parent_key_name {
                owners.select.group_by = vec![self.parent_column()];
            }
            owners.select.columns = vec![self.parent_column().alias(THROUGH), value.alias(AGGREGATE)];
            for chunk_keys in keys.chunks(CHUNK) {
                let chunk = owners
                    .clone()
                    .filter(self.parent_column().is_in(chunk_keys.iter().cloned()));
                all_rows.extend(chunk.into_query().select().await?);
            }
            return Ok(AggregateOutcome::Rows(all_rows));
        }

        let related = related.called_at(location);
        for chunk_keys in keys.chunks(CHUNK) {
            let mut chunk = self.apply_pick(
                related
                    .clone()
                    .filter(through.clone().is_in(chunk_keys.iter().cloned())),
                Some(chunk_keys),
            );
            let mut through = through.clone();
            let mut aggregate = aggregate.clone();
            if chunk.select.distinct {
                chunk.select.columns.clone_from(&identity);
                let key = std::mem::replace(&mut through, col(format!("{DISTINCT}.{THROUGH}")));
                chunk.select.columns.push(key.alias(THROUGH));
                if let Some(column) = aggregate.column_mut() {
                    let value = std::mem::replace(column, col(format!("{DISTINCT}.{VALUE}")));
                    chunk.select.columns.push(value.alias(VALUE));
                }
                chunk = chunk.wrapped(DISTINCT);
            }
            chunk.select.columns = vec![through.clone().alias(THROUGH), aggregate.select()];
            chunk.select.group_by = vec![through];
            all_rows.extend(chunk.into_query().select().await?);
        }

        Ok(AggregateOutcome::Rows(all_rows))
    }
}

impl<P, N, K, S> Definition<P, N, K, S>
where
    P: Model,
    N: Model,
    K: Clone + Eq + Hash + Decode + IntoExpr + Send + Sync + 'static,
    S: Slot<N>,
{
    fn plan(&self) -> Plan<'_> {
        let kind = match &self.kind {
            Kind::Has { morph, .. } => PlanKind::Has {
                morph: morph.as_ref().map(|morph| morph.name),
            },
            Kind::BelongsTo(_) => PlanKind::BelongsTo,
            Kind::BelongsToMany(table) => PlanKind::BelongsToMany(table),
            Kind::Through(Through { second, morph, filter }) => PlanKind::Through {
                second: *second,
                morph: *morph,
                filter: *filter,
            },
        };
        Plan {
            name: self.name,
            parent_table: P::META.table,
            parent_key_name: P::META.key.name(),
            parent_morph: P::META.morph,
            parent_column: self.parent_column,
            related_table: N::META.table,
            related_key_name: N::META.key.name(),
            related_key_aggregates: <N::Key as ModelKey>::AGGREGATES,
            related_column: self.related_column,
            related_connection: N::META.connection,
            kind,
            of_many: self.of_many,
            filter: self.filter,
        }
    }

    /// Returns the distinct keys of `parents`, in order.
    fn keys(&self, parents: &[&mut P]) -> Vec<K> {
        let mut seen = HashSet::new();
        parents
            .iter()
            .filter_map(|parent| (self.parent_key)(parent))
            .filter(|key| seen.insert(*key))
            .cloned()
            .collect()
    }

    /// Returns the parents whose field doesn't meet `holds`.
    fn lacking<'p>(&self, parents: &'p mut [&mut P], holds: impl Fn(&mut S) -> bool) -> Vec<&'p mut P> {
        parents
            .iter_mut()
            .filter_map(|parent| (!holds((self.field)(parent))).then_some(&mut **parent))
            .collect()
    }

    /// Puts each parent's related models into its field. Parents that share a key get copies.
    fn distribute(&self, parents: &mut [&mut P], rows: Vec<(K, N, S::Join)>) -> Result<()> {
        let mut related: HashMap<K, Vec<(N, S::Join)>> = HashMap::new();
        for (key, model, join) in rows {
            related.entry(key).or_default().push((model, join));
        }
        let mut sharing: HashMap<K, usize> = HashMap::new();
        for key in parents.iter().filter_map(|parent| (self.parent_key)(parent)) {
            *sharing.entry(key.clone()).or_default() += 1;
        }

        for parent in parents {
            let models = match (self.parent_key)(parent).cloned() {
                Some(key) => {
                    let remaining = sharing.get_mut(&key).expect("every parent key is counted");
                    *remaining -= 1;
                    if *remaining == 0 {
                        related.remove(&key).unwrap_or_default()
                    } else {
                        related.get(&key).cloned().unwrap_or_default()
                    }
                }
                None => Vec::new(),
            };
            (self.field)(parent).fill(models, self.name)?;
        }

        Ok(())
    }

    /// Loads the relation into `parents`.
    async fn load_into(
        &self,
        parents: &mut [&mut P],
        query: Builder<N>,
        location: &'static Location<'static>,
    ) -> Result<()> {
        let keys = self.keys(parents);
        let plan = self.plan();
        let query = on_parents(query, parents).map_select(|q| plan.joined(q, plan.intermediate()));
        let rows = related_rows::<N, K, S::Join>(query, &plan, keys, location).await?;
        self.distribute(parents, rows).map_err(|error| error.at(location))
    }

    /// Computes `aggregate` from the related rows of `parents`.
    async fn aggregate_into(
        &self,
        parents: &mut [&mut P],
        query: Builder<N>,
        aggregate: &Aggregate,
        location: &'static Location<'static>,
    ) -> Result<()> {
        let keys = self.keys(parents);
        let rows = if keys.is_empty() {
            HashMap::new()
        } else {
            let plan = self.plan();
            let key_exprs: Vec<Expr> = keys.iter().cloned().map(IntoExpr::into_expr).collect();
            let owners = on_parents(__query::<P>(), parents).into_untyped();
            let related = on_parents(query, parents).into_untyped();
            let mut identity = vec![col(format!("{}.{}", plan.related_table, plan.related_key_name)).into()];
            S::Join::__select(&mut identity);
            match plan
                .run_aggregate(owners, related, identity, &key_exprs, aggregate, location)
                .await?
            {
                AggregateOutcome::Exists(found) => {
                    for parent in parents {
                        let exists = (self.parent_key)(parent).is_some() && found;
                        (self.field)(parent).aggregates_mut().exists = Some(exists);
                    }
                    return Ok(());
                }
                AggregateOutcome::Single(row) => row.map(|row| (keys[0].clone(), row)).into_iter().collect(),
                AggregateOutcome::Rows(fetched) => {
                    let mut map = HashMap::with_capacity(fetched.len());
                    for row in fetched {
                        map.insert(row.try_get::<K>(THROUGH)?, row);
                    }
                    map
                }
            }
        };
        for parent in parents {
            let row = (self.parent_key)(parent).and_then(|key| rows.get(key));
            aggregate
                .put_from((self.field)(parent).aggregates_mut(), row, AGGREGATE)
                .map_err(|error| error.at(location))?;
        }

        Ok(())
    }
}

impl<P, N, K, S> AnyRelation<P, N> for Definition<P, N, K, S>
where
    P: Model,
    N: Model,
    K: Clone + Eq + Hash + Decode + IntoExpr + Send + Sync + 'static,
    S: Slot<N>,
{
    fn name(&self) -> &'static str {
        self.name
    }

    fn query(&self, parent: &P) -> Builder<N> {
        let plan = self.plan();
        let mut query = parent
            .__connection()
            .relate(__query::<N>())
            .map_select(|q| plan.joined(q, plan.intermediate()));
        if let Kind::Through(through) = &self.kind {
            query.creates = Creates::ReadOnly {
                relation: self.name,
                create_through: through.second.name(),
            };
        }
        let Some(key) = (self.parent_key)(parent) else {
            return query.filter(Condition::never());
        };
        let mut creates = attributes(self.condition().as_ref());
        if let Kind::Has { fill, morph } = &self.kind {
            fill(&mut creates, self.related_column, key.clone());
            if let Some(morph) = morph {
                (morph.fill)(&mut creates, morph.name);
            }
        }
        query.creates.extend(Creates::Sets(creates));
        let key_expr = key.clone().into_expr();
        query.map_select(|q| {
            let filtered = q.filter(plan.through_column().eq(key_expr.clone()));
            plan.apply_pick(filtered, Some(std::slice::from_ref(&key_expr)))
        })
    }

    fn load<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        query: Builder<N>,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.load_into(parents, query, location))
    }

    fn aggregate<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        query: Builder<N>,
        aggregate: &'a Aggregate,
        missing: bool,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if missing {
                let mut lacking = self.lacking(parents, |field| aggregate.held_by(field.aggregates()));
                self.aggregate_into(&mut lacking, query, aggregate, location).await
            } else {
                self.aggregate_into(parents, query, aggregate, location).await
            }
        })
    }

    fn inline_aggregate(
        &self,
        parent_query: &Builder<P>,
        query: Builder<N>,
        aggregate: &Aggregate,
        alias: String,
        location: &'static Location<'static>,
    ) -> Result<Option<InlineColumn<P>>> {
        let Some(selection) = self.plan().inline_aggregate_selection(
            &parent_query.select,
            &parent_query.on,
            query.into_untyped(),
            aggregate,
            &alias,
            location,
        )?
        else {
            return Ok(None);
        };

        let field = self.field;
        let aggregate = aggregate.clone();
        Ok(Some(InlineColumn {
            selection,
            put: Box::new(move |parent, row| aggregate.put_from((field)(parent).aggregates_mut(), Some(row), &alias)),
        }))
    }

    fn aggregate_subquery(&self, query: Builder<N>, aggregate: Expr) -> Expr {
        self.plan().aggregate_subquery(query.into_untyped(), aggregate)
    }

    fn load_missing<'a>(
        &'a self,
        parents: &'a mut [&mut P],
        mut query: Builder<N>,
        location: &'static Location<'static>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            // Load nested relations last so they reach previously loaded models too...
            let nested = std::mem::take(&mut query.eager);
            let mut missing = self.lacking(parents, |field| field.loaded_mut().is_some());
            self.load_into(&mut missing, query, location).await?;
            if nested.is_empty() {
                return Ok(());
            }

            let related = parents
                .iter_mut()
                .filter_map(|parent| (self.field)(parent).loaded_mut())
                .flatten()
                .collect();
            load_missing(&nested, related, location).await
        })
    }

    fn exists(&self, query: Builder<N>) -> Condition {
        self.plan().exists(query.into_untyped())
    }

    fn condition(&self) -> Option<Condition> {
        self.filter.and_then(|filter| filter())
    }

    fn join_table(&self) -> Option<&JoinTable> {
        match &self.kind {
            Kind::BelongsToMany(table) => Some(table),
            Kind::Has { .. } | Kind::BelongsTo(_) | Kind::Through(_) => None,
        }
    }

    fn put(&self, parent: &mut P, related: Vec<N>) -> Result<()> {
        let rows = related
            .into_iter()
            .map(|model| Some((model, S::Join::__unwritten()?)))
            .collect::<Option<Vec<_>>>();
        match rows {
            Some(rows) => (self.field)(parent).fill(rows, self.name),
            None => Ok(()),
        }
    }

    fn parent_setter(&self) -> Option<SetParent<P, N>> {
        match self.kind {
            Kind::BelongsTo(set) => Some(set),
            Kind::Has { .. } | Kind::BelongsToMany(_) | Kind::Through(_) => None,
        }
    }

    fn holds_one(&self) -> bool {
        S::HOLDS_ONE
    }

    fn inverse(&self) -> Option<Inverse<N, P>> {
        match &self.kind {
            Kind::Has { morph: Some(morph), .. } => Some(Inverse::MorphTo(morph.hold)),
            Kind::Has { morph: None, .. } => N::__inverse(TypeId::of::<P>(), self.related_column)?
                .downcast_ref::<&'static dyn AnyRelation<N, P>>()
                .copied()
                .map(Inverse::BelongsTo),
            Kind::BelongsTo(_) | Kind::BelongsToMany(_) | Kind::Through(_) => None,
        }
    }

    fn join_parent(&self, query: Builder, parent: &str, through: &'static str) -> Builder {
        self.plan().join_parent(query, parent, through)
    }
}

/// Requalifies `query`'s `table_name` references and `expr` under a fresh alias, returning it.
fn alias_query(query: &mut Builder, table_name: &str, expr: &mut Expr) -> String {
    let alias = reserved_alias();
    let table: Vec<String> = table_name.split('.').map(str::to_owned).collect();
    let requalify = Requalify {
        table: &table,
        alias: &alias,
    };
    requalify.select(&mut query.select);
    requalify.expr(expr);
    query.select.from = Source::from(format!("{table_name} as {alias}"));
    alias
}

/// Returns the condition that `query` returns a row whose `through` column holds
/// `parent_column`, a column of the outer query's `parent_table`, as a correlated `exists`
/// subquery.
pub(super) fn correlated<N>(query: Builder<N>, through: Expr, parent_table: &str, parent_column: Expr) -> Condition {
    exists(correlate(query.into_untyped(), through, parent_table, parent_column))
}

/// Returns the rows of `query` whose `through` column holds `parent_column`, a column of the
/// outer query's `parent_table`, as a subquery.
fn correlate(mut query: Builder, mut through: Expr, parent_table: &str, parent_column: Expr) -> Builder {
    // A self-relation's subquery reads the outer query's table, so it names it differently, and...
    // the outer table's columns stay correlated...
    let parent = TableName::parse(parent_table);
    if matches!(&query.select.from.0, SourceKind::Table { name, alias: None } if *name == parent) {
        alias_query(&mut query, parent_table, &mut through);
    }

    query.filter(through.eq(parent_column))
}

/// Returns the rows of `query` whose `through` column holds one of `keys`, each with that key and
/// its join row, with the query's own relations loaded.
async fn related_rows<N: Model, K, J: JoinItem<N>>(
    query: Builder<N>,
    plan: &Plan<'_>,
    keys: Vec<K>,
    location: &'static Location<'static>,
) -> Result<Vec<(K, N, J)>>
where
    K: Clone + Decode + IntoExpr + Send + 'static,
{
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let use_write_connection = query.uses_write_connection();
    let loaders = query.eager.clone();
    let mut rows = query.model_rows().called_at(location);
    rows.select.columns.push(plan.through_column().alias(THROUGH));
    J::__select(&mut rows.select.columns);
    let per_parent = rows.select.limit.is_some() || rows.select.offset.is_some();
    let key_exprs: Vec<Expr> = keys.into_iter().map(IntoExpr::into_expr).collect();

    let batches = plan.fetch_related_rows(rows, &key_exprs, per_parent).await?;
    let mut related = Vec::new();
    for (batch, reader) in batches {
        for row in &batch {
            related.push(reader.read::<Related<K, N, J>>(row)?);
        }
    }

    let (rows, mut models): (Vec<(K, J)>, Vec<N>) = related
        .into_iter()
        .map(|Related(key, model, join)| ((key, join), model))
        .unzip();
    load_all(&loaders, &mut models, use_write_connection, location).await?;

    Ok(rows
        .into_iter()
        .zip(models)
        .map(|((key, join), model)| (key, model, join))
        .collect())
}

/// Applies `query`'s limit and offset to each parent's rows.
///
/// The query numbers the rows of each key in the query's order, then keeps the rows whose
/// numbers are in range. A `distinct` query's repeated rows count once, at the first one's place.
fn ranked(mut query: Builder, mut through: Expr, related_table: &str, related_key_name: &str) -> Builder {
    let limit = query.select.limit.take();
    let offset = query.select.offset.take().unwrap_or(0);
    let mut order = std::mem::take(&mut query.select.order_by);
    if order.is_empty() {
        order.push(col(format!("{related_table}.{related_key_name}")).asc());
    }
    if query.select.distinct {
        let columns: Vec<Expr> = query
            .select
            .columns
            .iter()
            .filter_map(Selection::output_name)
            .map(|name| col(format!("{DISTINCT}.{name}")))
            .collect();
        query.select.distinct = false;
        query.select.columns.push(row_number(vec![through], order).alias(ROW));
        query = query.wrapped(DISTINCT);
        query.select.columns = columns.iter().cloned().map(Selection::from).collect();
        query.select.group_by = columns;
        through = col(format!("{DISTINCT}.{THROUGH}"));
        order = vec![col(format!("{DISTINCT}.{ROW}")).min().asc()];
    }
    query.select.columns.push(row_number(vec![through], order).alias(ROW));

    let row = col(format!("{RANKED}.{ROW}"));
    query
        .wrapped(RANKED)
        .filter(row.clone().gt(offset))
        .filter(limit.map(|limit| row.clone().le(offset.saturating_add(limit))))
        .order_by(row)
}

fn same_connection(on: &On, other: &On) -> bool {
    match (on, other) {
        (On::Default, On::Default) => true,
        (On::Named(name), On::Named(other)) => name == other,
        (On::Named(name), On::Default) | (On::Default, On::Named(name)) => {
            *name == crate::db::manager().default_connection_name()
        }
        _ => false,
    }
}

/// Moves `query`, a query of the related models of `parents`, onto the connection the parents
/// were read from, unless the query names its own connection.
fn on_parents<P: Model, N>(query: Builder<N>, parents: &[&mut P]) -> Builder<N> {
    match parents.first() {
        Some(parent) => parent.__connection().relate(query),
        None => query,
    }
}

/// A related model with the parent key it was found by, and its join row.
struct Related<K, N, J>(K, N, J);

impl<K: Decode, N: Model, J: JoinItem<N>> FromRow for Related<K, N, J> {
    fn from_row(row: &Row) -> Result<Self> {
        Ok(Self(row.try_get(THROUGH)?, N::from_row(row)?, J::__decode(row)?))
    }

    fn __read_from(&mut self, connection: &Arc<str>) {
        self.1.__read_from(connection);
    }
}

/// A foreign key field's value, read as the key it refers to.
///
/// The value is a `K`, or an `Option<K>` that holds no key when it's `None`.
#[diagnostic::on_unimplemented(
    message = "a `{Self}` field can't hold a `{K}` key",
    label = "expected a field of the key's type",
    note = "give the foreign key field the type of the key it refers to, or `Option` of it"
)]
pub trait ForeignKey<K> {
    /// Returns the key, or `None` when the field holds no key.
    fn key(&self) -> Option<&K>;

    #[doc(hidden)]
    fn __from_key(key: K) -> Self;
}

impl<K> ForeignKey<K> for K {
    fn key(&self) -> Option<&K> {
        Some(self)
    }

    fn __from_key(key: K) -> Self {
        key
    }
}

impl<K> ForeignKey<K> for Option<K> {
    fn key(&self) -> Option<&K> {
        self.as_ref()
    }

    fn __from_key(key: K) -> Self {
        Some(key)
    }
}

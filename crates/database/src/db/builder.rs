//! Queries you build clause by clause, which compile to an [`Query`](crate::db::Query) for
//! the connection's driver.

mod compile;
mod execute;
mod expr;
mod internals;
mod model;

use std::fmt;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;

use super::Connection;

pub use self::compile::Sql;
pub(crate) use self::compile::{Fragment, Parameters, PendingVector, render, search_language, sql_name, vector_text};
pub use self::execute::{IntoRows, IntoUpdates, MultipleRecordsFound, RecordNotFound};
pub(crate) use self::expr::borrowed_exprs;
pub use self::expr::{
    Condition, Direction, Expr, InOrderOfColumn, IntoColumn, IntoCondition, IntoExpr, IntoList, IntoSelections,
    IntoVector, Operator, Order, OrderColumn, Raw, Search, Selection, Source, Values, Vector, all, any, any_present,
    col, excluded, exists, expr, random, search, vector,
};
pub use self::internals::{BuilderInternals, ColumnTest, ConditionInternals, ExprInternals, OrderInternals, Test};
pub(crate) use self::model::{Creates, Entries, InlineColumn, Loader, Timestamps};

pub(crate) use self::expr::{ColumnName, ExprKind, Requalify, SourceKind, row_number};

/// Start a query on a table of the default connection.
///
/// The query resolves its connection when it runs, not when you build it. It therefore runs on
/// the connection that `db::using_connection` selects, and inside any transaction that is open at
/// that point.
///
/// ```no_run
/// # async fn example() -> laravel::Result<()> {
/// use laravel::db::{self, col};
///
/// #[derive(db::FromRow)]
/// struct User {
///     id: i64,
///     name: String,
/// }
///
/// let users: Vec<User> = db::table("users")
///     .filter(col("active").eq(true) & col("votes").gt(100))
///     .order_by(col("created_at").desc())
///     .limit(10)
///     .get()
///     .await?;
/// # Ok(()) }
/// ```
pub fn table(source: impl Into<Source>) -> Builder {
    Builder::new(On::Default, source.into())
}

/// Use a query as a table named `alias`, which you may pass to [`table`] or to a join.
///
/// ```
/// use laravel::db::{self, col};
///
/// let latest = db::table("posts")
///     .select(("user_id", col("created_at").max().alias("last_posted_at")))
///     .group_by(["user_id"]);
///
/// let authors = db::table("users")
///     .join(db::sub(latest, "latest"), col("latest.user_id").eq(col("users.id")));
/// ```
pub fn sub<M>(query: Builder<M>, alias: impl Into<String>) -> Source {
    Source(SourceKind::Subquery {
        query: Arc::new(query.select),
        alias: alias.into(),
    })
}

/// Combine the rows of `queries` and remove duplicate rows.
///
/// Each query keeps its own ordering, limit, and offset. The clauses you add to the union apply
/// to the combined rows. A union with no queries fails when it runs.
///
/// The queries must select the same number of columns. When they are model queries, the union
/// returns models and loads the relations of the first query.
///
/// ```
/// use laravel::db::{self, col};
///
/// let no_first_name = db::table("users").filter(col("first_name").is_null());
/// let no_last_name = db::table("users").filter(col("last_name").is_null());
///
/// let users = db::union([no_first_name, no_last_name]).order_by("id");
/// ```
pub fn union<M>(queries: impl IntoIterator<Item = Builder<M>>) -> Builder<M> {
    combine(queries, false)
}

/// Combine the rows of `queries`, keeping duplicate rows. Otherwise it works as [`union`] does.
///
/// ```
/// use laravel::db::{self, col};
///
/// let largest = db::table("orders").order_by(col("total").desc()).limit(3);
/// let smallest = db::table("orders").order_by("total").limit(3);
///
/// let extremes = db::union_all([largest, smallest]);
/// ```
pub fn union_all<M>(queries: impl IntoIterator<Item = Builder<M>>) -> Builder<M> {
    combine(queries, true)
}

fn combine<M>(queries: impl IntoIterator<Item = Builder<M>>, all: bool) -> Builder<M> {
    let mut queries = queries.into_iter();
    let Some(first) = queries.next() else {
        return Builder::new(
            On::Default,
            Source(SourceKind::Union {
                all,
                queries: Vec::new(),
            }),
        );
    };
    let mut selects = vec![Arc::new(first.select.clone())];
    selects.extend(queries.map(|query| Arc::new(query.select)));

    first.reading(Source(SourceKind::Union { all, queries: selects }))
}

impl Connection {
    /// Start a [query builder](Builder) on a table of this connection.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// let signups = db::connection("reporting")?
    ///     .table("events")
    ///     .filter(col("kind").eq("signup"))
    ///     .count()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn table(&self, source: impl Into<Source>) -> Builder {
        Builder::new(On::Connection(self.clone()), source.into())
    }
}

/// A query you build clause by clause and run with a method such as [`get`](Self::get),
/// [`first`](Self::first), or [`update`](Self::update).
///
/// Each clause method takes the query by value and returns the changed query. The methods that
/// run a query borrow it, so you may count a query's rows and then fetch them with the same
/// query. A query owns its values, which makes it `Send` and `'static`. You may store a query,
/// return it from a function, or clone it to build several different queries from it. The future
/// that runs a query doesn't borrow the query.
///
/// `M` is the model a query returns, such as `User` for `User::query()`. A query from
/// [`db::table`](table) has no model, so each method that runs it maps the rows into the type
/// that method names.
#[must_use = "a query does nothing until it runs"]
pub struct Builder<M = ()> {
    #[doc(hidden)]
    pub on: On,
    pub(crate) select: Select,
    use_write_connection: bool,
    /// The application call site that queries report, when it isn't where the query runs.
    called_at: Option<&'static Location<'static>>,
    /// The relations that a model query loads into the models it returns.
    pub(crate) eager: Vec<Arc<dyn Loader<M>>>,
    /// The columns that `create` through this query sets, such as a relation's foreign key.
    pub(crate) creates: Creates<M>,
    /// The model's timestamp columns, which `update` and `upsert` set when the values don't.
    pub(crate) timestamps: Timestamps,
    /// The table whose columns a model query returns, which its aggregates count distinct rows of.
    pub(crate) model_table: Option<&'static str>,
    model: PhantomData<fn() -> M>,
}

impl<M> Clone for Builder<M> {
    fn clone(&self) -> Self {
        Self {
            eager: self.eager.clone(),
            creates: self.creates.clone(),
            timestamps: self.timestamps,
            model_table: self.model_table,
            ..self.retyped()
        }
    }
}

impl<M> fmt::Debug for Builder<M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Builder")
            .field("on", &self.on)
            .field("select", &self.select)
            .field("use_write_connection", &self.use_write_connection)
            .finish()
    }
}

/// Where a query runs.
#[derive(Clone, Debug)]
pub enum On {
    /// Resolve the default connection when the query runs.
    Default,
    /// Resolve the named connection when the query runs.
    Named(String),
    Connection(Connection),
}

impl On {
    /// The connection, resolved now, so the default connection and scoped overrides apply.
    pub(crate) fn connection(&self) -> crate::Result<Connection> {
        match self {
            Self::Default => crate::db::default_connection(),
            Self::Named(name) => crate::db::connection(name),
            Self::Connection(connection) => Ok(connection.clone()),
        }
    }
}

/// The statement tree of a select. Writes use its source and filter.
#[derive(Clone, Debug)]
pub(crate) struct Select {
    pub(crate) distinct: bool,
    /// Empty means `*`.
    pub(crate) columns: Vec<Selection>,
    pub(crate) from: Source,
    pub(crate) joins: Vec<Join>,
    /// A conjunction. Nothing appends an `or` at this level.
    pub(crate) filter: Vec<Condition>,
    pub(crate) group_by: Vec<Expr>,
    pub(crate) having: Vec<Condition>,
    pub(crate) order_by: Vec<Order>,
    pub(crate) limit: Option<u64>,
    pub(crate) offset: Option<u64>,
    pub(crate) lock: Option<Lock>,
}

#[derive(Clone, Debug)]
pub(crate) struct Join {
    pub(crate) source: Source,
    pub(crate) kind: JoinKind,
}

#[derive(Clone, Debug)]
pub(crate) enum JoinKind {
    Inner(Condition),
    Left(Condition),
    Right(Condition),
    Cross,
}

/// A row lock: how strongly it locks, what it does with rows another transaction has locked, and
/// the tables whose rows it locks.
#[derive(Clone, Debug)]
pub(crate) struct Lock {
    pub(crate) strength: Strength,
    pub(crate) wait: Wait,
    /// Empty means every table of the query.
    pub(crate) tables: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Strength {
    Update,
    NoKeyUpdate,
    Share,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Wait {
    /// Wait until the other transaction ends.
    Block,
    /// Fail at once.
    Fail,
    /// Leave the locked rows out of the result.
    SkipLocked,
}

impl Lock {
    const fn new(strength: Strength) -> Self {
        Self {
            strength,
            wait: Wait::Block,
            tables: Vec::new(),
        }
    }
}

impl Select {
    /// Whether the query only reads its source's rows, so a union compiles without a derived table.
    pub(crate) fn only_reads_from(&self) -> bool {
        !self.distinct
            && self.columns.is_empty()
            && self.joins.is_empty()
            && self.filter.is_empty()
            && self.group_by.is_empty()
            && self.having.is_empty()
    }

    fn new(from: Source) -> Self {
        Self {
            distinct: false,
            columns: Vec::new(),
            from,
            joins: Vec::new(),
            filter: Vec::new(),
            group_by: Vec::new(),
            having: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            lock: None,
        }
    }
}

/// Methods of queries that map rows themselves, rather than into a model.
impl Builder {
    /// Replace the selected columns.
    ///
    /// A string names a column and may give it an alias, as in `["id", "users.name as author"]`.
    /// To mix column names and expressions, pass a tuple, such as
    /// `("user_id", col("votes").sum().alias("total"))`.
    ///
    /// A model query has no `select`, because a model needs every column.
    pub fn select(mut self, columns: impl IntoSelections) -> Self {
        self.select.columns = columns.into_selections();
        self
    }

    /// Add columns to the selection.
    ///
    /// When the query selects no columns yet, an added subquery keeps every column of the table,
    /// so `add_select([posts.alias("posts_count")])` reads each row along with its post count. Added
    /// columns and expressions replace the `*` instead.
    ///
    /// A model query has no `add_select`, because a model reads only its own columns. A model's
    /// relation fields hold the values that `with_count`, `with_sum`, and the other `with_*`
    /// aggregate methods compute. To read other values, map the rows into a
    /// [`FromRow`](super::FromRow) type instead.
    pub fn add_select(mut self, columns: impl IntoSelections) -> Self {
        let columns = columns.into_selections();
        // A subquery is a column added to a row, so the row keeps the columns `*` selected...
        if self.select.columns.is_empty() && columns.iter().any(|item| matches!(item.expr.0, ExprKind::Subquery(_))) {
            let all = self
                .select
                .from
                .qualifier()
                .map_or_else(|| "*".into(), |table| format!("{table}.*"));
            self.select.columns.push(col(all).into());
        }
        self.select.columns.extend(columns);
        self
    }
}

impl<M> Builder<M> {
    #[doc(hidden)]
    pub fn new(on: On, from: Source) -> Self {
        Self::from_select(on, Select::new(from), false, None)
    }

    fn from_select(
        on: On,
        select: Select,
        use_write_connection: bool,
        called_at: Option<&'static Location<'static>>,
    ) -> Self {
        Self {
            on,
            select,
            use_write_connection,
            called_at,
            eager: Vec::new(),
            creates: Creates::default(),
            timestamps: Timestamps::default(),
            model_table: None,
            model: PhantomData,
        }
    }

    /// This query with another model type, such as `Builder<()>` to map a model's rows. It loads no
    /// relations and creates no rows.
    pub(crate) fn retyped<N>(&self) -> Builder<N> {
        Builder::from_select(
            self.on.clone(),
            self.select.clone(),
            self.use_write_connection,
            self.called_at,
        )
    }

    pub(crate) fn into_untyped(self) -> Builder {
        Builder::from_select(self.on, self.select, self.use_write_connection, self.called_at)
    }

    /// Apply an untyped query's connection and clauses while keeping this query's model settings.
    pub(crate) fn map_select(mut self, f: impl FnOnce(Builder) -> Builder) -> Self {
        let untyped = Builder::from_select(self.on, self.select, self.use_write_connection, self.called_at);
        let result = f(untyped);
        self.on = result.on;
        self.select = result.select;
        self
    }

    /// A query of `from` on this query's connection, with none of this query's clauses.
    pub(crate) fn reading(&self, from: impl Into<Source>) -> Self {
        let mut query = self.clone();
        query.select = Select::new(from.into());
        query
    }

    /// A query of this query's rows, as a subquery under `alias`, on the same connection.
    pub(crate) fn wrapped(&self, alias: &str) -> Self {
        self.reading(sub(self.clone(), alias))
    }

    /// Where the queries this runs report that they were called.
    #[track_caller]
    pub(crate) fn call_site(&self) -> &'static Location<'static> {
        match self.called_at {
            Some(location) => location,
            None => Location::caller(),
        }
    }

    /// Report `location` as the call site of the queries this runs, for queries that run after an `.await`.
    pub(crate) const fn called_at(mut self, location: &'static Location<'static>) -> Self {
        self.called_at = Some(location);
        self
    }

    /// Select this query's single value under a name, as a column of an outer query.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let posts = db::table("posts")
    ///     .select([col("*").count()])
    ///     .filter(col("posts.user_id").eq(col("users.id")));
    ///
    /// let users = db::table("users").select(("name", posts.alias("posts_count")));
    /// ```
    pub fn alias(self, alias: impl Into<String>) -> Selection {
        self.into_expr().alias(alias)
    }

    /// Order an outer query by this query's single value, smallest first.
    pub fn asc(self) -> Order {
        self.into_expr().asc()
    }

    /// Order an outer query by this query's single value, largest first.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let last_login = db::table("logins")
    ///     .select([col("created_at").max()])
    ///     .filter(col("logins.user_id").eq(col("users.id")));
    ///
    /// let users = db::table("users").order_by(last_login.desc());
    /// ```
    pub fn desc(self) -> Order {
        self.into_expr().desc()
    }

    /// Return only distinct rows.
    pub fn distinct(mut self) -> Self {
        self.select.distinct = true;
        self
    }

    /// Add an `inner join` on `source`, which keeps only the rows that match `on`.
    ///
    /// `on` may be any condition. It may compare two columns, compare a column with a value, or
    /// group several conditions.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let query = db::table("users")
    ///     .join("contacts as c", col("c.user_id").eq(col("users.id")) & col("c.kind").eq("primary"));
    /// ```
    pub fn join(self, source: impl Into<Source>, on: impl Into<Condition>) -> Self {
        self.push_join(source.into(), JoinKind::Inner(on.into()))
    }

    /// Add a `left join` on `source`, which keeps every row of the query and fills the joined
    /// columns with NULL where no row matches `on`.
    pub fn left_join(self, source: impl Into<Source>, on: impl Into<Condition>) -> Self {
        self.push_join(source.into(), JoinKind::Left(on.into()))
    }

    /// Add a `right join` on `source`, which keeps every row of `source` and fills the query's
    /// columns with NULL where no row matches `on`.
    pub fn right_join(self, source: impl Into<Source>, on: impl Into<Condition>) -> Self {
        self.push_join(source.into(), JoinKind::Right(on.into()))
    }

    /// Add a `cross join` on `source`, which pairs every row of the query with every row of
    /// `source`.
    pub fn cross_join(self, source: impl Into<Source>) -> Self {
        self.push_join(source.into(), JoinKind::Cross)
    }

    fn push_join(mut self, source: Source, kind: JoinKind) -> Self {
        self.select.joins.push(Join { source, kind });
        self
    }

    /// Keep the rows that meet `condition`.
    ///
    /// Each call adds its condition with `and`. An `|` inside one call's condition never regroups
    /// the conditions of other calls. Passing `None` adds no condition.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let role: Option<&str> = Some("admin");
    /// let query = db::table("users")
    ///     .filter(col("status").eq("featured") | col("votes").ge(50))
    ///     .filter(role.map(|role| col("role").eq(role)));
    /// ```
    pub fn filter(mut self, condition: impl IntoCondition) -> Self {
        self.select.filter.extend(condition.into_condition());
        self
    }

    /// Group the rows by columns or expressions.
    pub fn group_by(mut self, columns: impl IntoIterator<Item: IntoColumn>) -> Self {
        self.select
            .group_by
            .extend(columns.into_iter().map(IntoColumn::into_column));
        self
    }

    /// Keep the groups that meet `condition`, such as `col("*").count().gt(10)`.
    pub fn having(mut self, condition: impl IntoCondition) -> Self {
        self.select.having.extend(condition.into_condition());
        self
    }

    /// Order the rows by a column name in ascending order, or by an expression with a direction,
    /// such as `col("created_at").desc()`. Each call adds to the existing ordering.
    pub fn order_by(mut self, order: impl Into<Order>) -> Self {
        self.select.order_by.push(order.into());
        self
    }

    /// Order the rows by `column`, newest first.
    ///
    /// On a [`db::table`](super::table) query, `column` is a column name or an expression, such as
    /// `col(..)` or `db::raw!(..)`. On a model query, it is a column of the model or of a join row,
    /// such as `Post::created_at`, as [`OrderColumn`] describes. Each call adds to the existing
    /// ordering, as [`order_by`](Self::order_by) does.
    ///
    /// ```no_run
    /// # use laravel::model::model;
    /// # #[model] pub struct Post { pub id: i64, pub created_at: laravel::time::Timestamp }
    /// use laravel::db;
    ///
    /// let logins = db::table("logins").latest("created_at").limit(10);
    /// let posts = Post::query().latest(Post::created_at);
    /// ```
    pub fn latest(self, column: impl OrderColumn<M>) -> Self {
        self.order_by(column.__order(Direction::Desc))
    }

    /// Order the rows by `column`, oldest first. `column` takes the same forms as it does for
    /// [`latest`](Self::latest).
    pub fn oldest(self, column: impl OrderColumn<M>) -> Self {
        self.order_by(column.__order(Direction::Asc))
    }

    /// Order the rows by the position of their `column` value in `values`. Rows whose value isn't
    /// in the list come last.
    ///
    /// The values bind as parameters. A model column accepts only values of its own type, as
    /// [`InOrderOfColumn`] describes. A `None` value matches NULL, and an empty list adds no
    /// ordering. `cursor_paginate` and union queries can't order by the list.
    ///
    /// ```
    /// use laravel::db;
    ///
    /// let orders = db::table("orders").in_order_of("status", ["shipped", "delivered", "cancelled"]);
    /// ```
    pub fn in_order_of<V: IntoExpr>(
        mut self,
        column: impl InOrderOfColumn<V>,
        values: impl IntoIterator<Item = V>,
    ) -> Self {
        let column = column.__into_column();
        let matches: Vec<Condition> = values.into_iter().map(|value| column.clone().eq(value)).collect();
        if !matches.is_empty() {
            self.select.order_by.push(Expr(ExprKind::Sequence(matches)).asc());
        }
        self
    }

    /// Remove every ordering, so that later `order_by` calls start a new ordering.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let newest = db::table("posts").order_by(col("created_at").desc());
    /// let by_title = newest.clone().unordered().order_by("title");
    /// ```
    pub fn unordered(mut self) -> Self {
        self.select.order_by.clear();
        self
    }

    /// Return at most `limit` rows.
    pub const fn limit(mut self, limit: u64) -> Self {
        self.select.limit = Some(limit);
        self
    }

    /// Skip the first `offset` rows.
    pub const fn offset(mut self, offset: u64) -> Self {
        self.select.offset = Some(offset);
        self
    }

    /// Remove the limit, so that the query returns every row after its offset, if it has one.
    /// [`without_offset`](Self::without_offset) removes the offset. A later `limit` call sets a
    /// new limit.
    ///
    /// ```
    /// use laravel::db;
    ///
    /// let first_page = db::table("posts").order_by("id").for_page(1, 15);
    /// let every_post = first_page.without_limit().without_offset();
    /// ```
    pub const fn without_limit(mut self) -> Self {
        self.select.limit = None;
        self
    }

    /// Remove the offset, so that the query starts at the first row again.
    pub const fn without_offset(mut self) -> Self {
        self.select.offset = None;
        self
    }

    /// Return page `page`, with `per_page` rows on each page. Pages start at 1, and page 0 returns
    /// the same rows as page 1.
    pub const fn for_page(self, page: u64, per_page: u64) -> Self {
        self.offset(page.saturating_sub(1).saturating_mul(per_page))
            .limit(per_page)
    }

    /// Lock the selected rows for update until the transaction ends. A locking query reads from
    /// the write connection. SQLite has no row locks, so the query leaves the clause out there.
    pub fn lock_for_update(self) -> Self {
        self.lock(Strength::Update)
    }

    /// Lock the selected rows for an update that doesn't change their keys, until the transaction
    /// ends. Other transactions can't write or lock the rows, but they can still insert rows whose
    /// foreign keys reference them, which [`lock_for_update`](Self::lock_for_update) blocks.
    ///
    /// Only PostgreSQL has this lock. MySQL and MariaDB lock the rows for update instead, and
    /// SQLite leaves the clause out. A locking query reads from the write connection.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let customer = db::table("customers").filter(col("id").eq(1)).lock_for_no_key_update();
    /// ```
    pub fn lock_for_no_key_update(self) -> Self {
        self.lock(Strength::NoKeyUpdate)
    }

    /// Lock the selected rows against writes by other transactions until the transaction ends. A
    /// locking query reads from the write connection. On SQLite, the query leaves the clause out.
    pub fn shared_lock(self) -> Self {
        self.lock(Strength::Share)
    }

    /// Lock only the rows of `tables`, instead of the rows of every table the query joins.
    ///
    /// Name each table by its alias, or by its name without a schema when it has no alias. An empty
    /// list locks the rows of every table.
    ///
    /// `lock_only` changes the query's existing lock. If the query has no lock, it locks the rows
    /// for update. It needs MySQL 8.0 or later. MariaDB can't limit a lock to some tables, so it
    /// locks the rows of every table.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let order = db::table("orders as o")
    ///     .join("customers as c", col("c.id").eq(col("o.customer_id")))
    ///     .filter(col("o.id").eq(1))
    ///     .lock_for_update()
    ///     .lock_only(["o"]);
    /// ```
    pub fn lock_only(self, tables: impl IntoIterator<Item: Into<String>>) -> Self {
        let tables = tables.into_iter().map(Into::into).collect();
        self.change_lock(|lock| lock.tables = tables)
    }

    /// Leave out the rows that another transaction has locked instead of waiting for them, so
    /// that several workers can each claim different rows.
    ///
    /// `skip_locked` changes the query's existing lock. If the query has no lock, it locks the
    /// rows for update. It needs MySQL 8.0 or later, or MariaDB 10.6 or later.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let next_job = db::table("jobs")
    ///     .filter(col("reserved_at").is_null())
    ///     .order_by("id")
    ///     .limit(1)
    ///     .skip_locked();
    /// ```
    pub fn skip_locked(self) -> Self {
        self.change_lock(|lock| lock.wait = Wait::SkipLocked)
    }

    /// Fail at once when another transaction has locked a selected row, instead of waiting for the
    /// lock.
    ///
    /// `no_wait` changes the query's existing lock. If the query has no lock, it locks the rows
    /// for update. It needs MySQL 8.0 or later, or MariaDB 10.3 or later.
    pub fn no_wait(self) -> Self {
        self.change_lock(|lock| lock.wait = Wait::Fail)
    }

    fn lock(mut self, strength: Strength) -> Self {
        self.select.lock = Some(Lock::new(strength));
        self
    }

    /// Change the query's lock, which locks the rows for update when the query had none.
    fn change_lock(mut self, change: impl FnOnce(&mut Lock)) -> Self {
        change(self.select.lock.get_or_insert_with(|| Lock::new(Strength::Update)));
        self
    }

    /// Keep the rows whose vector `column` has a cosine similarity of at least `min_similarity` to
    /// `embedding`, and order them from most to least similar.
    ///
    /// The similarity is 1 minus the [cosine distance](Expr::cosine_distance), so a similarity of
    /// 1 means the vectors point in the same direction. The query runs on PostgreSQL with the
    /// pgvector extension and on MariaDB 11.7 or later. `embedding` must have as many dimensions as
    /// the column. If it doesn't, PostgreSQL fails the query and MariaDB returns no rows.
    ///
    /// ```
    /// use laravel::db;
    ///
    /// let embedding: Vec<f32> = vec![0.12, -0.53, 0.88];
    /// let documents = db::table("documents").similar_to("embedding", &embedding, 0.4).limit(10);
    /// ```
    pub fn similar_to(self, column: impl IntoColumn, embedding: impl IntoVector, min_similarity: f64) -> Self {
        let distance = column.into_column().cosine_distance(embedding);
        self.filter(distance.clone().le(1.0 - min_similarity))
            .order_by(distance)
    }

    /// Apply `clauses` to this query, such as a reusable scope function.
    ///
    /// ```
    /// use laravel::db::{self, Builder, col};
    ///
    /// fn popular(query: Builder) -> Builder {
    ///     query.filter(col("votes").ge(100)).order_by(col("votes").desc())
    /// }
    ///
    /// let posts = db::table("posts").scope(popular).limit(10);
    /// ```
    pub fn scope(self, clauses: impl FnOnce(Self) -> Self) -> Self {
        clauses(self)
    }

    /// Apply `clauses` when `condition` holds.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let newest_first = true;
    /// let query = db::table("posts").when(newest_first, |query| {
    ///     query.order_by(col("created_at").desc())
    /// });
    /// ```
    pub fn when(self, condition: bool, clauses: impl FnOnce(Self) -> Self) -> Self {
        if condition { clauses(self) } else { self }
    }

    /// Apply `clauses` when `value` is `Some`, passing them the value inside it.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let per_page: Option<u64> = Some(25);
    /// let query = db::table("posts").when_some(per_page, |query, per_page| query.limit(per_page));
    /// ```
    pub fn when_some<V>(self, value: Option<V>, clauses: impl FnOnce(Self, V) -> Self) -> Self {
        match value {
            Some(value) => clauses(self, value),
            None => self,
        }
    }

    /// Run the query on the connection named `name`. The query resolves the connection when it
    /// runs, and fails then if the application defines no connection with that name.
    ///
    /// ```
    /// use laravel::db::{self, col};
    ///
    /// let signups = db::table("events").connection("reporting").filter(col("kind").eq("signup"));
    /// ```
    pub fn connection(mut self, name: impl Into<String>) -> Self {
        self.on = On::Named(name.into());
        self
    }

    /// Read from the write connection, for reads that must see writes made earlier in the same
    /// request.
    pub const fn use_write_connection(mut self) -> Self {
        self.use_write_connection = true;
        self
    }

    /// Whether this query routes reads to the write connection.
    pub(crate) const fn uses_write_connection(&self) -> bool {
        self.use_write_connection || self.select.lock.is_some()
    }
}

/// Build [`Values`] from `column: value` pairs.
///
/// Each key is a column name, or a string that names a JSON path, such as `"options->theme"`.
/// Each value may be anything that converts into an expression, so `votes: col("votes") + 1`
/// increments the column.
///
/// ```
/// use laravel::db::{self, col};
///
/// let row = db::values! { name: "Taylor", votes: 0 };
/// let changes = db::values! { votes: col("votes") + 1, "options->theme": "dark" };
/// ```
#[macro_export]
#[doc(hidden)]
macro_rules! __db_values {
    (@key $key:ident) => {{
        // A raw identifier such as `r#type` names the column `type`.
        let key = ::std::stringify!($key);
        key.strip_prefix("r#").unwrap_or(key)
    }};
    (@key $key:literal) => {
        $key
    };
    ($($key:tt : $value:expr),* $(,)?) => {
        $crate::db::Values::new() $(.set($crate::__db_values!(@key $key), $value))*
    };
}

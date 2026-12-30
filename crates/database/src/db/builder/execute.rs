//! The methods that run a query, which read rows, compute aggregates, stream results, and write
//! rows.

use std::collections::HashSet;
use std::panic::Location;
use std::sync::Arc;

use futures_util::TryStreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;

use super::compile::{Conflict, Returning, Sql, Statement, compile, whole_table};
use super::expr::{
    Aggregate, ColumnName, ColumnRef, Condition, Direction, Expr, ExprKind, IntoColumn, IntoExpr, Order, Selection,
    Source, SourceKind, Values, col,
};
use super::{Builder, On, Select, Timestamps};
use crate::Result;
use crate::db::identifier::push_quoted;
use crate::db::{AssertSqlSafe, Connection, Decode, Driver, FromRow, Query, Row, RowReader, Value, read};
use crate::error::ErrorInternals as _;

/// The error a query returns when it needs a row and no row matches, such as [`Builder::sole`].
///
/// When a handler returns this error, the response has status 404.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, crate::errors::Status)]
#[error("No query results.")]
#[status(404)]
pub struct RecordNotFound;

/// The error a query returns when it needs exactly one row and several rows match, such as
/// [`Builder::sole`].
///
/// When a handler returns this error, the response has status 500.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, crate::errors::Status)]
#[error("several records match the query")]
#[status(500)]
pub struct MultipleRecordsFound;

/// A query's connection and the application's call site, captured before the first `.await`.
pub(super) struct Execution {
    connection: Connection,
    location: &'static Location<'static>,
    use_write_connection: bool,
}

impl Execution {
    /// Expand stars in place in the select list, keeping the source and order of each column.
    /// Preparing `source.*` asks the driver for its names without executing the select.
    pub(super) async fn expanded_columns(&self, select: &Select) -> Result<Vec<Selection>> {
        let mut probe = Select::new(select.from.clone());
        probe.joins.clone_from(&select.joins);
        let mut expanded = Vec::new();
        let implicit = [Selection::from("*")];
        let columns = if select.columns.is_empty() {
            &implicit[..]
        } else {
            &select.columns
        };
        for item in columns {
            let ExprKind::Column(ColumnRef {
                qualifiers,
                name: ColumnName::Star,
            }) = &item.expr.0
            else {
                expanded.push(item.clone());
                continue;
            };
            let sources = if qualifiers.is_empty() {
                std::iter::once(&select.from)
                    .chain(select.joins.iter().map(|join| &join.source))
                    .map(|source| {
                        source
                            .qualifier()
                            .map(|name| name.split('.').map(str::to_owned).collect())
                            .ok_or_else(|| {
                                crate::error::fail(
                                    "can't expand `*` from a raw source; select its qualified columns instead",
                                )
                                .at(self.location)
                            })
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                vec![qualifiers.clone()]
            };
            for qualifiers in sources {
                let column = |name| {
                    Expr(ExprKind::Column(ColumnRef {
                        qualifiers: qualifiers.clone(),
                        name,
                    }))
                };
                probe.columns = vec![column(ColumnName::Star).into()];
                let names = self.query(Statement::Select(&probe)).column_names().await?;
                expanded.extend(
                    names
                        .into_iter()
                        .map(|name| Selection::from(column(ColumnName::Named(name)))),
                );
            }
        }
        Ok(expanded)
    }

    fn query(&self, statement: Statement<'_>) -> Query<'static> {
        let sql = match compile(self.connection.driver(), statement) {
            Ok(sql) => sql,
            Err(error) => return Query::failed(error.at(self.location)),
        };
        let mut query = self.connection.query(AssertSqlSafe(sql.text)).at(self.location);
        for value in sql.bindings {
            query = query.bind(value);
        }
        if !sql.pending_vectors.is_empty() {
            query = query.with_pending_vectors(sql.pending_vectors);
        }
        if self.use_write_connection {
            query = query.use_write_connection();
        }

        query
    }
}

#[track_caller]
fn require_row<T>(query: impl Future<Output = Result<Option<T>>>) -> impl Future<Output = Result<T>> {
    let location = Location::caller();
    async move {
        query
            .await?
            .ok_or_else(|| crate::Error::from(RecordNotFound).at(location))
    }
}

impl Builder {
    /// Run the query and map every row with [`FromRow`].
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
    /// let users: Vec<User> = db::table("users").filter(col("active").eq(true)).get().await?;
    /// let names: Vec<String> = db::table("users").select(["name"]).get().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when a row
    /// doesn't map into `T`.
    #[track_caller]
    pub fn get<T: FromRow>(&self) -> impl Future<Output = Result<Vec<T>>> + use<T> {
        let query = self.prepare(Statement::Select(&self.select));
        async move { query.select_as::<T>().await }
    }

    /// Run the query and return the first row, or `None` when no row matches.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when a row
    /// doesn't map into `T`.
    #[track_caller]
    pub fn first<T: FromRow>(&self) -> impl Future<Output = Result<Option<T>>> + use<T> {
        let query = self.prepare(Statement::Select(&self.limited(1)));
        async move { query.select_one_as::<T>().await }
    }

    /// Return the first matching row or a 404 error.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// # use laravel::db::{self, col};
    /// # #[derive(db::FromRow)] struct User { id: i64 }
    /// let user: User = db::table("users").filter(col("active").eq(true)).first_or_fail().await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails with [`RecordNotFound`] when no row matches. Propagates errors from [`first`](Self::first).
    #[track_caller]
    pub fn first_or_fail<T: FromRow>(&self) -> impl Future<Output = Result<T>> + use<T> {
        require_row(self.first())
    }

    /// Run the query and return the row whose `id` column equals `id`, or `None` when no row has
    /// that `id`.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// # use laravel::db;
    /// # #[derive(db::FromRow)] struct User { id: i64 }
    /// let user: Option<User> = db::table("users").find(42).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when a row
    /// doesn't map into `T`.
    #[track_caller]
    pub fn find<T: FromRow + Send + 'static>(&self, id: impl IntoExpr) -> BoxFuture<'static, Result<Option<T>>> {
        let mut query = self.limited(1);
        query.filter.push(col("id").eq(id));
        let query = self.prepare(Statement::Select(&query));
        Box::pin(async move { query.select_one_as::<T>().await })
    }

    /// Return the matching row with the given `id` or a 404 error.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// # use laravel::db;
    /// # #[derive(db::FromRow)] struct User { id: i64 }
    /// let user: User = db::table("users").find_or_fail(42).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails with [`RecordNotFound`] when no row matches. Propagates errors from [`find`](Self::find).
    #[track_caller]
    pub fn find_or_fail<T: FromRow + Send + 'static>(
        &self,
        id: impl IntoExpr,
    ) -> impl Future<Output = Result<T>> + 'static {
        require_row(self.find(id))
    }

    /// Run the query and return the only matching row.
    ///
    /// # Errors
    /// Fails with [`RecordNotFound`] when no row matches, which responds with a 404, and with
    /// [`MultipleRecordsFound`] when several rows match, which responds with a 500. To tell them
    /// apart, check `error.is::<db::RecordNotFound>()`. Also fails when the query's connection
    /// can't be resolved, when the query fails, or when the row doesn't map into `T`.
    #[track_caller]
    pub fn sole<T: FromRow>(&self) -> impl Future<Output = Result<T>> + use<T> {
        let location = Location::caller();
        let query = self.prepare(Statement::Select(&self.limited(2)));
        async move {
            let mut rows = query.select_as::<T>().await?;
            match (rows.pop(), rows.is_empty()) {
                (Some(row), true) => Ok(row),
                (None, _) => Err(crate::Error::from(RecordNotFound).at(location)),
                (Some(_), false) => Err(crate::Error::from(MultipleRecordsFound).at(location)),
            }
        }
    }

    /// Run the query and return one column of the first row, or `None` when no row matches or the
    /// value is NULL.
    ///
    /// If the query's select already returns `column`, such as under an alias, the query keeps
    /// its select. Otherwise it selects only `column`.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// let email: Option<String> = db::table("users")
    ///     .filter(col("name").eq("Taylor"))
    ///     .value("email")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when the value
    /// doesn't decode into `T`.
    #[track_caller]
    pub fn value<T: Decode + Send + 'static>(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Option<T>>> {
        let values = self.clone().limit(1).pluck::<Option<T>>(column);
        Box::pin(async move { Ok(values.await?.into_iter().next().flatten()) })
    }

    /// Run the query and return one column of every row. Use `Option<T>` when the column can be
    /// NULL.
    ///
    /// If the query's select already returns `column`, such as under an alias, the query keeps
    /// its select. Otherwise it selects only `column`.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// let titles: Vec<String> = db::table("posts")
    ///     .filter(col("featured").eq(true))
    ///     .pluck("title")
    ///     .await?;
    ///
    /// let headlines: Vec<String> = db::table("posts")
    ///     .select([db::raw!("upper(title)").alias("headline")])
    ///     .pluck("headline")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when the value
    /// doesn't decode into `T`.
    #[track_caller]
    pub fn pluck<T: Decode + Send + 'static>(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Vec<T>>> {
        let column = Selection::from(column.into_column());
        let mut query = self.select.clone();
        if let Some((index, name)) = self.pluck_column(&column) {
            let location = Location::caller();
            if name.is_none() {
                query.columns[index].expr = column.expr;
            }
            // A star or raw select before a qualified column can expand to several result columns...
            let read_last = name.is_none() && query.columns[..index].iter().any(|item| item.output_name().is_none());
            if read_last {
                query.columns.push(query.columns[index].clone());
            }
            let query = self.prepare(Statement::Select(&query));
            return Box::pin(async move {
                let rows = query.select().await?;
                rows.iter()
                    .map(|row| {
                        match &name {
                            Some(name) => row.try_get::<T>(name.as_str()),
                            None if read_last => row.try_get::<T>(row.len() - 1),
                            None => row.try_get::<T>(index),
                        }
                        .map_err(|error| error.at(location))
                    })
                    .collect()
            });
        }
        query.columns = vec![column];
        let query = self.prepare(Statement::Select(&query));
        Box::pin(async move { query.select_as::<T>().await })
    }

    fn pluck_column(&self, column: &Selection) -> Option<(usize, Option<String>)> {
        let ExprKind::Column(requested) = &column.expr.0 else {
            return None;
        };
        let name = requested.named()?;
        let by_name = requested.qualifiers.is_empty();
        let index = selected_column(&self.select.columns, requested)?;
        Some((index, by_name.then(|| name.to_owned())))
    }
}

/// Non-generic borrowed view of `Builder<M>`'s model-independent fields, so every SQL preparation
/// and execution routine compiles once in `laravel-rust-database` instead of once per model `M`.
#[derive(Clone, Copy)]
struct QueryRef<'a> {
    on: &'a On,
    select: &'a Select,
    use_write_connection: bool,
    location: &'static Location<'static>,
    timestamps: Timestamps,
    model_table: Option<&'static str>,
}

impl QueryRef<'_> {
    fn execution(&self) -> Result<Execution> {
        Ok(Execution {
            connection: self.on.connection()?,
            location: self.location,
            use_write_connection: self.use_write_connection,
        })
    }

    fn prepare(&self, statement: Statement<'_>) -> Query<'static> {
        match self.execution() {
            Ok(execution) => execution.query(statement),
            Err(error) => Query::failed(error),
        }
    }

    fn page_key_position(&self, key: &Expr) -> BoxFuture<'static, Result<Option<usize>>> {
        let ExprKind::Column(key) = &key.0 else {
            return Box::pin(async { Ok(None) });
        };
        if key.qualifiers.is_empty() || self.model_table.is_some() || self.select.joins.is_empty() {
            return Box::pin(async { Ok(None) });
        }
        let execution = self.execution();
        let key = key.clone();
        let select = self.select.clone();
        Box::pin(async move {
            let execution = execution?;
            let columns = execution.expanded_columns(&select).await?;
            let Some(index) = selected_column(&columns, &key) else {
                let table = key.qualifiers.join(".");
                let name = key.named().unwrap_or("*");
                return Err(
                    crate::error::fail(format!("select `{table}.{name}` to use it as a page key"))
                        .at(execution.location),
                );
            };
            // Unaliased raw SQL can project multiple columns before the key...
            if columns[..index]
                .iter()
                .any(|item| item.alias.is_none() && matches!(item.expr.0, ExprKind::Raw(_)))
            {
                let mut prefix = select;
                prefix.columns = columns[..=index].to_vec();
                prefix.order_by.clear();
                let names = execution.query(Statement::Select(&prefix)).column_names().await?;
                return Ok(Some(names.len() - 1));
            }
            Ok(Some(index))
        })
    }

    fn exists(&self) -> impl Future<Output = Result<bool>> + use<> {
        let mut query = self.select.clone();
        query.order_by.clear();
        // A grouped `select *` names ungrouped columns, which PostgreSQL and MySQL reject...
        if query.columns.is_empty() {
            query.columns = query.group_by.iter().cloned().map(Selection::from).collect();
        }
        let query = self.prepare(Statement::Exists(&query));
        async move { Ok(query.scalar::<bool>().await?.unwrap_or(false)) }
    }

    fn count(&self) -> impl Future<Output = Result<u64>> + use<> {
        let query = self.aggregate(Aggregate::Count, col("*"));
        async move { Ok(query.await?.scalar::<u64>().await?.unwrap_or(0)) }
    }

    fn insert_returning(&self, row: &Values) -> impl Future<Output = Result<(Row, RowReader)>> + use<> {
        let location = self.location;
        let query = self.prepare(Statement::Insert {
            table: &self.select.from,
            rows: std::slice::from_ref(row),
            conflict: Conflict::Fail,
            returning: Returning::Row(&self.select.columns),
        });
        let reader = query.row_reader();
        async move {
            let row = query
                .insert_returning()
                .await?
                .ok_or_else(|| crate::error::fail("the insert returned no row").at(location))?;
            Ok((row, reader))
        }
    }

    fn rows(&self) -> impl Future<Output = Result<(Vec<Row>, RowReader)>> + use<> {
        let query = self.prepare(Statement::Select(self.select));
        let reader = query.row_reader();
        async move { Ok((query.select().await?, reader)) }
    }

    fn first_row(&self) -> impl Future<Output = Result<Option<(Row, RowReader)>>> + use<> {
        let query = self.prepare(Statement::Select(self.select));
        let reader = query.row_reader();
        async move { Ok(query.select_one().await?.map(|row| (row, reader))) }
    }

    fn update_rows(
        &self,
        from: Option<(&Source, &Condition)>,
        mut values: Values,
    ) -> impl Future<Output = Result<u64>> + use<> {
        self.timestamps.updating(&mut values);
        let query = self.prepare(Statement::Update {
            query: self.select,
            from,
            values: &values,
            returning: false,
        });
        async move { query.update().await }
    }

    fn prepare_update_returning(&self, mut values: Values) -> Query<'static> {
        self.timestamps.updating(&mut values);
        self.prepare(Statement::Update {
            query: self.select,
            from: None,
            values: &values,
            returning: true,
        })
    }

    fn delete_rows(&self) -> impl Future<Output = Result<u64>> + use<> {
        let query = self.prepare(Statement::Delete(self.select));
        async move { query.delete().await }
    }

    fn truncate(&self) -> impl Future<Output = Result<()>> + use<> {
        let execution = self.execution();
        let query = self.select.clone();
        async move {
            let execution = execution?;
            whole_table(&query).map_err(|error| error.at(execution.location))?;
            let truncate = || execution.query(Statement::Truncate(&query.from));
            if execution.connection.driver() == Driver::Sqlite
                && let SourceKind::Table { name, .. } = &query.from.0
            {
                return execution
                    .connection
                    .transaction(async |tx| {
                        truncate().statement().await?;
                        // Resolve unqualified names in SQLite's order: temp, main, then attached databases...
                        let schema = tx
                            .query(
                                "select target.schema from ( \
                             select t.schema from pragma_table_list t join pragma_database_list d on d.name = t.schema \
                             where t.name = ? collate nocase and (? is null or t.schema = ? collate nocase) \
                             order by case t.schema when 'temp' then -1 else d.seq end limit 1 \
                             ) target where exists ( \
                             select 1 from pragma_table_list where schema = target.schema and name = 'sqlite_sequence' \
                             )",
                            )
                            .at(execution.location)
                            .bind(name.name.as_str())
                            .bind(name.schema.as_deref())
                            .bind(name.schema.as_deref())
                            .scalar::<String>()
                            .await?;
                        if let Some(schema) = schema {
                            let mut sql = String::from("delete from ");
                            push_quoted(&mut sql, Driver::Sqlite, &schema);
                            sql.push_str(".sqlite_sequence where name = ? collate nocase");
                            tx.query(AssertSqlSafe(sql))
                                .at(execution.location)
                                .bind(name.name.as_str())
                                .delete()
                                .await?;
                        }
                        Ok(())
                    })
                    .await;
            }

            truncate().statement().await?;
            Ok(())
        }
    }

    fn to_sql(self) -> Result<Sql> {
        let execution = self.execution()?;
        compile(execution.connection.driver(), Statement::Select(self.select)).map_err(|error| error.at(self.location))
    }

    fn aggregate(
        &self,
        aggregate: Aggregate,
        mut expr: Expr,
    ) -> impl Future<Output = Result<Query<'static>>> + 'static + use<> {
        let mut query = self.select.clone();
        let execution = self.execution();
        let model_table = self.model_table;
        async move {
            let execution = execution?;
            let derived = query.distinct
                || !query.group_by.is_empty()
                || !query.having.is_empty()
                || query.limit.is_some()
                || query.offset.is_some();
            let lock_subquery = !derived && query.lock.is_some() && execution.connection.driver() != Driver::Sqlite;
            resolve_union_columns(&execution, &mut query, &mut expr).await?;
            if derived || lock_subquery {
                if lock_subquery {
                    query.columns.clear();
                }
                // A model query returns its table's columns, so distinct rows are distinct models...
                if query.distinct
                    && query.group_by.is_empty()
                    && let Some(table) = model_table
                {
                    query.columns.insert(0, col(format!("{table}.*")).into());
                }
                if query.columns.is_empty() && (!query.distinct || !query.group_by.is_empty()) {
                    // Each group already contributes one row. Repeating a bound grouping expression...
                    // in the select list would give PostgreSQL two different parameters...
                    query.distinct = false;
                    let value = if matches!(aggregate, Aggregate::Count) {
                        Expr(ExprKind::Null)
                    } else {
                        expr.clone()
                    };
                    query.columns.push(value.alias("aggregate_value"));
                    if !matches!(aggregate, Aggregate::Count) {
                        expr = col("aggregate_value");
                    }
                } else {
                    if has_wildcard(&query) && (!query.joins.is_empty() || query.columns.len() > 1) {
                        query.columns = execution.expanded_columns(&query).await?;
                    }
                    unique_output_names(&mut query.columns);
                    map_columns(&mut expr, &|column| resolve_output(&query, column));
                }
                if query.limit.is_none() && query.offset.is_none() {
                    query.order_by.clear();
                }
                query = Select::new(Source(SourceKind::Subquery {
                    query: Arc::new(query),
                    alias: "aggregate_table".into(),
                }));
            }
            query.columns = vec![Expr(ExprKind::Aggregate(aggregate, Box::new(expr))).alias("aggregate")];
            query.order_by.clear();
            Ok(execution.query(Statement::Select(&query)))
        }
    }
}

fn aggregate_value_inner<T: Decode + Send + 'static>(
    query_ref: QueryRef<'_>,
    aggregate: Aggregate,
    expr: Expr,
) -> BoxFuture<'static, Result<Option<T>>> {
    if !query_ref.select.group_by.is_empty() {
        let error = crate::error::fail(format!(
            "`{}` can't aggregate a grouped query; select the aggregate and `get` each group instead",
            aggregate.name()
        ))
        .at(query_ref.location);
        return Box::pin(async move { Err(error) });
    }
    let query = query_ref.aggregate(aggregate, expr);
    Box::pin(async move { Ok(query.await?.scalar::<Option<T>>().await?.flatten()) })
}

impl<M> Builder<M> {
    fn query_ref(&self, location: &'static Location<'static>) -> QueryRef<'_> {
        QueryRef {
            on: &self.on,
            select: &self.select,
            use_write_connection: self.uses_write_connection(),
            location,
            timestamps: self.timestamps,
            model_table: self.model_table,
        }
    }

    /// Locate a qualified paging key without adding columns to the rows passed to `FromRow`.
    pub(crate) fn page_key_position(&self, key: &Expr) -> BoxFuture<'static, Result<Option<usize>>> {
        self.query_ref(self.call_site()).page_key_position(key)
    }

    /// Return whether any row matches the query.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved or when the query fails.
    #[track_caller]
    pub fn exists(&self) -> impl Future<Output = Result<bool>> + use<M> {
        self.query_ref(self.call_site()).exists()
    }

    /// Return the number of matching rows. When the query has `distinct`, grouping, `having`, a
    /// limit, or an offset, `count` counts the rows that the query returns.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved or when the query fails.
    #[track_caller]
    pub fn count(&self) -> impl Future<Output = Result<u64>> + use<M> {
        self.query_ref(self.call_site()).count()
    }

    /// Return the smallest value of a column, or `None` when no row matches.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when the value
    /// doesn't decode into `T`.
    #[track_caller]
    pub fn min<T: Decode + Send + 'static>(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Option<T>>> {
        self.aggregate_value(Aggregate::Min, column.into_column())
    }

    /// Return the largest value of a column, or `None` when no row matches.
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when the value
    /// doesn't decode into `T`.
    #[track_caller]
    pub fn max<T: Decode + Send + 'static>(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Option<T>>> {
        self.aggregate_value(Aggregate::Max, column.into_column())
    }

    /// Return the sum of a column, or `None` when no row matches.
    ///
    /// A sum of integers decodes into `i64` or [`Decimal`](crate::numeric::Decimal) on every
    /// driver, even though PostgreSQL and MySQL compute it as a decimal.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    /// use laravel::numeric::Decimal;
    ///
    /// let revenue: Option<Decimal> = db::table("orders")
    ///     .filter(col("status").eq("paid"))
    ///     .sum("total")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved, when the query fails, or when the value
    /// doesn't decode into `T`.
    #[track_caller]
    pub fn sum<T: Decode + Send + 'static>(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Option<T>>> {
        self.aggregate_value(Aggregate::Sum, column.into_column())
    }

    /// Return the average of a column as a float, or `None` when no row matches.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// let rating: Option<f64> = laravel::db::table("reviews").avg("stars").await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved or when the query fails.
    #[track_caller]
    pub fn avg(&self, column: impl IntoColumn) -> BoxFuture<'static, Result<Option<f64>>> {
        self.aggregate_value(Aggregate::Avg, column.into_column())
    }

    #[track_caller]
    fn aggregate_value<T: Decode + Send + 'static>(
        &self,
        aggregate: Aggregate,
        expr: Expr,
    ) -> BoxFuture<'static, Result<Option<T>>> {
        aggregate_value_inner(self.query_ref(self.call_site()), aggregate, expr)
    }
}

/// Methods that map rows into a type the caller names.
impl Builder {
    /// Stream the rows of one query, mapping each row into `T`, without loading every row into
    /// memory.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db;
    /// use laravel::stream::TryStreamExt;
    ///
    /// let mut emails = db::table("users").select(["email"]).cursor::<String>();
    ///
    /// while let Some(email) = emails.try_next().await? {
    ///     println!("{email}");
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// The stream yields an error when the query's connection can't be resolved, when the query
    /// fails, or when a row doesn't map into `T`.
    #[track_caller]
    pub fn cursor<T: FromRow + Send + 'static>(&self) -> BoxStream<'static, Result<T>> {
        self.prepare(Statement::Select(&self.select)).cursor_as::<T>()
    }

    /// Stream pages of `size` rows, fetching each page with a limit and an offset.
    ///
    /// The query needs an `order_by` so that pages don't overlap. The stream fetches each page
    /// only when you poll it for that page, so your loop body runs between the queries. If the
    /// loop body changes which rows the query matches, use [`Self::chunk_by_id`] instead.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db;
    /// use laravel::stream::TryStreamExt;
    ///
    /// let mut total = 0;
    /// let mut pages = db::table("users").select(["email"]).order_by("id").chunk::<String>(100);
    /// while let Some(emails) = pages.try_next().await? {
    ///     total += emails.len();
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// When the query has no `order_by` or `size` is 0, the stream's first item is an error and
    /// no query runs. The stream ends after the first error from a query or from mapping a row.
    #[track_caller]
    pub fn chunk<T: FromRow + Send + 'static>(&self, size: u64) -> BoxStream<'static, Result<Vec<T>>> {
        let execution = self.execution();
        let query = self.select.clone();
        let location = Location::caller();
        Box::pin(async_stream::try_stream! {
            let execution = execution?;
            if query.order_by.is_empty() {
                Err(crate::error::fail("`chunk` needs an `order_by`, so pages don't overlap").at(location))?;
            }
            if size == 0 {
                Err(crate::error::fail("`chunk` needs a size of at least 1").at(location))?;
            }
            let mut offset = query.offset.unwrap_or(0);
            let mut remaining = query.limit;
            loop {
                let page_size = remaining.map_or(size, |remaining| remaining.min(size));
                if page_size == 0 {
                    break;
                }
                let mut page = query.clone();
                page.limit = Some(page_size);
                page.offset = Some(offset);
                let rows = execution.query(Statement::Select(&page)).select_as::<T>().await?;
                let complete = rows.len() as u64 == page_size;
                if !rows.is_empty() {
                    yield rows;
                }
                if !complete {
                    break;
                }
                offset += page_size;
                remaining = remaining.map(|remaining| remaining - page_size);
            }
        })
    }

    /// Stream pages of `size` rows ordered by a key column, such as an integer, UUID, or ULID. Each
    /// page starts after the last key of the previous page, so the pages stay correct when the loop
    /// body updates or deletes rows.
    ///
    /// Pass the column name for ascending keys, or `col("id").desc()` for descending keys. The
    /// selected columns must include the key column, and `chunk_by_id` replaces the query's
    /// ordering.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col, values};
    /// use laravel::stream::TryStreamExt;
    ///
    /// #[derive(db::FromRow)]
    /// struct User {
    ///     id: i64,
    /// }
    ///
    /// let mut pages = db::table("users")
    ///     .filter(col("active").eq(false))
    ///     .chunk_by_id::<User>(100, "id");
    ///
    /// while let Some(users) = pages.try_next().await? {
    ///     let ids: Vec<i64> = users.iter().map(|user| user.id).collect();
    ///
    ///     db::table("users")
    ///         .filter(col("id").is_in(&ids))
    ///         .update(values! { archived: true })
    ///         .await?;
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// When `size` is 0 or the key isn't a column name, the stream's first item is an error and no
    /// query runs. The stream ends with an error if a page's last key is NULL, a query fails,
    /// or a key or row can't be decoded.
    #[track_caller]
    pub fn chunk_by_id<T: FromRow + Send + 'static>(
        &self,
        size: u64,
        key: impl Into<Order>,
    ) -> BoxStream<'static, Result<Vec<T>>> {
        let execution = self.execution();
        let Order {
            expr: column,
            direction,
            ..
        } = key.into();
        let mut query = self.select.clone();
        query.order_by = vec![column.clone().order(direction)];
        let mut remaining = query.limit;
        let mut offset = query.offset.take();
        let position = self.page_key_position(&column);
        let key = match &column.0 {
            ExprKind::Column(column) => column.named().map(str::to_owned),
            _ => None,
        };
        let location = Location::caller();
        Box::pin(async_stream::try_stream! {
            let execution = execution?;
            let connection: Arc<str> = execution.connection.name().into();
            if size == 0 {
                Err(crate::error::fail("`chunk_by_id` needs a size of at least 1").at(location))?;
            }
            let Some(key) = key else {
                Err(crate::error::fail("the `chunk_by_id` key must be a column name, such as `\"id\"`").at(location))?;
                return;
            };
            let mut after: Option<Value<'static>> = None;
            let position = position.await?;
            loop {
                let page_size = remaining.map_or(size, |remaining| remaining.min(size));
                if page_size == 0 {
                    break;
                }
                let mut page = query.clone();
                page.limit = Some(page_size);
                // The query's offset skips rows before the first page only...
                page.offset = offset.take();
                if let Some(after) = &after {
                    page.filter.push(match direction {
                        Direction::Asc => column.clone().gt(after.clone()),
                        Direction::Desc => column.clone().lt(after.clone()),
                    });
                }
                let rows: Vec<Row> = execution.query(Statement::Select(&page)).select().await?;
                let complete = rows.len() as u64 == page_size;
                remaining = remaining.map(|remaining| remaining - rows.len() as u64);
                let Some(last) = rows.last() else { break };
                let index = position.map_or_else(|| key.as_str().into(), crate::db::ColumnIndex::Position);
                let value = last.value(&index).map_err(|error| error.at(location))?;
                if value.is_null() {
                    Err(crate::error::fail(format!("`chunk_by_id` found NULL in `{key}`; use a non-null key column")).at(location))?;
                }
                after = Some(value);
                let rows = rows
                    .iter()
                    .map(|row| read(row, Some(&connection)).map_err(|error| error.at(location)))
                    .collect::<Result<Vec<_>>>()?;
                yield rows;
                if !complete {
                    break;
                }
            }
        })
    }

    /// Stream rows one at a time, fetching them in pages of `size` as [`Self::chunk_by_id`] does.
    ///
    /// The key follows the same rules. Pass a column name for ascending keys, or
    /// `col("id").desc()` for descending keys.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    /// use laravel::stream::TryStreamExt;
    ///
    /// #[derive(db::FromRow)]
    /// struct User {
    ///     id: i64,
    ///     email: String,
    /// }
    ///
    /// let mut newest_first = db::table("users").lazy_by_id::<User>(500, col("id").desc());
    /// while let Some(user) = newest_first.try_next().await? {
    ///     println!("{}", user.email);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// The stream yields the same errors as [`Self::chunk_by_id`].
    #[track_caller]
    pub fn lazy_by_id<T: FromRow + Send + 'static>(
        &self,
        size: u64,
        key: impl Into<Order>,
    ) -> BoxStream<'static, Result<T>> {
        let mut pages = self.chunk_by_id::<T>(size, key);
        Box::pin(async_stream::try_stream! {
            while let Some(page) = pages.try_next().await? {
                for row in page {
                    yield row;
                }
            }
        })
    }
}

/// Methods that write plain rows, which only `db::table` queries have. A model writes rows with
/// its own typed functions, such as `Post::insert` and `Post::upsert`.
impl Builder {
    /// Insert one row, or several rows from an array or a `Vec`, and return the number of rows
    /// inserted. Inserting no rows runs no query.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, values};
    ///
    /// db::table("users").insert([
    ///     values! { name: "Taylor", votes: 0 },
    ///     values! { name: "Abigail", votes: 3 },
    /// ]).await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the rows have different columns or when the query fails.
    #[track_caller]
    pub fn insert<R: IntoRows>(&self, rows: R) -> impl Future<Output = Result<u64>> + use<R> {
        self.insert_rows(&rows.into_rows(), Conflict::Fail)
    }

    /// Insert rows, skipping rows that would violate a unique index, and return the number of
    /// rows inserted.
    ///
    /// # Errors
    /// Fails when the rows have different columns or when the query fails.
    #[track_caller]
    pub fn insert_or_ignore<R: IntoRows>(&self, rows: R) -> impl Future<Output = Result<u64>> + use<R> {
        self.insert_rows(&rows.into_rows(), Conflict::Ignore)
    }

    /// Insert rows, and update the existing rows that conflict with them on the `unique_by`
    /// columns instead.
    ///
    /// `updates` is either a list of the columns to copy from the incoming row, or a [`Values`]
    /// map that may use [`excluded`](crate::db::excluded) to read the incoming value. `upsert`
    /// returns the driver's count of affected rows, and MySQL counts each updated row twice.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, values};
    ///
    /// db::table("flights")
    ///     .upsert(
    ///         [
    ///             values! { departure: "Oakland", destination: "San Diego", price: 99 },
    ///             values! { departure: "Chicago", destination: "New York", price: 150 },
    ///         ],
    ///         ["departure", "destination"],
    ///         ["price"],
    ///     )
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// The `unique_by` columns need a unique index. A row that conflicts on another unique index
    /// fails the upsert with a unique violation. MySQL needs version 8.0.19 or later.
    ///
    /// # Errors
    /// Fails when `unique_by` or `updates` is empty, when the rows have different columns, or when
    /// the query fails.
    #[track_caller]
    pub fn upsert<R, K, U>(&self, rows: R, unique_by: K, updates: U) -> impl Future<Output = Result<u64>> + use<R, K, U>
    where
        R: IntoRows,
        K: IntoIterator<Item: IntoColumn>,
        U: IntoUpdates,
    {
        let mut rows = rows.into_rows();
        let unique_by: Vec<Expr> = unique_by.into_iter().map(IntoColumn::into_column).collect();
        let mut updates = updates.into_updates();
        self.timestamps.inserting(&mut rows);
        self.timestamps.upserting(&mut updates);
        self.insert_rows(
            &rows,
            Conflict::Update {
                unique_by: &unique_by,
                updates: &updates,
            },
        )
    }

    #[track_caller]
    fn insert_rows(&self, rows: &[Values], conflict: Conflict<'_>) -> impl Future<Output = Result<u64>> + use<> {
        let query = if rows.is_empty() {
            None
        } else {
            Some(self.prepare(Statement::Insert {
                table: &self.select.from,
                rows,
                conflict,
                returning: Returning::Nothing,
            }))
        };
        async move {
            match query {
                Some(query) => Ok(query.insert().await?.rows_affected()),
                None => Ok(0),
            }
        }
    }

    /// Insert the rows that `query` returns, and return the number of rows inserted.
    ///
    /// `columns` names the columns to fill, in the order that `query` selects them. If `columns` is
    /// empty, the selected values fill the table's columns in order. `query` runs on this query's
    /// connection.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col};
    ///
    /// let inactive = db::table("users")
    ///     .select(["id", "email"])
    ///     .filter(col("active").eq(false));
    ///
    /// let archived = db::table("archived_users")
    ///     .insert_using(["user_id", "email"], inactive)
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when a column isn't a plain column name or when the query fails.
    #[track_caller]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers build the query inline, as for `union`"
    )]
    pub fn insert_using<K, N>(&self, columns: K, query: Builder<N>) -> impl Future<Output = Result<u64>> + use<K, N>
    where
        K: IntoIterator<Item: IntoColumn>,
    {
        let columns: Vec<Expr> = columns.into_iter().map(IntoColumn::into_column).collect();
        let query = self.prepare(Statement::InsertSelect {
            table: &self.select.from,
            columns: &columns,
            source: &query.select,
        });
        async move { Ok(query.insert().await?.rows_affected()) }
    }

    /// Insert one row and return the value of its integer key column, `column`.
    ///
    /// On PostgreSQL and SQLite, the insert reads the key with `returning`. On MySQL and MariaDB,
    /// it reads the row's auto-increment value.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, values};
    ///
    /// let id = db::table("users")
    ///     .insert_get_id(values! { name: "Taylor", email: "taylor@example.com" }, "id")
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when the insert returns no key or when the query fails.
    #[track_caller]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "callers pass `values!` without a reference"
    )]
    pub fn insert_get_id(&self, row: Values, column: &str) -> impl Future<Output = Result<i64>> + use<> {
        let location = Location::caller();
        let query = self.prepare(Statement::Insert {
            table: &self.select.from,
            rows: std::slice::from_ref(&row),
            conflict: Conflict::Fail,
            returning: Returning::Id(column),
        });
        let missing = format!("the insert didn't return `{column}`");
        async move {
            query
                .insert_returning_id()
                .await?
                .ok_or_else(|| crate::error::fail(missing).at(location))
        }
    }

    /// Update the rows that match `attributes` with `values`. If no row matches, insert
    /// `attributes` and `values` together as a new row.
    ///
    /// `update_or_insert` checks for a match and then writes in a separate query, so two
    /// concurrent callers may both insert a row. Use [`Self::upsert`] for an atomic write.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, values};
    ///
    /// db::table("users")
    ///     .update_or_insert(values! { email: "taylor@example.com" }, values! { name: "Taylor" })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails in the same cases as [`Self::update`] and [`Self::insert`].
    #[track_caller]
    pub fn update_or_insert(&self, attributes: Values, values: Values) -> impl Future<Output = Result<()>> + use<> {
        let execution = self.execution();
        let mut matching = self.select.clone();
        matching.filter.extend(attributes.conditions());
        let mut row = attributes;
        row.merge(&values);
        async move {
            let execution = execution?;
            let exists = execution
                .query(Statement::Exists(&matching))
                .use_write_connection()
                .scalar::<bool>()
                .await?
                .unwrap_or(false);
            if !exists {
                let rows = [row];
                let insert = Statement::Insert {
                    table: &matching.from,
                    rows: &rows,
                    conflict: Conflict::Fail,
                    returning: Returning::Nothing,
                };
                execution.query(insert).insert().await?;
            } else if !values.0.is_empty() {
                let update = Statement::Update {
                    query: &matching,
                    from: None,
                    values: &values,
                    returning: false,
                };
                execution.query(update).update().await?;
            }

            Ok(())
        }
    }
}

impl<M> Builder<M> {
    /// Insert one row and return it as the database stored it, with its defaults and generated key.
    /// Only a driver that [returns inserted rows](Driver::returns_inserted_rows) can.
    #[track_caller]
    pub(crate) fn insert_returning(&self, row: &Values) -> impl Future<Output = Result<(Row, RowReader)>> + use<M> {
        self.query_ref(self.call_site()).insert_returning(row)
    }

    /// Run the query and return every row, with what maps them.
    #[track_caller]
    pub(crate) fn rows(&self) -> impl Future<Output = Result<(Vec<Row>, RowReader)>> + use<M> {
        self.query_ref(self.call_site()).rows()
    }

    /// Run the query and return its first row, with what maps it.
    #[track_caller]
    pub(crate) fn first_row(mut self) -> impl Future<Output = Result<Option<(Row, RowReader)>>> + use<M> {
        self.select.limit = Some(1);
        self.query_ref(self.call_site()).first_row()
    }

    /// Update matching rows with `values`, and a model query's `updated_at` unless `values` sets
    /// it, and return how many changed.
    #[track_caller]
    pub(crate) fn update_rows(&self, values: Values) -> impl Future<Output = Result<u64>> + use<M> {
        self.query_ref(self.call_site()).update_rows(None, values)
    }

    /// Update matching rows as [`update_rows`](Self::update_rows) does, with `values` that can read
    /// the row of `source` that `on` pairs with each one.
    #[track_caller]
    pub(crate) fn update_rows_from(
        &self,
        source: &Source,
        on: &Condition,
        values: Values,
    ) -> impl Future<Output = Result<u64>> + use<M> {
        self.query_ref(self.call_site()).update_rows(Some((source, on)), values)
    }

    /// Update matching rows with `values` and return the first updated row as `T`, or `None` when
    /// no row matched. Only PostgreSQL and SQLite support `UPDATE ... RETURNING`.
    #[track_caller]
    pub(super) fn update_returning_first<T: FromRow>(
        &self,
        values: Values,
    ) -> impl Future<Output = Result<Option<T>>> + use<M, T> {
        let query = self.query_ref(self.call_site()).prepare_update_returning(values);
        async move { query.update_returning_as::<T>().await }
    }

    /// Delete matching rows and return how many were deleted.
    #[track_caller]
    pub(crate) fn delete_rows(&self) -> impl Future<Output = Result<u64>> + use<M> {
        self.query_ref(self.call_site()).delete_rows()
    }

    /// Delete every row of the table and reset its auto-increment counter. On PostgreSQL,
    /// `truncate` also truncates the tables whose foreign keys reference this table. On SQLite,
    /// `truncate` deletes the rows and resets the counter in a transaction or savepoint.
    ///
    /// # Errors
    /// Fails when the query's source isn't a table, when the query has a filter, a join, `having`,
    /// an order, a limit, or an offset, or when the query fails. On SQLite, also fails when the
    /// transaction cannot start or a transaction guard rejects it.
    #[track_caller]
    pub fn truncate(&self) -> impl Future<Output = Result<()>> + use<M> {
        self.query_ref(self.call_site()).truncate()
    }

    /// Return the SQL and bindings that this query runs as a select on its connection, for
    /// debugging and tests.
    ///
    /// ```
    /// # #[cfg(feature = "database-sqlite")]
    /// # fn example() -> laravel::Result<()> {
    /// use laravel::config::database::{ConnectionConfig, Database};
    /// use laravel::db::{DatabaseManager, Value, col};
    ///
    /// let connection = DatabaseManager::new(&Database::default(), "/tmp")
    ///     .connect(ConnectionConfig::new("sqlite::memory:"))?;
    ///
    /// let sql = connection.table("users").filter(col("votes").gt(100)).to_sql()?;
    ///
    /// assert_eq!(sql.text(), "select * from `users` where `votes` > ?");
    ///
    /// let votes: Value = 100.into();
    /// assert_eq!(sql.bindings(), [votes]);
    /// # Ok(()) }
    /// # #[cfg(feature = "database-sqlite")]
    /// # example().unwrap();
    /// ```
    ///
    /// # Errors
    /// Fails when the query's connection can't be resolved or when the query can't compile.
    #[track_caller]
    pub fn to_sql(&self) -> Result<Sql> {
        self.query_ref(Location::caller()).to_sql()
    }

    /// Return the compiled select as a raw query, for reading [`Row`]s or setting [`Query`]
    /// options.
    ///
    /// If the connection can't be resolved or the query can't compile, the returned query fails
    /// with that error when it runs.
    #[track_caller]
    pub fn into_query(self) -> Query<'static> {
        self.query_ref(self.call_site())
            .prepare(Statement::Select(&self.select))
    }

    /// The name of the connection the query runs on, when it resolves, for the models it reads.
    pub(crate) fn connection_name(&self) -> Option<Arc<str>> {
        self.on.connection().ok().map(|connection| connection.name().into())
    }

    /// Resolve the connection now, so the default connection and scoped overrides at the call site apply.
    #[track_caller]
    pub(super) fn execution(&self) -> Result<Execution> {
        self.query_ref(self.call_site()).execution()
    }

    /// Resolve, compile, and bind. A failure becomes a query that returns the error when it runs.
    #[track_caller]
    fn prepare(&self, statement: Statement<'_>) -> Query<'static> {
        self.query_ref(self.call_site()).prepare(statement)
    }

    fn limited(&self, limit: u64) -> Select {
        let mut query = self.select.clone();
        query.limit = Some(limit);
        query
    }
}

/// When `query` reads a union, give the union's rows unique column names, and point the qualified
/// columns of `query` and `expr` at them.
async fn resolve_union_columns(execution: &Execution, query: &mut Select, expr: &mut Expr) -> Result<()> {
    let SourceKind::Union { queries, .. } = &mut query.from.0 else {
        return Ok(());
    };
    let Some((first, rest)) = queries.split_first_mut() else {
        return Ok(());
    };
    for member in std::iter::once(&mut *first).chain(rest.iter_mut()) {
        if has_wildcard(member) && (!member.joins.is_empty() || member.from.qualifier().is_some()) {
            Arc::make_mut(member).columns = execution.expanded_columns(member).await?;
        }
    }
    unique_output_names(&mut Arc::make_mut(first).columns);
    if query.joins.is_empty() {
        let source = super::expr::union_alias(std::slice::from_ref(first));
        let resolve = |column: &mut ColumnRef| {
            if column.qualifiers.is_empty() {
                return;
            }
            let position = std::iter::once(&*first)
                .chain(rest.iter())
                .find_map(|member| selected_column(&member.columns, column));
            if let Some(name) = position.and_then(|index| first.columns.get(index)?.output_name()) {
                column.name = ColumnName::Named(name.to_owned());
                column.qualifiers = vec![source.to_owned()];
            }
        };
        map_columns(expr, &resolve);
        for item in &mut query.columns {
            let name = item.output_name().map(str::to_owned);
            map_columns(&mut item.expr, &resolve);
            if item.output_name() != name.as_deref() {
                item.alias = name;
            }
        }
        for order in &mut query.order_by {
            map_columns(&mut order.expr, &resolve);
        }
    }

    Ok(())
}

fn has_wildcard(query: &Select) -> bool {
    query.columns.is_empty()
        || query
            .columns
            .iter()
            .any(|item| matches!(&item.expr.0, ExprKind::Column(column) if column.named().is_none()))
}

fn selected_column(columns: &[Selection], column: &ColumnRef) -> Option<usize> {
    let name = column.named()?;
    if column.qualifiers.is_empty() {
        return columns.iter().position(|item| item.output_name() == Some(name));
    }
    columns.iter().position(|item| match &item.expr.0 {
        ExprKind::Column(source) => {
            source.name == column.name
                && (source.qualifiers.is_empty() || source.qualifiers.ends_with(&column.qualifiers))
        }
        _ => false,
    })
}

fn resolve_output(query: &Select, column: &mut ColumnRef) {
    if let Some(name) = selected_column(&query.columns, column).and_then(|i| query.columns[i].output_name()) {
        column.name = ColumnName::Named(name.to_owned());
        column.qualifiers.clear();
    } else if has_wildcard(query) {
        // Multi-source wildcards have already been expanded; this row has only one source...
        column.qualifiers.clear();
    }
}

/// MySQL requires distinct column names on a derived table, even for count(*).
fn unique_output_names(columns: &mut [Selection]) {
    let reserved: HashSet<_> = columns
        .iter()
        .filter_map(Selection::output_name)
        .map(str::to_ascii_lowercase)
        .collect();
    let mut aliases = (0u64..)
        .map(|n| format!("laravel_aggregate_{n}"))
        .filter(|name| !reserved.contains(name));
    let mut seen = HashSet::new();
    for item in columns {
        if let Some(name) = item.output_name()
            && !seen.insert(name.to_ascii_lowercase())
        {
            item.alias = aliases.next();
        }
    }
}

/// Resolve columns at this select level; a scalar subquery keeps its own table names.
fn map_columns(expr: &mut Expr, map: &impl Fn(&mut ColumnRef)) {
    match &mut expr.0 {
        ExprKind::Column(column) => map(column),
        ExprKind::Json(path) => map(&mut path.column),
        ExprKind::Binary(left, _, right) | ExprKind::CosineDistance(left, right) => {
            map_columns(left, map);
            map_columns(right, map);
        }
        ExprKind::Function(_, inner) | ExprKind::JsonLength(inner) => map_columns(inner, map),
        ExprKind::Raw(raw) => raw.exprs_mut().for_each(|expr| map_columns(expr, map)),
        _ => {}
    }
}

/// One row or several rows, for [`Builder::insert`] and [`Builder::upsert`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the rows of an insert",
    label = "expected one row or a list of rows",
    note = "pass `db::values! {{ .. }}` for one row, or an array or `Vec` of them for several"
)]
pub trait IntoRows {
    /// Return the rows to insert.
    fn into_rows(self) -> Vec<Values>;
}

impl IntoRows for Values {
    fn into_rows(self) -> Vec<Values> {
        vec![self]
    }
}

impl<const N: usize> IntoRows for [Values; N] {
    fn into_rows(self) -> Vec<Values> {
        self.into()
    }
}

impl IntoRows for Vec<Values> {
    fn into_rows(self) -> Vec<Values> {
        self
    }
}

/// The values that [`Builder::upsert`] sets on a conflicting row. These are either column names,
/// whose values it copies from the incoming row, or a [`Values`] map.
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be the updates of an upsert",
    label = "expected column names or values",
    note = "pass names such as `[\"price\"]`, or `db::values! {{ .. }}` that can use `db::excluded(..)`"
)]
pub trait IntoUpdates {
    /// Return the values to set.
    fn into_updates(self) -> Values;
}

impl<const N: usize> IntoUpdates for [&str; N] {
    fn into_updates(self) -> Values {
        updates_from_columns(self)
    }
}

impl IntoUpdates for Vec<&str> {
    fn into_updates(self) -> Values {
        updates_from_columns(self)
    }
}

fn updates_from_columns<'a>(columns: impl IntoIterator<Item = &'a str>) -> Values {
    columns.into_iter().fold(Values::new(), |values, column| {
        values.set(column, super::excluded(column))
    })
}

impl IntoUpdates for Values {
    fn into_updates(self) -> Values {
        self
    }
}

/// Methods that write columns named by strings. A model query takes typed columns instead, through
/// its own `update`, `increment`, and `decrement`, and takes string-keyed values through
/// `update_values`.
impl Builder {
    /// Update the matching rows and return how many rows changed.
    ///
    /// Each value is an expression, so `col("votes") + 1` increments the column. A JSON path key,
    /// such as `"options->theme"`, sets one key of a JSON column.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col, values};
    ///
    /// db::table("users")
    ///     .filter(col("id").eq(1))
    ///     .update(values! { votes: col("votes") + 1, "options->theme": "dark" })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails when `values` is empty, when the query has joins, a `having`, a union, an ordering, a
    /// limit, or an offset, or when the query fails.
    #[track_caller]
    pub fn update(&self, values: Values) -> impl Future<Output = Result<u64>> + use<> {
        self.update_rows(values)
    }

    /// Update the matching rows with values from the rows of `source`, and return how many rows
    /// changed.
    ///
    /// `source` may be a table, a subquery from [`db::sub`](super::sub), or raw SQL. `on` pairs its
    /// rows with the table's rows, and rows without a pair don't change. When several rows of
    /// `source` match one row, the database picks which of them to use. Qualify the columns that
    /// `on`, `values`, and the query's filters read with their tables.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::db::{self, col, values};
    ///
    /// let returned = db::table("returns")
    ///     .select(("product_id", col("quantity").sum().alias("quantity")))
    ///     .group_by(["product_id"]);
    ///
    /// db::table("products")
    ///     .update_from(
    ///         db::sub(returned, "returned"),
    ///         col("returned.product_id").eq(col("products.id")),
    ///         values! { stock: col("products.stock") + col("returned.quantity") },
    ///     )
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    /// Fails in the same cases as [`Self::update`].
    #[track_caller]
    pub fn update_from<S, C>(&self, source: S, on: C, values: Values) -> impl Future<Output = Result<u64>> + use<S, C>
    where
        S: Into<Source>,
        C: Into<Condition>,
    {
        self.update_rows_from(&source.into(), &on.into(), values)
    }

    /// Add `amount` to a column of the matching rows, and return how many rows changed.
    ///
    /// # Errors
    /// Fails in the same cases as [`Self::update`].
    #[track_caller]
    pub fn increment<A: IntoExpr>(&self, column: &str, amount: A) -> impl Future<Output = Result<u64>> + use<A> {
        self.update(Values::new().set(column, col(column) + amount))
    }

    /// Subtract `amount` from a column of the matching rows, and return how many rows changed.
    ///
    /// # Errors
    /// Fails in the same cases as [`Self::update`].
    #[track_caller]
    pub fn decrement<A: IntoExpr>(&self, column: &str, amount: A) -> impl Future<Output = Result<u64>> + use<A> {
        self.update(Values::new().set(column, col(column) - amount))
    }

    /// Delete the matching rows and return how many rows were deleted.
    ///
    /// # Errors
    /// Fails when the query has joins, a `having`, a union, an ordering, a limit, or an offset, or
    /// when the query fails.
    #[track_caller]
    pub fn delete(&self) -> impl Future<Output = Result<u64>> + use<> {
        self.delete_rows()
    }
}

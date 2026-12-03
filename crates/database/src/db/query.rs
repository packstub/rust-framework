use crate::wasm::Instant;
use std::fmt;
use std::marker::PhantomData;
use std::panic::Location;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use futures_util::stream::BoxStream;
use sqlx::error::BoxDynError;
use sqlx::{
    Arguments, AssertSqlSafe, Column, ColumnIndex, Decode, Either, Encode, Execute, Executor, Row, Type, ValueRef,
};
use tracing::Instrument;

use crate::Result;
use crate::context::Internals;

use super::pools::Lease;
use super::routing::RoutingState;
use super::transaction::{Holder, Locked, Pinned};
use super::{Backend, Binding, Connection, Driver, Entry, QueryInfo};

pub(super) enum Source<'c, DB: Backend> {
    Connection(Connection<DB>),
    Transaction {
        pinned: Pinned<DB>,
        entry: Arc<Entry>,
        /// Whether the query joined the transaction instead of going through `tx`.
        joined: bool,
        parent: PhantomData<&'c mut ()>,
    },
}

enum Session<DB: Backend> {
    Pooled(Lease<DB>),
    Transaction(Locked<DB>),
}

enum CursorExecution<DB: Backend> {
    Streaming(Session<DB>),
    Declared(Declared<DB>),
}

impl<DB: Backend> Session<DB> {
    /// Run one statement and locate its error. In a transaction, the statement counts as running until it
    /// returns, and its error is recorded against the transaction.
    async fn run<T>(
        &mut self,
        info: &QueryInfo,
        query: sqlx::query::Query<'static, DB, DB::Arguments>,
        execute: &(
             impl for<'s> Fn(
            &'s mut DB::Connection,
            sqlx::query::Query<'static, DB, DB::Arguments>,
        ) -> BoxFuture<'s, sqlx::Result<T>>
             + Sync
         ),
    ) -> Result<T> {
        match self {
            Self::Pooled(connection) => {
                let result = execute(connection, query).await;
                if finished(result.as_ref().err()) {
                    connection.mark_clean();
                }
                result.map_err(|error| pooled_error::<DB>(info, error))
            }
            Self::Transaction(locked) => locked.run(info, move |connection| execute(connection, query)).await,
        }
    }
}

impl<DB: Backend> Source<'_, DB> {
    fn entry(&self) -> Arc<Entry> {
        match self {
            Self::Connection(connection) => Arc::clone(&connection.entry),
            Self::Transaction { entry, .. } => Arc::clone(entry),
        }
    }

    /// A connection's query joins the transaction this task has open on the connection, if any.
    fn resolve(&mut self, sql: &str) -> Result<()> {
        if let Self::Connection(connection) = self
            && let Some(joined) = connection.joined(Some(sql))?
        {
            let entry = Arc::clone(&connection.entry);
            *self = Self::Transaction {
                pinned: joined.pinned,
                entry,
                joined: true,
                parent: PhantomData,
            };
        }
        Ok(())
    }

    const fn joined(&self) -> bool {
        matches!(self, Self::Transaction { joined: true, .. })
    }

    async fn acquire(self, read: bool, force_write: bool) -> Result<(Session<DB>, Option<Arc<RoutingState>>)> {
        match self {
            Self::Connection(connection) => {
                let state = connection.entry.routing();
                let physical = if read {
                    connection.acquire_read(state.as_deref(), force_write).await?
                } else {
                    connection.lease().await?
                };
                Ok((Session::Pooled(physical), state))
            }
            Self::Transaction { pinned, entry, .. } => {
                Ok((Session::Transaction(pinned.lock().await?), entry.routing()))
            }
        }
    }
}

/// A raw SQL query on a connection of one `SQLx` backend, or in a transaction it borrows.
///
/// Start one with [`Connection::query`] or [`Transaction::query`](super::Transaction::query), using
/// the backend's own placeholders. Nothing runs until you call one of the methods that execute it,
/// which return `DB`'s native rows and results. Reads go to a read replica when the connection has
/// one, unless a transaction, a sticky write, or [`use_write_connection`](Self::use_write_connection)
/// sends them to the writer. Writes and every `_returning` method use the writer.
#[must_use = "a query does nothing until it is executed"]
pub struct Query<'c, DB: Backend> {
    source: Source<'c, DB>,
    sql: sqlx::SqlStr,
    /// The bound values, or the first binding error, which running the query returns.
    arguments: std::result::Result<DB::Arguments, BoxDynError>,
    force_write: bool,
    bindings: Vec<Binding>,
    replay: bool,
    location: &'static Location<'static>,
}

impl<DB: Backend> fmt::Debug for Query<'_, DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Query")
            .field("connection", &self.source.entry().name)
            .field("driver", &self.source.entry().driver::<DB>())
            .field("sql", &self.sql.as_str())
            .field("bindings", &self.bindings)
            .field("force_write", &self.force_write)
            .field("replay", &self.replay)
            .finish_non_exhaustive()
    }
}

impl<'c, DB: Backend> Query<'c, DB> {
    #[track_caller]
    pub(super) fn new(source: Source<'c, DB>, sql: impl sqlx::SqlSafeStr) -> Self {
        Self {
            source,
            sql: sql.into_sql_str(),
            arguments: Ok(DB::Arguments::default()),
            force_write: false,
            bindings: Vec::new(),
            replay: false,
            location: Location::caller(),
        }
    }

    /// Bind `value` to the next placeholder with `SQLx`'s encoder for `DB`. Query listeners see its
    /// type but not its value. Bind user input this way instead of writing it into the SQL.
    pub fn bind<'t, T: Encode<'t, DB> + Type<DB>>(self, value: T) -> Self {
        self.push(value, None)
    }

    fn push<'t, T: Encode<'t, DB> + Type<DB>>(mut self, value: T, shown: Option<String>) -> Self {
        self.bindings.push(Binding {
            type_name: std::any::type_name::<T>(),
            value: shown,
        });
        if let Ok(arguments) = &mut self.arguments
            && let Err(error) = arguments.add(value)
        {
            let number = self.bindings.len();
            self.arguments = Err(format!("Encoding argument ${number} failed: {error}").into());
        }
        self
    }

    #[doc(hidden)]
    pub fn __bind_template<'t, T: Encode<'t, DB> + Type<DB>>(self, sql: &mut String, value: T) -> Self {
        use std::fmt::Write;

        match DB::DRIVER {
            Driver::Postgres => write!(sql, "${}", self.bindings.len() + 1).expect("writing to a String cannot fail"),
            Driver::MySql | Driver::MariaDb | Driver::Sqlite => sql.push('?'),
        }

        self.bind(value)
    }

    #[doc(hidden)]
    pub fn __finish_template(mut self, sql: impl sqlx::SqlSafeStr, empty_list: bool) -> Self {
        self.sql = sql.into_sql_str();
        if empty_list {
            self.arguments = Err("SQL expansion requires at least one value or row".into());
        }
        self
    }

    /// Report this query's diagnostics and errors at `location`, for a query the framework builds for the application.
    pub(crate) const fn at(mut self, location: &'static Location<'static>) -> Self {
        self.location = location;
        self
    }

    pub(crate) const fn location(&self) -> &'static Location<'static> {
        self.location
    }

    /// The fractional digits of seconds that the query's connection keeps of bound times.
    pub(crate) fn time_precision(&self) -> u8 {
        self.source.entry().config.time_precision
    }

    /// The name of the connection the query runs on.
    pub(crate) fn connection_name(&self) -> Arc<str> {
        self.source.entry().name.as_str().into()
    }

    /// Bind `value` to the next placeholder, and show its `Debug` output to query listeners and in
    /// errors. Never use this for passwords, tokens, or other secrets.
    pub fn bind_visible<'t, T: Encode<'t, DB> + Type<DB> + std::fmt::Debug>(self, value: T) -> Self {
        let shown = format!("{value:?}");
        self.push(value, Some(shown))
    }

    /// Run the query once more, on a new connection, when the connection is lost while it runs.
    ///
    /// Use it only for a query that's safe to run twice, because the server may have run the first
    /// attempt before the connection broke. Queries in a transaction and cursors never run twice.
    pub const fn retry_on_lost_connection(mut self) -> Self {
        self.replay = true;
        self
    }

    /// Run this query on the writer, such as a `SELECT ... FOR UPDATE`. Writes and queries in a
    /// transaction always use the writer.
    pub const fn use_write_connection(mut self) -> Self {
        self.force_write = true;
        self
    }

    /// Resolve the transaction the query joins and run the before-query guards. Returns the query's
    /// diagnostics, its connection and its arguments, leaving `self.source` ready to acquire and the
    /// bindings in the diagnostics.
    fn start(&mut self, read: bool) -> Result<(QueryInfo, Arc<Entry>, DB::Arguments)> {
        let entry = self.source.entry();
        let mut info = QueryInfo {
            connection: entry.name.clone(),
            driver: entry.driver::<DB>(),
            sql: self.sql.as_str().to_owned(),
            // The query runs on its arguments, so the diagnostics take the bindings...
            bindings: std::mem::take(&mut self.bindings),
            read,
            joined_transaction: false,
            elapsed: crate::time::ExactDuration::default(),
            location: self.location,
        };
        self.source.resolve(&info.sql).map_err(|error| info.locate(error))?;
        info.joined_transaction = self.source.joined();
        entry.before_query(&info)?;
        let arguments = std::mem::replace(&mut self.arguments, Ok(DB::Arguments::default()))
            .map_err(|error| info.error(sqlx::Error::Encode(error)))?;

        Ok((info, entry, arguments))
    }

    fn span(&self) -> tracing::Span {
        span(self.source.entry().driver::<DB>(), self.sql.as_str())
    }
}

/// The span of one statement: a query, or a transaction's `BEGIN`, `COMMIT`, `ROLLBACK`, or
/// savepoint command.
pub(super) fn span(driver: Driver, sql: &str) -> tracing::Span {
    let system = match driver {
        Driver::Postgres => "postgresql",
        Driver::MariaDb => "mariadb",
        Driver::MySql => "mysql",
        Driver::Sqlite => "sqlite",
    };
    let span = tracing::debug_span!(
        target: crate::foundation::telemetry::DB_TARGET,
        "db_query",
        otel.name = system,
        otel.kind = "client",
        otel.status_code = tracing::field::Empty,
        db.system.name = system,
        db.operation.name = tracing::field::Empty,
        db.collection.name = tracing::field::Empty,
        db.query.text = tracing::field::Empty,
    );

    if span.is_disabled() {
        return span;
    }
    if let Some(text) = super::sanitize::sanitize(sql, driver) {
        span.record("db.query.text", text.as_str());
    }
    if let Some((operation, collection)) = statement_target(sql) {
        span.record("db.operation.name", operation.as_str());
        if let Some(collection) = collection {
            let name = format!("{operation} {collection}");
            span.record("otel.name", name.as_str());
            span.record("db.collection.name", collection.as_str());
        } else {
            span.record("otel.name", operation.as_str());
        }
    }

    span
}

/// How a query uses its connection: reading, or writing and marking records modified before it
/// runs, or after it succeeds when the result shows a change.
enum Access<T> {
    Read,
    Write,
    WriteIf(fn(&T) -> bool),
}

/// What [`Backend::run_operation`] runs: the part of each [`Query`] method that uses the connection.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum Operation {
    Select,
    SelectOne,
    ColumnNames,
    ResultSets,
    Statement,
    Unprepared,
    Returning { insert: bool, limit: usize },
    Update,
}

/// The result of an [`Operation`], in the variant the operation returns.
#[doc(hidden)]
pub enum Outcome<DB: Backend> {
    Rows(Vec<DB::Row>),
    Row(Option<DB::Row>),
    Columns(Vec<String>),
    Sets(Vec<ResultSet<DB>>),
    Result(DB::QueryResult),
    Count(u64),
}

impl<DB: Backend> fmt::Debug for Outcome<DB> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outcome").finish_non_exhaustive()
    }
}

/// One result set from [`Query::select_result_sets`], including sets with no rows.
#[non_exhaustive]
pub struct ResultSet<DB: Backend> {
    /// The set's rows.
    pub rows: Vec<DB::Row>,
    /// The set's native result, with its affected-row count and, on MySQL and SQLite, the last
    /// inserted ID.
    pub result: DB::QueryResult,
}

impl<DB: Backend> fmt::Debug for ResultSet<DB>
where
    DB::Row: fmt::Debug,
    DB::QueryResult: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResultSet")
            .field("rows", &self.rows)
            .field("result", &self.result)
            .finish()
    }
}

impl<'c, DB: Backend> Query<'c, DB>
where
    for<'s> &'s mut DB::Connection: Executor<'s, Database = DB>,
    DB::Arguments: sqlx::IntoArguments<DB>,
{
    /// Run the query as a read and return every row. It doesn't count as a write for sticky reads,
    /// even when the SQL has side effects.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the query
    /// fails.
    pub async fn select(self) -> Result<Vec<DB::Row>> {
        match DB::run_operation(self, Operation::Select).await? {
            Outcome::Rows(rows) => Ok(rows),
            _ => unreachable!(),
        }
    }

    pub(crate) async fn column_names(self) -> Result<Vec<String>> {
        match DB::run_operation(self, Operation::ColumnNames).await? {
            Outcome::Columns(columns) => Ok(columns),
            _ => unreachable!(),
        }
    }

    /// Run `operation` on the query's connection. [`Backend::run_operation`] calls it, so it's
    /// compiled in this crate once per backend.
    pub(super) async fn run_operation(self, operation: Operation) -> Result<Outcome<DB>> {
        Ok(match operation {
            Operation::Select => Outcome::Rows(
                self.run(Access::Read, |connection, query| Box::pin(query.fetch_all(connection)))
                    .await?,
            ),
            Operation::ColumnNames => Outcome::Columns(
                self.run(Access::Read, |connection, query| {
                    Box::pin(async move {
                        let statement = connection.prepare(query.sql()).await?;
                        Ok(sqlx::Statement::columns(&statement)
                            .iter()
                            .map(|column| column.name().to_owned())
                            .collect())
                    })
                })
                .await?,
            ),
            Operation::SelectOne => Outcome::Row(
                self.run(Access::Read, |connection, query| {
                    Box::pin(query.fetch_optional(connection))
                })
                .await?,
            ),
            Operation::ResultSets => Outcome::Sets(
                self.run(Access::Read, |connection, query| {
                    Box::pin(collect_sets(connection.fetch_many(query)))
                })
                .await?,
            ),
            Operation::Statement => Outcome::Result(
                self.run(Access::Write, |connection, query| Box::pin(query.execute(connection)))
                    .await?,
            ),
            Operation::Unprepared => Outcome::Result(
                self.run(Access::WriteIf(|_| true), |connection, query| {
                    Box::pin(sqlx::raw_sql(query.sql()).execute(connection))
                })
                .await?,
            ),
            Operation::Returning { insert, limit } => Outcome::Rows(self.returning(insert, limit).await?),
            Operation::Update => Outcome::Count(
                self.run(Access::WriteIf(|count| *count > 0), |connection, query| {
                    Box::pin(async move { query.execute(connection).await.map(|result| DB::rows_affected(&result)) })
                })
                .await?,
            ),
        })
    }

    /// Run the query as a read and return its first row, or `None` when it returns no rows.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the query
    /// fails.
    pub async fn select_one(self) -> Result<Option<DB::Row>> {
        match DB::run_operation(self, Operation::SelectOne).await? {
            Outcome::Row(row) => Ok(row),
            _ => unreachable!(),
        }
    }

    /// Run the query as a read and return its first row's only column, or `None` when it returns no
    /// rows. Read a column that can be NULL as `Option<T>`.
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let count = connection.query("SELECT COUNT(*) FROM users").scalar::<i64>().await?.unwrap_or(0);
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the query's error, or an error when the row has more than one column or its value
    /// doesn't decode as `T`.
    pub async fn scalar<T>(self) -> Result<Option<T>>
    where
        T: for<'r> Decode<'r, DB> + Type<DB>,
        usize: ColumnIndex<DB::Row>,
    {
        self.select_one()
            .await?
            .map(|row| {
                if row.columns().len() != 1 {
                    return Err(crate::error::fail(
                        "a scalar database query must return exactly one column",
                    ));
                }
                row.try_get(0).map_err(Into::into)
            })
            .transpose()
    }

    /// Run the query as a read and return every result set, such as from a stored procedure call.
    /// The result includes sets with no rows, such as a procedure's final status.
    ///
    /// It doesn't count as a write for sticky reads, so call
    /// [`use_write_connection`](Self::use_write_connection) first for a procedure that writes.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the query
    /// fails.
    pub async fn select_result_sets(self) -> Result<Vec<ResultSet<DB>>> {
        match DB::run_operation(self, Operation::ResultSets).await? {
            Outcome::Sets(sets) => Ok(sets),
            _ => unreachable!(),
        }
    }

    /// Run a statement on the writer, such as DDL, and return its native result.
    ///
    /// The statement counts as a write for sticky reads as soon as it starts, even when it changes
    /// no rows or fails.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the statement
    /// fails.
    pub async fn statement(self) -> Result<DB::QueryResult> {
        match DB::run_operation(self, Operation::Statement).await? {
            Outcome::Result(result) => Ok(result),
            _ => unreachable!(),
        }
    }

    /// Run SQL on the writer without preparing it, such as several statements separated by
    /// semicolons where the backend allows them. The query can't have bindings. Once it succeeds, it
    /// counts as a write for sticky reads.
    ///
    /// # Errors
    ///
    /// Returns an error when the query has bindings, a connection can't be acquired, or the SQL
    /// fails.
    pub async fn unprepared(self) -> Result<DB::QueryResult> {
        if !self.bindings.is_empty() {
            return Err(crate::error::fail(
                "unprepared database statements don't accept bindings",
            ));
        }
        match DB::run_operation(self, Operation::Unprepared).await? {
            Outcome::Result(result) => Ok(result),
            _ => unreachable!(),
        }
    }

    /// Run an insert on the writer and return its native result. Like [`Self::statement`], it counts
    /// as a write for sticky reads as soon as it starts.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the insert
    /// fails.
    pub async fn insert(self) -> Result<DB::QueryResult> {
        self.statement().await
    }

    /// Run an insert on the writer and return the first row its `RETURNING` clause returns, or `None`.
    ///
    /// Write the `RETURNING` clause yourself. PostgreSQL, SQLite, and MariaDB support it, and MySQL
    /// doesn't. Like [`Self::insert`], it counts as a write for sticky reads as soon as it starts.
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let user = connection
    ///     .query("INSERT INTO users (name) VALUES (?) RETURNING id, name")
    ///     .bind("Taylor")
    ///     .insert_returning()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the insert
    /// fails, such as on a database without `RETURNING`.
    pub async fn insert_returning(self) -> Result<Option<DB::Row>> {
        Ok(self.returning_rows(true, 1).await?.into_iter().next())
    }

    /// Run an insert on the writer and return every row its `RETURNING` clause returns. See
    /// [`Self::insert_returning`].
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the insert
    /// fails.
    pub async fn insert_returning_all(self) -> Result<Vec<DB::Row>> {
        self.returning_rows(true, usize::MAX).await
    }

    /// Run an update on the writer and return the first row its `RETURNING` clause returns, or
    /// `None`. The update runs to completion, and this method discards the other returned rows.
    ///
    /// Write the `RETURNING` clause yourself. PostgreSQL and SQLite support it on updates. The
    /// update counts as a write for sticky reads only when it changes a row.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the update
    /// fails, such as on a database without `RETURNING`.
    pub async fn update_returning(self) -> Result<Option<DB::Row>> {
        Ok(self.returning_rows(false, 1).await?.into_iter().next())
    }

    /// Run an update on the writer and return every row its `RETURNING` clause returns. See
    /// [`Self::update_returning`].
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the update
    /// fails.
    pub async fn update_returning_all(self) -> Result<Vec<DB::Row>> {
        self.returning_rows(false, usize::MAX).await
    }

    /// Run a delete on the writer and return the first row its `RETURNING` clause returns, or `None`.
    /// PostgreSQL, SQLite, and MariaDB support `RETURNING` on deletes. The delete counts as a write
    /// for sticky reads only when it removes a row.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the delete
    /// fails, such as on a database without `RETURNING`.
    pub async fn delete_returning(self) -> Result<Option<DB::Row>> {
        self.update_returning().await
    }

    /// Run a delete on the writer and return every row its `RETURNING` clause returns. See
    /// [`Self::delete_returning`].
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the delete
    /// fails.
    pub async fn delete_returning_all(self) -> Result<Vec<DB::Row>> {
        self.update_returning_all().await
    }

    async fn returning_rows(self, insert: bool, limit: usize) -> Result<Vec<DB::Row>> {
        match DB::run_operation(self, Operation::Returning { insert, limit }).await? {
            Outcome::Rows(rows) => Ok(rows),
            _ => unreachable!(),
        }
    }

    async fn returning(self, insert: bool, limit: usize) -> Result<Vec<DB::Row>> {
        let access = if insert {
            Access::Write
        } else {
            Access::WriteIf(|(_, modified)| *modified)
        };
        self.run(access, move |connection, query| {
            Box::pin(async move {
                let mut stream = connection.fetch_many(query);
                let mut rows = Vec::new();
                let mut modified = false;
                while let Some(result) = stream.try_next().await? {
                    match result {
                        Either::Left(result) => modified |= DB::rows_affected(&result) > 0,
                        Either::Right(row) if rows.len() < limit => rows.push(row),
                        Either::Right(_) => {}
                    }
                }
                Ok((rows, modified))
            })
        })
        .await
        .map(|(rows, _)| rows)
    }

    /// Run an insert on the writer and return the integer ID of the row it created.
    ///
    /// On PostgreSQL and SQLite, add `RETURNING id` with exactly one integer column. On MySQL and
    /// MariaDB, leave it off, and the ID comes from the auto-increment column. `None` means the insert
    /// returned no row, or MySQL generated no ID. For UUIDs, other key types, or several columns, use
    /// [`Self::insert_returning`].
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// let id = connection
    ///     .query("INSERT INTO users (name) VALUES (?) RETURNING id")
    ///     .bind("Taylor")
    ///     .insert_returning_id()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns the insert's error, or an error when it returns more than one column, a NULL or
    /// non-integer ID, or a MySQL ID above `i64::MAX`.
    pub async fn insert_returning_id(self) -> Result<Option<i64>>
    where
        i64: for<'r> Decode<'r, DB> + Type<DB>,
        i32: for<'r> Decode<'r, DB> + Type<DB>,
        i16: for<'r> Decode<'r, DB> + Type<DB>,
        usize: ColumnIndex<DB::Row>,
    {
        if DB::INSERT_ID_FROM_RESULT {
            return DB::last_insert_id(&self.insert().await?);
        }

        self.insert_returning()
            .await?
            .map(|row| {
                if row.columns().len() != 1 {
                    return Err(crate::error::fail(
                        "an insert returning ID must return exactly one column",
                    ));
                }
                if row.try_get_raw(0)?.is_null() {
                    return Err(sqlx::Error::ColumnDecode {
                        index: "0".into(),
                        source: sqlx::error::UnexpectedNullError.into(),
                    }
                    .into());
                }
                let type_info = row.columns()[0].type_info();
                if <i64 as Type<DB>>::compatible(type_info) {
                    row.try_get::<i64, _>(0).map_err(Into::into)
                } else if <i32 as Type<DB>>::compatible(type_info) {
                    row.try_get::<i32, _>(0).map(i64::from).map_err(Into::into)
                } else {
                    row.try_get::<i16, _>(0).map(i64::from).map_err(Into::into)
                }
            })
            .transpose()
    }

    /// Run an update on the writer and return the number of rows it affected. It counts as a write
    /// for sticky reads only when that number is above 0.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the update
    /// fails.
    pub async fn update(self) -> Result<u64> {
        match DB::run_operation(self, Operation::Update).await? {
            Outcome::Count(count) => Ok(count),
            _ => unreachable!(),
        }
    }

    /// Run a delete on the writer and return the number of rows it removed. It counts as a write for
    /// sticky reads only when that number is above 0.
    ///
    /// # Errors
    ///
    /// Returns an error when a connection can't be acquired, a value can't be bound, or the delete
    /// fails.
    pub async fn delete(self) -> Result<u64> {
        self.update().await
    }

    async fn run<T: Send>(
        self,
        access: Access<T>,
        execute: impl for<'s> Fn(
            &'s mut DB::Connection,
            sqlx::query::Query<'static, DB, DB::Arguments>,
        ) -> BoxFuture<'s, sqlx::Result<T>>
        + Send
        + Sync,
    ) -> Result<T> {
        let span = self.span();
        // `Backend::run_operation` boxes this future, which keeps SQLx's deep connection types out of every
        // caller's future type. Otherwise rustc's layout and `Send` checks walk them and can overflow their depth limit.
        let outcome = self.run_query(access, execute).instrument(span.clone()).await;
        if let Err(error) = &outcome {
            crate::foundation::telemetry::fail(&span, error);
        }

        outcome
    }

    async fn run_query<T: Send>(
        mut self,
        access: Access<T>,
        execute: impl for<'s> Fn(
            &'s mut DB::Connection,
            sqlx::query::Query<'static, DB, DB::Arguments>,
        ) -> BoxFuture<'s, sqlx::Result<T>>
        + Send
        + Sync,
    ) -> Result<T> {
        let read = matches!(access, Access::Read);
        let (mut info, entry, arguments) = self.start(read)?;
        let sql = self.sql;
        let pooled = match &self.source {
            Source::Connection(connection) => Some(connection.clone()),
            Source::Transaction { .. } => None,
        };
        let retry_arguments = self.replay.then(|| arguments.clone());

        let (mut session, state) = self
            .source
            .acquire(read, self.force_write)
            .await
            .map_err(|error| info.locate(error))?;
        if matches!(access, Access::Write)
            && let Some(state) = &state
        {
            state.mark_modified(true);
        }

        let started = Instant::now();
        let result = session
            .run(&info, sqlx::query_with(sql.clone(), arguments), &execute)
            .await;
        info.elapsed = started.elapsed().into();
        drop(session);

        let result = match (result, pooled) {
            // Fresh connections let the next query reach the new primary after a failover, even without a replay...
            (Err(error), Some(connection)) if super::is_lost_connection(&error) => {
                connection.disconnect();
                let Some(retry_arguments) = retry_arguments else {
                    return Err(error);
                };
                let (mut session, _) = Source::Connection(connection)
                    .acquire(read, self.force_write)
                    .await
                    .map_err(|error| info.locate(error))?;
                let started = Instant::now();
                let retry = sqlx::query_with(sql, retry_arguments);
                let result = session.run(&info, retry, &execute).await;
                info.elapsed += started.elapsed();
                result
            }
            (result, _) => result,
        };

        let value = result?;
        if let Access::WriteIf(modified) = access
            && let Some(state) = state
        {
            state.mark_modified(modified(&value));
        }
        entry.record_query(&info);

        Ok(value)
    }

    /// Run the query as a read and call `callback` on each row in turn, without loading every row
    /// into memory.
    ///
    /// Outside a transaction, the query keeps its pooled connection while the callback runs, and
    /// returns it when the rows end, an error stops them, or the future drops. Inside a transaction on
    /// PostgreSQL, the callback may run other queries in the transaction. [`Self::cursor`] describes
    /// how each database reads rows in a transaction.
    ///
    /// ```no_run
    /// # #[cfg(feature = "database-sqlite")]
    /// # async fn example(connection: laravel::db::Connection<laravel::db::sqlx::Sqlite>) -> laravel::Result<()> {
    /// use laravel::db::sqlx::Row;
    ///
    /// connection
    ///     .query("SELECT email FROM users")
    ///     .each(|row| async move {
    ///         let email: String = row.try_get("email")?;
    ///         println!("{email}");
    ///
    ///         Ok(())
    ///     })
    ///     .await?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// Stops at the first acquisition, binding, query, or callback error and returns it.
    pub async fn each<F, Fut>(self, mut callback: F) -> Result<()>
    where
        F: FnMut(DB::Row) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let mut cursor = self.cursor();
        while let Some(row) = cursor.try_next().await? {
            callback(row).await?;
        }

        Ok(())
    }

    /// Run the query as a read and return a stream of its rows, read as you poll it.
    ///
    /// The stream runs in the application context and tracing span it was created in. It never runs
    /// the query twice, even with [`retry_on_lost_connection`](Self::retry_on_lost_connection). Query
    /// listeners see the query when its first rows arrive, so time spent between polls doesn't count
    /// toward [`QueryInfo::elapsed`]. The stream yields an error once and then ends.
    ///
    /// Outside a transaction, the cursor keeps one pooled connection until its rows end or it drops.
    /// Inside a transaction, it uses the transaction's connection:
    ///
    /// - PostgreSQL declares a server-side cursor and fetches 1000 rows at a time, leaving the
    ///   connection free for other queries in the transaction between batches. The cursor reads the
    ///   data as it was when the cursor opened, so it doesn't see later writes.
    /// - On MySQL and SQLite, and for PostgreSQL statements that can't have a cursor, such as ones
    ///   that write, the cursor holds the connection until it finishes or drops. Other queries in the
    ///   transaction fail meanwhile, including ones from an [`each`](Self::each) callback. Read the
    ///   rows with [`select`](Self::select) first, or page by key, such as
    ///   `WHERE id > ? ORDER BY id LIMIT 1000`.
    pub fn cursor(self) -> BoxStream<'c, Result<DB::Row>> {
        let context = crate::context::Context::current();
        let span = self.span();
        let stream = async_stream::try_stream! {
            let mut query = self;
            let (mut info, entry, arguments) = query.start(true)?;

            let execution = match query.source {
                Source::Transaction { pinned, .. } => {
                    let mut locked = pinned.lock().await.map_err(|error| info.locate(error))?;
                    let declared = if matches!(DB::DRIVER, Driver::Postgres) {
                        declare(&mut locked, &info.sql, arguments.clone(), &info).await?
                    } else {
                        None
                    };
                    match declared {
                        Some(name) => CursorExecution::Declared(Declared { name, pinned, open: true }),
                        None => CursorExecution::Streaming(Session::Transaction(locked)),
                    }
                }
                source => CursorExecution::Streaming(
                    source.acquire(true, query.force_write).await.map_err(|error| info.locate(error))?.0
                ),
            };

            let started = Instant::now();
            let mut session = match execution {
                CursorExecution::Streaming(session) => session,
                CursorExecution::Declared(mut cursor) => {
                    let fetch = format!("FETCH {CURSOR_BATCH} FROM {}", cursor.name);
                    let mut observed = false;
                    loop {
                        let rows = cursor.run(&info, |connection| {
                            Box::pin(sqlx::query(AssertSqlSafe(fetch.clone())).persistent(false).fetch_all(connection))
                        }).await?;
                        if !observed {
                            info.elapsed = started.elapsed().into();
                            entry.record_query(&info);
                            observed = true;
                        }
                        let last = rows.len() < CURSOR_BATCH;
                        for row in rows {
                            yield row;
                        }
                        if last {
                            break;
                        }
                    }
                    let close = format!("CLOSE {}", cursor.name);
                    cursor.run(&info, |connection| {
                        Box::pin(sqlx::query(AssertSqlSafe(close.clone())).persistent(false).execute(connection))
                    }).await?;
                    cursor.open = false;
                    return;
                }
            };

            // Other queries in the transaction fail while this cursor holds its connection, instead of
            // waiting for it forever, such as from an `each` callback.
            let _hold = match &session {
                Session::Transaction(locked) => Some(locked.pinned().hold(Holder::Cursor)),
                Session::Pooled(_) => None,
            };
            let (connection, mut state) = match &mut session {
                Session::Pooled(connection) => (&mut ***connection, None),
                Session::Transaction(locked) => {
                    let (connection, state) = locked.statement(info.location);
                    (connection, Some(state))
                }
            };
            let mut observed = false;
            let mut rows = sqlx::query_with(query.sql, arguments).fetch(connection);
            let error = loop {
                match rows.try_next().await {
                    Ok(row) => {
                        if !observed {
                            if let Some(state) = state.take() {
                                state.answered();
                            }
                            info.elapsed = started.elapsed().into();
                            entry.record_query(&info);
                            observed = true;
                        }
                        match row {
                            Some(row) => yield row,
                            None => break None,
                        }
                    }
                    Err(error) => break Some(error),
                }
            };
            drop(rows);
            if let Some(state) = state {
                state.answered();
            }

            if let Session::Pooled(connection) = &mut session
                && finished(error.as_ref())
            {
                connection.mark_clean();
            }
            if let Some(error) = error {
                info.elapsed = started.elapsed().into();
                match &mut session {
                    Session::Pooled(_) => Err(pooled_error::<DB>(&info, error))?,
                    Session::Transaction(locked) => locked.finish::<()>(Err(error), &info)?,
                }
            }
        };

        let mut stream = Box::pin(stream);
        Box::pin(futures_util::stream::poll_fn(move |cx| {
            let _entered = span.enter();
            let polled = match &context {
                Some(context) => context
                    .clone()
                    .sync_scope(|| futures_util::Stream::poll_next(stream.as_mut(), cx)),
                None => futures_util::Stream::poll_next(stream.as_mut(), cx),
            };
            if let std::task::Poll::Ready(Some(Err(error))) = &polled {
                crate::foundation::telemetry::fail(&span, error);
            }

            polled
        }))
    }
}

/// Whether a statement ran to completion, leaving nothing unread on its connection: it succeeded, or
/// the server answered with an error that doesn't mean the connection is gone. A cancelled statement
/// never reaches here, and client-side failures, such as I/O, protocol, and decoding errors, may
/// leave a response half read.
fn finished(error: Option<&sqlx::Error>) -> bool {
    match error {
        None => true,
        Some(sqlx::Error::Database(error)) => !super::diagnostics::is_lost_database_error(error.as_ref()),
        Some(_) => false,
    }
}

/// Locate a pooled query's error. A SQLite busy error says which writer the query likely waited for,
/// because SQLite's own message names only the lock.
fn pooled_error<DB: Backend>(info: &QueryInfo, error: sqlx::Error) -> crate::Error {
    let in_transaction = super::callbacks::current().is_some();
    explain_busy::<DB>(info.error(error), Waiting::Pooled { in_transaction })
}

/// What a statement that SQLite reported busy was waiting on.
#[derive(Clone, Copy)]
pub(super) enum Waiting {
    /// A statement on a pooled connection, while this task does or doesn't run a transaction's closure.
    Pooled { in_transaction: bool },
    /// A statement in a transaction, which waits only for other connections.
    Transaction,
}

/// Put SQLite's busy errors in words, because SQLite's own message names only the lock.
pub(super) fn explain_busy<DB: Backend>(error: crate::Error, waiting: Waiting) -> crate::Error {
    if !matches!(DB::DRIVER, Driver::Sqlite) || !DB::retryable(&error) {
        return error;
    }
    // SQLITE_BUSY_SNAPSHOT: SQLite fails it at once, without waiting for the busy timeout...
    let snapshot = error
        .downcast_ref::<sqlx::Error>()
        .and_then(sqlx::Error::as_database_error)
        .and_then(sqlx::error::DatabaseError::code)
        .is_some_and(|code| code == "517");
    let message = match waiting {
        _ if snapshot => {
            "another connection wrote to the SQLite database after this transaction read it, so this transaction \
             can't write. Retry the transaction, such as with `transaction_with_attempts`"
        }
        Waiting::Pooled { in_transaction: true } => {
            "the SQLite database is locked by another write. This task has a transaction open, and SQLite allows \
             one writer, so once that transaction has written, a write on another connection to the same database \
             waits for it until the busy timeout. Run the write in the transaction, or after it"
        }
        Waiting::Pooled { in_transaction: false } => {
            "the SQLite database is locked by another connection's write, and the busy timeout passed. If this task \
             began a transaction with `begin` and has written in it, run this query inside `tx.scope` or through \
             `tx`, because a query beside the transaction waits for it"
        }
        Waiting::Transaction => {
            "the SQLite database is locked by another connection's write, and the busy timeout passed, so this \
             transaction couldn't write"
        }
    };
    error.context(message)
}

/// Rows a PostgreSQL server-side cursor fetches at a time inside a transaction.
const CURSOR_BATCH: usize = 1000;

/// Numbers server-side cursors, whose names must be unique within a transaction.
static CURSORS: AtomicU64 = AtomicU64::new(1);

/// Declare a PostgreSQL server-side cursor for `sql` in a transaction, first closing cursors dropped
/// since the last one. Returns `None` when PostgreSQL rejects the declaration, such as for a statement
/// that writes, so the caller reads the statement directly. A savepoint around the declaration keeps
/// that rejection from aborting the transaction. Declaring only plans the query, so reading it
/// afterwards doesn't run anything twice.
async fn declare<DB: Backend>(
    locked: &mut Locked<DB>,
    sql: &str,
    arguments: DB::Arguments,
    info: &QueryInfo,
) -> Result<Option<String>>
where
    for<'s> &'s mut DB::Connection: Executor<'s, Database = DB>,
    DB::Arguments: sqlx::IntoArguments<DB>,
{
    async fn statement<DB: Backend>(connection: &mut DB::Connection, sql: String) -> sqlx::Result<Option<DB::Row>>
    where
        for<'s> &'s mut DB::Connection: Executor<'s, Database = DB>,
        DB::Arguments: sqlx::IntoArguments<DB>,
    {
        sqlx::query(AssertSqlSafe(sql))
            .persistent(false)
            .fetch_optional(connection)
            .await
    }

    let unclosed = locked.pinned().take_unclosed_cursors();
    let name = format!("laravel_cursor_{}", CURSORS.fetch_add(1, Ordering::Relaxed));
    let declare = format!("DECLARE {name} NO SCROLL CURSOR FOR {sql}");
    locked
        .run(info, move |connection| {
            Box::pin(async move {
                for name in unclosed {
                    let exists = format!("SELECT 1 FROM pg_cursors WHERE name = '{name}'");
                    if statement::<DB>(connection, exists).await?.is_some() {
                        statement::<DB>(connection, format!("CLOSE {name}")).await?;
                    }
                }
                statement::<DB>(connection, "SAVEPOINT laravel_cursor".to_owned()).await?;
                let declared = sqlx::query_with(AssertSqlSafe(declare), arguments)
                    .persistent(false)
                    .execute(&mut *connection)
                    .await;
                match declared {
                    Ok(_) => {
                        statement::<DB>(connection, "RELEASE SAVEPOINT laravel_cursor".to_owned()).await?;
                        Ok(Some(name))
                    }
                    Err(error) if error.as_database_error().is_some() => {
                        statement::<DB>(connection, "ROLLBACK TO SAVEPOINT laravel_cursor".to_owned()).await?;
                        statement::<DB>(connection, "RELEASE SAVEPOINT laravel_cursor".to_owned()).await?;
                        Ok(None)
                    }
                    Err(error) => Err(error),
                }
            })
        })
        .await
}

/// A PostgreSQL server-side cursor declared in a transaction. One dropped before it closes is closed
/// before the next cursor opens on the connection, and the transaction's end closes it otherwise.
struct Declared<DB: Backend> {
    name: String,
    pinned: Pinned<DB>,
    open: bool,
}

impl<DB: Backend> Declared<DB> {
    /// Run one of the cursor's own statements.
    async fn run<T>(
        &self,
        info: &QueryInfo,
        statement: impl for<'s> FnOnce(&'s mut DB::Connection) -> BoxFuture<'s, sqlx::Result<T>>,
    ) -> Result<T> {
        let mut locked = self
            .pinned
            .lock_for_cursor()
            .await
            .map_err(|error| info.locate(error))?;
        locked.run(info, statement).await
    }
}

impl<DB: Backend> Drop for Declared<DB> {
    fn drop(&mut self) {
        if self.open {
            self.pinned.abandon_cursor(std::mem::take(&mut self.name));
        }
    }
}

async fn collect_sets<DB: Backend>(
    mut stream: BoxStream<'_, sqlx::Result<Either<DB::QueryResult, DB::Row>>>,
) -> sqlx::Result<Vec<ResultSet<DB>>> {
    let mut sets = Vec::new();
    let mut rows = Vec::new();
    while let Some(item) = stream.try_next().await? {
        match item {
            Either::Right(row) => rows.push(row),
            Either::Left(result) => sets.push(ResultSet {
                rows: std::mem::take(&mut rows),
                result,
            }),
        }
    }
    Ok(sets)
}

/// Extract the SQL operation (such as `SELECT`) and primary target table name (such as `orders`)
/// from a SQL statement. Returns `None` for the table when the statement has no single table
/// target (such as `SELECT 1`, `COMMIT`, or a subquery in `FROM`).
fn statement_target(query: &str) -> Option<(String, Option<String>)> {
    let mut scanner = SqlScanner::new(query);
    let mut token = scanner.next();
    while matches!(token, SqlToken::LParen) {
        token = scanner.next();
    }
    let SqlToken::Word(word) = token else {
        return None;
    };
    if !is_ascii_alpha(word) {
        return None;
    }

    let op = word.to_ascii_uppercase();
    if op == "WITH" {
        if let Some(target) = parse_cte(&mut scanner) {
            return Some(target);
        }
        return Some((op, None));
    }

    let collection = parse_table_for_op(&op, &mut scanner);
    Some((op, collection))
}

fn parse_cte(scanner: &mut SqlScanner<'_>) -> Option<(String, Option<String>)> {
    let saved = scanner.pos;
    let mut token = scanner.next();
    if token.is_keyword("RECURSIVE") {
        token = scanner.next();
    }
    loop {
        if !matches!(token, SqlToken::Word(_) | SqlToken::Ident(_)) {
            scanner.pos = saved;
            return None;
        }
        token = scanner.next();
        if matches!(token, SqlToken::LParen) {
            if !scanner.skip_balanced_parens() {
                scanner.pos = saved;
                return None;
            }
            token = scanner.next();
        }
        if !token.is_keyword("AS") {
            scanner.pos = saved;
            return None;
        }
        token = scanner.next();
        if token.is_keyword("NOT") {
            token = scanner.next();
        }
        if token.is_keyword("MATERIALIZED") {
            token = scanner.next();
        }
        if !matches!(token, SqlToken::LParen) || !scanner.skip_balanced_parens() {
            scanner.pos = saved;
            return None;
        }
        token = scanner.next();
        if matches!(token, SqlToken::Comma) {
            token = scanner.next();
            continue;
        }
        break;
    }
    let SqlToken::Word(word) = token else {
        scanner.pos = saved;
        return None;
    };
    if !is_ascii_alpha(word) {
        scanner.pos = saved;
        return None;
    }

    let op = word.to_ascii_uppercase();
    let collection = parse_table_for_op(&op, scanner);
    Some((op, collection))
}

fn parse_table_for_op(op: &str, scanner: &mut SqlScanner<'_>) -> Option<String> {
    match op {
        "SELECT" | "DELETE" => scanner.find_table_after_from(),
        "INSERT" | "REPLACE" => {
            let token = scanner.next();
            let mut token = scanner.skip_keywords(token, &["IGNORE", "LOW_PRIORITY", "DELAYED", "HIGH_PRIORITY"]);
            if token.is_keyword("INTO") {
                token = scanner.next();
            }
            scanner.read_table(token)
        }
        "UPDATE" => {
            let token = scanner.next();
            let token = scanner.skip_keywords(token, &["LOW_PRIORITY", "IGNORE", "ONLY"]);
            scanner.read_table(token)
        }
        "MERGE" => {
            let token = scanner.next();
            let token = scanner.skip_keywords(token, &["INTO", "ONLY"]);
            scanner.read_table(token)
        }
        "TRUNCATE" => {
            let token = scanner.next();
            let token = scanner.skip_keywords(token, &["TABLE", "ONLY"]);
            scanner.read_table(token)
        }
        "CREATE" | "ALTER" | "DROP" => {
            let token = scanner.next();
            let token = scanner.skip_keywords(token, &["TEMP", "TEMPORARY", "UNLOGGED", "GLOBAL", "LOCAL"]);
            if !token.is_keyword("TABLE") {
                return None;
            }
            let mut token = scanner.next();
            if token.is_keyword("IF") {
                token = scanner.next();
                if token.is_keyword("NOT") {
                    token = scanner.next();
                }
                if !token.is_keyword("EXISTS") {
                    return None;
                }
                token = scanner.next();
            }
            let token = scanner.skip_keywords(token, &["ONLY"]);
            scanner.read_table(token)
        }
        _ => None,
    }
}

enum SqlToken<'a> {
    Eof,
    Word(&'a str),
    Ident(String),
    LParen,
    RParen,
    Dot,
    Comma,
    Semicolon,
    Other,
}

impl SqlToken<'_> {
    fn is_keyword(&self, kw: &str) -> bool {
        matches!(self, Self::Word(word) if word.eq_ignore_ascii_case(kw))
    }
}

struct SqlScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SqlScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn find_table_after_from(&mut self) -> Option<String> {
        let mut depth = 0usize;
        loop {
            match self.next() {
                SqlToken::Eof => return None,
                SqlToken::Semicolon if depth == 0 => return None,
                SqlToken::LParen => depth += 1,
                SqlToken::RParen => depth = depth.saturating_sub(1),
                SqlToken::Word(word) if depth == 0 && word.eq_ignore_ascii_case("FROM") => {
                    let mut next = self.next();
                    if next.is_keyword("ONLY") {
                        next = self.next();
                    }
                    let table = self.read_table(next)?;
                    if matches!(self.next(), SqlToken::LParen) {
                        return None;
                    }
                    return Some(table);
                }
                _ => {}
            }
        }
    }

    fn read_table(&mut self, first: SqlToken<'a>) -> Option<String> {
        let mut name = match first {
            SqlToken::Word(word) => {
                if word.is_empty()
                    || word.eq_ignore_ascii_case("LATERAL")
                    || word.eq_ignore_ascii_case("SELECT")
                    || word.eq_ignore_ascii_case("VALUES")
                    || word.eq_ignore_ascii_case("WHERE")
                    || word.eq_ignore_ascii_case("SET")
                {
                    return None;
                }
                word.to_owned()
            }
            SqlToken::Ident(ident) if !ident.is_empty() => ident,
            _ => return None,
        };

        loop {
            let saved = self.pos;
            if !matches!(self.next(), SqlToken::Dot) {
                self.pos = saved;
                return Some(name);
            }
            match self.next() {
                SqlToken::Word(part) if !part.is_empty() => {
                    name.push('.');
                    name.push_str(part);
                }
                SqlToken::Ident(part) if !part.is_empty() => {
                    name.push('.');
                    name.push_str(&part);
                }
                _ => {
                    self.pos = saved;
                    return Some(name);
                }
            }
        }
    }

    /// The first token from `token` on that isn't one of `keywords` or part of SQLite's
    /// `OR <conflict>` clause.
    fn skip_keywords(&mut self, mut token: SqlToken<'a>, keywords: &[&str]) -> SqlToken<'a> {
        loop {
            if token.is_keyword("OR") {
                self.next();
            } else if !keywords.iter().any(|keyword| token.is_keyword(keyword)) {
                return token;
            }
            token = self.next();
        }
    }

    fn skip_balanced_parens(&mut self) -> bool {
        let mut depth = 1usize;
        while depth > 0 {
            match self.next() {
                SqlToken::Eof => return false,
                SqlToken::LParen => depth += 1,
                SqlToken::RParen => depth -= 1,
                _ => {}
            }
        }
        true
    }

    fn next(&mut self) -> SqlToken<'a> {
        while self.pos < self.bytes.len() {
            let c = self.bytes[self.pos];
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
                continue;
            }
            if c == b'-' && self.bytes.get(self.pos + 1) == Some(&b'-') {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if c == b'/' && self.bytes.get(self.pos + 1) == Some(&b'*') {
                self.pos += 2;
                while self.pos + 1 < self.bytes.len()
                    && !(self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/')
                {
                    self.pos += 1;
                }
                self.pos = if self.pos + 1 < self.bytes.len() {
                    self.pos + 2
                } else {
                    self.bytes.len()
                };
                continue;
            }

            match c {
                b'(' => {
                    self.pos += 1;
                    return SqlToken::LParen;
                }
                b')' => {
                    self.pos += 1;
                    return SqlToken::RParen;
                }
                b'.' => {
                    self.pos += 1;
                    return SqlToken::Dot;
                }
                b',' => {
                    self.pos += 1;
                    return SqlToken::Comma;
                }
                b';' => {
                    self.pos += 1;
                    return SqlToken::Semicolon;
                }
                b'\'' => {
                    self.skip_quoted(b'\'');
                    return SqlToken::Other;
                }
                b'"' | b'`' => {
                    return self.read_quoted(c).map_or(SqlToken::Other, SqlToken::Ident);
                }
                b'[' => {
                    return self.read_quoted(b']').map_or(SqlToken::Other, SqlToken::Ident);
                }
                _ => {}
            }

            if is_word_start(c) {
                let start = self.pos;
                self.pos += 1;
                while self.pos < self.bytes.len() && is_word_continue(self.bytes[self.pos]) {
                    self.pos += 1;
                }
                return SqlToken::Word(&self.src[start..self.pos]);
            }

            self.pos += 1;
            return SqlToken::Other;
        }

        SqlToken::Eof
    }

    fn skip_quoted(&mut self, close: u8) {
        self.pos += 1;
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == close {
                self.pos += 1;
                if self.bytes.get(self.pos) == Some(&close) {
                    self.pos += 1;
                    continue;
                }
                return;
            }
            self.pos += 1;
        }
    }

    fn read_quoted(&mut self, close: u8) -> Option<String> {
        self.pos += 1;
        let mut start = self.pos;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            if self.bytes[self.pos] == close {
                let end = self.pos;
                self.pos += 1;
                if self.bytes.get(self.pos) == Some(&close) {
                    out.push_str(&self.src[start..end]);
                    out.push(char::from(close));
                    self.pos += 1;
                    start = self.pos;
                    continue;
                }
                if out.is_empty() {
                    return Some(self.src[start..end].to_owned());
                }
                out.push_str(&self.src[start..end]);
                return Some(out);
            }
            self.pos += 1;
        }
        None
    }
}

fn is_ascii_alpha(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphabetic())
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_word_continue(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

#[cfg(test)]
mod tests {
    use super::statement_target;

    #[test]
    fn extracts_operation_and_table_from_sql() {
        let cases = [
            (
                r#"select "orders".* from "orders" where "orders"."id" = $1 limit 1"#,
                Some(("SELECT", Some("orders"))),
            ),
            (
                "SELECT * FROM `app`.`orders` WHERE `id` = ?",
                Some(("SELECT", Some("app.orders"))),
            ),
            (
                r#"select * from "public"."orders""#,
                Some(("SELECT", Some("public.orders"))),
            ),
            (
                r#"SELECT 'from fake', EXTRACT(YEAR FROM created_at), (SELECT count(*) FROM "items") FROM "orders""#,
                Some(("SELECT", Some("orders"))),
            ),
            (r#"SELECT * FROM ONLY "orders""#, Some(("SELECT", Some("orders")))),
            ("select 1", Some(("SELECT", None))),
            (
                r#"select * from (select * from "orders") as sub"#,
                Some(("SELECT", None)),
            ),
            ("select * from generate_series(1, 10)", Some(("SELECT", None))),
            (
                r#"insert into "jobs" ("queue", "payload") values ($1, $2)"#,
                Some(("INSERT", Some("jobs"))),
            ),
            (
                r#"insert or replace into "cache" ("key", "value") values (?, ?)"#,
                Some(("INSERT", Some("cache"))),
            ),
            (
                "INSERT IGNORE INTO `jobs` (`queue`) VALUES (?)",
                Some(("INSERT", Some("jobs"))),
            ),
            (
                r#"REPLACE INTO "sessions" ("id") VALUES (?)"#,
                Some(("REPLACE", Some("sessions"))),
            ),
            (
                r#"update "workflow_runs" set "status" = $1 where "id" = $2"#,
                Some(("UPDATE", Some("workflow_runs"))),
            ),
            (
                r#"UPDATE ONLY "orders" SET status = $1"#,
                Some(("UPDATE", Some("orders"))),
            ),
            (
                r#"delete from "workflow_waits" where "run_id" in ($1)"#,
                Some(("DELETE", Some("workflow_waits"))),
            ),
            (r#"TRUNCATE TABLE "sessions""#, Some(("TRUNCATE", Some("sessions")))),
            (
                r#"MERGE INTO "orders" USING "staging" ON orders.id = staging.id"#,
                Some(("MERGE", Some("orders"))),
            ),
            (
                r#"CREATE TABLE IF NOT EXISTS "users" ("id" integer primary key)"#,
                Some(("CREATE", Some("users"))),
            ),
            (
                r#"CREATE INDEX "orders_tenant_idx" ON "orders" ("tenant")"#,
                Some(("CREATE", None)),
            ),
            (
                r#"ALTER TABLE "users" ADD COLUMN "bio" text"#,
                Some(("ALTER", Some("users"))),
            ),
            (
                r#"DROP TABLE IF EXISTS "temp_imports""#,
                Some(("DROP", Some("temp_imports"))),
            ),
            (
                r#"WITH stale AS (SELECT id FROM "jobs" WHERE attempts > 3) DELETE FROM "jobs" WHERE id IN (SELECT id FROM stale)"#,
                Some(("DELETE", Some("jobs"))),
            ),
            (
                "/* load orders */\n-- primary lookup\n(SELECT * FROM \"orders\")",
                Some(("SELECT", Some("orders"))),
            ),
            ("COMMIT", Some(("COMMIT", None))),
            ("   ", None),
        ];

        for (sql, expected) in cases {
            let actual = statement_target(sql);
            let expected = expected.map(|(op, col)| (op.to_owned(), col.map(str::to_owned)));
            assert_eq!(actual, expected, "sql: {sql}");
        }
    }
}

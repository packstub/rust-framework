//! Query diagnostics, listeners, guards, error context, and error classification helpers.

use std::panic::Location;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::Result;
use crate::error::ErrorInternals as _;
use crate::time::ExactDuration;

use super::driver::DatabaseError;
use super::{Connection, DatabaseManager, Driver, Entry};

/// A bound value as query listeners see it.
///
/// A listener always sees the value's Rust type. It sees the value itself only when the query bound
/// it with `bind_visible`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Binding {
    /// The Rust type of the bound value, as `std::any::type_name` reports it.
    pub type_name: &'static str,
    /// The value's `Debug` output, or `None` unless the query bound it with `bind_visible`.
    pub value: Option<String>,
}

/// Details about a query that ran, which query listeners receive.
///
/// A failed query's [`QueryError`] holds these details too.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct QueryInfo {
    /// The name of the connection the query ran on.
    pub connection: String,
    /// The connection's SQL dialect, which tells MariaDB from MySQL.
    pub driver: Driver,
    /// The SQL as sent, with placeholders and without bound values.
    pub sql: String,
    /// The bound values, in placeholder order.
    pub bindings: Vec<Binding>,
    /// Whether a read method, such as `select`, ran the query. A read may still have run on the
    /// writer, such as inside a transaction or after a sticky write.
    pub read: bool,
    /// Whether the query joined a transaction open on its connection without going through `tx`.
    pub joined_transaction: bool,
    /// How long the database took to run the query, not counting the wait for a pooled connection.
    pub elapsed: ExactDuration,
    /// Where the application built the query, such as its `db::query!` call. A transaction's begin,
    /// commit, rollback, or savepoint points inside Laravel.
    pub location: &'static Location<'static>,
}

impl QueryInfo {
    /// The query's error, located where the application built the query.
    pub(super) fn error(&self, error: DatabaseError) -> crate::Error {
        let reason = match error.as_server_error() {
            Some(server) => server.message.clone(),
            None => error.to_string(),
        };
        let context = QueryError {
            reason,
            query: self.clone(),
        };

        self.locate(crate::Error::wrap(error, context).stating_its_causes())
    }

    /// Points `error` at the application's query while keeping its trace for the debug page's application frame.
    pub(super) fn locate(&self, error: crate::Error) -> crate::Error {
        error.returned_at(self.location)
    }
}

/// The context of a failed query: the database's reason and the query that failed.
///
/// The error's message starts with the reason, followed by the connection, the driver, and the SQL
/// with its placeholders:
///
/// ```text
/// no such table: posts (Connection: primary, Driver: SQLite, SQL: SELECT * FROM posts)
/// ```
///
/// [`Error::is`](crate::Error::is) reports a failed query's underlying error as a
/// [`DatabaseError`]. To read the failed query, call
/// [`Error::downcast_ref`](crate::Error::downcast_ref) with `QueryError`.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct QueryError {
    reason: String,
    /// The query that failed.
    pub query: QueryInfo,
}

impl std::fmt::Display for QueryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let QueryInfo {
            connection,
            driver,
            sql,
            ..
        } = &self.query;

        write!(
            formatter,
            "{} (Connection: {connection}, Driver: {driver}, SQL: {sql})",
            self.reason
        )
    }
}

impl std::error::Error for QueryError {}

/// What a failed query's span exports: the database's code for the error, never its message, which
/// can quote a bound value.
fn summary(error: &(dyn std::error::Error + 'static)) -> Option<crate::foundation::telemetry::Summary> {
    use crate::foundation::telemetry::Summary;

    let error = error.downcast_ref::<DatabaseError>()?;
    let Some(server) = error.as_server_error() else {
        return Some(Summary::new("_OTHER", "database error"));
    };
    if let Some(errno) = server.mysql_errno {
        let number = errno.to_string();
        return Some(Summary::new(&number, format!("database error {number}")).with_response_status_code(number));
    }

    Some(match server.code.as_deref() {
        Some(code) => Summary::new(code, format!("database error {code}")).with_response_status_code(code),
        None => Summary::new("_OTHER", "database error"),
    })
}

inventory::submit! { crate::foundation::telemetry::Summarizer(summary) }

type Listener = Arc<dyn Fn(&QueryInfo) + Send + Sync>;
type Before = Arc<dyn Fn(&QueryInfo) -> Result<()> + Send + Sync>;
type BeforeTransaction = Arc<dyn Fn(&str, usize) -> Result<()> + Send + Sync>;

#[derive(Default)]
struct Hooks {
    listeners: Vec<Listener>,
    before: Vec<Before>,
    before_transaction: Vec<BeforeTransaction>,
}

#[derive(Default)]
pub(super) struct Diagnostics(Mutex<Hooks>);

impl Diagnostics {
    fn hooks(&self) -> MutexGuard<'_, Hooks> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn listen(&self, callback: impl Fn(&QueryInfo) + Send + Sync + 'static) {
        self.hooks().listeners.push(Arc::new(callback));
    }

    fn before(&self, callback: impl Fn(&QueryInfo) -> Result<()> + Send + Sync + 'static) {
        self.hooks().before.push(Arc::new(callback));
    }

    fn before_transaction(&self, callback: impl Fn(&str, usize) -> Result<()> + Send + Sync + 'static) {
        self.hooks().before_transaction.push(Arc::new(callback));
    }
}

impl Entry {
    pub(super) fn before_transaction(&self, level: usize) -> Result<()> {
        for callback in self.hooks(|hooks| &hooks.before_transaction) {
            callback(&self.name, level)?;
        }
        Ok(())
    }

    pub(super) fn before_query(&self, info: &QueryInfo) -> Result<()> {
        for callback in self.hooks(|hooks| &hooks.before) {
            callback(info)?;
        }
        Ok(())
    }

    pub(super) fn record_query(&self, info: &QueryInfo) {
        for listener in self.hooks(|hooks| &hooks.listeners) {
            listener(info);
        }
    }

    fn hooks<T: Clone>(&self, select: impl Fn(&Hooks) -> &Vec<T>) -> Vec<T> {
        [&self.global_diagnostics, &self.diagnostics]
            .into_iter()
            .flat_map(|diagnostics| select(&diagnostics.hooks()).clone())
            .collect()
    }
}

impl DatabaseManager {
    /// Call `callback` before every connection begins a transaction or savepoint. Returning an error
    /// stops the transaction from beginning and returns that error.
    ///
    /// The callback receives the connection name and the nesting level the transaction begins in:
    /// 0 for a root transaction, and 1 or more for a savepoint.
    pub fn before_starting_transaction(&self, callback: impl Fn(&str, usize) -> Result<()> + Send + Sync + 'static) {
        self.diagnostics.before_transaction(callback);
    }

    /// Call `callback` after each successful query on every connection. See [`db::listen`](super::listen).
    pub fn listen(&self, callback: impl Fn(&QueryInfo) + Send + Sync + 'static) {
        self.diagnostics.listen(callback);
    }

    /// Call `callback` before every query on every connection runs, before the query acquires a
    /// pooled connection.
    pub fn before_executing(&self, callback: impl Fn(&QueryInfo) -> Result<()> + Send + Sync + 'static) {
        self.diagnostics.before(callback);
    }
}

impl Connection {
    /// Call `callback` before this connection begins a transaction or savepoint. See
    /// [`DatabaseManager::before_starting_transaction`].
    pub fn before_starting_transaction(&self, callback: impl Fn(&str, usize) -> Result<()> + Send + Sync + 'static) {
        self.entry.diagnostics.before_transaction(callback);
    }

    /// Call `callback` after each successful query on this connection. See [`db::listen`](super::listen).
    pub fn listen(&self, callback: impl Fn(&QueryInfo) + Send + Sync + 'static) {
        self.entry.diagnostics.listen(callback);
    }

    /// Call `callback` before every query on this connection. See
    /// [`DatabaseManager::before_executing`].
    pub fn before_executing(&self, callback: impl Fn(&QueryInfo) -> Result<()> + Send + Sync + 'static) {
        self.entry.diagnostics.before(callback);
    }
}

/// Return whether `error` is a database's unique constraint violation, such as a duplicate email
/// address.
#[must_use]
pub fn is_unique_violation(error: &crate::Error) -> bool {
    error
        .downcast_ref::<DatabaseError>()
        .is_some_and(DatabaseError::is_unique_violation)
}

/// Return whether `error` is a foreign key constraint violation from the database, such as
/// referencing a missing parent row or deleting a row that another table still references.
#[must_use]
pub fn is_foreign_key_violation(error: &crate::Error) -> bool {
    error
        .downcast_ref::<DatabaseError>()
        .is_some_and(DatabaseError::is_foreign_key_violation)
}

/// Return whether `error` is a `CHECK` constraint violation from the database.
#[must_use]
pub fn is_check_violation(error: &crate::Error) -> bool {
    error
        .downcast_ref::<DatabaseError>()
        .is_some_and(DatabaseError::is_check_violation)
}

/// Return whether `error` means the connection broke, or reached a server that can't serve it, such
/// as a primary demoted to a read-only replica. Authentication and SQL errors return `false`.
#[must_use]
pub fn is_lost_connection(error: &crate::Error) -> bool {
    error
        .downcast_ref::<DatabaseError>()
        .is_some_and(DatabaseError::is_lost_connection)
}

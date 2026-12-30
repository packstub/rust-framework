//! SQLite driver built on `rusqlite` with one dedicated worker thread per connection and
//! `InterruptHandle` cancellation on future drop.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use futures_util::stream::BoxStream;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use rusqlite::types::{Value as SqliteParam, ValueRef};
use rusqlite::{Connection, InterruptHandle, OpenFlags};
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::config::database::{SqliteJournalMode, SqliteOptions, SqliteSynchronous};
use crate::db::{RawColumn, Value};
use crate::numeric::Decimal;

use super::error::{DatabaseError, ErrorKind, ServerError, classify_sqlite};
use super::{DriverResult, DriverRow, LastInsertId};

const STREAM_BATCH_SIZE: usize = 64;

type SqliteResultSet = (Vec<SqliteRow>, DriverResult);

enum Command {
    Ping {
        reply: oneshot::Sender<Result<(), DatabaseError>>,
    },
    IsAutocommit {
        reply: oneshot::Sender<Result<bool, DatabaseError>>,
    },
    ExecuteSimple {
        sql: String,
        reply: oneshot::Sender<Result<DriverResult, DatabaseError>>,
    },
    ColumnNames {
        sql: String,
        reply: oneshot::Sender<Result<Vec<String>, DatabaseError>>,
    },
    QueryAll {
        sql: String,
        params: Vec<SqliteParam>,
        persistent: bool,
        reply: oneshot::Sender<Result<Vec<SqliteRow>, DatabaseError>>,
    },
    QueryOne {
        sql: String,
        params: Vec<SqliteParam>,
        persistent: bool,
        reply: oneshot::Sender<Result<Option<SqliteRow>, DatabaseError>>,
    },
    Execute {
        sql: String,
        params: Vec<SqliteParam>,
        persistent: bool,
        reply: oneshot::Sender<Result<DriverResult, DatabaseError>>,
    },
    Returning {
        sql: String,
        params: Vec<SqliteParam>,
        limit: usize,
        reply: oneshot::Sender<Result<(Vec<SqliteRow>, bool), DatabaseError>>,
    },
    QueryResultSets {
        sql: String,
        params: Vec<SqliteParam>,
        reply: oneshot::Sender<Result<Vec<SqliteResultSet>, DatabaseError>>,
    },
    Stream {
        sql: String,
        params: Vec<SqliteParam>,
        tx: tokio::sync::mpsc::Sender<Result<Vec<SqliteRow>, DatabaseError>>,
    },
    Close,
}

pub(crate) struct SqliteConn {
    tx: Option<mpsc::Sender<Command>>,
    interrupt: Arc<InterruptHandle>,
    closed: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    read_only: bool,
}

struct CancelGuard<'a> {
    interrupt: &'a InterruptHandle,
    armed: bool,
}

impl<'a> CancelGuard<'a> {
    const fn new(interrupt: &'a InterruptHandle) -> Self {
        Self { interrupt, armed: true }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.interrupt.interrupt();
        }
    }
}

impl SqliteConn {
    pub(crate) async fn connect(
        options: &SqliteOptions,
        deadline: tokio::time::Instant,
    ) -> Result<Self, DatabaseError> {
        let read_only = options.read_only;
        let options = options.clone();
        let (init_tx, init_rx) = oneshot::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let closed = Arc::new(AtomicBool::new(false));
        let worker_closed = Arc::clone(&closed);

        let worker = std::thread::Builder::new()
            .name("laravel-sqlite".into())
            .spawn(move || {
                let conn = match open_sqlite(&options) {
                    Ok(conn) => conn,
                    Err(error) => {
                        worker_closed.store(true, Ordering::Release);
                        let _ = init_tx.send(Err(error));
                        return;
                    }
                };
                let interrupt = conn.get_interrupt_handle();
                if init_tx.send(Ok(interrupt)).is_err() {
                    worker_closed.store(true, Ordering::Release);
                    return;
                }
                worker_loop(conn, &cmd_rx);
                worker_closed.store(true, Ordering::Release);
            })
            .map_err(DatabaseError::Io)?;

        let interrupt = match tokio::time::timeout_at(deadline, init_rx).await {
            Ok(Ok(Ok(interrupt))) => interrupt,
            Ok(Ok(Err(error))) => {
                let _ = worker.join();
                return Err(error);
            }
            Ok(Err(_)) => {
                let _ = worker.join();
                return Err(DatabaseError::Protocol(
                    "SQLite worker thread terminated during connect".into(),
                ));
            }
            Err(_) => {
                drop(cmd_tx);
                return Err(DatabaseError::PoolTimedOut);
            }
        };

        Ok(Self {
            tx: Some(cmd_tx),
            interrupt: Arc::new(interrupt),
            closed,
            worker: Some(worker),
            read_only,
        })
    }

    pub(crate) const fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.tx.is_none()
    }

    pub(crate) async fn ping(&mut self) -> Result<(), DatabaseError> {
        self.request(|reply| Command::Ping { reply }).await
    }

    pub(crate) async fn is_autocommit(&mut self) -> Result<bool, DatabaseError> {
        self.request(|reply| Command::IsAutocommit { reply }).await
    }

    /// Closes the SQLite connection deterministically and waits for the worker thread to exit so
    /// `-wal` / `-shm` files are checkpointed and removed before returning.
    pub(crate) async fn close(self) {
        let _ = tokio::task::spawn_blocking(move || self.close_blocking()).await;
    }

    /// Closes the SQLite connection as [`Self::close`] does, for callers that can't await.
    pub(crate) fn close_blocking(mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Command::Close);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub(crate) async fn execute_simple(&mut self, sql: &str) -> Result<DriverResult, DatabaseError> {
        let sql = sql.to_owned();
        self.request(|reply| Command::ExecuteSimple { sql, reply }).await
    }

    pub(crate) async fn column_names(&mut self, sql: &str) -> Result<Vec<String>, DatabaseError> {
        let sql = sql.to_owned();
        self.request(|reply| Command::ColumnNames { sql, reply }).await
    }

    pub(crate) async fn query_all(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
    ) -> Result<Vec<SqliteRow>, DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let sql = sql.to_owned();
        self.request(|reply| Command::QueryAll {
            sql,
            params: encoded,
            persistent,
            reply,
        })
        .await
    }

    pub(crate) async fn query_one(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
    ) -> Result<Option<SqliteRow>, DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let sql = sql.to_owned();
        self.request(|reply| Command::QueryOne {
            sql,
            params: encoded,
            persistent,
            reply,
        })
        .await
    }

    pub(crate) async fn execute(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
    ) -> Result<DriverResult, DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let sql = sql.to_owned();
        self.request(|reply| Command::Execute {
            sql,
            params: encoded,
            persistent,
            reply,
        })
        .await
    }

    pub(crate) async fn returning(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        limit: usize,
    ) -> Result<(Vec<SqliteRow>, bool), DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let sql = sql.to_owned();
        self.request(|reply| Command::Returning {
            sql,
            params: encoded,
            limit,
            reply,
        })
        .await
    }

    pub(crate) async fn query_result_sets(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
    ) -> Result<Vec<(Vec<SqliteRow>, DriverResult)>, DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let sql = sql.to_owned();
        self.request(|reply| Command::QueryResultSets {
            sql,
            params: encoded,
            reply,
        })
        .await
    }

    pub(crate) async fn query_stream<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [Value<'static>],
        time_precision: u8,
    ) -> Result<BoxStream<'a, Result<DriverRow, DatabaseError>>, DatabaseError> {
        let encoded = encode_params(params, time_precision)?;
        let (batch_tx, batch_rx) = tokio::sync::mpsc::channel(4);
        let Some(tx) = self.tx.as_ref() else {
            return Err(DatabaseError::Protocol("SQLite connection is closed".into()));
        };
        tx.send(Command::Stream {
            sql: sql.to_owned(),
            params: encoded,
            tx: batch_tx,
        })
        .map_err(|_| DatabaseError::Protocol("SQLite worker thread terminated unexpectedly".into()))?;

        let interrupt = Arc::clone(&self.interrupt);
        struct StreamState {
            rx: tokio::sync::mpsc::Receiver<Result<Vec<SqliteRow>, DatabaseError>>,
            buffer: std::vec::IntoIter<SqliteRow>,
            interrupt: Arc<InterruptHandle>,
            finished: bool,
        }
        impl Drop for StreamState {
            fn drop(&mut self) {
                if !self.finished {
                    self.interrupt.interrupt();
                }
            }
        }

        let state = StreamState {
            rx: batch_rx,
            buffer: Vec::new().into_iter(),
            interrupt,
            finished: false,
        };

        let stream = futures_util::stream::unfold(state, |mut state| async move {
            loop {
                if let Some(row) = state.buffer.next() {
                    return Some((Ok(DriverRow::Sqlite(row)), state));
                }
                match state.rx.recv().await {
                    Some(Ok(batch)) => {
                        state.buffer = batch.into_iter();
                    }
                    Some(Err(error)) => {
                        state.finished = true;
                        return Some((Err(error), state));
                    }
                    None => {
                        state.finished = true;
                        drop(state);
                        return None;
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }

    async fn request<T>(
        &mut self,
        make_cmd: impl FnOnce(oneshot::Sender<Result<T, DatabaseError>>) -> Command,
    ) -> Result<T, DatabaseError> {
        let Some(tx) = self.tx.as_ref() else {
            return Err(DatabaseError::Protocol("SQLite connection is closed".into()));
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(make_cmd(reply_tx))
            .map_err(|_| DatabaseError::Protocol("SQLite worker thread terminated unexpectedly".into()))?;

        let mut guard = CancelGuard::new(&self.interrupt);
        let reply = reply_rx.await;
        guard.disarm();

        match reply {
            Ok(result) => result,
            Err(_) => Err(DatabaseError::Protocol(
                "SQLite worker thread panicked or closed without replying".into(),
            )),
        }
    }
}

impl Drop for SqliteConn {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Command::Close);
        }
    }
}

fn open_sqlite(options: &SqliteOptions) -> Result<Connection, DatabaseError> {
    let mut flags = OpenFlags::SQLITE_OPEN_NO_MUTEX;
    if options.read_only {
        flags |= OpenFlags::SQLITE_OPEN_READ_ONLY;
    } else {
        flags |= OpenFlags::SQLITE_OPEN_READ_WRITE;
        if options.create_if_missing {
            flags |= OpenFlags::SQLITE_OPEN_CREATE;
        }
    }
    if options.shared_cache {
        flags |= OpenFlags::SQLITE_OPEN_SHARED_CACHE;
    } else {
        flags |= OpenFlags::SQLITE_OPEN_PRIVATE_CACHE;
    }

    let in_memory = options.in_memory || options.filename == std::path::Path::new(":memory:");
    let conn = if in_memory {
        if options.shared_cache {
            flags |= OpenFlags::SQLITE_OPEN_URI;
            Connection::open_with_flags("file::memory:?cache=shared", flags)
        } else {
            Connection::open_in_memory_with_flags(flags)
        }
    } else if let Some(vfs) = &options.vfs {
        Connection::open_with_flags_and_vfs(&options.filename, flags, vfs.as_str())
    } else {
        Connection::open_with_flags(&options.filename, flags)
    }
    .map_err(map_rusqlite_error)?;

    conn.set_prepared_statement_cache_capacity(options.statement_cache_capacity);
    let busy: Duration = options.busy_timeout.into();
    conn.busy_timeout(busy).map_err(map_rusqlite_error)?;

    let mut pragmas = String::new();
    pragmas.push_str(if options.foreign_keys {
        "PRAGMA foreign_keys = ON;"
    } else {
        "PRAGMA foreign_keys = OFF;"
    });

    if let Some(mode) = options
        .journal_mode
        .or_else(|| (!options.read_only && !in_memory).then_some(SqliteJournalMode::Wal))
    {
        pragmas.push_str("PRAGMA journal_mode = ");
        pragmas.push_str(mode.as_str());
        pragmas.push(';');
    }

    let sync_mode = options.synchronous.unwrap_or(SqliteSynchronous::Normal);
    pragmas.push_str("PRAGMA synchronous = ");
    pragmas.push_str(sync_mode.as_str());
    pragmas.push(';');

    conn.execute_batch(&pragmas).map_err(map_rusqlite_error)?;
    Ok(conn)
}

fn worker_loop(conn: Connection, rx: &mpsc::Receiver<Command>) {
    while let Ok(command) = rx.recv() {
        match command {
            Command::Ping { reply } => {
                let _ = reply.send(conn.execute_batch("").map_err(map_rusqlite_error));
            }
            Command::IsAutocommit { reply } => {
                let _ = reply.send(Ok(conn.is_autocommit()));
            }
            Command::ExecuteSimple { sql, reply } => {
                let res = (|| {
                    let before = conn.total_changes();
                    conn.execute_batch(&sql).map_err(map_rusqlite_error)?;
                    let diff = conn.total_changes().saturating_sub(before);
                    Ok(DriverResult {
                        rows_affected: diff,
                        last_insert_id: Some(LastInsertId::Signed(conn.last_insert_rowid())),
                    })
                })();
                let _ = reply.send(res);
            }
            Command::ColumnNames { sql, reply } => {
                let res = (|| {
                    let stmt = conn.prepare(&sql).map_err(map_rusqlite_error)?;
                    Ok(stmt.column_names().map(str::to_owned).collect())
                })();
                let _ = reply.send(res);
            }
            Command::QueryAll {
                sql,
                params,
                persistent,
                reply,
            } => {
                let res = run_query_all(&conn, &sql, &params, persistent);
                let _ = reply.send(res);
            }
            Command::QueryOne {
                sql,
                params,
                persistent,
                reply,
            } => {
                let res = run_query_one(&conn, &sql, &params, persistent);
                let _ = reply.send(res);
            }
            Command::Execute {
                sql,
                params,
                persistent,
                reply,
            } => {
                let res = run_execute(&conn, &sql, &params, persistent);
                let _ = reply.send(res);
            }
            Command::Returning {
                sql,
                params,
                limit,
                reply,
            } => {
                let res = run_returning(&conn, &sql, &params, limit);
                let _ = reply.send(res);
            }
            Command::QueryResultSets { sql, params, reply } => {
                let res = run_result_sets(&conn, &sql, &params);
                let _ = reply.send(res);
            }
            Command::Stream { sql, params, tx } => {
                run_stream(&conn, &sql, &params, &tx);
            }
            Command::Close => break,
        }
    }
    // `conn` drops here synchronously on the worker thread, running `sqlite3_close_v2` and
    // checkpointing / removing `-wal` and `-shm` files before the thread exits.
    drop(conn);
}

fn row_columns(row: &rusqlite::Row<'_>) -> Arc<[String]> {
    Arc::from(row.as_ref().column_names().map(str::to_owned).collect::<Vec<_>>())
}

fn with_stmt<T>(
    conn: &Connection,
    sql: &str,
    persistent: bool,
    run: impl FnOnce(&mut rusqlite::Statement<'_>) -> Result<T, DatabaseError>,
) -> Result<T, DatabaseError> {
    if persistent {
        let mut stmt = conn.prepare_cached(sql).map_err(map_rusqlite_error)?;
        run(&mut stmt)
    } else {
        let mut stmt = conn.prepare(sql).map_err(map_rusqlite_error)?;
        run(&mut stmt)
    }
}

fn read_rows_from_stmt(
    stmt: &mut rusqlite::Statement<'_>,
    params: &[SqliteParam],
) -> Result<Vec<SqliteRow>, DatabaseError> {
    // Read column names after stepping so `ALTER TABLE ADD COLUMN` + `SELECT *` sees the new schema.
    let mut rows_iter = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(map_rusqlite_error)?;
    let mut columns: Option<Arc<[String]>> = None;
    let mut out = Vec::new();
    while let Some(row) = rows_iter.next().map_err(map_rusqlite_error)? {
        let cols = columns.get_or_insert_with(|| row_columns(row));
        out.push(extract_row(row, Arc::clone(cols))?);
    }
    Ok(out)
}

fn run_query_all(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
    persistent: bool,
) -> Result<Vec<SqliteRow>, DatabaseError> {
    with_stmt(conn, sql, persistent, |stmt| read_rows_from_stmt(stmt, params))
}

fn run_query_one(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
    persistent: bool,
) -> Result<Option<SqliteRow>, DatabaseError> {
    with_stmt(conn, sql, persistent, |stmt| {
        let mut rows_iter = stmt
            .query(rusqlite::params_from_iter(params.iter()))
            .map_err(map_rusqlite_error)?;
        match rows_iter.next().map_err(map_rusqlite_error)? {
            Some(row) => Ok(Some(extract_row(row, row_columns(row))?)),
            None => Ok(None),
        }
    })
}

fn run_execute(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
    persistent: bool,
) -> Result<DriverResult, DatabaseError> {
    let before = conn.total_changes();
    with_stmt(conn, sql, persistent, |stmt| {
        let mut rows = stmt
            .query(rusqlite::params_from_iter(params.iter()))
            .map_err(map_rusqlite_error)?;
        while rows.next().map_err(map_rusqlite_error)?.is_some() {}
        Ok(())
    })?;
    let rows_affected = conn.total_changes().saturating_sub(before);
    Ok(DriverResult {
        rows_affected,
        last_insert_id: Some(LastInsertId::Signed(conn.last_insert_rowid())),
    })
}

fn run_result_sets(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
) -> Result<Vec<(Vec<SqliteRow>, DriverResult)>, DatabaseError> {
    use rusqlite::fallible_iterator::FallibleIterator as _;

    let mut sets = Vec::new();
    let mut offset = 0usize;
    let mut batch = rusqlite::Batch::new(conn, sql);
    while let Some(mut stmt) = batch.next().map_err(map_rusqlite_error)? {
        let count = stmt.parameter_count();
        let slice = params.get(offset..offset + count).ok_or_else(|| {
            DatabaseError::Encode(format!(
                "not enough parameters for SQLite batch statement: expected at least {}, got {}",
                offset + count,
                params.len()
            ))
        })?;
        offset += count;
        let before = conn.total_changes();
        let rows = read_rows_from_stmt(&mut stmt, slice)?;
        let rows_affected = conn.total_changes().saturating_sub(before);
        let result = DriverResult {
            rows_affected,
            last_insert_id: Some(LastInsertId::Signed(conn.last_insert_rowid())),
        };
        sets.push((rows, result));
    }
    Ok(sets)
}

fn run_returning(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
    limit: usize,
) -> Result<(Vec<SqliteRow>, bool), DatabaseError> {
    let before = conn.total_changes();
    let mut stmt = conn.prepare_cached(sql).map_err(map_rusqlite_error)?;
    let mut rows_iter = stmt
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(map_rusqlite_error)?;
    let mut columns: Option<Arc<[String]>> = None;
    let mut out = Vec::new();
    let mut any = false;
    while let Some(row) = rows_iter.next().map_err(map_rusqlite_error)? {
        any = true;
        if out.len() < limit {
            let cols = columns.get_or_insert_with(|| row_columns(row));
            out.push(extract_row(row, Arc::clone(cols))?);
        }
    }
    drop(rows_iter);
    drop(stmt);
    let modified = any || conn.total_changes() > before;
    Ok((out, modified))
}

fn run_stream(
    conn: &Connection,
    sql: &str,
    params: &[SqliteParam],
    tx: &tokio::sync::mpsc::Sender<Result<Vec<SqliteRow>, DatabaseError>>,
) {
    let mut stmt = match conn.prepare_cached(sql) {
        Ok(stmt) => stmt,
        Err(error) => {
            let _ = tx.blocking_send(Err(map_rusqlite_error(error)));
            return;
        }
    };
    let mut rows_iter = match stmt.query(rusqlite::params_from_iter(params.iter())) {
        Ok(rows) => rows,
        Err(error) => {
            let _ = tx.blocking_send(Err(map_rusqlite_error(error)));
            return;
        }
    };
    let mut columns: Option<Arc<[String]>> = None;
    let mut batch = Vec::with_capacity(STREAM_BATCH_SIZE);
    loop {
        match rows_iter.next() {
            Ok(Some(row)) => {
                let cols = columns.get_or_insert_with(|| row_columns(row));
                match extract_row(row, Arc::clone(cols)) {
                    Ok(extracted) => batch.push(extracted),
                    Err(error) => {
                        let _ = tx.blocking_send(Err(error));
                        return;
                    }
                }
                if batch.len() >= STREAM_BATCH_SIZE {
                    let to_send = std::mem::replace(&mut batch, Vec::with_capacity(STREAM_BATCH_SIZE));
                    if tx.blocking_send(Ok(to_send)).is_err() {
                        return;
                    }
                }
            }
            Ok(None) => {
                if !batch.is_empty() {
                    let _ = tx.blocking_send(Ok(batch));
                }
                return;
            }
            Err(error) => {
                if !batch.is_empty() && tx.blocking_send(Ok(batch)).is_err() {
                    return;
                }
                let _ = tx.blocking_send(Err(map_rusqlite_error(error)));
                return;
            }
        }
    }
}

fn extract_row(row: &rusqlite::Row<'_>, columns: Arc<[String]>) -> Result<SqliteRow, DatabaseError> {
    let mut values = Vec::with_capacity(columns.len());
    for index in 0..columns.len() {
        let cell = match row.get_ref(index).map_err(map_rusqlite_error)? {
            ValueRef::Null => SqliteCell::Null,
            ValueRef::Integer(n) => SqliteCell::Integer(n),
            ValueRef::Real(v) => SqliteCell::Real(v),
            ValueRef::Text(bytes) => SqliteCell::Text(String::from_utf8_lossy(bytes).into_owned()),
            ValueRef::Blob(bytes) => SqliteCell::Blob(bytes.to_vec()),
        };
        values.push(cell);
    }
    Ok(SqliteRow { columns, values })
}

fn map_rusqlite_error(error: rusqlite::Error) -> DatabaseError {
    match error {
        rusqlite::Error::SqliteFailure(ffi_err, message) => {
            let extended = ffi_err.extended_code;
            let text = message.unwrap_or_else(|| ffi_err.to_string());
            DatabaseError::Database(ServerError {
                message: text,
                code: Some(extended.to_string()),
                mysql_errno: None,
                constraint: None,
                routine: None,
                kind: classify_sqlite(extended),
            })
        }
        other => DatabaseError::Database(ServerError {
            message: other.to_string(),
            code: None,
            mysql_errno: None,
            constraint: None,
            routine: None,
            kind: ErrorKind::Other,
        }),
    }
}

fn encode_params(params: &[Value<'static>], time_precision: u8) -> Result<Vec<SqliteParam>, DatabaseError> {
    let mut out = Vec::with_capacity(params.len());
    for value in params {
        if value.is_null() {
            out.push(SqliteParam::Null);
            continue;
        }
        let param = match value {
            Value::Boolean(Some(b)) => SqliteParam::Integer(i64::from(*b)),
            Value::SmallInteger(Some(n)) => SqliteParam::Integer(i64::from(*n)),
            Value::Integer(Some(n)) => SqliteParam::Integer(i64::from(*n)),
            Value::BigInteger(Some(n)) => SqliteParam::Integer(*n),
            Value::UnsignedInteger(Some(n)) => {
                let signed = i64::try_from(*n)
                    .map_err(|_| DatabaseError::Encode(format!("unsigned integer {n} exceeds i64::MAX")))?;
                SqliteParam::Integer(signed)
            }
            Value::Real(Some(v)) => SqliteParam::Real(f64::from(*v)),
            Value::Double(Some(v)) => SqliteParam::Real(*v),
            Value::Text(Some(text)) => SqliteParam::Text(text.clone().into_owned()),
            Value::Binary(Some(bytes)) => SqliteParam::Blob(bytes.clone().into_owned()),
            Value::Date(Some(date)) => SqliteParam::Text(crate::db::temporal::sqlite::date(*date)),
            Value::Time(Some(time)) => SqliteParam::Text(crate::db::temporal::sqlite::time(*time, time_precision)),
            Value::DateTime(Some(dt)) => SqliteParam::Text(crate::db::temporal::sqlite::datetime(*dt, time_precision)),
            Value::Timestamp(Some(ts)) => {
                SqliteParam::Text(crate::db::temporal::sqlite::timestamp(*ts, time_precision))
            }
            Value::Decimal(Some(decimal)) => SqliteParam::Text(decimal.to_string()),
            Value::Json(Some(encoded)) => {
                let payload = encoded
                    .0
                    .as_ref()
                    .map_err(|error| DatabaseError::Encode(error.to_string()))?;
                SqliteParam::Text(payload.to_json_string())
            }
            Value::Uuid(Some(uuid)) => SqliteParam::Text(uuid.to_string()),
            Value::Ulid(Some(ulid)) => SqliteParam::Text(ulid.to_string()),
            Value::Vector(Some(_)) => {
                return Err(DatabaseError::Encode("SQLite doesn't support vector bindings".into()));
            }
            _ => unreachable!("null values handled above"),
        };
        out.push(param);
    }
    Ok(out)
}

#[derive(Clone, Debug)]
pub(crate) enum SqliteCell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Clone)]
pub(crate) struct SqliteRow {
    columns: Arc<[String]>,
    values: Vec<SqliteCell>,
}

impl fmt::Debug for SqliteRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteRow")
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl SqliteRow {
    pub(crate) fn len(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn column_names(&self) -> Vec<&str> {
        self.columns.iter().map(String::as_str).collect()
    }

    pub(crate) fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column == name)
    }

    pub(crate) fn is_null(&self, index: usize) -> Result<bool, DatabaseError> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Ok(true),
            Some(_) => Ok(false),
            None => Err(DatabaseError::ColumnNotFound(index.to_string())),
        }
    }

    pub(crate) fn cell(&self, index: usize) -> crate::Result<&SqliteCell> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Err(crate::error::fail("unexpected null value")),
            Some(cell) => Ok(cell),
            None => Err(DatabaseError::ColumnNotFound(index.to_string()).into()),
        }
    }

    pub(crate) fn raw_column(&self, index: usize) -> crate::Result<RawColumn<'_>> {
        let (type_name, bytes) = match self.cell(index)? {
            SqliteCell::Text(text) => ("text", text.as_bytes()),
            SqliteCell::Blob(bytes) => ("blob", bytes.as_slice()),
            other => return Err(sqlite_type_mismatch("RawColumn", other)),
        };

        Ok(RawColumn { type_name, bytes })
    }

    pub(crate) fn decode_bool(&self, index: usize) -> crate::Result<bool> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok(*n != 0),
            other => Err(sqlite_type_mismatch("bool", other)),
        }
    }

    pub(crate) fn decode_i64(&self, index: usize) -> crate::Result<i64> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok(*n),
            other => Err(sqlite_type_mismatch("i64", other)),
        }
    }

    pub(crate) fn decode_f32(&self, index: usize) -> crate::Result<f32> {
        match self.cell(index)? {
            SqliteCell::Real(v) => Ok(*v as f32),
            SqliteCell::Integer(n) => Ok(*n as f32),
            other => Err(sqlite_type_mismatch("f32", other)),
        }
    }

    pub(crate) fn decode_f64(&self, index: usize) -> crate::Result<f64> {
        match self.cell(index)? {
            SqliteCell::Real(v) => Ok(*v),
            SqliteCell::Integer(n) => Ok(*n as f64),
            other => Err(sqlite_type_mismatch("f64", other)),
        }
    }

    pub(crate) fn decode_string(&self, index: usize) -> crate::Result<String> {
        match self.cell(index)? {
            SqliteCell::Text(text) => Ok(text.clone()),
            other => Err(sqlite_type_mismatch("String", other)),
        }
    }

    pub(crate) fn decode_bytes(&self, index: usize) -> crate::Result<Vec<u8>> {
        match self.cell(index)? {
            SqliteCell::Blob(bytes) => Ok(bytes.clone()),
            SqliteCell::Text(text) => Ok(text.as_bytes().to_vec()),
            other => Err(sqlite_type_mismatch("Vec<u8>", other)),
        }
    }

    pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(&self, index: usize) -> crate::Result<T> {
        match self.cell(index)? {
            SqliteCell::Text(text) => Ok(serde_json::from_str(text)?),
            SqliteCell::Blob(bytes) => Ok(serde_json::from_slice(bytes)?),
            other => Err(sqlite_type_mismatch("Json", other)),
        }
    }

    pub(crate) fn decode_uuid(&self, index: usize) -> crate::Result<Uuid> {
        Ok(self.decode_string(index)?.parse()?)
    }

    pub(crate) fn decode_decimal(&self, index: usize) -> crate::Result<Decimal> {
        match self.cell(index)? {
            SqliteCell::Integer(n) => Ok((*n).into()),
            // A `decimal` column has numeric affinity, so SQLite stores a fraction as a float.
            // Rounding to 15 significant digits strips SQL float noise regardless of SQLite version.
            SqliteCell::Real(v) => Ok(format!("{v:.14e}").parse::<Decimal>()?.normalized()),
            SqliteCell::Text(text) => Ok(text.parse()?),
            other => Err(sqlite_type_mismatch("Decimal", other)),
        }
    }

    pub(crate) fn decode_date(&self, index: usize) -> crate::Result<Date> {
        crate::db::temporal::sqlite::decode_date(self, index)
    }

    pub(crate) fn decode_time(&self, index: usize) -> crate::Result<Time> {
        crate::db::temporal::sqlite::decode_time(self, index)
    }

    pub(crate) fn decode_datetime(&self, index: usize) -> crate::Result<DateTime> {
        crate::db::temporal::sqlite::decode_datetime(self, index)
    }

    pub(crate) fn decode_timestamp(&self, index: usize) -> crate::Result<Timestamp> {
        crate::db::temporal::sqlite::decode_timestamp(self, index)
    }

    pub(crate) fn value(&self, index: usize) -> crate::Result<Value<'static>> {
        match self.values.get(index) {
            Some(SqliteCell::Null) => Ok(Value::Text(None)),
            Some(SqliteCell::Integer(n)) => Ok((*n).into()),
            Some(SqliteCell::Real(v)) => Ok((*v).into()),
            Some(SqliteCell::Text(text)) => Ok(text.clone().into()),
            Some(SqliteCell::Blob(bytes)) => Ok(bytes.clone().into()),
            None => Err(DatabaseError::ColumnNotFound(index.to_string()).into()),
        }
    }
}

fn sqlite_type_mismatch(expected: &str, actual: &SqliteCell) -> crate::Error {
    let kind = match actual {
        SqliteCell::Null => "NULL",
        SqliteCell::Integer(_) => "INTEGER",
        SqliteCell::Real(_) => "REAL",
        SqliteCell::Text(_) => "TEXT",
        SqliteCell::Blob(_) => "BLOB",
    };
    crate::error::fail(format!(
        "mismatched types; Rust type `{expected}` is not compatible with SQLite type `{kind}`"
    ))
}

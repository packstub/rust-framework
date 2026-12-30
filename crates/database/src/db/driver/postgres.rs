//! PostgreSQL driver built on `tokio-postgres` and `tokio-postgres-rustls`.

use std::error::Error as StdError;
use std::fmt;
use std::net::IpAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bigdecimal::BigDecimal;
use bigdecimal::num_bigint::{BigInt, Sign};
use bytes::{BufMut, BytesMut};
use futures_util::TryStreamExt as _;
use futures_util::stream::BoxStream;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Span, Timestamp};
use tokio::task::JoinHandle;
use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type};
use tokio_postgres::{Client, NoTls, Row as NativeRow, Statement};
use tokio_postgres_rustls::MakeRustlsConnect;
use uuid::Uuid;

use crate::config::database::{PostgresOptions, SslMode};
use crate::db::{RawColumn, Value};
use crate::numeric::{Decimal, DecimalInternals as _};

use super::error::{DatabaseError, ServerError, classify_postgres};
use super::{DriverResult, DriverRow, StatementCache, decimal_to_i64, tls};

const PG_EPOCH_UNIX_MICROS: i64 = 946_684_800_000_000;
const PG_EPOCH_DATE: Date = Date::constant(2000, 1, 1);

/// Unspecified OID (0) tells PostgreSQL `Parse` to infer the parameter type from SQL context.
fn oid_unspecified() -> Type {
    Type::new(String::new(), 0, Kind::Simple, String::new())
}

async fn connect_with<T>(
    config: &tokio_postgres::Config,
    tls: T,
    deadline: tokio::time::Instant,
    conn_error: &Arc<Mutex<Option<DatabaseError>>>,
) -> Result<(Client, JoinHandle<()>), DatabaseError>
where
    T: tokio_postgres::tls::MakeTlsConnect<tokio_postgres::Socket> + 'static + Send,
    T::TlsConnect: Send,
    T::Stream: Send,
    <T::TlsConnect as tokio_postgres::tls::TlsConnect<tokio_postgres::Socket>>::Future: Send,
{
    let (client, connection) = tokio::time::timeout_at(deadline, config.connect(tls))
        .await
        .map_err(|_| DatabaseError::PoolTimedOut)?
        .map_err(|error| map_pg_error(&error, None))?;
    let slot = Arc::clone(conn_error);
    let task = tokio::spawn(async move {
        if let Err(error) = connection.await {
            *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(map_pg_error(&error, None));
        }
    });
    Ok((client, task))
}

pub(crate) struct PgConn {
    client: Client,
    statements: StatementCache<Statement>,
    conn_error: Arc<Mutex<Option<DatabaseError>>>,
    task: Option<JoinHandle<()>>,
}

impl PgConn {
    pub(crate) async fn connect(
        options: &PostgresOptions,
        deadline: tokio::time::Instant,
    ) -> Result<Self, DatabaseError> {
        let mut config = tokio_postgres::Config::new();
        if let Some(socket) = &options.socket {
            // tokio-postgres only connects through a socket path on Unix.
            #[cfg(unix)]
            config.host_path(socket);
            #[cfg(not(unix))]
            return Err(DatabaseError::Io(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!(
                    "PostgreSQL can't connect through the Unix socket {} on this platform",
                    socket.display()
                ),
            )));
        } else {
            config.host(&options.host);
        }
        config.port(options.port);
        config.user(&options.username);
        if let Some(password) = &options.password {
            config.password(password);
        }
        if let Some(database) = &options.database {
            config.dbname(database);
        }
        if let Some(application_name) = &options.application_name {
            config.application_name(application_name);
        }
        if let Some(pg_options) = &options.options {
            config.options(pg_options);
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(DatabaseError::PoolTimedOut);
        }
        config.connect_timeout(remaining);

        let conn_error = Arc::new(Mutex::new(None));
        let (client, task) = match options.ssl_mode {
            SslMode::Disable => {
                config.ssl_mode(tokio_postgres::config::SslMode::Disable);
                connect_with(&config, NoTls, deadline, &conn_error).await?
            }
            mode => {
                config.ssl_mode(match mode {
                    SslMode::Prefer => tokio_postgres::config::SslMode::Prefer,
                    _ => tokio_postgres::config::SslMode::Require,
                });
                let tls_config = tls::client_config(
                    mode,
                    options.ssl_root_cert.as_deref(),
                    options.ssl_client_cert.as_deref(),
                    options.ssl_client_key.as_deref(),
                )?;
                connect_with(&config, MakeRustlsConnect::new(tls_config), deadline, &conn_error).await?
            }
        };

        let mut conn = Self {
            client,
            statements: StatementCache::new(options.statement_cache_capacity),
            conn_error,
            task: Some(task),
        };
        match tokio::time::timeout_at(deadline, conn.execute_simple("SET TIME ZONE 'UTC'")).await {
            Ok(Ok(_)) => Ok(conn),
            Ok(Err(error)) => {
                if let Some(task) = conn.task.take() {
                    task.abort();
                }
                Err(error)
            }
            Err(_) => {
                if let Some(task) = conn.task.take() {
                    task.abort();
                }
                Err(DatabaseError::PoolTimedOut)
            }
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    pub(crate) async fn ping(&mut self) -> Result<(), DatabaseError> {
        self.client
            .batch_execute("")
            .await
            .map_err(|error| self.map_error(&error))
    }

    pub(crate) async fn close(mut self) {
        let task = self.task.take();
        drop(self.client);
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(2), &mut task).await.is_err()
        {
            task.abort();
        }
    }

    pub(crate) async fn execute_simple(&mut self, sql: &str) -> Result<DriverResult, DatabaseError> {
        let messages = self
            .client
            .simple_query(sql)
            .await
            .map_err(|error| self.map_error(&error))?;
        let mut rows_affected = 0;
        for message in messages {
            if let tokio_postgres::SimpleQueryMessage::CommandComplete(count) = message {
                rows_affected = count;
            }
        }
        Ok(DriverResult {
            rows_affected,
            last_insert_id: None,
        })
    }

    /// Reads the names from a row of nulls, without running `sql`. Preparing `sql` instead would create
    /// a named statement, which can collide with another client's behind a transaction-mode pooler.
    pub(crate) async fn column_names(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        in_transaction: bool,
    ) -> Result<Vec<String>, DatabaseError> {
        let probe = format!("SELECT probe.* FROM (SELECT 1) AS one LEFT JOIN ({sql}) AS probe ON FALSE");
        let row = self
            .query_one(&probe, params, time_precision, false, in_transaction)
            .await?;
        Ok(row.iter().flat_map(PgRow::column_names).map(str::to_owned).collect())
    }

    pub(crate) async fn query_all(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
        in_transaction: bool,
    ) -> Result<Vec<PgRow>, DatabaseError> {
        self.run_stream(
            sql,
            params,
            time_precision,
            persistent,
            in_transaction,
            |stream| async move {
                let mut stream = pin!(stream);
                let mut rows = Vec::new();
                while let Some(row) = stream.try_next().await? {
                    rows.push(PgRow(row));
                }
                Ok(rows)
            },
        )
        .await
    }

    pub(crate) async fn query_one(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
        in_transaction: bool,
    ) -> Result<Option<PgRow>, DatabaseError> {
        self.run_stream(
            sql,
            params,
            time_precision,
            persistent,
            in_transaction,
            |stream| async move {
                let mut stream = pin!(stream);
                let mut first = None;
                while let Some(row) = stream.try_next().await? {
                    if first.is_none() {
                        first = Some(PgRow(row));
                    }
                }
                Ok(first)
            },
        )
        .await
    }

    pub(crate) async fn execute(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
        in_transaction: bool,
    ) -> Result<DriverResult, DatabaseError> {
        validate_pg_params(params)?;
        let cached = persistent && self.statements.is_enabled();
        let mut retried = false;
        loop {
            let outcome = if cached {
                let statement = self.prepare_cached(sql, params).await?;
                self.client
                    .execute_raw(&statement, pg_params(params, time_precision))
                    .await
            } else {
                let encoded: Vec<PgParam<'_>> = pg_params(params, time_precision).collect();
                let typed: Vec<(&(dyn ToSql + Sync), Type)> = encoded
                    .iter()
                    .zip(params.iter().map(param_oid_hint))
                    .map(|(p, ty)| (p as &(dyn ToSql + Sync), ty))
                    .collect();
                self.client.execute_typed(sql, &typed).await
            };
            match outcome {
                Ok(rows_affected) => {
                    return Ok(DriverResult {
                        rows_affected,
                        last_insert_id: None,
                    });
                }
                Err(error) if self.should_retry_stale(&error, cached, sql, params, in_transaction, &mut retried) => {}
                Err(error) => return Err(self.map_error(&error)),
            }
        }
    }

    pub(crate) async fn returning(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        limit: usize,
        in_transaction: bool,
    ) -> Result<(Vec<PgRow>, bool), DatabaseError> {
        self.run_stream(
            sql,
            params,
            time_precision,
            true,
            in_transaction,
            move |stream| async move {
                let mut stream = pin!(stream);
                let mut rows = Vec::new();
                let mut any = false;
                while let Some(row) = stream.try_next().await? {
                    any = true;
                    if rows.len() < limit {
                        rows.push(PgRow(row));
                    }
                }
                let modified = any || stream.rows_affected().is_some_and(|count| count > 0);
                Ok((rows, modified))
            },
        )
        .await
    }

    pub(crate) async fn query_result_sets(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        in_transaction: bool,
    ) -> Result<Vec<(Vec<PgRow>, DriverResult)>, DatabaseError> {
        self.run_stream(sql, params, time_precision, true, in_transaction, |stream| async move {
            let mut stream = pin!(stream);
            let mut rows = Vec::new();
            while let Some(row) = stream.try_next().await? {
                rows.push(PgRow(row));
            }
            let rows_affected = stream.rows_affected().unwrap_or(rows.len() as u64);
            Ok(vec![(
                rows,
                DriverResult {
                    rows_affected,
                    last_insert_id: None,
                },
            )])
        })
        .await
    }

    pub(crate) async fn query_stream<'a>(
        &'a mut self,
        sql: &'a str,
        params: &'a [Value<'static>],
        time_precision: u8,
        in_transaction: bool,
    ) -> Result<BoxStream<'a, Result<DriverRow, DatabaseError>>, DatabaseError> {
        validate_pg_params(params)?;
        let cached = self.statements.is_enabled();
        let mut retried = false;
        loop {
            match self.start_row_stream(sql, params, time_precision, cached).await? {
                Ok(stream) => {
                    let conn_error = Arc::clone(&self.conn_error);
                    return Ok(Box::pin(stream.map_ok(|row| DriverRow::Postgres(PgRow(row))).map_err(
                        move |error| {
                            let bg = conn_error
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .take();
                            map_pg_error(&error, bg)
                        },
                    )));
                }
                Err(error) if self.should_retry_stale(&error, cached, sql, params, in_transaction, &mut retried) => {}
                Err(error) => return Err(self.map_error(&error)),
            }
        }
    }

    async fn run_stream<T, F, Fut>(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
        in_transaction: bool,
        mut consume: F,
    ) -> Result<T, DatabaseError>
    where
        F: FnMut(tokio_postgres::RowStream) -> Fut,
        Fut: Future<Output = Result<T, tokio_postgres::Error>>,
    {
        validate_pg_params(params)?;
        let cached = persistent && self.statements.is_enabled();
        let mut retried = false;
        loop {
            let outcome = match self.start_row_stream(sql, params, time_precision, cached).await? {
                Ok(stream) => consume(stream).await,
                Err(error) => Err(error),
            };
            match outcome {
                Ok(result) => return Ok(result),
                Err(error) if self.should_retry_stale(&error, cached, sql, params, in_transaction, &mut retried) => {}
                Err(error) => return Err(self.map_error(&error)),
            }
        }
    }

    async fn start_row_stream(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        cached: bool,
    ) -> Result<Result<tokio_postgres::RowStream, tokio_postgres::Error>, DatabaseError> {
        if cached {
            let statement = self.prepare_cached(sql, params).await?;
            return Ok(self
                .client
                .query_raw(&statement, pg_params(params, time_precision))
                .await);
        }

        // Unnamed statement (`""`) in one pipelined round-trip so `statement_cache_capacity(0)`
        // works with PgBouncer transaction pooling without creating named prepared statements.
        let typed = params
            .iter()
            .map(|value| (PgParam { value, time_precision }, param_oid_hint(value)));
        Ok(self.client.query_typed_raw(sql, typed).await)
    }

    async fn prepare_cached(&mut self, sql: &str, params: &[Value<'static>]) -> Result<Statement, DatabaseError> {
        if let Some(statement) = self.statements.get(sql, params) {
            return Ok(statement.clone());
        }
        let param_types: Vec<Type> = params.iter().map(param_oid_hint).collect();
        let statement = self
            .client
            .prepare_typed(sql, &param_types)
            .await
            .map_err(|error| self.map_error(&error))?;
        // Dropping an evicted Statement sends PG `Close(S, name)` automatically.
        let _evicted = self.statements.insert(sql, params, statement.clone());
        Ok(statement)
    }

    /// Handles stale cached plans (`0A000` in `RevalidateCachedQuery` after `ALTER TABLE`) and
    /// server-deallocated prepared statements (`26000` after `DISCARD ALL` / `DEALLOCATE`). Always
    /// evicts the dead entry; retries once when outside a transaction.
    fn should_retry_stale(
        &mut self,
        error: &tokio_postgres::Error,
        cached: bool,
        sql: &str,
        params: &[Value<'static>],
        in_transaction: bool,
        retried: &mut bool,
    ) -> bool {
        if !cached {
            return false;
        }
        let Some(db) = error.as_db_error() else {
            return false;
        };
        let stale = (db.code().code() == "0A000" && db.routine() == Some("RevalidateCachedQuery"))
            || db.code().code() == "26000";
        if !stale {
            return false;
        }
        // Evict (and drop -> Close) regardless of transaction state so future queries don't reuse it.
        self.statements.remove(sql, params);
        if !in_transaction && !*retried {
            *retried = true;
            return true;
        }
        false
    }

    fn map_error(&self, error: &tokio_postgres::Error) -> DatabaseError {
        let bg = self
            .conn_error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        map_pg_error(error, bg)
    }
}

/// Chooses the PostgreSQL parameter OID hint for `Parse`. Typed primitives (including their `None`
/// values) and `Decimal` send concrete OIDs, while `Text`, `Ulid`, `Json`, and `Vector` send OID 0
/// so PostgreSQL infers custom enums, domains, `citext`, `bpchar`, `inet`, `json`/`jsonb`, and
/// `vector` directly from SQL context.
fn param_oid_hint(value: &Value<'_>) -> Type {
    match value {
        Value::Boolean(_) => Type::BOOL,
        Value::SmallInteger(_) => Type::INT2,
        Value::Integer(_) => Type::INT4,
        Value::BigInteger(_) | Value::UnsignedInteger(_) => Type::INT8,
        Value::Real(_) => Type::FLOAT4,
        Value::Double(_) => Type::FLOAT8,
        Value::Binary(_) => Type::BYTEA,
        Value::Date(_) => Type::DATE,
        Value::Time(_) => Type::TIME,
        Value::DateTime(_) => Type::TIMESTAMP,
        Value::Timestamp(_) => Type::TIMESTAMPTZ,
        Value::Decimal(_) => Type::NUMERIC,
        Value::Uuid(_) => Type::UUID,
        Value::Text(_) | Value::Ulid(_) | Value::Json(_) | Value::Vector(_) => oid_unspecified(),
    }
}

fn map_pg_error(error: &tokio_postgres::Error, background: Option<DatabaseError>) -> DatabaseError {
    if let Some(db) = error.as_db_error() {
        let code = db.code().code().to_owned();
        let message = db.message().to_owned();
        let kind = classify_postgres(&code, &message);
        return DatabaseError::Database(ServerError {
            message,
            code: Some(code),
            mysql_errno: None,
            constraint: db.constraint().map(str::to_owned),
            routine: db.routine().map(str::to_owned),
            kind,
        });
    }

    if let Some(io) = find_io_error(error) {
        return DatabaseError::Io(std::io::Error::new(io.kind(), io.to_string()));
    }

    // When the background connection task died (e.g. server `57P01` shutdown or TCP reset), prefer
    // its real error over the generic "connection closed" error reported by the client channel.
    if let Some(bg) = background {
        return bg;
    }

    if error.is_closed() {
        return DatabaseError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            error.to_string(),
        ));
    }

    DatabaseError::Protocol(error.to_string())
}

fn find_io_error<'a>(error: &'a (dyn StdError + 'static)) -> Option<&'a std::io::Error> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return Some(io);
        }
        current = err.source();
    }
    None
}

struct PgParam<'a> {
    value: &'a Value<'static>,
    time_precision: u8,
}

impl std::fmt::Debug for PgParam<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

fn pg_params<'a>(params: &'a [Value<'static>], time_precision: u8) -> impl ExactSizeIterator<Item = PgParam<'a>> {
    params.iter().map(move |value| PgParam { value, time_precision })
}

fn validate_pg_params(params: &[Value<'static>]) -> Result<(), DatabaseError> {
    for value in params {
        match value {
            Value::UnsignedInteger(Some(n)) => {
                i64::try_from(*n)
                    .map_err(|_| DatabaseError::Encode(format!("unsigned integer {n} exceeds i64::MAX")))?;
            }
            Value::Json(Some(encoded)) => {
                if let Err(error) = &encoded.0 {
                    return Err(DatabaseError::Encode(error.to_string()));
                }
            }
            Value::Vector(Some(components)) => {
                u16::try_from(components.len())
                    .map_err(|_| DatabaseError::Encode("vector has more than 65535 dimensions".into()))?;
            }
            _ => {}
        }
    }
    Ok(())
}

impl ToSql for PgParam<'_> {
    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, ty: &Type) -> Format {
        // PostgreSQL looks up the format's input function even for NULL, and only text has one for every type...
        if self.value.is_null() {
            return Format::Text;
        }

        match self.value {
            Value::Boolean(Some(_)) => {
                if *ty == Type::BOOL {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::SmallInteger(Some(_))
            | Value::Integer(Some(_))
            | Value::BigInteger(Some(_))
            | Value::UnsignedInteger(Some(_)) => {
                if matches!(
                    *ty,
                    Type::INT2 | Type::INT4 | Type::INT8 | Type::OID | Type::FLOAT4 | Type::FLOAT8
                ) {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::Real(Some(_)) | Value::Double(Some(_)) => {
                if matches!(*ty, Type::FLOAT4 | Type::FLOAT8) {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            // Text format allows binding Rust strings cleanly to PostgreSQL native enums, domains,
            // inet, uuid, citext, xml, numeric, and text/varchar without knowing custom OIDs.
            Value::Text(Some(_)) | Value::Ulid(Some(_)) => Format::Text,
            Value::Binary(Some(_)) => Format::Binary,
            Value::Date(Some(_)) => {
                if *ty == Type::DATE {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::Time(Some(_)) => {
                if *ty == Type::TIME {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::DateTime(Some(_)) => {
                if matches!(*ty, Type::TIMESTAMP | Type::TIMESTAMPTZ) {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::Timestamp(Some(_)) => {
                if matches!(*ty, Type::TIMESTAMPTZ | Type::TIMESTAMP) {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            // Text format for NUMERIC preserves exact scale and works for domains too.
            Value::Decimal(Some(_)) => Format::Text,
            Value::Json(Some(_)) => {
                if matches!(*ty, Type::JSONB | Type::JSON) {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::Uuid(Some(_)) => {
                if *ty == Type::UUID {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            Value::Vector(Some(_)) => {
                if ty.name() == "vector" {
                    Format::Binary
                } else {
                    Format::Text
                }
            }
            _ => Format::Binary,
        }
    }

    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        if self.value.is_null() {
            return Ok(IsNull::Yes);
        }

        match self.value {
            Value::Boolean(Some(b)) => {
                if *ty == Type::BOOL {
                    out.put_u8(u8::from(*b));
                } else {
                    out.extend_from_slice(if *b { b"true" } else { b"false" });
                }
                Ok(IsNull::No)
            }
            Value::SmallInteger(Some(n)) => encode_int(i64::from(*n), ty, out),
            Value::Integer(Some(n)) => encode_int(i64::from(*n), ty, out),
            Value::BigInteger(Some(n)) => encode_int(*n, ty, out),
            Value::UnsignedInteger(Some(n)) => {
                let signed = i64::try_from(*n)?;
                encode_int(signed, ty, out)
            }
            Value::Real(Some(v)) => Ok(encode_float(f64::from(*v), Some(*v), ty, out)),
            Value::Double(Some(v)) => Ok(encode_float(*v, None, ty, out)),
            Value::Text(Some(text)) => {
                out.extend_from_slice(text.as_bytes());
                Ok(IsNull::No)
            }
            Value::Ulid(Some(ulid)) => {
                out.extend_from_slice(ulid.to_string().as_bytes());
                Ok(IsNull::No)
            }
            Value::Binary(Some(bytes)) => {
                out.extend_from_slice(bytes);
                Ok(IsNull::No)
            }
            Value::Date(Some(date)) => {
                if *ty == Type::DATE {
                    let days = PG_EPOCH_DATE.until(*date)?.get_days();
                    out.put_i32(days);
                } else {
                    out.extend_from_slice(date.to_string().as_bytes());
                }
                Ok(IsNull::No)
            }
            Value::Time(Some(time)) => {
                let micros = time_to_pg_micros(*time, self.time_precision);
                if *ty == Type::TIME {
                    out.put_i64(micros);
                } else {
                    let truncated = truncate_time(*time, self.time_precision);
                    out.extend_from_slice(truncated.to_string().as_bytes());
                }
                Ok(IsNull::No)
            }
            Value::DateTime(Some(dt)) => {
                let micros = datetime_to_pg_micros(*dt, self.time_precision)?;
                if matches!(*ty, Type::TIMESTAMP | Type::TIMESTAMPTZ) {
                    out.put_i64(micros);
                } else {
                    let truncated = dt.date().to_datetime(truncate_time(dt.time(), self.time_precision));
                    out.extend_from_slice(truncated.to_string().as_bytes());
                }
                Ok(IsNull::No)
            }
            Value::Timestamp(Some(ts)) => {
                let micros = timestamp_to_pg_micros(*ts, self.time_precision)?;
                if matches!(*ty, Type::TIMESTAMPTZ | Type::TIMESTAMP) {
                    out.put_i64(micros);
                } else {
                    let truncated = crate::db::temporal::truncate_timestamp(*ts, self.time_precision);
                    out.extend_from_slice(truncated.to_string().as_bytes());
                }
                Ok(IsNull::No)
            }
            Value::Decimal(Some(decimal)) => {
                out.extend_from_slice(decimal.to_string().as_bytes());
                Ok(IsNull::No)
            }
            Value::Json(Some(encoded)) => {
                let payload = encoded.0.as_ref().map_err(|error| error.to_string())?;
                if *ty == Type::JSONB {
                    out.put_u8(1);
                }
                out.extend_from_slice(payload.to_json_string().as_bytes());
                Ok(IsNull::No)
            }
            Value::Uuid(Some(uuid)) => {
                if *ty == Type::UUID {
                    out.extend_from_slice(uuid.as_bytes());
                } else {
                    out.extend_from_slice(uuid.to_string().as_bytes());
                }
                Ok(IsNull::No)
            }
            Value::Vector(Some(components)) => {
                if ty.name() == "vector" {
                    let dim = u16::try_from(components.len())?;
                    out.put_u16(dim);
                    out.put_u16(0);
                    for component in components.iter() {
                        out.put_f32(*component);
                    }
                } else {
                    let json = serde_json::to_string(components.as_ref())?;
                    out.extend_from_slice(json.as_bytes());
                }
                Ok(IsNull::No)
            }
            _ => unreachable!("null values handled above"),
        }
    }

    tokio_postgres::types::to_sql_checked!();
}

fn encode_int(n: i64, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
    match *ty {
        Type::INT8 => out.put_i64(n),
        Type::INT4 => out.put_i32(i32::try_from(n)?),
        Type::INT2 => out.put_i16(i16::try_from(n)?),
        Type::OID => out.put_u32(u32::try_from(n)?),
        Type::FLOAT8 => out.put_f64(n as f64),
        Type::FLOAT4 => out.put_f32(n as f32),
        _ => out.extend_from_slice(n.to_string().as_bytes()),
    }
    Ok(IsNull::No)
}

fn encode_float(as_f64: f64, exact_f32: Option<f32>, ty: &Type, out: &mut BytesMut) -> IsNull {
    match *ty {
        Type::FLOAT8 => out.put_f64(as_f64),
        Type::FLOAT4 => out.put_f32(exact_f32.unwrap_or(as_f64 as f32)),
        _ => out.extend_from_slice(as_f64.to_string().as_bytes()),
    }
    IsNull::No
}

pub(crate) struct PgRow(NativeRow);

impl fmt::Debug for PgRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Zero-copy raw binary slice extractor accepting any PostgreSQL OID without panicking.
struct RawCell<'a>(Option<&'a [u8]>);

impl<'a> FromSql<'a> for RawCell<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(Self(Some(raw)))
    }

    fn from_sql_null(_ty: &Type) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(Self(None))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

impl PgRow {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn column_names(&self) -> Vec<&str> {
        self.0.columns().iter().map(|c| c.name()).collect()
    }

    pub(crate) fn column_index(&self, name: &str) -> Option<usize> {
        let columns = self.0.columns();
        columns.iter().position(|column| column.name() == name).or_else(|| {
            columns
                .iter()
                .position(|column| column.name().eq_ignore_ascii_case(name))
        })
    }

    pub(crate) fn column_type(&self, index: usize) -> &Type {
        self.0.columns()[index].type_()
    }

    pub(crate) fn raw(&self, index: usize) -> Result<Option<&[u8]>, DatabaseError> {
        let cell: RawCell<'_> = self.0.try_get(index).map_err(|error| map_pg_error(&error, None))?;
        Ok(cell.0)
    }

    pub(crate) fn is_null(&self, index: usize) -> Result<bool, DatabaseError> {
        Ok(self.raw(index)?.is_none())
    }

    fn bytes(&self, index: usize) -> crate::Result<&[u8]> {
        self.raw(index)?
            .ok_or_else(|| crate::error::fail("unexpected null value"))
    }

    pub(crate) fn raw_column(&self, index: usize) -> crate::Result<RawColumn<'_>> {
        Ok(RawColumn {
            type_name: self.column_type(index).name(),
            bytes: self.bytes(index)?,
        })
    }

    pub(crate) fn decode_bool(&self, index: usize) -> crate::Result<bool> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty != Type::BOOL {
            return Err(type_mismatch("bool", ty));
        }
        match bytes {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(crate::error::fail("invalid PostgreSQL boolean value")),
        }
    }

    pub(crate) fn decode_i64(&self, index: usize) -> crate::Result<i64> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        match *ty {
            Type::INT2 => Ok(i64::from(read_i16(bytes)?)),
            Type::INT4 => Ok(i64::from(read_i32(bytes)?)),
            Type::INT8 => read_i64(bytes),
            Type::OID => Ok(i64::from(read_u32(bytes)?)),
            Type::NUMERIC => decimal_to_i64(&decode_pg_numeric(bytes)?),
            _ => Err(type_mismatch("i64", ty)),
        }
    }

    pub(crate) fn decode_f32(&self, index: usize) -> crate::Result<f32> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty != Type::FLOAT4 {
            return Err(type_mismatch("f32", ty));
        }
        let arr: [u8; 4] = bytes
            .try_into()
            .map_err(|_| crate::error::fail("invalid PostgreSQL float4 length"))?;
        Ok(f32::from_be_bytes(arr))
    }

    pub(crate) fn decode_f64(&self, index: usize) -> crate::Result<f64> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        match *ty {
            Type::FLOAT4 => Ok(f64::from(self.decode_f32(index)?)),
            Type::FLOAT8 => {
                let arr: [u8; 8] = bytes
                    .try_into()
                    .map_err(|_| crate::error::fail("invalid PostgreSQL float8 length"))?;
                Ok(f64::from_be_bytes(arr))
            }
            _ => Err(type_mismatch("f64", ty)),
        }
    }

    pub(crate) fn decode_string(&self, index: usize) -> crate::Result<String> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty == Type::UUID {
            return Ok(decode_uuid(bytes)?.to_string());
        }
        if *ty == Type::JSONB {
            let payload = bytes
                .strip_prefix(&[1])
                .ok_or_else(|| crate::error::fail("unsupported PostgreSQL jsonb version byte"))?;
            return Ok(std::str::from_utf8(payload)?.to_owned());
        }
        // Binary results are a value's text only for these types, enums, and CITEXT, so any other
        // type (INT4, INET, an array, an extension's HSTORE, ...) fails cleanly instead of reading as
        // its raw bytes. A domain arrives as its base type.
        let is_text = matches!(
            *ty,
            Type::TEXT
                | Type::VARCHAR
                | Type::BPCHAR
                | Type::CHAR
                | Type::NAME
                | Type::JSON
                | Type::XML
                | Type::UNKNOWN
                | Type::CSTRING
                | Type::REFCURSOR
                | Type::PG_NODE_TREE
        ) || matches!(ty.kind(), Kind::Enum(_))
            || ty.name() == "citext";
        if !is_text {
            return Err(type_mismatch("String", ty));
        }
        Ok(std::str::from_utf8(bytes)?.to_owned())
    }

    pub(crate) fn decode_bytes(&self, index: usize) -> crate::Result<Vec<u8>> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty != Type::BYTEA {
            return Err(type_mismatch("Vec<u8>", ty));
        }
        Ok(bytes.to_vec())
    }

    pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(&self, index: usize) -> crate::Result<T> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        let slice = match *ty {
            Type::JSONB => bytes
                .strip_prefix(&[1])
                .ok_or_else(|| crate::error::fail("unsupported PostgreSQL jsonb version byte"))?,
            Type::JSON | Type::TEXT | Type::VARCHAR | Type::BPCHAR => bytes,
            _ => return Err(type_mismatch("Json", ty)),
        };
        Ok(serde_json::from_slice(slice)?)
    }

    pub(crate) fn decode_uuid(&self, index: usize) -> crate::Result<Uuid> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty == Type::UUID {
            return decode_uuid(bytes);
        }
        Ok(self.decode_string(index)?.parse()?)
    }

    pub(crate) fn decode_ip(&self, index: usize) -> crate::Result<IpAddr> {
        if *self.column_type(index) != Type::INET {
            return Ok(self.decode_string(index)?.parse()?);
        }
        let (address, prefix) = decode_pg_inet(self.bytes(index)?)?;
        if prefix != if address.is_ipv4() { 32 } else { 128 } {
            return Err(crate::error::fail(format!(
                "the PostgreSQL inet value `{address}/{prefix}` has a netmask, which an IP address can't hold"
            )));
        }
        Ok(address)
    }

    pub(crate) fn decode_decimal(&self, index: usize) -> crate::Result<Decimal> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        match *ty {
            Type::INT2 | Type::INT4 | Type::INT8 => Ok(self.decode_i64(index)?.into()),
            Type::NUMERIC => decode_pg_numeric(bytes),
            _ => Err(type_mismatch("Decimal", ty)),
        }
    }

    pub(crate) fn decode_vector(&self, index: usize) -> crate::Result<Vec<f32>> {
        let bytes = self.bytes(index)?;
        let header = bytes
            .get(..4)
            .ok_or_else(|| crate::error::fail("a pgvector value is shorter than its header"))?;
        let dim = usize::from(u16::from_be_bytes([header[0], header[1]]));
        let payload = &bytes[4..];
        if payload.len() != dim * 4 {
            return Err(crate::error::fail(
                "pgvector payload length does not match its dimension",
            ));
        }
        let mut components = Vec::with_capacity(dim);
        for &chunk in payload.as_chunks::<4>().0 {
            components.push(f32::from_be_bytes(chunk));
        }
        Ok(components)
    }

    pub(crate) fn decode_date(&self, index: usize) -> crate::Result<Date> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if *ty != Type::DATE {
            return Err(type_mismatch("Date", ty));
        }
        let days = read_i32(bytes)?;
        if days == i32::MIN || days == i32::MAX {
            return Err(out_of_range());
        }
        let span = Span::new().try_days(i64::from(days)).map_err(|_| out_of_range())?;
        PG_EPOCH_DATE.checked_add(span).map_err(|_| out_of_range())
    }

    pub(crate) fn decode_time(&self, index: usize) -> crate::Result<Time> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        match *ty {
            Type::TIME => pg_micros_to_time(read_i64(bytes)?),
            // Connections run in UTC, so the time in UTC writes back as the same time...
            Type::TIMETZ => {
                let (time, offset) = decode_pg_timetz(bytes)?;
                Ok(time.wrapping_sub(SignedDuration::from_secs(offset.seconds().into())))
            }
            _ => Err(type_mismatch("Time", ty)),
        }
    }

    pub(crate) fn decode_datetime(&self, index: usize) -> crate::Result<DateTime> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if !matches!(*ty, Type::TIMESTAMP | Type::TIMESTAMPTZ) {
            return Err(type_mismatch("DateTime", ty));
        }
        let micros = read_i64(bytes)?;
        pg_micros_to_datetime(micros)
    }

    pub(crate) fn decode_timestamp(&self, index: usize) -> crate::Result<Timestamp> {
        let ty = self.column_type(index);
        let bytes = self.bytes(index)?;
        if !matches!(*ty, Type::TIMESTAMPTZ | Type::TIMESTAMP) {
            return Err(type_mismatch("Timestamp", ty));
        }
        let micros = read_i64(bytes)?;
        pg_micros_to_timestamp(micros)
    }

    pub(crate) fn value(&self, index: usize) -> crate::Result<Value<'static>> {
        if self.is_null(index)? {
            return Ok(Value::Text(None));
        }
        let ty = self.column_type(index);
        Ok(match *ty {
            Type::BOOL => self.decode_bool(index)?.into(),
            Type::INT2 | Type::INT4 | Type::INT8 => self.decode_i64(index)?.into(),
            Type::FLOAT4 | Type::FLOAT8 => self.decode_f64(index)?.into(),
            Type::NUMERIC => self.decode_decimal(index)?.into(),
            Type::TIMESTAMPTZ => self.decode_timestamp(index)?.into(),
            Type::TIMESTAMP => self.decode_datetime(index)?.into(),
            Type::DATE => self.decode_date(index)?.into(),
            Type::TIME => self.decode_time(index)?.into(),
            // PostgreSQL's order depends on the offset, so paging past this value needs it too...
            Type::TIMETZ => {
                let (time, offset) = decode_pg_timetz(self.bytes(index)?)?;
                format!("{time}{offset}").into()
            }
            Type::UUID => self.decode_uuid(index)?.into(),
            Type::BYTEA => self.decode_bytes(index)?.into(),
            Type::INET => {
                let (address, prefix) = decode_pg_inet(self.bytes(index)?)?;
                format!("{address}/{prefix}").into()
            }
            _ => self.decode_string(index)?.into(),
        })
    }
}

fn type_mismatch(expected: &str, actual: &Type) -> crate::Error {
    crate::error::fail(format!(
        "mismatched types; Rust type `{expected}` is not compatible with PostgreSQL type `{}`",
        actual.name()
    ))
}

fn read_i16(bytes: &[u8]) -> crate::Result<i16> {
    let arr: [u8; 2] = bytes
        .try_into()
        .map_err(|_| crate::error::fail("invalid PostgreSQL int2 length"))?;
    Ok(i16::from_be_bytes(arr))
}

fn read_i32(bytes: &[u8]) -> crate::Result<i32> {
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| crate::error::fail("invalid PostgreSQL int4 length"))?;
    Ok(i32::from_be_bytes(arr))
}

fn read_u32(bytes: &[u8]) -> crate::Result<u32> {
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| crate::error::fail("invalid PostgreSQL oid length"))?;
    Ok(u32::from_be_bytes(arr))
}

fn read_i64(bytes: &[u8]) -> crate::Result<i64> {
    let arr: [u8; 8] = bytes
        .try_into()
        .map_err(|_| crate::error::fail("invalid PostgreSQL int8 length"))?;
    Ok(i64::from_be_bytes(arr))
}

fn decode_uuid(bytes: &[u8]) -> crate::Result<Uuid> {
    let arr: [u8; 16] = bytes
        .try_into()
        .map_err(|_| crate::error::fail("invalid PostgreSQL uuid length"))?;
    Ok(Uuid::from_bytes(arr))
}

/// Decodes PostgreSQL's binary `INET` (`[family: u8, prefix: u8, is_cidr: u8, length: u8, address]`) into
/// the address and the length of its network prefix.
fn decode_pg_inet(bytes: &[u8]) -> crate::Result<(IpAddr, u8)> {
    let invalid = || crate::error::fail("invalid PostgreSQL inet value");
    let [_family, prefix, _is_cidr, _length, address @ ..] = bytes else {
        return Err(invalid());
    };
    let address = match address.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(address)?),
        16 => IpAddr::from(<[u8; 16]>::try_from(address)?),
        _ => return Err(invalid()),
    };

    Ok((address, *prefix))
}

/// Decodes PostgreSQL's binary `NUMERIC` wire format (`[ndigits: u16, weight: i16, sign: u16, dscale: i16,
/// digits: [u16; ndigits]]` in base 10,000), preserving the exact `dscale` and rejecting `NaN` / `±Infinity`.
fn decode_pg_numeric(bytes: &[u8]) -> crate::Result<Decimal> {
    if bytes.len() < 8 {
        return Err(crate::error::fail("PostgreSQL numeric value is truncated"));
    }
    let ndigits = usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
    let weight = i16::from_be_bytes([bytes[2], bytes[3]]);
    let sign_bits = u16::from_be_bytes([bytes[4], bytes[5]]);
    let dscale = i16::from_be_bytes([bytes[6], bytes[7]]);

    let sign = match sign_bits {
        0x0000 => Sign::Plus,
        0x4000 => Sign::Minus,
        0xC000 => return Err(crate::error::fail("PostgreSQL numeric NaN is not supported")),
        0xD000 | 0xF000 => return Err(crate::error::fail("PostgreSQL numeric infinity is not supported")),
        _ => return Err(crate::error::fail("invalid PostgreSQL numeric sign")),
    };

    if bytes.len() != 8 + ndigits * 2 {
        return Err(crate::error::fail(
            "PostgreSQL numeric digit count does not match length",
        ));
    }
    if dscale < 0 {
        return Err(crate::error::fail("invalid PostgreSQL numeric scale"));
    }

    if ndigits == 0 {
        let zero = BigDecimal::new(BigInt::from(0), i64::from(dscale));
        return Ok(Decimal::from_bigdecimal(zero));
    }

    let mut magnitude = BigInt::from(0);
    let base = BigInt::from(10_000_u32);
    for &chunk in bytes[8..].as_chunks::<2>().0 {
        let digit = u16::from_be_bytes(chunk);
        if digit >= 10_000 {
            return Err(crate::error::fail("invalid PostgreSQL numeric base-10000 digit"));
        }
        magnitude = magnitude * &base + BigInt::from(digit);
    }

    let signed = if sign == Sign::Minus { -magnitude } else { magnitude };
    // `ndigits` base-10000 groups starting at 10000^weight gives a natural decimal scale of
    // `(ndigits - 1 - weight) * 4`.
    let raw_scale = (ndigits as i64 - 1 - i64::from(weight)) * 4;
    let value = BigDecimal::new(signed, raw_scale);
    let scale = i64::from(dscale);
    let adjusted = if scale == 0 && value.fractional_digit_count() <= 0 {
        value
    } else {
        value.with_scale(scale)
    };
    Ok(Decimal::from_bigdecimal(adjusted))
}

fn truncate_time(time: Time, precision: u8) -> Time {
    let nanos = crate::db::temporal::truncated(time.subsec_nanosecond() as u32, precision) as i32;
    Time::new(time.hour(), time.minute(), time.second(), nanos).expect("truncated time is valid")
}

fn time_to_pg_micros(time: Time, precision: u8) -> i64 {
    let nanos = crate::db::temporal::truncated(time.subsec_nanosecond() as u32, precision);
    (i64::from(time.hour()) * 3_600 + i64::from(time.minute()) * 60 + i64::from(time.second())) * 1_000_000
        + i64::from(nanos / 1_000)
}

fn datetime_to_pg_micros(dt: DateTime, precision: u8) -> Result<i64, Box<dyn StdError + Sync + Send>> {
    let days = i64::from(PG_EPOCH_DATE.until(dt.date())?.get_days());
    let time_micros = time_to_pg_micros(dt.time(), precision);
    days.checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(time_micros))
        .ok_or_else(|| "datetime is outside PostgreSQL range".into())
}

fn timestamp_to_pg_micros(ts: Timestamp, precision: u8) -> Result<i64, Box<dyn StdError + Sync + Send>> {
    let truncated = crate::db::temporal::truncate_timestamp(ts, precision);
    let unix_micros = truncated.as_microsecond();
    unix_micros
        .checked_sub(PG_EPOCH_UNIX_MICROS)
        .ok_or_else(|| "timestamp is outside PostgreSQL range".into())
}

fn out_of_range() -> crate::Error {
    crate::error::fail("database temporal value is outside the supported finite range")
}

fn pg_micros_to_time(micros: i64) -> crate::Result<Time> {
    if !(0..86_400_000_000).contains(&micros) {
        return Err(out_of_range());
    }
    let total_secs = micros / 1_000_000;
    let subsec_nanos = ((micros % 1_000_000) * 1_000) as i32;
    let hour = (total_secs / 3_600) as i8;
    let minute = ((total_secs / 60) % 60) as i8;
    let second = (total_secs % 60) as i8;
    Ok(Time::new(hour, minute, second, subsec_nanos)?)
}

/// Decodes PostgreSQL's binary `TIMETZ` (`[micros: i64, zone: i32]`, the zone in seconds west of UTC).
fn decode_pg_timetz(bytes: &[u8]) -> crate::Result<(Time, Offset)> {
    let (micros, zone) = bytes
        .split_at_checked(8)
        .ok_or_else(|| crate::error::fail("invalid PostgreSQL timetz length"))?;
    let offset = Offset::from_seconds(-read_i32(zone)?)?;

    Ok((pg_micros_to_time(read_i64(micros)?)?, offset))
}

fn pg_micros_to_datetime(micros: i64) -> crate::Result<DateTime> {
    if micros == i64::MIN || micros == i64::MAX {
        return Err(out_of_range());
    }
    let days = micros.div_euclid(86_400_000_000);
    let time_micros = micros.rem_euclid(86_400_000_000);
    let span = Span::new().try_days(days).map_err(|_| out_of_range())?;
    let date = PG_EPOCH_DATE.checked_add(span).map_err(|_| out_of_range())?;
    let time = pg_micros_to_time(time_micros)?;
    Ok(date.to_datetime(time))
}

fn pg_micros_to_timestamp(micros: i64) -> crate::Result<Timestamp> {
    let dt = pg_micros_to_datetime(micros)?;
    Offset::UTC.to_timestamp(dt).map_err(|_| out_of_range())
}

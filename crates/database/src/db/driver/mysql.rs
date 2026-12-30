//! MySQL / MariaDB driver built on standalone `mysql_async::Conn` connections.

use std::borrow::Cow;
use std::fmt;
use std::time::Duration;

use futures_util::stream::BoxStream;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use mysql_async::consts::{ColumnFlags, ColumnType, StatusFlags};
use mysql_async::prelude::Queryable as _;
use mysql_async::{
    ClientIdentity, Conn, DriverError, Error as MyError, IoError, OptsBuilder, Params, Row as NativeRow, SslOpts,
    Statement, Value as MyValue,
};
use uuid::Uuid;

use crate::config::database::{MySqlOptions, SslMode};
use crate::db::{RawColumn, Value};
use crate::numeric::Decimal;

use super::error::{DatabaseError, ServerError, classify_mysql};
use super::{DriverResult, DriverRow, LastInsertId, StatementCache, decimal_to_i64};

pub(crate) struct MySqlConn {
    conn: Conn,
    statements: StatementCache<Statement>,
    broken: bool,
}

impl MySqlConn {
    pub(crate) async fn connect(options: &MySqlOptions, deadline: tokio::time::Instant) -> Result<Self, DatabaseError> {
        crate::tls::install_crypto_provider();

        if options.enable_cleartext_plugin && matches!(options.ssl_mode, SslMode::Disable | SslMode::Prefer) {
            return Err(DatabaseError::Tls(
                "`enable_cleartext_plugin` requires `SslMode::Require`, `SslMode::VerifyCa`, or `SslMode::VerifyFull`"
                    .into(),
            ));
        }

        if deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .is_zero()
        {
            return Err(DatabaseError::PoolTimedOut);
        }

        let conn = match options.ssl_mode {
            SslMode::Disable => connect_with_timeout(build_opts(options, None), deadline).await?,
            SslMode::Prefer => {
                let ssl = build_ssl_opts(options, SslMode::Prefer)?;
                match tokio::time::timeout_at(deadline, Conn::new(build_opts(options, Some(ssl))))
                    .await
                    .map_err(|_| DatabaseError::PoolTimedOut)?
                {
                    Ok(conn) => conn,
                    Err(MyError::Driver(DriverError::NoClientSslFlagFromServer)) => {
                        connect_with_timeout(build_opts(options, None), deadline).await?
                    }
                    Err(error) => return Err(map_mysql_error(error)),
                }
            }
            mode => {
                let ssl = build_ssl_opts(options, mode)?;
                connect_with_timeout(build_opts(options, Some(ssl)), deadline).await?
            }
        };

        let mut wrapper = Self {
            conn,
            statements: StatementCache::new(options.statement_cache_capacity),
            broken: false,
        };

        tokio::time::timeout_at(deadline, async {
            wrapper.execute_simple("SET time_zone = '+00:00'").await?;
            if !options.charset.eq_ignore_ascii_case("utf8mb4") && !options.charset.is_empty() {
                let safe_charset = options.charset.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if safe_charset {
                    wrapper
                        .execute_simple(&format!("SET NAMES {}", options.charset))
                        .await?;
                }
            }
            Ok::<_, DatabaseError>(())
        })
        .await
        .map_err(|_| DatabaseError::PoolTimedOut)??;

        Ok(wrapper)
    }

    pub(crate) const fn is_closed(&self) -> bool {
        self.broken
    }

    pub(crate) async fn ping(&mut self) -> Result<(), DatabaseError> {
        self.conn.ping().await.map_err(|error| self.record_error(error))
    }

    pub(crate) async fn transaction_active(&mut self) -> Result<bool, DatabaseError> {
        // An error clears the last OK packet, so ping for fresh status flags without running SQL...
        self.ping().await?;
        Ok(self
            .conn
            .last_ok_packet()
            .is_some_and(|packet| packet.status_flags().contains(StatusFlags::SERVER_STATUS_IN_TRANS)))
    }

    pub(crate) async fn close(self) {
        let _ = tokio::time::timeout(Duration::from_secs(2), self.conn.disconnect()).await;
    }

    pub(crate) async fn execute_simple(&mut self, sql: &str) -> Result<DriverResult, DatabaseError> {
        let outcome: Result<DriverResult, MyError> = async {
            let mut query_result = self.conn.query_iter(sql).await?;
            let mut last;
            loop {
                while query_result.next().await?.is_some() {}
                last = DriverResult {
                    rows_affected: query_result.affected_rows(),
                    last_insert_id: non_zero_insert_id(query_result.last_insert_id()),
                };
                if query_result.is_empty() {
                    break;
                }
            }
            // An empty result can still hold an error from the next result set...
            query_result.drop_result().await?;
            Ok(last)
        }
        .await;
        outcome.map_err(|error| self.record_error(error))
    }

    pub(crate) async fn column_names(&mut self, sql: &str) -> Result<Vec<String>, DatabaseError> {
        let stmt = match self.conn.prep(sql).await {
            Ok(stmt) => stmt,
            Err(error) => return Err(self.record_error(error)),
        };
        let names = stmt.columns().iter().map(|c| c.name_str().into_owned()).collect();
        let _ = self.conn.close(stmt).await;
        Ok(names)
    }

    pub(crate) async fn query_all(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
    ) -> Result<Vec<MySqlRow>, DatabaseError> {
        self.exec_with(sql, params, time_precision, persistent, async |result| {
            let mut rows = Vec::new();
            loop {
                while let Some(row) = result.next().await? {
                    rows.push(MySqlRow(row));
                }
                if result.is_empty() {
                    break;
                }
            }
            Ok(rows)
        })
        .await
    }

    pub(crate) async fn query_one(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
    ) -> Result<Option<MySqlRow>, DatabaseError> {
        self.exec_with(sql, params, time_precision, persistent, async |result| {
            let mut first = None;
            loop {
                while let Some(row) = result.next().await? {
                    if first.is_none() {
                        first = Some(MySqlRow(row));
                    }
                }
                if result.is_empty() {
                    break;
                }
            }
            Ok(first)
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
        self.exec_with(sql, params, time_precision, persistent, async |result| {
            let mut status;
            loop {
                while result.next().await?.is_some() {}
                status = DriverResult {
                    rows_affected: result.affected_rows(),
                    last_insert_id: non_zero_insert_id(result.last_insert_id()),
                };
                if result.is_empty() {
                    break;
                }
            }
            Ok(status)
        })
        .await
    }

    pub(crate) async fn returning(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        limit: usize,
    ) -> Result<(Vec<MySqlRow>, bool), DatabaseError> {
        self.exec_with(sql, params, time_precision, true, async |result| {
            let mut rows = Vec::new();
            let mut modified = false;
            loop {
                while let Some(row) = result.next().await? {
                    modified = true;
                    if rows.len() < limit {
                        rows.push(MySqlRow(row));
                    }
                }
                if result.affected_rows() > 0 {
                    modified = true;
                }
                if result.is_empty() {
                    break;
                }
            }
            Ok((rows, modified))
        })
        .await
    }

    pub(crate) async fn query_result_sets(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
    ) -> Result<Vec<(Vec<MySqlRow>, DriverResult)>, DatabaseError> {
        self.exec_with(sql, params, time_precision, true, async |result| {
            let mut sets = Vec::new();
            while result.columns().is_some() {
                let mut rows = Vec::new();
                while let Some(row) = result.next().await? {
                    rows.push(MySqlRow(row));
                }
                let status = DriverResult {
                    rows_affected: result.affected_rows(),
                    last_insert_id: non_zero_insert_id(result.last_insert_id()),
                };
                sets.push((rows, status));
            }
            Ok(sets)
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
        let (stmt, _cached) = self.prepare_for(sql, params, true).await?;
        let broken = &mut self.broken;
        let result = match self.conn.exec_iter(&stmt, Params::Positional(encoded)).await {
            Ok(result) => result,
            Err(error) => {
                if error.is_fatal() {
                    *broken = true;
                }
                return Err(map_mysql_error(error));
            }
        };

        let stream = futures_util::stream::try_unfold(result, |mut result| async move {
            loop {
                if let Some(row) = result.next().await.map_err(map_mysql_error)? {
                    return Ok(Some((DriverRow::MySql(MySqlRow(row)), result)));
                }
                if result.is_empty() {
                    result.drop_result().await.map_err(map_mysql_error)?;
                    return Ok(None);
                }
            }
        });
        Ok(Box::pin(stream))
    }

    async fn exec_with<T, F>(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        time_precision: u8,
        persistent: bool,
        consume: F,
    ) -> Result<T, DatabaseError>
    where
        F: AsyncFnOnce(&mut mysql_async::QueryResult<'_, '_, mysql_async::BinaryProtocol>) -> Result<T, MyError>,
    {
        let encoded = encode_params(params, time_precision)?;
        let (stmt, cached) = self.prepare_for(sql, params, persistent).await?;
        let outcome: Result<T, MyError> = async {
            let mut result = self.conn.exec_iter(&stmt, Params::Positional(encoded)).await?;
            let value = consume(&mut result).await?;
            // Closing an uncached statement would otherwise consume any pending error...
            result.drop_result().await?;
            Ok(value)
        }
        .await;
        let outcome = outcome.map_err(|error| self.record_error(error));
        if !cached {
            let _ = self.conn.close(stmt).await;
        }
        outcome
    }

    async fn prepare_for(
        &mut self,
        sql: &str,
        params: &[Value<'static>],
        persistent: bool,
    ) -> Result<(Statement, bool), DatabaseError> {
        let cached = persistent && self.statements.is_enabled();
        if cached && let Some(stmt) = self.statements.get(sql, params) {
            return Ok((stmt.clone(), true));
        }

        let prepared_sql = rewrite_vector_placeholders(sql, params);
        let stmt = self
            .conn
            .prep(prepared_sql.as_ref())
            .await
            .map_err(|error| self.record_error(error))?;
        if cached && let Some(evicted) = self.statements.insert(sql, params, stmt.clone()) {
            let _ = self.conn.close(evicted).await;
        }
        Ok((stmt, cached))
    }

    fn record_error(&mut self, error: MyError) -> DatabaseError {
        if error.is_fatal() {
            self.broken = true;
        }
        map_mysql_error(error)
    }
}

async fn connect_with_timeout(opts: OptsBuilder, deadline: tokio::time::Instant) -> Result<Conn, DatabaseError> {
    tokio::time::timeout_at(deadline, Conn::new(opts))
        .await
        .map_err(|_| DatabaseError::PoolTimedOut)?
        .map_err(map_mysql_error)
}

fn non_zero_insert_id(id: Option<u64>) -> Option<LastInsertId> {
    id.filter(|&n| n != 0).map(LastInsertId::Unsigned)
}

fn build_opts(options: &MySqlOptions, ssl: Option<SslOpts>) -> OptsBuilder {
    let mut builder = OptsBuilder::default()
        .ip_or_hostname(&options.host)
        .tcp_port(options.port)
        .user(Some(&options.username))
        .pass(options.password.clone())
        .db_name(options.database.clone())
        // Disable mysql_async's SQL-only cache so our `(sql, param_kinds)` cache owns lifecycles.
        .stmt_cache_size(0)
        .prefer_socket(options.socket.is_some())
        .socket(options.socket.as_ref().map(|path| path.display().to_string()));

    if let Some(ssl) = ssl {
        builder = builder.ssl_opts(ssl);
        if options.enable_cleartext_plugin {
            builder = builder.enable_cleartext_plugin(true);
        }
    }

    builder
}

fn build_ssl_opts(options: &MySqlOptions, mode: SslMode) -> Result<SslOpts, DatabaseError> {
    let mut ssl = SslOpts::default();
    match mode {
        SslMode::Disable => return Err(DatabaseError::Tls("TLS disabled".into())),
        SslMode::Prefer | SslMode::Require => {
            ssl = ssl
                .with_danger_accept_invalid_certs(true)
                .with_danger_skip_domain_validation(true);
        }
        SslMode::VerifyCa => {
            ssl = ssl.with_danger_skip_domain_validation(true);
        }
        SslMode::VerifyFull => {}
    }

    if let Some(root) = &options.ssl_root_cert {
        ssl = ssl
            .with_root_certs(vec![root.clone().into()])
            .with_disable_built_in_roots(true);
    }

    match (&options.ssl_client_cert, &options.ssl_client_key) {
        (Some(cert), Some(key)) => {
            ssl = ssl.with_client_identity(Some(ClientIdentity::new(cert.clone().into(), key.clone().into())));
        }
        (None, None) => {}
        _ => {
            return Err(DatabaseError::Tls(
                "TLS client authentication requires both `ssl_client_cert` and `ssl_client_key`".into(),
            ));
        }
    }

    Ok(ssl)
}

fn map_mysql_error(error: MyError) -> DatabaseError {
    match error {
        MyError::Server(server) => {
            let kind = classify_mysql(server.code, &server.state, &server.message);
            DatabaseError::Database(ServerError {
                message: server.message,
                code: Some(server.state),
                mysql_errno: Some(server.code),
                constraint: None,
                routine: None,
                kind,
            })
        }
        MyError::Io(IoError::Io(io)) => DatabaseError::Io(io),
        MyError::Io(IoError::Tls(tls)) => DatabaseError::Tls(tls.to_string()),
        MyError::Driver(driver) => DatabaseError::Protocol(driver.to_string()),
        MyError::Other(other) => DatabaseError::Protocol(other.to_string()),
        MyError::Url(url) => DatabaseError::Protocol(url.to_string()),
    }
}

fn encode_params(params: &[Value<'static>], time_precision: u8) -> Result<Vec<MyValue>, DatabaseError> {
    let mut out = Vec::with_capacity(params.len());
    for value in params {
        if value.is_null() {
            out.push(MyValue::NULL);
            continue;
        }
        let encoded = match value {
            Value::Boolean(Some(b)) => MyValue::Int(i64::from(*b)),
            Value::SmallInteger(Some(n)) => MyValue::Int(i64::from(*n)),
            Value::Integer(Some(n)) => MyValue::Int(i64::from(*n)),
            Value::BigInteger(Some(n)) => MyValue::Int(*n),
            Value::UnsignedInteger(Some(n)) => MyValue::UInt(*n),
            Value::Real(Some(v)) => MyValue::Float(*v),
            Value::Double(Some(v)) => MyValue::Double(*v),
            Value::Text(Some(text)) => MyValue::Bytes(text.as_bytes().to_vec()),
            Value::Binary(Some(bytes)) => MyValue::Bytes(bytes.to_vec()),
            Value::Date(Some(date)) => {
                let year = u16::try_from(date.year()).map_err(|_| {
                    DatabaseError::Encode(format!("MySQL date year `{}` must be non-negative", date.year()))
                })?;
                MyValue::Date(year, date.month() as u8, date.day() as u8, 0, 0, 0, 0)
            }
            Value::Time(Some(time)) => {
                let micros = crate::db::temporal::truncated(time.subsec_nanosecond() as u32, time_precision) / 1_000;
                MyValue::Time(
                    false,
                    0,
                    time.hour() as u8,
                    time.minute() as u8,
                    time.second() as u8,
                    micros,
                )
            }
            Value::DateTime(Some(dt)) => encode_mysql_datetime(*dt, time_precision)?,
            Value::Timestamp(Some(ts)) => {
                let truncated = crate::db::temporal::truncate_timestamp(*ts, time_precision);
                let dt = Offset::UTC.to_datetime(truncated);
                encode_mysql_datetime(dt, time_precision)?
            }
            Value::Decimal(Some(decimal)) => MyValue::Bytes(decimal.to_string().into_bytes()),
            Value::Json(Some(encoded)) => {
                let payload = encoded
                    .0
                    .as_ref()
                    .map_err(|error| DatabaseError::Encode(error.to_string()))?;
                MyValue::Bytes(payload.to_json_string().into_bytes())
            }
            Value::Uuid(Some(uuid)) => MyValue::Bytes(uuid.to_string().into_bytes()),
            Value::Ulid(Some(ulid)) => MyValue::Bytes(ulid.to_string().into_bytes()),
            Value::Vector(Some(components)) => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let mut hex = Vec::with_capacity(components.len() * 8);
                for component in components.iter() {
                    for byte in component.to_le_bytes() {
                        hex.push(HEX[(byte >> 4) as usize]);
                        hex.push(HEX[(byte & 0x0f) as usize]);
                    }
                }
                MyValue::Bytes(hex)
            }
            _ => unreachable!("null values handled above"),
        };
        out.push(encoded);
    }
    Ok(out)
}

fn encode_mysql_datetime(dt: DateTime, time_precision: u8) -> Result<MyValue, DatabaseError> {
    let year = u16::try_from(dt.year())
        .map_err(|_| DatabaseError::Encode(format!("MySQL datetime year `{}` must be non-negative", dt.year())))?;
    let micros = crate::db::temporal::truncated(dt.subsec_nanosecond() as u32, time_precision) / 1_000;
    Ok(MyValue::Date(
        year,
        dt.month() as u8,
        dt.day() as u8,
        dt.hour() as u8,
        dt.minute() as u8,
        dt.second() as u8,
        micros,
    ))
}

pub(crate) struct MySqlRow(NativeRow);

impl fmt::Debug for MySqlRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl MySqlRow {
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn column_names(&self) -> Vec<&str> {
        self.0
            .columns_ref()
            .iter()
            .map(|c| std::str::from_utf8(c.name_ref()).unwrap_or(""))
            .collect()
    }

    pub(crate) fn column_index(&self, name: &str) -> Option<usize> {
        self.0
            .columns_ref()
            .iter()
            .position(|column| column.name_ref() == name.as_bytes())
    }

    pub(crate) fn is_null(&self, index: usize) -> Result<bool, DatabaseError> {
        match self.0.as_ref(index) {
            Some(MyValue::NULL) => Ok(true),
            Some(_) => Ok(false),
            None => Err(DatabaseError::ColumnNotFound(index.to_string())),
        }
    }

    fn cell(&self, index: usize) -> crate::Result<&MyValue> {
        match self.0.as_ref(index) {
            Some(MyValue::NULL) => Err(crate::error::fail("unexpected null value")),
            Some(val) => Ok(val),
            None => Err(DatabaseError::ColumnNotFound(index.to_string()).into()),
        }
    }

    fn col_type(&self, index: usize) -> ColumnType {
        self.0.columns_ref()[index].column_type()
    }

    fn is_unsigned(&self, index: usize) -> bool {
        self.0.columns_ref()[index].flags().contains(ColumnFlags::UNSIGNED_FLAG)
    }

    pub(crate) fn raw_column(&self, index: usize) -> crate::Result<RawColumn<'_>> {
        let column = &self.0.columns_ref()[index];
        match self.cell(index)? {
            MyValue::Bytes(bytes) => Ok(RawColumn {
                type_name: type_name(column),
                bytes,
            }),
            _ => Err(mysql_type_mismatch("RawColumn", column.column_type())),
        }
    }

    pub(crate) fn decode_bool(&self, index: usize) -> crate::Result<bool> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Int(n) => Ok(*n != 0),
            MyValue::UInt(n) => Ok(*n != 0),
            MyValue::Bytes(bytes) if col == ColumnType::MYSQL_TYPE_BIT => Ok(bytes.iter().any(|&b| b != 0)),
            _ => Err(mysql_type_mismatch("bool", col)),
        }
    }

    pub(crate) fn decode_i64(&self, index: usize) -> crate::Result<i64> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Int(n) => Ok(*n),
            MyValue::UInt(n) => Ok(i64::try_from(*n)?),
            MyValue::Bytes(bytes)
                if matches!(col, ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL) =>
            {
                let decimal: Decimal = std::str::from_utf8(bytes)?.parse()?;
                decimal_to_i64(&decimal)
            }
            MyValue::Bytes(bytes) if col.is_numeric_type() || col == ColumnType::MYSQL_TYPE_YEAR => {
                Ok(std::str::from_utf8(bytes)?.parse()?)
            }
            _ => Err(mysql_type_mismatch("i64", col)),
        }
    }

    pub(crate) fn decode_u64(&self, index: usize) -> crate::Result<u64> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::UInt(n) => Ok(*n),
            MyValue::Int(n) => Ok(u64::try_from(*n)?),
            _ if self.is_unsigned(index) => match self.cell(index)? {
                MyValue::Bytes(bytes) => Ok(std::str::from_utf8(bytes)?.parse()?),
                _ => Err(mysql_type_mismatch("u64", col)),
            },
            _ => Ok(u64::try_from(self.decode_i64(index)?)?),
        }
    }

    pub(crate) fn decode_f32(&self, index: usize) -> crate::Result<f32> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Float(v) => Ok(*v),
            MyValue::Bytes(bytes) if col == ColumnType::MYSQL_TYPE_FLOAT => Ok(std::str::from_utf8(bytes)?.parse()?),
            _ => Err(mysql_type_mismatch("f32", col)),
        }
    }

    pub(crate) fn decode_f64(&self, index: usize) -> crate::Result<f64> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Double(v) => Ok(*v),
            MyValue::Float(v) => Ok(f64::from(*v)),
            MyValue::Bytes(bytes) if matches!(col, ColumnType::MYSQL_TYPE_FLOAT | ColumnType::MYSQL_TYPE_DOUBLE) => {
                Ok(std::str::from_utf8(bytes)?.parse()?)
            }
            _ => Err(mysql_type_mismatch("f64", col)),
        }
    }

    pub(crate) fn decode_string(&self, index: usize) -> crate::Result<String> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Bytes(bytes)
                if matches!(
                    col,
                    ColumnType::MYSQL_TYPE_VARCHAR
                        | ColumnType::MYSQL_TYPE_VAR_STRING
                        | ColumnType::MYSQL_TYPE_STRING
                        | ColumnType::MYSQL_TYPE_ENUM
                        | ColumnType::MYSQL_TYPE_SET
                        | ColumnType::MYSQL_TYPE_JSON
                        | ColumnType::MYSQL_TYPE_TINY_BLOB
                        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
                        | ColumnType::MYSQL_TYPE_LONG_BLOB
                        | ColumnType::MYSQL_TYPE_BLOB
                ) =>
            {
                Ok(std::str::from_utf8(bytes)?.to_owned())
            }
            _ => Err(mysql_type_mismatch("String", col)),
        }
    }

    pub(crate) fn decode_bytes(&self, index: usize) -> crate::Result<Vec<u8>> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Bytes(bytes) => Ok(bytes.clone()),
            _ => Err(mysql_type_mismatch("Vec<u8>", col)),
        }
    }

    pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(&self, index: usize) -> crate::Result<T> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Bytes(bytes) => Ok(serde_json::from_slice(bytes)?),
            _ => Err(mysql_type_mismatch("Json", col)),
        }
    }

    pub(crate) fn decode_uuid(&self, index: usize) -> crate::Result<Uuid> {
        Ok(self.decode_string(index)?.parse()?)
    }

    pub(crate) fn decode_decimal(&self, index: usize) -> crate::Result<Decimal> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Int(n) => Ok((*n).into()),
            MyValue::UInt(n) => Ok((*n).into()),
            MyValue::Bytes(bytes)
                if matches!(col, ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL) =>
            {
                Ok(std::str::from_utf8(bytes)?.parse()?)
            }
            _ => Err(mysql_type_mismatch("Decimal", col)),
        }
    }

    pub(crate) fn decode_vector(&self, index: usize) -> crate::Result<Vec<f32>> {
        let bytes = self.decode_bytes(index)?;
        Ok(bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| f32::from_le_bytes(chunk))
            .collect())
    }

    pub(crate) fn decode_date(&self, index: usize) -> crate::Result<Date> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Date(year, month, day, _, _, _, _) => Ok(Date::new(*year as i16, *month as i8, *day as i8)?),
            MyValue::Bytes(bytes) if col == ColumnType::MYSQL_TYPE_DATE => Ok(std::str::from_utf8(bytes)?.parse()?),
            _ => Err(mysql_type_mismatch("Date", col)),
        }
    }

    pub(crate) fn decode_time(&self, index: usize) -> crate::Result<Time> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Time(negative, days, hours, minutes, seconds, micros) => {
                if *negative || *days > 0 || *hours >= 24 {
                    return Err(crate::error::fail("database TIME isn't a valid time of day"));
                }
                Ok(Time::new(
                    *hours as i8,
                    *minutes as i8,
                    *seconds as i8,
                    (*micros * 1_000) as i32,
                )?)
            }
            _ => Err(mysql_type_mismatch("Time", col)),
        }
    }

    pub(crate) fn decode_datetime(&self, index: usize) -> crate::Result<DateTime> {
        let col = self.col_type(index);
        match self.cell(index)? {
            MyValue::Date(year, month, day, hour, minute, second, micros) => Ok(DateTime::new(
                *year as i16,
                *month as i8,
                *day as i8,
                *hour as i8,
                *minute as i8,
                *second as i8,
                (*micros * 1_000) as i32,
            )?),
            _ => Err(mysql_type_mismatch("DateTime", col)),
        }
    }

    pub(crate) fn decode_timestamp(&self, index: usize) -> crate::Result<Timestamp> {
        let dt = self.decode_datetime(index)?;
        Ok(Offset::UTC.to_timestamp(dt)?)
    }

    pub(crate) fn value(&self, index: usize) -> crate::Result<Value<'static>> {
        if self.is_null(index)? {
            return Ok(Value::Text(None));
        }
        let col = self.col_type(index);
        let unsigned = self.is_unsigned(index);
        Ok(match col {
            ColumnType::MYSQL_TYPE_TINY
            | ColumnType::MYSQL_TYPE_SHORT
            | ColumnType::MYSQL_TYPE_INT24
            | ColumnType::MYSQL_TYPE_LONG
            | ColumnType::MYSQL_TYPE_LONGLONG
                if unsigned =>
            {
                self.decode_u64(index)?.into()
            }
            ColumnType::MYSQL_TYPE_TINY
            | ColumnType::MYSQL_TYPE_SHORT
            | ColumnType::MYSQL_TYPE_INT24
            | ColumnType::MYSQL_TYPE_LONG
            | ColumnType::MYSQL_TYPE_LONGLONG
            | ColumnType::MYSQL_TYPE_YEAR => self.decode_i64(index)?.into(),
            ColumnType::MYSQL_TYPE_FLOAT | ColumnType::MYSQL_TYPE_DOUBLE => self.decode_f64(index)?.into(),
            ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => self.decode_decimal(index)?.into(),
            ColumnType::MYSQL_TYPE_TIMESTAMP | ColumnType::MYSQL_TYPE_TIMESTAMP2 => {
                self.decode_timestamp(index)?.into()
            }
            ColumnType::MYSQL_TYPE_DATETIME | ColumnType::MYSQL_TYPE_DATETIME2 => self.decode_datetime(index)?.into(),
            ColumnType::MYSQL_TYPE_DATE | ColumnType::MYSQL_TYPE_NEWDATE => self.decode_date(index)?.into(),
            ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => self.decode_time(index)?.into(),
            _ if matches!(type_name(&self.0.columns_ref()[index]), "binary" | "varbinary" | "blob") => {
                self.decode_bytes(index)?.into()
            }
            _ => self.decode_string(index)?.into(),
        })
    }
}

/// The SQL name of a type whose values arrive as bytes. MySQL reports text and binary columns as the same
/// type, and only the character set tells them apart.
fn type_name(column: &mysql_async::Column) -> &'static str {
    // The `binary` character set...
    let binary = column.character_set() == 63;
    match column.column_type() {
        ColumnType::MYSQL_TYPE_GEOMETRY => "geometry",
        ColumnType::MYSQL_TYPE_VECTOR => "vector",
        ColumnType::MYSQL_TYPE_JSON => "json",
        ColumnType::MYSQL_TYPE_BIT => "bit",
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => "decimal",
        _ if column.flags().contains(ColumnFlags::ENUM_FLAG) => "enum",
        _ if column.flags().contains(ColumnFlags::SET_FLAG) => "set",
        ColumnType::MYSQL_TYPE_STRING if binary => "binary",
        ColumnType::MYSQL_TYPE_STRING => "char",
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING if binary => "varbinary",
        ColumnType::MYSQL_TYPE_VARCHAR | ColumnType::MYSQL_TYPE_VAR_STRING => "varchar",
        _ if binary => "blob",
        _ => "text",
    }
}

fn mysql_type_mismatch(expected: &str, actual: ColumnType) -> crate::Error {
    crate::error::fail(format!(
        "mismatched types; Rust type `{expected}` is not compatible with MySQL type `{actual:?}`"
    ))
}

/// `mysql_async` sends every `Value::Bytes` parameter as `MYSQL_TYPE_VAR_STRING` (client charset),
/// which MariaDB rejects for `VECTOR` columns because it requires binary charset. Wrap any `?`
/// placeholder bound to `Value::Vector` in `UNHEX(?)` so the ASCII hex payload converts to binary
/// bytes on the server (and `UNHEX(NULL)` remains `NULL`).
fn rewrite_vector_placeholders<'a>(sql: &'a str, params: &[Value<'static>]) -> Cow<'a, str> {
    if !params.iter().any(|p| matches!(p, Value::Vector(_))) {
        return Cow::Borrowed(sql);
    }

    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 16);
    let mut start = 0;
    let mut i = 0;
    let mut params = params.iter();
    while i < bytes.len() {
        match &bytes[i..] {
            [b'\'' | b'"' | b'`', ..] => {
                let quote = bytes[i];
                i = crate::db::sanitize::string_end(bytes, i, quote, quote != b'`').unwrap_or(sql.len());
            }
            [b'-', b'-', ..] | [b'#', ..] => {
                i += sql[i..].find('\n').unwrap_or(sql.len() - i);
            }
            [b'/', b'*', ..] => {
                i = match sql[i + 2..].find("*/") {
                    Some(end) => i + 2 + end + 2,
                    None => sql.len(),
                };
            }
            [b'?', ..] => {
                if matches!(params.next(), Some(Value::Vector(_))) {
                    out.push_str(&sql[start..i]);
                    out.push_str("UNHEX(?)");
                    start = i + 1;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    out.push_str(&sql[start..]);
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_vector_placeholders_skips_quotes_and_comments() {
        let params: [Value<'static>; 3] = [
            Value::Text(Some(Cow::Borrowed("label"))),
            Value::Vector(Some(Cow::Owned(vec![0.0, 1.0]))),
            Value::Vector(None),
        ];
        let sql = "INSERT INTO `t?` (a, b, c) VALUES ('?' /* ? */, ?, ? -- ?\n)";
        assert_eq!(
            rewrite_vector_placeholders(sql, &params),
            "INSERT INTO `t?` (a, b, c) VALUES ('?' /* ? */, ?, UNHEX(?) -- ?\n)"
        );

        let sql2 = "INSERT INTO t (a, b, c) VALUES (?, ?, ?)";
        assert_eq!(
            rewrite_vector_placeholders(sql2, &params),
            "INSERT INTO t (a, b, c) VALUES (?, UNHEX(?), UNHEX(?))"
        );

        let plain: [Value<'static>; 2] = [Value::Text(Some(Cow::Borrowed("a"))), Value::BigInteger(Some(1))];
        assert!(matches!(rewrite_vector_placeholders(sql2, &plain), Cow::Borrowed(_)));
    }

    #[test]
    fn cleartext_plugin_is_enabled_only_when_requested_with_tls() {
        let mut options = MySqlOptions::new().ssl_mode(SslMode::VerifyFull);
        let ssl = build_ssl_opts(&options, SslMode::VerifyFull).unwrap();
        assert!(!mysql_async::Opts::from(build_opts(&options, Some(ssl.clone()))).enable_cleartext_plugin());

        options.enable_cleartext_plugin = true;
        assert!(mysql_async::Opts::from(build_opts(&options, Some(ssl))).enable_cleartext_plugin());
        assert!(!mysql_async::Opts::from(build_opts(&options, None)).enable_cleartext_plugin());
    }

    #[tokio::test]
    async fn connect_refuses_cleartext_plugin_without_required_tls() {
        for mode in [SslMode::Disable, SslMode::Prefer] {
            let options = MySqlOptions::new().ssl_mode(mode).enable_cleartext_plugin(true);
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            let error = MySqlConn::connect(&options, deadline).await.err().unwrap();
            assert!(matches!(error, DatabaseError::Tls(_)), "{mode:?}: {error}");
        }
    }
}

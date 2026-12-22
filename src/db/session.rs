//! Async transactional session: the [`DbSession`] trait and the tiberius-backed
//! [`SqlServerSession`] implementation.
//!
//! Values travel as bound parameters only; SQL text is never concatenated with
//! data, so an apostrophe inside a value can never change SQL structure.
//! Connection secrets never appear in error text or `Debug` output.

use std::borrow::Cow;
use std::fmt;
use std::pin::Pin;

use futures::stream;
use futures::{Stream, StreamExt, TryStreamExt};
use tiberius::numeric::Numeric;
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel, Row, ToSql};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::error::ToolError;

/// The boxed row stream returned by [`DbSession::stream_rows`].
type DbRowStream<'a> = Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>;

/// A single SQL Server value, tagged by kind.
///
/// `Decimal` and `DateTime` carry their text form and are bound as NVARCHAR
/// parameters; SQL Server converts them server-side.
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    /// SQL NULL.
    Null,
    /// BIT.
    Bool(bool),
    /// Any integer width (TINYINT..BIGINT), widened.
    I64(i64),
    /// FLOAT.
    F64(f64),
    /// NUMERIC/DECIMAL in text form.
    Decimal(String),
    /// NVARCHAR/VARCHAR and friends.
    Text(String),
    /// BINARY/VARBINARY.
    Bytes(Vec<u8>),
    /// Date/time types in text form.
    DateTime(String),
}

/// One result row: ordered column names and matching values.
#[derive(Debug, Clone)]
pub struct DbRow {
    /// Column names in result order.
    pub columns: Vec<String>,
    /// Values in result order.
    pub values: Vec<DbValue>,
}

impl DbRow {
    /// First value whose column name matches, if any.
    pub fn get(&self, name: &str) -> Option<&DbValue> {
        self.columns
            .iter()
            .position(|c| c == name)
            .and_then(|i| self.values.get(i))
    }
}

/// Connection settings for SQL Server 2017.
///
/// The password is private; [`fmt::Debug`] redacts it, so connection secrets
/// never leak into logs or error output.
pub struct SqlServerConfig {
    /// Server host name or address.
    pub host: String,
    /// TDS port (1433 by default).
    pub port: u16,
    /// Database name.
    pub database: String,
    /// SQL auth user name.
    pub username: String,
    password: String,
    /// Writes are rejected when the server's compatibility level is lower
    /// (140 for SQL Server 2017).
    pub required_compatibility_level: u16,
}

impl fmt::Debug for SqlServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlServerConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field(
                "required_compatibility_level",
                &self.required_compatibility_level,
            )
            .finish()
    }
}

impl SqlServerConfig {
    /// New config; the required compatibility level defaults to 140
    /// (SQL Server 2017).
    pub fn new(
        host: impl Into<String>,
        port: u16,
        database: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            database: database.into(),
            username: username.into(),
            password: password.into(),
            required_compatibility_level: 140,
        }
    }

    /// Parse a `Server=localhost,1433;User Id=sa;Password=...;Database=...`
    /// connection string. Error messages never echo any part of the string,
    /// so passwords cannot leak through them.
    pub fn from_connection_string(cs: &str) -> Result<Self, ToolError> {
        let mut host: Option<String> = None;
        let mut port: Option<u16> = None;
        let mut database: Option<String> = None;
        let mut username: Option<String> = None;
        let mut password: Option<String> = None;

        for part in cs.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "server" | "address" | "addr" | "data source" => {
                    let value = value.trim_start_matches("tcp:");
                    let mut pieces = value.splitn(2, ',');
                    host = Some(pieces.next().unwrap_or_default().trim().to_string());
                    if let Some(p) = pieces.next() {
                        port = p.trim().parse::<u16>().ok();
                    }
                }
                "user id" | "uid" | "user" => username = Some(value.to_string()),
                "password" | "pwd" => password = Some(value.to_string()),
                "database" | "initial catalog" => database = Some(value.to_string()),
                _ => {}
            }
        }

        let host = host
            .filter(|h| !h.is_empty())
            .ok_or_else(|| ToolError::Validation("connection string: missing Server".into()))?;
        let username = username
            .filter(|u| !u.is_empty())
            .ok_or_else(|| ToolError::Validation("connection string: missing User Id".into()))?;
        Ok(Self {
            host,
            port: port.unwrap_or(1433),
            database: database.unwrap_or_else(|| "master".to_string()),
            username,
            password: password.unwrap_or_default(),
            required_compatibility_level: 140,
        })
    }
}

/// Narrow async database session: everything later tasks need from a live
/// SQL Server connection, and everything offline fakes must imitate.
///
/// Native `async fn` in traits is intentional (toolchain 1.100); the trait is
/// used through generics, never `dyn`.
#[allow(async_fn_in_trait)]
pub trait DbSession: Send {
    /// Start an explicit transaction.
    async fn begin(&mut self) -> Result<(), ToolError>;
    /// Execute a write statement with bound parameters; returns affected rows.
    async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError>;
    /// Run a query with bound parameters; returns all rows.
    async fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError>;
    /// Commit the active transaction.
    async fn commit(&mut self) -> Result<(), ToolError>;
    /// Roll back the active transaction.
    async fn rollback(&mut self) -> Result<(), ToolError>;
    /// Stream rows of a read-only query, for bounded-memory reads.
    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>;
}

/// SQL Server session over the tiberius TDS driver.
pub struct SqlServerSession {
    client: Client<Compat<TcpStream>>,
    compat_level: u16,
    required_level: u16,
    in_transaction: bool,
}

impl SqlServerSession {
    /// Reject writes when the server compatibility level is too low.
    fn reject_if_compatibility_too_low(&self) -> Result<(), ToolError> {
        if self.compat_level < self.required_level {
            return Err(ToolError::EngineMismatch(format!(
                "server compatibility level {} is below the required {}",
                self.compat_level, self.required_level
            )));
        }
        Ok(())
    }
}

/// Connect to SQL Server and read the server's compatibility level.
///
/// Writes through the returned session fail with
/// [`ToolError::EngineMismatch`] when the level is below
/// `cfg.required_compatibility_level` (140 for SQL Server 2017).
pub async fn connect_sqlserver(cfg: &SqlServerConfig) -> Result<SqlServerSession, ToolError> {
    let mut tcfg = Config::new();
    tcfg.host(&cfg.host);
    tcfg.port(cfg.port);
    tcfg.database(&cfg.database);
    tcfg.authentication(AuthMethod::sql_server(&cfg.username, &cfg.password));
    // The driver is built without TLS support; do not negotiate encryption.
    tcfg.encryption(EncryptionLevel::NotSupported);
    // Backups stream millions of rows; the driver's 30s default command
    // timeout aborts the stream while the server prepares the next batch.
    // Wait indefinitely instead (abort stays possible via Ctrl-C).
    tcfg.command_timeout(None);
    // nvarchar columns may hold lone UTF-16 surrogates (legal in SQL Server,
    // invalid in Rust strings). Strict decoding aborts the whole backup with
    // "nvarchar: invalid UTF-16 sequence"; decode lossily (U+FFFD) instead.
    tcfg.lossy_utf16_decoding(true);

    let addr = tcfg.get_addr();
    let tcp = TcpStream::connect(&addr)
        .await
        .map_err(|e| ToolError::Db(format!("cannot connect to {addr}: {e}")))?;
    let mut client = Client::connect(tcfg, tcp.compat_write())
        .await
        .map_err(db_err)?;

    let compat_level = read_compatibility_level(&mut client).await?;
    Ok(SqlServerSession {
        client,
        compat_level,
        required_level: cfg.required_compatibility_level,
        in_transaction: false,
    })
}

async fn read_compatibility_level(
    client: &mut Client<Compat<TcpStream>>,
) -> Result<u16, ToolError> {
    let mut rows = client
        .query(
            "SELECT CAST(compatibility_level AS INT) FROM sys.databases WHERE name = DB_NAME()",
            &[],
        )
        .await
        .map_err(db_err)?
        .into_row_stream();
    let row = rows
        .try_next()
        .await
        .map_err(db_err)?
        .ok_or_else(|| ToolError::Db("compatibility level query returned no rows".into()))?;
    let level: Option<i32> = row.try_get(0).map_err(db_err)?;
    let level = level.ok_or_else(|| ToolError::Db("compatibility level is NULL".into()))?;
    u16::try_from(level).map_err(|_| ToolError::Db("invalid compatibility level".into()))
}

/// Map a driver error to a [`ToolError`]; TDS errors carry protocol and
/// server diagnostics only, never credentials.
fn db_err(e: tiberius::error::Error) -> ToolError {
    ToolError::Db(e.to_string())
}

/// Owned binding of one [`DbValue`] to a TDS parameter.
enum BoundParam {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl BoundParam {
    fn from_value(value: &DbValue) -> Self {
        match value {
            DbValue::Null => BoundParam::Null,
            DbValue::Bool(b) => BoundParam::Bool(*b),
            DbValue::I64(v) => BoundParam::I64(*v),
            DbValue::F64(v) => BoundParam::F64(*v),
            DbValue::Decimal(s) | DbValue::DateTime(s) | DbValue::Text(s) => {
                BoundParam::Text(s.clone())
            }
            DbValue::Bytes(b) => BoundParam::Bytes(b.clone()),
        }
    }
}

impl ToSql for BoundParam {
    fn to_sql(&self) -> ColumnData<'_> {
        match self {
            // NULL is sent as a typed NVARCHAR NULL; the server converts it.
            BoundParam::Null => ColumnData::String(None),
            BoundParam::Bool(b) => ColumnData::Bit(Some(*b)),
            BoundParam::I64(v) => ColumnData::I64(Some(*v)),
            BoundParam::F64(v) => ColumnData::F64(Some(*v)),
            BoundParam::Text(s) => ColumnData::String(Some(Cow::Borrowed(s.as_str()))),
            BoundParam::Bytes(b) => ColumnData::Binary(Some(Cow::Borrowed(b.as_slice()))),
        }
    }
}

fn row_to_dbrow_result(row: tiberius::Result<Row>) -> Result<DbRow, ToolError> {
    row.map(|r| row_to_dbrow(&r)).map_err(db_err)
}

fn row_to_dbrow(row: &Row) -> DbRow {
    let columns: Vec<String> = row.columns().iter().map(|c| c.name().to_string()).collect();
    let values: Vec<DbValue> = (0..columns.len())
        .map(|idx| column_value(row, idx))
        .collect();
    DbRow { columns, values }
}

/// Convert one column to a [`DbValue`] by probing typed `FromSql` impls.
///
/// The driver exposes no dynamic value type; the first probe whose type
/// matches the TDS column type wins. Columns no probe can read become
/// [`DbValue::Null`].
fn column_value(row: &Row, idx: usize) -> DbValue {
    let text: Result<Option<&str>, _> = row.try_get(idx);
    if let Ok(Some(v)) = text {
        return DbValue::Text(v.to_string());
    }
    let bigint: Result<Option<i64>, _> = row.try_get(idx);
    if let Ok(Some(v)) = bigint {
        return DbValue::I64(v);
    }
    let int: Result<Option<i32>, _> = row.try_get(idx);
    if let Ok(Some(v)) = int {
        return DbValue::I64(i64::from(v));
    }
    let smallint: Result<Option<i16>, _> = row.try_get(idx);
    if let Ok(Some(v)) = smallint {
        return DbValue::I64(i64::from(v));
    }
    let tinyint: Result<Option<u8>, _> = row.try_get(idx);
    if let Ok(Some(v)) = tinyint {
        return DbValue::I64(i64::from(v));
    }
    let double: Result<Option<f64>, _> = row.try_get(idx);
    if let Ok(Some(v)) = double {
        return DbValue::F64(v);
    }
    let float: Result<Option<f32>, _> = row.try_get(idx);
    if let Ok(Some(v)) = float {
        return DbValue::F64(f64::from(v));
    }
    let bit: Result<Option<bool>, _> = row.try_get(idx);
    if let Ok(Some(v)) = bit {
        return DbValue::Bool(v);
    }
    let bytes: Result<Option<&[u8]>, _> = row.try_get(idx);
    if let Ok(Some(v)) = bytes {
        return DbValue::Bytes(v.to_vec());
    }
    let decimal: Result<Option<Numeric>, _> = row.try_get(idx);
    if let Ok(Some(v)) = decimal {
        return DbValue::Decimal(v.to_string());
    }
    DbValue::Null
}

impl DbSession for SqlServerSession {
    async fn begin(&mut self) -> Result<(), ToolError> {
        if self.in_transaction {
            return Err(ToolError::Db("transaction already active".into()));
        }
        self.client
            .execute("BEGIN TRANSACTION", &[])
            .await
            .map_err(db_err)?;
        self.in_transaction = true;
        Ok(())
    }

    async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError> {
        self.reject_if_compatibility_too_low()?;
        let bound: Vec<BoundParam> = params.iter().map(BoundParam::from_value).collect();
        let refs: Vec<&dyn ToSql> = bound.iter().map(|p| p as &dyn ToSql).collect();
        let result = self.client.execute(sql, &refs).await.map_err(db_err)?;
        Ok(result.rows_affected().iter().sum())
    }

    async fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        let bound: Vec<BoundParam> = params.iter().map(BoundParam::from_value).collect();
        let refs: Vec<&dyn ToSql> = bound.iter().map(|p| p as &dyn ToSql).collect();
        let mut rows = self
            .client
            .query(sql, &refs)
            .await
            .map_err(db_err)?
            .into_row_stream();
        let mut out = Vec::new();
        while let Some(row) = rows.try_next().await.map_err(db_err)? {
            out.push(row_to_dbrow(&row));
        }
        Ok(out)
    }

    async fn commit(&mut self) -> Result<(), ToolError> {
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        self.client
            .execute("COMMIT TRANSACTION", &[])
            .await
            .map_err(db_err)?;
        self.in_transaction = false;
        Ok(())
    }

    async fn rollback(&mut self) -> Result<(), ToolError> {
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        self.client
            .execute("ROLLBACK TRANSACTION", &[])
            .await
            .map_err(db_err)?;
        self.in_transaction = false;
        Ok(())
    }

    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        let fut = async move {
            let rows = self
                .client
                .query(sql, &[])
                .await
                .map_err(db_err)?
                .into_row_stream();
            let mapped: DbRowStream<'a> = Box::pin(rows.map(row_to_dbrow_result));
            Ok(mapped)
        };
        let outer =
            stream::once(fut).flat_map(|result: Result<DbRowStream<'a>, ToolError>| match result {
                Ok(s) => s,
                Err(e) => Box::pin(stream::iter(vec![Err(e)])) as DbRowStream<'a>,
            });
        Box::pin(outer)
    }
}

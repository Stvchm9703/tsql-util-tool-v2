//! Async transactional session: the [`DbSession`] trait and the tiberius-backed
//! [`SqlServerSession`] implementation.
//!
//! Values travel as bound parameters only; SQL text is never concatenated with
//! data, so an apostrophe inside a value can never change SQL structure.
//! Connection secrets never appear in error text or `Debug` output.

use std::borrow::Cow;
use std::fmt;
use std::pin::Pin;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use futures::stream;
use futures::{Stream, StreamExt, TryStreamExt};
use tiberius::time::{Date, DateTime, DateTime2, DateTimeOffset, SmallDateTime, Time};
use tiberius::{AuthMethod, Client, ColumnData, ColumnType, Config, EncryptionLevel, Row, ToSql};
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

/// The parenthesized VALUES tuple text for one row: the literal `NULL` for
/// [`DbValue::Null`], `@P{n}` (advancing the counter) for every other
/// value.
///
/// NULL must be the literal, not a bound parameter: the session binds NULL
/// as a typed NVARCHAR parameter, and SQL Server refuses the implicit
/// NVARCHAR -> binary conversion (error 257). Callers bind exactly the
/// non-null values, in row order, so the placeholders match the parameter
/// list.
pub(crate) fn values_tuple(row: &[DbValue], next_param: &mut usize) -> String {
    let parts: Vec<String> = row
        .iter()
        .map(|value| match value {
            DbValue::Null => "NULL".to_string(),
            _ => {
                let n = *next_param;
                *next_param += 1;
                format!("@P{n}")
            }
        })
        .collect();
    format!("({})", parts.join(", "))
}

/// Connection settings for SQL Server 2017.
///
/// The password is private; [`fmt::Debug`] redacts it, so connection secrets
/// never leak into logs or error output. Cloning copies the password along
/// (to retarget a copied config at another database, for example); the
/// clone keeps the same redacted `Debug` output.
#[derive(Clone)]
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
    /// Run a statement that must outlive the call: transaction control, SET
    /// options, temp-table DDL, and whole script batches. No parameters.
    async fn execute_batch(&mut self, sql: &str) -> Result<(), ToolError> {
        self.execute(sql, &[]).await.map(|_| ())
    }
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
    row.map_err(db_err).and_then(|r| row_to_dbrow(&r))
}

fn row_to_dbrow(row: &Row) -> Result<DbRow, ToolError> {
    let mut columns = Vec::new();
    let mut values = Vec::new();
    for (col, data) in row.cells() {
        let value = decode_cell(col.column_type(), data).map_err(|e| {
            // Names the column only; a row value never enters error text.
            ToolError::Db(format!("column {}: {e}", col.name()))
        })?;
        columns.push(col.name().to_string());
        values.push(value);
    }
    Ok(DbRow { columns, values })
}

/// Decode one driver cell by its [`ColumnData`] variant.
///
/// Every variant is matched explicitly: a value the tool cannot represent
/// is an error, never a silent NULL. `kind` distinguishes the money types,
/// which share the driver's `F64` representation with floats. Text forms:
///
/// - `datetime` -> `YYYY-MM-DDTHH:MM:SS.mmm`
/// - `smalldatetime` -> `YYYY-MM-DDTHH:MM:00`
/// - `date` -> `YYYY-MM-DD`
/// - `time(s)`, `datetime2(s)` -> exactly `s` fraction digits (no dot at 0)
/// - `datetimeoffset(s)` -> local time (stored UTC plus the offset), then
///   `±HH:MM`
/// - `uniqueidentifier` -> upper-case hyphenated text
/// - `xml` -> the document text
/// - `money`, `smallmoney` -> decimal text with exactly 4 fraction digits
fn decode_cell(kind: ColumnType, data: &ColumnData<'static>) -> Result<DbValue, ToolError> {
    match data {
        ColumnData::U8(None)
        | ColumnData::I16(None)
        | ColumnData::I32(None)
        | ColumnData::I64(None)
        | ColumnData::F32(None)
        | ColumnData::F64(None)
        | ColumnData::Bit(None)
        | ColumnData::String(None)
        | ColumnData::Guid(None)
        | ColumnData::Binary(None)
        | ColumnData::Numeric(None)
        | ColumnData::Xml(None)
        | ColumnData::DateTime(None)
        | ColumnData::SmallDateTime(None)
        | ColumnData::Time(None)
        | ColumnData::Date(None)
        | ColumnData::DateTime2(None)
        | ColumnData::DateTimeOffset(None) => Ok(DbValue::Null),
        ColumnData::U8(Some(v)) => Ok(DbValue::I64(i64::from(*v))),
        ColumnData::I16(Some(v)) => Ok(DbValue::I64(i64::from(*v))),
        ColumnData::I32(Some(v)) => Ok(DbValue::I64(i64::from(*v))),
        ColumnData::I64(Some(v)) => Ok(DbValue::I64(*v)),
        ColumnData::F32(Some(v)) => Ok(DbValue::F64(f64::from(*v))),
        ColumnData::F64(Some(v)) => Ok(match kind {
            ColumnType::Money | ColumnType::Money4 => DbValue::Decimal(money_text(*v)?),
            _ => DbValue::F64(*v),
        }),
        ColumnData::Bit(Some(v)) => Ok(DbValue::Bool(*v)),
        ColumnData::String(Some(s)) => Ok(DbValue::Text(s.to_string())),
        ColumnData::Guid(Some(id)) => Ok(DbValue::Text(
            id.hyphenated().to_string().to_ascii_uppercase(),
        )),
        ColumnData::Binary(Some(b)) => Ok(DbValue::Bytes(b.to_vec())),
        ColumnData::Numeric(Some(n)) => Ok(DbValue::Decimal(n.to_string())),
        ColumnData::Xml(Some(x)) => Ok(DbValue::Text(x.as_ref().to_string())),
        ColumnData::DateTime(Some(dt)) => Ok(DbValue::DateTime(datetime_text(*dt)?)),
        ColumnData::SmallDateTime(Some(dt)) => Ok(DbValue::DateTime(smalldatetime_text(*dt)?)),
        ColumnData::Time(Some(t)) => Ok(DbValue::DateTime(time_text(*t)?)),
        ColumnData::Date(Some(d)) => Ok(DbValue::DateTime(date_text(*d)?)),
        ColumnData::DateTime2(Some(dt)) => Ok(DbValue::DateTime(datetime2_text(*dt)?)),
        ColumnData::DateTimeOffset(Some(dto)) => Ok(DbValue::DateTime(datetimeoffset_text(*dto)?)),
    }
}

/// A value the tool cannot represent. Carries no part of the value itself.
fn out_of_range() -> ToolError {
    ToolError::Db("value is out of the representable date/time range".into())
}

/// The `datetime`/`smalldatetime` epoch: 1900-01-01.
fn epoch_1900() -> NaiveDate {
    NaiveDate::from_ymd_opt(1900, 1, 1).expect("1900-01-01 is a valid date")
}

/// The `date`/`datetime2`/`datetimeoffset` epoch: 0001-01-01.
fn epoch_1() -> NaiveDate {
    NaiveDate::from_ymd_opt(1, 1, 1).expect("0001-01-01 is a valid date")
}

/// Calendar date `days` after `epoch`, as `(year, month, day)`.
fn civil_date(days: i64, epoch: NaiveDate) -> Result<(i32, u32, u32), ToolError> {
    let date = epoch
        .checked_add_signed(Duration::days(days))
        .ok_or_else(out_of_range)?;
    Ok((date.year(), date.month(), date.day()))
}

/// `(hour, minute, second)` and the fraction text of a time of day given as
/// `10^-scale`-second increments since midnight: exactly `scale` digits,
/// no dot when the scale is 0.
fn time_of_day(increments: u64, scale: u8) -> Result<(u32, u32, u32, String), ToolError> {
    if scale > 9 {
        return Err(ToolError::Db("time scale is out of range".into()));
    }
    let unit = 10u64.pow(u32::from(scale));
    let secs = increments / unit;
    if secs >= 86_400 {
        return Err(out_of_range());
    }
    let frac = increments % unit;
    let text = if scale == 0 {
        String::new()
    } else {
        format!(".{frac:0width$}", width = scale as usize)
    };
    Ok((
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
        text,
    ))
}

/// `datetime`: days since 1900 plus 1/300-second ticks, as
/// `YYYY-MM-DDTHH:MM:SS.mmm` with `ms = (ticks * 1000 + 150) / 300`.
fn datetime_text(dt: DateTime) -> Result<String, ToolError> {
    let (y, mo, d) = civil_date(i64::from(dt.days()), epoch_1900())?;
    let ms_of_day = (u64::from(dt.seconds_fragments()) * 1000 + 150) / 300;
    if ms_of_day >= 86_400_000 {
        return Err(out_of_range());
    }
    let secs = ms_of_day / 1000;
    let ms = ms_of_day % 1000;
    Ok(format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    ))
}

/// `smalldatetime`: days since 1900 plus minutes since midnight, as
/// `YYYY-MM-DDTHH:MM:00`.
fn smalldatetime_text(dt: SmallDateTime) -> Result<String, ToolError> {
    let (y, mo, d) = civil_date(i64::from(dt.days()), epoch_1900())?;
    let minutes = u64::from(dt.seconds_fragments());
    if minutes >= 1440 {
        return Err(out_of_range());
    }
    Ok(format!(
        "{y:04}-{mo:02}-{d:02}T{:02}:{:02}:00",
        minutes / 60,
        minutes % 60
    ))
}

/// `date`: days since 0001-01-01, as `YYYY-MM-DD`.
fn date_text(d: Date) -> Result<String, ToolError> {
    let (y, mo, day) = civil_date(i64::from(d.days()), epoch_1())?;
    Ok(format!("{y:04}-{mo:02}-{day:02}"))
}

/// `time(s)`: increments since midnight, as `HH:MM:SS[.fff]` with exactly
/// `s` fraction digits, no dot when `s = 0`.
fn time_text(t: Time) -> Result<String, ToolError> {
    let (h, m, s, frac) = time_of_day(t.increments(), t.scale())?;
    Ok(format!("{h:02}:{m:02}:{s:02}{frac}"))
}

/// The date, clock time and fraction text of a `datetime2`.
fn datetime2_parts(dt: DateTime2) -> Result<(NaiveDate, u32, u32, u32, String), ToolError> {
    let date = epoch_1()
        .checked_add_signed(Duration::days(i64::from(dt.date().days())))
        .ok_or_else(out_of_range)?;
    let (h, m, s, frac) = time_of_day(dt.time().increments(), dt.time().scale())?;
    Ok((date, h, m, s, frac))
}

/// `datetime2(s)`: as `YYYY-MM-DDTHH:MM:SS[.fff]` with exactly `s` digits.
fn datetime2_text(dt: DateTime2) -> Result<String, ToolError> {
    let (date, h, m, s, frac) = datetime2_parts(dt)?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{h:02}:{m:02}:{s:02}{frac}",
        date.year(),
        date.month(),
        date.day()
    ))
}

/// `datetimeoffset(s)`: the stored UTC time plus the offset (the local
/// time), as `YYYY-MM-DDTHH:MM:SS[.fff]±HH:MM`.
fn datetimeoffset_text(dto: DateTimeOffset) -> Result<String, ToolError> {
    let dt2 = dto.datetime2();
    let (date, h, m, s, frac) = datetime2_parts(dt2)?;
    let scale = u32::from(dt2.time().scale());
    // Fraction of the second in nanoseconds, so the whole clock shifts by
    // the offset with calendar arithmetic (crossing midnight or an epoch).
    let unit = 10u64.pow(scale);
    let nanos = (dt2.time().increments() % unit) * 10u64.pow(9 - scale);
    let stored = NaiveDateTime::new(
        date,
        NaiveTime::from_hms_nano_opt(h, m, s, nanos as u32).ok_or_else(out_of_range)?,
    );
    let local = stored
        .checked_add_signed(Duration::minutes(i64::from(dto.offset())))
        .ok_or_else(out_of_range)?;
    let (sign, off) = if dto.offset() < 0 {
        ('-', -i32::from(dto.offset()))
    } else {
        ('+', i32::from(dto.offset()))
    };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{frac}{sign}{:02}:{:02}",
        local.year(),
        local.month(),
        local.day(),
        local.hour(),
        local.minute(),
        local.second(),
        off / 60,
        off % 60
    ))
}

/// Money (the driver's `f64` approximation of a 4-digit fixed-point value)
/// as decimal text with exactly 4 fraction digits.
fn money_text(v: f64) -> Result<String, ToolError> {
    if !v.is_finite() {
        return Err(ToolError::Db("money value is not a finite number".into()));
    }
    Ok(format!("{v:.4}"))
}

impl DbSession for SqlServerSession {
    async fn begin(&mut self) -> Result<(), ToolError> {
        if self.in_transaction {
            return Err(ToolError::Db("transaction already active".into()));
        }
        // A plain batch: through sp_executesql, BEGIN TRANSACTION raises
        // error 266 and leaves the transaction dangling on the session.
        self.execute_batch("SET XACT_ABORT ON; BEGIN TRANSACTION")
            .await?;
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

    async fn execute_batch(&mut self, sql: &str) -> Result<(), ToolError> {
        self.reject_if_compatibility_too_low()?;
        // A plain Batch request, not sp_executesql: session state (temp
        // tables, SET options, the transaction) must outlive the call. Every
        // result set is drained so trailing error tokens surface as Err.
        let stream = self.client.simple_query(sql).await.map_err(db_err)?;
        let _ = stream.into_results().await.map_err(db_err)?;
        Ok(())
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
            out.push(row_to_dbrow(&row)?);
        }
        Ok(out)
    }

    async fn commit(&mut self) -> Result<(), ToolError> {
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        self.execute_batch("COMMIT TRANSACTION").await?;
        self.in_transaction = false;
        Ok(())
    }

    async fn rollback(&mut self) -> Result<(), ToolError> {
        if !self.in_transaction {
            return Err(ToolError::Db("no active transaction".into()));
        }
        // Guarded by @@TRANCOUNT so a batch-level rollback cannot error; the
        // session no longer holds a transaction whatever the outcome.
        let result = self
            .execute_batch("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
            .await;
        self.in_transaction = false;
        result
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

#[cfg(test)]
mod tests {
    use super::*;
    use tiberius::xml::XmlData;

    #[test]
    fn null_values_are_literals_not_parameters() {
        let mut n = 1;
        assert_eq!(
            values_tuple(
                &[DbValue::I64(1), DbValue::Null, DbValue::Text("a".into())],
                &mut n
            ),
            "(@P1, NULL, @P2)"
        );
        assert_eq!(n, 3);
    }

    #[test]
    fn decodes_datetime_edges() {
        use tiberius::time::DateTime;
        let at = |days, ticks| {
            decode_cell(
                ColumnType::Datetime,
                &ColumnData::DateTime(Some(DateTime::new(days, ticks))),
            )
            .unwrap()
        };
        assert_eq!(
            at(0, 0),
            DbValue::DateTime("1900-01-01T00:00:00.000".into())
        );
        assert_eq!(
            at(0, 25_919_999),
            DbValue::DateTime("1900-01-01T23:59:59.997".into())
        );
        assert_eq!(
            at(-1, 2),
            DbValue::DateTime("1899-12-31T00:00:00.007".into())
        );
    }

    #[test]
    fn decodes_offset_across_midnight() {
        // stored UTC 2024-03-01 16:30:00, offset +08:00
        assert_eq!(
            decoded_offset("2024-03-01", 59_400, 480),
            "2024-03-02T00:30:00+08:00"
        );
        // stored UTC 2024-03-01 02:00:00, offset -05:00 (2024 is a leap year)
        assert_eq!(
            decoded_offset("2024-03-01", 7_200, -300),
            "2024-02-29T21:00:00-05:00"
        );
    }

    /// Build a scale-0 `datetimeoffset` from a stored-UTC date, seconds of
    /// day and offset minutes, then decode it to its text form.
    fn decoded_offset(date: &str, utc_seconds: u64, offset_minutes: i16) -> String {
        use tiberius::time::{Date, DateTime2, DateTimeOffset, Time};
        let mut parts = date.split('-');
        let y: i32 = parts.next().unwrap().parse().unwrap();
        let m: u32 = parts.next().unwrap().parse().unwrap();
        let d: u32 = parts.next().unwrap().parse().unwrap();
        let days = NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .signed_duration_since(NaiveDate::from_ymd_opt(1, 1, 1).unwrap())
            .num_days();
        let dto = DateTimeOffset::new(
            DateTime2::new(Date::new(days as u32), Time::new(utc_seconds, 0)),
            offset_minutes,
        );
        match decode_cell(
            ColumnType::DatetimeOffsetn,
            &ColumnData::DateTimeOffset(Some(dto)),
        )
        .unwrap()
        {
            DbValue::DateTime(s) => s,
            other => panic!("expected a datetime, got {other:?}"),
        }
    }

    #[test]
    fn null_of_every_variant_is_null_and_values_are_not() {
        use tiberius::time::{Date, DateTime2, SmallDateTime, Time};

        // A NULL of any variant is NULL...
        assert_eq!(
            decode_cell(ColumnType::Int1, &ColumnData::U8(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Int2, &ColumnData::I16(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Int4, &ColumnData::I32(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Int8, &ColumnData::I64(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Float4, &ColumnData::F32(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Float8, &ColumnData::F64(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Bit, &ColumnData::Bit(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::NVarchar, &ColumnData::String(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Guid, &ColumnData::Guid(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::BigVarBin, &ColumnData::Binary(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Decimaln, &ColumnData::Numeric(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Xml, &ColumnData::Xml(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Datetime, &ColumnData::DateTime(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Datetime4, &ColumnData::SmallDateTime(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Timen, &ColumnData::Time(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Daten, &ColumnData::Date(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(ColumnType::Datetime2, &ColumnData::DateTime2(None)).unwrap(),
            DbValue::Null
        );
        assert_eq!(
            decode_cell(
                ColumnType::DatetimeOffsetn,
                &ColumnData::DateTimeOffset(None)
            )
            .unwrap(),
            DbValue::Null
        );

        // ... and no readable value ever is.
        let id = tiberius::Uuid::from_u128(0x0123456789abcdef0123456789abcdef);
        assert_eq!(
            decode_cell(ColumnType::Guid, &ColumnData::Guid(Some(id))).unwrap(),
            DbValue::Text("01234567-89AB-CDEF-0123-456789ABCDEF".into())
        );
        assert_eq!(
            decode_cell(ColumnType::Money, &ColumnData::F64(Some(1234.5))).unwrap(),
            DbValue::Decimal("1234.5000".into())
        );
        assert_eq!(
            decode_cell(ColumnType::Money4, &ColumnData::F64(Some(-0.0001))).unwrap(),
            DbValue::Decimal("-0.0001".into())
        );
        assert_eq!(
            decode_cell(ColumnType::Float8, &ColumnData::F64(Some(1.5))).unwrap(),
            DbValue::F64(1.5)
        );
        assert_eq!(
            decode_cell(ColumnType::Int4, &ColumnData::I32(Some(7))).unwrap(),
            DbValue::I64(7)
        );
        assert_eq!(
            decode_cell(ColumnType::Bit, &ColumnData::Bit(Some(true))).unwrap(),
            DbValue::Bool(true)
        );
        assert_eq!(
            decode_cell(
                ColumnType::NVarchar,
                &ColumnData::String(Some(Cow::Borrowed("x")))
            )
            .unwrap(),
            DbValue::Text("x".into())
        );
        assert_eq!(
            decode_cell(ColumnType::Daten, &ColumnData::Date(Some(Date::new(0)))).unwrap(),
            DbValue::DateTime("0001-01-01".into())
        );
        assert_eq!(
            decode_cell(
                ColumnType::Datetime2,
                &ColumnData::DateTime2(Some(DateTime2::new(Date::new(0), Time::new(1_234_567, 7))))
            )
            .unwrap(),
            DbValue::DateTime("0001-01-01T00:00:00.1234567".into())
        );
        assert_eq!(
            decode_cell(
                ColumnType::Timen,
                &ColumnData::Time(Some(Time::new(1_234, 3)))
            )
            .unwrap(),
            DbValue::DateTime("00:00:01.234".into())
        );
        assert_eq!(
            decode_cell(
                ColumnType::Datetime4,
                &ColumnData::SmallDateTime(Some(SmallDateTime::new(0, 901)))
            )
            .unwrap(),
            DbValue::DateTime("1900-01-01T15:01:00".into())
        );
        assert_eq!(
            decode_cell(
                ColumnType::Xml,
                &ColumnData::Xml(Some(Cow::Owned(XmlData::new("<a/>"))))
            )
            .unwrap(),
            DbValue::Text("<a/>".into())
        );
    }
}

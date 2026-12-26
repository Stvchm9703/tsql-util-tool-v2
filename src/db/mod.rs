//! Live SQL Server 2017 access, hidden behind a narrow async [`DbSession`].
//!
//! # Driver choice (proof record)
//!
//! Driver: [`tiberius`] 0.13, a pure-Rust TDS implementation, built with the
//! `tds73` feature so the client speaks TDS 7.3, which SQL Server 2017
//! (compatibility level 140) accepts. Chosen over the alternatives:
//!
//! * `sqlx` has no SQL Server backend; it must not be assumed to have one.
//! * ODBC (`odbc-api` and friends) is blocking, needs an installed ODBC driver
//!   manager plus the SQL Server driver, and would force every call through
//!   `tokio::task::spawn_blocking`. Not chosen, so no blocking bridge exists.
//!
//! Runtime integration: tokio 1 + `tokio-util` 0.7 (`compat_write`) adapts the
//! tokio TCP stream to the futures-based I/O the driver expects.
//!
//! TLS settings: the driver is built WITHOUT a TLS feature
//! (`default-features = false, features = ["tds73"]`) and the session pins
//! `EncryptionLevel::NotSupported`. This connects to SQL Server 2017 servers
//! with "Force Encryption" off (the default for disposable test servers).
//! Limitation found: if the server forces encryption, rebuild with a TLS
//! feature (`native-tls` or `rustls`) and switch the level to `On`/`Required`.
//!
//! Other limitations found, recorded for later tasks:
//!
//! * `tiberius` exposes no dynamic value type, so rows are converted by
//!   probing typed `FromSql` impls in a fixed order; columns no probe can read
//!   (e.g. date/time without the `chrono` feature) surface as
//!   [`DbValue::Null`].
//! * `DbValue::Decimal` and `DbValue::DateTime` are bound as NVARCHAR
//!   parameters; SQL Server converts them server-side.
//! * SQL Server named instances (`host\instance`) are unsupported; use host
//!   plus port (1433 by default).
//! * NULL is bound as a typed NVARCHAR NULL parameter.

pub mod catalog;
pub mod provider;
pub mod session;

pub(crate) use provider::provider_for_role;
pub use provider::{
    ConnectionRole, DatabaseProvider, SnapshotCapability, SnapshotCleanup, SqlServerProvider,
};
pub use session::{
    DbRow, DbSession, DbValue, SqlServerConfig, SqlServerSession, connect_sqlserver,
};

pub(crate) use session::values_tuple;

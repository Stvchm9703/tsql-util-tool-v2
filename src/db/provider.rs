//! The database provider boundary: which engine backs the live use cases.
//!
//! [`DbSession`] (in `session.rs`) stays the query/transaction contract;
//! a [`DatabaseProvider`] is everything AROUND a session — connection by
//! role, a redacted label for messages, catalog capture and the optional
//! consistent-snapshot capability. Today only SQL Server implements it
//! ([`SqlServerProvider`]); this is the seam a later PostgreSQL provider
//! plugs into, so the trait is used through generics, never `dyn` — the
//! one `dyn` object in this module is the capability.
//!
//! Secret hygiene: [`DatabaseProvider::label`] is `server/database` only
//! and never the user, password or connection string, so it is safe to
//! show in messages; every constructor error names the offending
//! environment variable, never its value.

use std::env;
use std::fmt;
use std::fs;
use std::future::Future;
use std::pin::Pin;

use super::{DbSession, SqlServerConfig, SqlServerSession, connect_sqlserver};
use crate::backup::{SnapshotGuard, create_snapshot};
use crate::description::{DescriptionSet, Engine};
use crate::error::ToolError;
use crate::migration::config::MigrationConfig;
use crate::object_selector::ObjectSelector;

/// A boxed, engine-agnostic future returned by the (object-safe)
/// [`SnapshotCapability`].
type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Which side of a comparison or migration a connection is for. Later
/// T7 commands resolve one provider per role (`migrate snapshot
/// --from source|target`); the legacy single-database commands use
/// [`ConnectionRole::Default`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionRole {
    /// The one database of a single-database command (the legacy
    /// `DATABASE_CONNECTION` resolution).
    Default,
    /// The schema source whose objects are captured or diffed.
    Source,
    /// The migration target the authored changes are applied to.
    Target,
}

/// A database engine behind the live use cases: connection, catalog
/// capture and the optional consistent-snapshot capability.
///
/// Native `async fn` in traits is intentional (toolchain 1.100), matching
/// [`DbSession`]; the trait is used through generics, never `dyn`. The
/// one object-safe piece is [`SnapshotCapability`], returned as
/// `Option<&dyn>` so engines without a snapshot capability simply report
/// [`None`].
#[allow(async_fn_in_trait)]
pub trait DatabaseProvider: Send + Sync {
    /// The session type this provider connects to.
    type Session: DbSession;

    /// The engine (and required compatibility level) behind the provider.
    fn engine(&self) -> Engine;

    /// A redacted label for messages: `server/database` only — never the
    /// user, the password or any part of the connection string.
    fn label(&self) -> &str;

    /// Open one session with the provider's resolved settings.
    async fn connect(&self) -> Result<Self::Session, ToolError>;

    /// Capture the catalog description of the session's database through
    /// `selector`: the full schema when unscoped, otherwise only the
    /// selected objects — an unsupported object outside the scope cannot
    /// fail the capture.
    async fn capture_descriptions(
        &self,
        session: &mut Self::Session,
        selector: &ObjectSelector,
    ) -> Result<DescriptionSet, ToolError>;

    /// The engine's consistent-snapshot capability, or [`None`] when the
    /// engine has none.
    fn snapshot_capability(&self) -> Option<&dyn SnapshotCapability>;
}

/// The consistent-snapshot capability of an engine: create a snapshot
/// whose reads all see one point in time, and drop it again on every
/// path. Object-safe (boxed futures) because it is exposed as a `dyn`
/// object from [`DatabaseProvider::snapshot_capability`].
///
/// The SQL Server implementation wraps `backup/db_snapshot.rs` unchanged:
/// `create_snapshot` runs the same `CREATE DATABASE ... AS SNAPSHOT OF`
/// statement (on a connection of its own into the source database), and
/// [`SnapshotCapability::guard`] wraps [`SnapshotGuard`], so the drop
/// runs on success AND on every failure path, a failed drop only warns
/// on stderr, and a dropped-without-finish guard leaves the operator the
/// exact statement to run by hand.
pub trait SnapshotCapability: Send + Sync {
    /// Create a consistent snapshot of `database` and return its name.
    /// The implementation opens its own connection into `database` (the
    /// snapshot's source is described there); a failure must abort the
    /// run before any output is written.
    fn create_snapshot<'a>(&'a self, database: &'a str)
    -> BoxFuture<'a, Result<String, ToolError>>;

    /// A guard that drops the snapshot `name` again — on success and on
    /// every failure path. [`SnapshotCleanup::finish`] never fails the
    /// run: a failed drop is reported to the operator on stderr and the
    /// snapshot is left for manual removal.
    fn guard(&self, name: String) -> Box<dyn SnapshotCleanup>;
}

/// A created engine snapshot that must be dropped again, whatever
/// happened to the run it was created for. The object-safe twin of the
/// SQL Server [`SnapshotGuard`]: `finish` consumes the guard and drops
/// the snapshot, and a guard dropped without `finish` warns, so a leaked
/// snapshot is visible to the operator.
pub trait SnapshotCleanup: Send {
    /// Drop the guarded snapshot. Never fails the run: a failed drop is
    /// reported on stderr, never returned as an error.
    fn finish(self: Box<Self>) -> BoxFuture<'static, ()>;
}

// ---------------------------------------------------------------------------
// SQL Server implementation
// ---------------------------------------------------------------------------

/// The live SQL Server 2017 provider: connection settings, a redacted
/// label and the database-snapshot capability, all built from
/// [`SqlServerConfig`].
pub struct SqlServerProvider {
    /// Resolved connection settings (password kept private by
    /// [`SqlServerConfig`]; `Debug` stays redacted).
    cfg: SqlServerConfig,
    /// `host,port/database` — see [`DatabaseProvider::label`].
    label: String,
    /// The snapshot capability (SQL Server always has one).
    snapshot: SqlServerSnapshot,
}

/// [`SqlServerProvider`] holds the connection settings, so its `Debug`
/// is redacted like [`SqlServerConfig`]'s: the settings print through
/// their own redacted impl, the label is public by design, and the
/// snapshot capability is not printed at all.
impl fmt::Debug for SqlServerProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlServerProvider")
            .field("cfg", &self.cfg)
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl SqlServerProvider {
    /// Build the provider from already-resolved connection settings.
    /// The label is `host,port/database` with the default port spelled
    /// out, so two providers of the same server and database always
    /// compare equal as strings.
    pub fn from_config(cfg: SqlServerConfig) -> Self {
        let label = format!("{},{}/{}", cfg.host, cfg.port, cfg.database);
        SqlServerProvider {
            snapshot: SqlServerSnapshot { cfg: cfg.clone() },
            cfg,
            label,
        }
    }

    /// Resolve the connection from the environment exactly as the live
    /// use cases always have: `DATABASE_CONNECTION`, optionally from a
    /// best-effort `.env` load (with the lenient python-dotenv-like
    /// re-read when `dotenvy` rejects the file); `db_name`, when given,
    /// overrides the connection string's database. Error text never
    /// includes any part of the connection string.
    pub fn from_default_env(db_name: Option<&str>) -> Result<Self, ToolError> {
        Ok(Self::from_config(resolve_default_env(db_name)?))
    }

    /// Read the connection string from the named environment variable
    /// ONLY (no `.env` lookup, no `DATABASE_CONNECTION` fallback — the
    /// `[database.target]` resolution of later T7 commands). A missing
    /// or unparsable value is a [`ToolError::Validation`] naming the
    /// variable, never its value.
    pub fn from_env_var(var: &str) -> Result<Self, ToolError> {
        let connection = match env::var(var) {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => {
                return Err(ToolError::Validation(format!("{var} is not set")));
            }
            Err(env::VarError::NotUnicode(_)) => {
                return Err(ToolError::Validation(format!("{var} is not valid UTF-8")));
            }
        };
        let cfg = SqlServerConfig::from_connection_string(&connection).map_err(|e| {
            // `e` never echoes any part of the connection string, so the
            // variable's value cannot leak through it.
            ToolError::Validation(format!(
                "{var} is not a valid SQL Server connection string: {e}"
            ))
        })?;
        Ok(Self::from_config(cfg))
    }

    /// The resolved connection settings (for retargeting a copy at
    /// another database, as the snapshot backup path does).
    pub fn config(&self) -> &SqlServerConfig {
        &self.cfg
    }
}

/// Resolve the provider of a configured connection role (the
/// `migrate snapshot --from` resolution). `[database.source|target]`
/// name one environment variable each; a missing section is a
/// validation error naming the section, and a missing, empty or
/// unparsable variable value is a validation error naming the
/// variable — never its value, and never a fallback to
/// `DATABASE_CONNECTION`. [`ConnectionRole::Default`] keeps the legacy
/// single-database resolution.
pub(crate) fn provider_for_role(
    cfg: &MigrationConfig,
    role: ConnectionRole,
) -> Result<SqlServerProvider, ToolError> {
    match role {
        ConnectionRole::Default => SqlServerProvider::from_default_env(None),
        ConnectionRole::Source => {
            profile_provider(cfg.databases.source.as_deref(), "database.source")
        }
        ConnectionRole::Target => {
            profile_provider(cfg.databases.target.as_deref(), "database.target")
        }
    }
}

/// One `[database.<section>]` profile: a configured variable name
/// resolves through [`SqlServerProvider::from_env_var`]; a missing
/// section names itself so the operator knows what to add.
fn profile_provider(var: Option<&str>, section: &str) -> Result<SqlServerProvider, ToolError> {
    var.map_or_else(
        || {
            Err(ToolError::Validation(format!(
                "[{section}] is not configured in migrate.toml; add connection_env to use \
                 the {section} profile"
            )))
        },
        SqlServerProvider::from_env_var,
    )
}

impl DatabaseProvider for SqlServerProvider {
    type Session = SqlServerSession;

    fn engine(&self) -> Engine {
        Engine::SqlServer {
            compatibility_level: self.cfg.required_compatibility_level,
        }
    }

    fn label(&self) -> &str {
        &self.label
    }

    async fn connect(&self) -> Result<SqlServerSession, ToolError> {
        connect_sqlserver(&self.cfg).await
    }

    async fn capture_descriptions(
        &self,
        session: &mut SqlServerSession,
        selector: &ObjectSelector,
    ) -> Result<DescriptionSet, ToolError> {
        // The full catalog for an unscoped run; a scoped one extracts
        // and converts only the selected objects.
        if selector.is_all() {
            crate::backup::extract_descriptions(session).await
        } else {
            Ok(crate::backup::extract_descriptions_selected(session, selector)
                .await?
                .0)
        }
    }

    fn snapshot_capability(&self) -> Option<&dyn SnapshotCapability> {
        Some(&self.snapshot)
    }
}

/// SQL Server's consistent-snapshot capability: `CREATE DATABASE ... AS
/// SNAPSHOT OF` through [`create_snapshot`], dropped again through
/// [`SnapshotGuard`] — both from `backup/db_snapshot.rs`, unchanged.
struct SqlServerSnapshot {
    /// Connection settings into the SOURCE database (the snapshot's
    /// creator and the drop session both connect there).
    cfg: SqlServerConfig,
}

impl SnapshotCapability for SqlServerSnapshot {
    fn create_snapshot<'a>(
        &'a self,
        database: &'a str,
    ) -> BoxFuture<'a, Result<String, ToolError>> {
        Box::pin(async move {
            // A session into the source database: `sys.database_files`
            // describes the session's own database. A failure here (e.g.
            // a missing CREATE DATABASE permission) aborts the run
            // before any output is written.
            let mut session = connect_sqlserver(&self.cfg).await?;
            create_snapshot(&mut session, database).await
        })
    }

    fn guard(&self, name: String) -> Box<dyn SnapshotCleanup> {
        Box::new(SqlServerSnapshotCleanup {
            guard: SnapshotGuard::new(self.cfg.clone(), name),
        })
    }
}

/// [`SnapshotCleanup`] of a SQL Server database snapshot: the existing
/// [`SnapshotGuard`], boxed. `finish` drops the snapshot through a fresh
/// session and only warns when the drop fails; dropping the box without
/// finishing prints the exact `DROP DATABASE` statement to run by hand.
struct SqlServerSnapshotCleanup {
    guard: SnapshotGuard,
}

impl SnapshotCleanup for SqlServerSnapshotCleanup {
    fn finish(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let cleanup = *self;
            cleanup.guard.finish().await;
        })
    }
}

// ---------------------------------------------------------------------------
// Environment resolution (moved from `usecases/live.rs`, unchanged)
// ---------------------------------------------------------------------------

/// Resolve the SQL Server connection config from `DATABASE_CONNECTION`.
///
/// `.env` is loaded best-effort first (a missing or unreadable `.env` is
/// not an error), so credentials can live in a project `.env` file. A
/// real exported `DATABASE_CONNECTION` (or one set by `.env` lines
/// `dotenvy` loaded before a bad line) always wins. If `dotenvy` rejected
/// the file and the variable is still unset, the nearest `.env` (current
/// directory, then its ancestors — the same lookup `dotenvy` uses) is
/// re-read and only `DATABASE_CONNECTION` is extracted with lenient
/// python-dotenv-like rules ([`dotenv_value_lenient`]). If that also
/// finds nothing, a static validation error explains that `.env` could
/// not be parsed; the `dotenvy` error itself is never printed because
/// its `Display` echoes the raw `.env` line, password included.
///
/// The connection string itself is parsed by
/// [`SqlServerConfig::from_connection_string`], which never echoes any
/// part of it in its errors.
///
/// `db_name`, when given, overrides the connection string's database; a
/// session built from the returned [`SqlServerConfig`] connects straight
/// into that database, whose name is the config's `database` field.
fn resolve_default_env(db_name: Option<&str>) -> Result<SqlServerConfig, ToolError> {
    // Best effort: a missing or unreadable .env simply falls back to the
    // environment; only a *parse* failure is remembered. The error value is
    // deliberately dropped: its Display echoes the raw .env line.
    let env_parse_failed = matches!(dotenvy::dotenv(), Err(dotenvy::Error::LineParse(..)));
    let connection = match env::var("DATABASE_CONNECTION") {
        Ok(value) => value,
        Err(_) if env_parse_failed => {
            let lenient = env::current_dir()
                .ok()
                .and_then(|cwd| {
                    cwd.ancestors()
                        .map(|dir| dir.join(".env"))
                        .find(|path| path.is_file())
                })
                .and_then(|path| fs::read_to_string(path).ok())
                .and_then(|contents| dotenv_value_lenient(&contents, "DATABASE_CONNECTION"));
            match lenient {
                Some(value) => value,
                None => {
                    return Err(ToolError::Validation(
                        "DATABASE_CONNECTION is not set and .env could not be parsed (a value \
                         contains an unquoted space or other unsupported syntax); wrap the value \
                         in double quotes, e.g. \
                         DATABASE_CONNECTION=\"Server=host,1433;User Id=...;Password=...\""
                            .into(),
                    ));
                }
            }
        }
        Err(_) => {
            return Err(ToolError::Validation(
                "DATABASE_CONNECTION is not set (export it or add it to .env)".into(),
            ));
        }
    };
    let mut cfg = SqlServerConfig::from_connection_string(&connection)?;
    if let Some(name) = db_name.filter(|n| !n.is_empty()) {
        cfg.database = name.to_string();
    }
    Ok(cfg)
}

/// Extract `key` from `.env` `contents` with lenient, python-dotenv-like
/// rules (pure; no I/O, no environment mutation).
///
/// Every line is trimmed; empty lines and `#` comments are skipped and an
/// optional leading `export ` is stripped. The line is split at the first
/// `=` and the trimmed left side must equal `key`. The trimmed value is
/// returned verbatim between matching `"` or `'` quotes; otherwise it is
/// cut at the first whitespace-preceded `#` (inline comment) and trimmed.
/// Unquoted values may contain spaces. The first matching line wins (the
/// same rule as `dotenvy`). No variable substitution is performed.
fn dotenv_value_lenient(contents: &str, key: &str) -> Option<String> {
    for raw in contents.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k.trim() != key {
            continue;
        }
        let v = v.trim();
        let b = v.as_bytes();
        if b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0] {
            return Some(v[1..v.len() - 1].to_string());
        }
        let cut = v
            .char_indices()
            .find(|&(i, c)| c == '#' && v[..i].ends_with(char::is_whitespace))
            .map_or(v.len(), |(i, _)| i);
        return Some(v[..cut].trim().to_string());
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::env;
    use std::pin::Pin;
    use std::sync::Mutex;

    use futures::{Stream, stream};

    use super::*;
    use crate::db::{DbRow, DbValue};

    /// Serialize the env-mutating tests: `std::env` is process-global and
    /// the test binary runs its tests in parallel threads. The lock is
    /// held for the whole test (set, call, assert, clean up).
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    // -----------------------------------------------------------------------
    // label redaction
    // -----------------------------------------------------------------------

    /// The plan's pinned example: `server=host,1433;database=FMS;
    /// user=sa;password=x` labels as `host,1433/FMS` — server and
    /// database only, never the user, the password or the string.
    #[test]
    fn label_omits_credentials() {
        let provider = SqlServerProvider::from_config(
            SqlServerConfig::from_connection_string(
                "server=host,1433;database=FMS;user=sa;password=x",
            )
            .unwrap(),
        );
        assert_eq!(provider.label(), "host,1433/FMS");
        for secret in ["sa", "password", "user", "x"] {
            assert!(!provider.label().contains(secret), "{}", provider.label());
        }

        // A connection string without a port spells the default out, so
        // labels of the same server stay comparable as strings.
        let provider = SqlServerProvider::from_config(
            SqlServerConfig::from_connection_string("server=solo;database=DB;user id=u;password=p")
                .unwrap(),
        );
        assert_eq!(provider.label(), "solo,1433/DB");

        // The provider reports the engine it backs.
        assert_eq!(
            provider.engine(),
            Engine::SqlServer {
                compatibility_level: 140
            }
        );
    }

    // -----------------------------------------------------------------------
    // from_env_var error contract
    // -----------------------------------------------------------------------

    /// A missing variable is a validation error naming the variable only.
    #[test]
    fn from_env_var_missing_names_variable_only() {
        let _guard = ENV_MUTEX.lock().unwrap();
        let var = "TSQL_UTIL_PROVIDER_TEST_MISSING";
        unsafe { env::remove_var(var) };
        let err = SqlServerProvider::from_env_var(var).unwrap_err();
        drop(_guard);
        assert!(matches!(err, ToolError::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains(var), "{msg}");
        // The variable is unset, so there is no value to leak; the
        // message is the variable name plus static guidance only.
        assert_eq!(msg, format!("validation error: {var} is not set"));
    }

    /// An unparsable value is a validation error naming the variable,
    /// never echoing the value (connection string, server or password).
    #[test]
    fn from_env_var_invalid_value_is_not_echoed() {
        let _guard = ENV_MUTEX.lock().unwrap();
        let var = "TSQL_UTIL_PROVIDER_TEST_INVALID";
        // Missing User Id, so parsing fails — with the server host and
        // password chosen to be recognizable if they ever leak.
        unsafe { env::set_var(var, "Server=leaky-host,1433;Password=hunter2") };
        let err = SqlServerProvider::from_env_var(var).unwrap_err();
        unsafe { env::remove_var(var) };
        drop(_guard);
        assert!(matches!(err, ToolError::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains(var), "{msg}");
        for secret in ["hunter2", "leaky-host", "Password"] {
            assert!(!msg.contains(secret), "{msg}");
        }
    }

    /// A valid connection string in a named variable resolves into a
    /// provider with the redacted label and the variable's database.
    #[test]
    fn from_env_var_resolves_a_valid_connection_string() {
        let _guard = ENV_MUTEX.lock().unwrap();
        let var = "TSQL_UTIL_PROVIDER_TEST_VALID";
        unsafe { env::set_var(var, "Server=h,1433;Database=FMS;User Id=sa;Password=p") };
        let provider = SqlServerProvider::from_env_var(var).unwrap();
        unsafe { env::remove_var(var) };
        drop(_guard);
        assert_eq!(provider.label(), "h,1433/FMS");
        assert_eq!(provider.config().database, "FMS");
    }

    // -----------------------------------------------------------------------
    // snapshot capability
    // -----------------------------------------------------------------------

    /// The SQL Server provider always exposes the snapshot capability.
    #[test]
    fn sqlserver_provider_exposes_snapshot_capability() {
        let provider =
            SqlServerProvider::from_config(SqlServerConfig::new("h", 1433, "db", "u", "p"));
        assert!(provider.snapshot_capability().is_some());
    }

    /// `finish` of a guarded snapshot never fails the run: here the drop
    /// session cannot even open (nothing listens on 127.0.0.1:1) and the
    /// call still returns normally after warning on stderr.
    #[tokio::test]
    async fn snapshot_guard_finish_never_fails_the_run() {
        let provider =
            SqlServerProvider::from_config(SqlServerConfig::new("127.0.0.1", 1, "db", "u", "p"));
        let capability = provider.snapshot_capability().unwrap();
        let guard = capability.guard("db_bkp_20260101000000".into());
        guard.finish().await;
    }

    // -----------------------------------------------------------------------
    // the trait is implementable without TDS
    // -----------------------------------------------------------------------

    /// A provider over a purely in-memory session: no tiberius, no
    /// network, no catalog SQL — proving the seam is engine-agnostic.
    struct FakeProvider {
        label: String,
    }

    /// Minimal session: records the queries it is asked, answers nothing.
    struct FakeSession {
        queries: Vec<String>,
    }

    impl DbSession for FakeSession {
        async fn begin(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        async fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64, ToolError> {
            Ok(0)
        }
        async fn query(&mut self, sql: &str, _params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
            self.queries.push(sql.to_string());
            Ok(Vec::new())
        }
        async fn commit(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        async fn rollback(&mut self) -> Result<(), ToolError> {
            Ok(())
        }
        fn stream_rows<'a>(
            &'a mut self,
            _sql: &'a str,
        ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
            Box::pin(stream::empty::<Result<DbRow, ToolError>>())
        }
    }

    impl DatabaseProvider for FakeProvider {
        type Session = FakeSession;

        fn engine(&self) -> Engine {
            Engine::SqlServer {
                compatibility_level: 140,
            }
        }

        fn label(&self) -> &str {
            &self.label
        }

        async fn connect(&self) -> Result<FakeSession, ToolError> {
            Ok(FakeSession {
                queries: Vec::new(),
            })
        }

        async fn capture_descriptions(
            &self,
            session: &mut FakeSession,
            _selector: &crate::object_selector::ObjectSelector,
        ) -> Result<DescriptionSet, ToolError> {
            session.queries.push("-- fake capture".into());
            let mut set = DescriptionSet::default();
            set.synonyms.push(SynonymDescription {
                schema: "dbo".into(),
                name: "captured".into(),
                target_schema: "dbo".into(),
                target_name: "real".into(),
                dependencies_references: Vec::new(),
            });
            Ok(set)
        }

        fn snapshot_capability(&self) -> Option<&dyn SnapshotCapability> {
            None
        }
    }

    /// Generic use of the trait (no `dyn DatabaseProvider`): connect and
    /// capture through the seam, on a provider with no TDS underneath.
    #[tokio::test]
    async fn fake_provider_captures_descriptions() {
        async fn capture_via<P: DatabaseProvider>(
            provider: &P,
        ) -> Result<DescriptionSet, ToolError> {
            let mut session = provider.connect().await?;
            provider
                .capture_descriptions(&mut session, &crate::object_selector::ObjectSelector::all())
                .await
        }

        let provider = FakeProvider {
            label: "fake/none".into(),
        };
        // An engine without a consistent-snapshot capability reports None.
        assert!(provider.snapshot_capability().is_none());
        let set = capture_via(&provider).await.unwrap();
        assert_eq!(set.synonyms.len(), 1);
        assert_eq!(set.synonyms[0].name, "captured");
        assert_eq!(set.synonyms[0].target_name, "real");
    }

    // -----------------------------------------------------------------------
    // lenient .env re-read (moved from usecases/live.rs, unchanged)
    // -----------------------------------------------------------------------

    use crate::description::SynonymDescription;

    const KEY: &str = "DATABASE_CONNECTION";

    fn lenient(contents: &str) -> Option<String> {
        dotenv_value_lenient(contents, KEY)
    }

    #[test]
    fn unquoted_full_connection_string_with_space() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=Server=h,1433;User Id=sa;Password=p").as_deref(),
            Some("Server=h,1433;User Id=sa;Password=p")
        );
    }

    #[test]
    fn unquoted_value_with_space() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=User Id=sa").as_deref(),
            Some("User Id=sa")
        );
    }

    #[test]
    fn double_quoted_value_is_unquoted() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=\"User Id=sa;Password=p\"").as_deref(),
            Some("User Id=sa;Password=p")
        );
    }

    #[test]
    fn export_prefix_and_single_quotes() {
        assert_eq!(
            lenient("export DATABASE_CONNECTION='a b'").as_deref(),
            Some("a b")
        );
    }

    #[test]
    fn comments_and_other_keys_skipped_first_wins() {
        let contents = "# comment\n\nOTHER=1\n  # DATABASE_CONNECTION=commented\nDATABASE_CONNECTION=first\nDATABASE_CONNECTION=second\n";
        assert_eq!(lenient(contents).as_deref(), Some("first"));
    }

    #[test]
    fn inline_comment_is_cut() {
        assert_eq!(
            lenient("DATABASE_CONNECTION=a b # note").as_deref(),
            Some("a b")
        );
        // A `#` not preceded by whitespace is part of the value.
        assert_eq!(
            lenient("DATABASE_CONNECTION=Password=p#1").as_deref(),
            Some("Password=p#1")
        );
    }

    #[test]
    fn missing_key_is_none() {
        assert_eq!(lenient("OTHER=x\n# DATABASE_CONNECTION=y\n"), None);
        assert_eq!(lenient(""), None);
    }
}

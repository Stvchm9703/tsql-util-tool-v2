//! T7-P6A contract tests: snapshot capture by database profile and the
//! configured-target session resolution. No test here may touch a real
//! database: every command-level connection attempt is aimed at
//! `127.0.0.1:1` (instant loopback refusal) or never connects at all,
//! and the capture body runs against a fake [`DbSession`] answering
//! canned catalog rows.
//!
//! Every test that reads or writes the process environment holds
//! `ENV_LOCK`, so parallel test threads in this binary never race on it.
//! The repo's own `.env` (with a live `DATABASE_CONNECTION`) is never
//! relied on: an exported variable always wins over it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::description::read_description;
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::object_selector::ObjectSelector;
use tsql_util_tool_v2::usecases::migrate::{
    HistoryArgs, NewArgs, NewOutcome, SnapshotArgs, SnapshotSlot, StatusArgs,
    capture_snapshot_with_session, run_history, run_new, run_snapshot, run_status,
};

/// Serializes every test that manipulates the process environment.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Acquire the env lock even when a previous test poisoned it: one
/// failing env test must not cascade `PoisonError` into the others.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A fresh project directory with an empty `migrations/`.
fn temp_project(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p6a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("migrations")).unwrap();
    dir
}

/// Write a `migrate.toml` with the standard engine block plus `extra`.
fn write_config(project: &Path, extra: &str) {
    let toml = format!(
        "default_author = \"tester\"\n\n[engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n\n{extra}"
    );
    fs::write(project.join("migrate.toml"), toml).unwrap();
}

/// A connection string that always fails fast (loopback, closed port)
/// and carries a sentinel password no output may ever echo.
const REFUSED: &str = "Server=127.0.0.1,1;Database=src;User Id=sa;Password=never-printed;";

// ---------------------------------------------------------------------------
// capture body (fake session)
// ---------------------------------------------------------------------------

/// Fake catalog session: the first marker contained in the SQL text
/// selects the canned rows (markers most-specific first, mirroring
/// `tests/live_extract.rs`).
struct CatalogFake {
    responses: Vec<(&'static str, Vec<DbRow>)>,
}

fn row(pairs: &[(&str, DbValue)]) -> DbRow {
    DbRow {
        columns: pairs.iter().map(|(c, _)| c.to_string()).collect(),
        values: pairs.iter().map(|(_, v)| v.clone()).collect(),
    }
}

fn text(s: &str) -> DbValue {
    DbValue::Text(s.to_string())
}
fn int(n: i64) -> DbValue {
    DbValue::I64(n)
}
fn bit(b: bool) -> DbValue {
    DbValue::Bool(b)
}
fn null() -> DbValue {
    DbValue::Null
}

/// Catalog rows for one small table `dbo.items` (id int identity, name
/// nvarchar nullable), everything else empty.
fn items_catalog() -> Vec<(&'static str, Vec<DbRow>)> {
    vec![
        // The view-columns query joins sys.columns too; match it first.
        ("o.type = 'V'", vec![]),
        ("sys.types", vec![]),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        ("sys.indexes", vec![]),
        (
            "sys.columns",
            vec![
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("items")),
                    ("column_name", text("id")),
                    ("type_name", text("int")),
                    ("max_length", int(4)),
                    ("precision", int(10)),
                    ("scale", int(0)),
                    ("is_nullable", bit(false)),
                    ("identity_seed", int(1)),
                    ("identity_increment", int(1)),
                    ("default_definition", null()),
                    ("computed_definition", null()),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("items")),
                    ("column_name", text("name")),
                    ("type_name", text("nvarchar")),
                    ("max_length", int(100)),
                    ("precision", int(0)),
                    ("scale", int(0)),
                    ("is_nullable", bit(true)),
                    ("identity_seed", null()),
                    ("identity_increment", null()),
                    ("default_definition", text("('n')")),
                    ("computed_definition", null()),
                ]),
            ],
        ),
        ("sys.sql_modules", vec![]),
        ("sys.parameters", vec![]),
        ("sys.synonyms", vec![]),
    ]
}

impl DbSession for CatalogFake {
    async fn begin(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64, ToolError> {
        Ok(0)
    }
    async fn query(&mut self, sql: &str, _params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        for (marker, rows) in &self.responses {
            if sql.contains(marker) {
                return Ok(rows.clone());
            }
        }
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
        sql: &'a str,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        let _ = sql;
        Box::pin(futures::stream::empty())
    }
}

/// A scoped capture writes the selected schema and the `[coverage]`
/// record — schema only: no manifest, no data directory.
#[tokio::test]
async fn snapshot_writes_selected_schema_and_coverage() {
    let project = temp_project("capture");
    write_config(&project, "[objects]\ninclude = [\"dbo.items\"]\n");
    let dest = project.join("snap/after");
    let selector = ObjectSelector::new(&["dbo.items".to_string()], &[]).unwrap();

    let mut fake = CatalogFake {
        responses: items_catalog(),
    };
    let written = capture_snapshot_with_session(&mut fake, &selector, &dest)
        .await
        .unwrap();
    assert_eq!(written, dest);

    let set = read_description(&dest).unwrap();
    assert_eq!(set.tables.len(), 1);
    assert_eq!(set.tables[0].name, "items");
    let coverage = set.meta.as_ref().and_then(|m| m.coverage.clone());
    assert_eq!(
        coverage.map(|c| c.include),
        Some(vec!["dbo.items".to_string()])
    );
    // Schema only: no manifest, no data files.
    assert!(!dest.join("manifest.toml").exists());
    assert!(!dest.join("data").exists());
}

/// An explicit `[objects]` selection that matches nothing publishes
/// nothing — not even the destination directory.
#[tokio::test]
async fn explicit_selection_matching_nothing_publishes_nothing() {
    let project = temp_project("capture-empty");
    write_config(&project, "[objects]\ninclude = [\"dbo.nothere\"]\n");
    let dest = project.join("snap/after");
    let selector = ObjectSelector::new(&["dbo.nothere".to_string()], &[]).unwrap();

    let mut fake = CatalogFake {
        responses: items_catalog(),
    };
    let err = capture_snapshot_with_session(&mut fake, &selector, &dest)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no object matches"), "{err}");
    assert!(!dest.exists());
}

// ---------------------------------------------------------------------------
// command-level profile and slot resolution
// ---------------------------------------------------------------------------

/// Both the database profile and the destination slot must be
/// configured; each missing piece is an error naming its section, and
/// nothing is written or connected.
#[tokio::test]
async fn snapshot_requires_configured_profile_and_slot() {
    let _guard = env_lock();
    unsafe { std::env::remove_var("T7_SNAP_SOURCE") };

    // [snapshots] configured but no [database.source]: the error names
    // the missing profile section.
    let project = temp_project("cfg-profile");
    write_config(
        &project,
        "[snapshots]\nsource = \"snap/before\"\ntarget = \"snap/after\"\n",
    );
    let err = run_snapshot(SnapshotArgs {
        project: project.clone(),
        from: SnapshotSlot::Source,
        into: SnapshotSlot::Target,
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("[database.source]"), "{err}");

    // Profile configured (variable present, so resolution succeeds
    // without connecting) but the destination slot is not.
    write_config(
        &project,
        "[database.source]\nconnection_env = \"T7_SNAP_SOURCE\"\n\n[snapshots]\nsource = \"snap/before\"\n",
    );
    unsafe { std::env::set_var("T7_SNAP_SOURCE", REFUSED) };
    let err = run_snapshot(SnapshotArgs {
        project: project.clone(),
        from: SnapshotSlot::Source,
        into: SnapshotSlot::Target,
    })
    .await
    .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("[snapshots]"), "{text}");
    assert!(text.contains("target"), "{text}");
    // The refusal happened before any connect or write.
    assert!(!project.join("snap").exists());

    unsafe { std::env::remove_var("T7_SNAP_SOURCE") };
}

/// A destination that already holds anything is refused, before any
/// connection is opened.
#[tokio::test]
async fn snapshot_refuses_non_empty_destination() {
    let _guard = env_lock();
    let project = temp_project("dest-nonempty");
    write_config(
        &project,
        "[database.source]\nconnection_env = \"T7_SNAP_SOURCE\"\n\n[snapshots]\ntarget = \"snap/after\"\n",
    );
    fs::create_dir_all(project.join("snap/after")).unwrap();
    fs::write(project.join("snap/after/keep.txt"), b"state").unwrap();

    unsafe { std::env::set_var("T7_SNAP_SOURCE", REFUSED) };
    let err = run_snapshot(SnapshotArgs {
        project: project.clone(),
        from: SnapshotSlot::Source,
        into: SnapshotSlot::Target,
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("is not empty"), "{err}");
    // The existing state is untouched.
    assert!(project.join("snap/after/keep.txt").exists());

    unsafe { std::env::remove_var("T7_SNAP_SOURCE") };
}

/// A configured `[database.target]` reads its named variable only: a
/// missing or unparsable value errors naming the variable, and the
/// legacy `DATABASE_CONNECTION` (set!) is never a fallback.
#[tokio::test]
async fn configured_target_profile_has_no_fallback() {
    let _guard = env_lock();
    let project = temp_project("target-profile");
    write_config(
        &project,
        "[database.target]\nconnection_env = \"T7_TARGET_URL\"\n",
    );

    // The legacy variable IS set; the configured profile must ignore it.
    unsafe {
        std::env::set_var("DATABASE_CONNECTION", REFUSED);
        std::env::remove_var("T7_TARGET_URL");
    }
    let err = run_history(HistoryArgs {
        project: project.clone(),
    })
    .await
    .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("T7_TARGET_URL"), "{text}");
    assert!(!text.contains("DATABASE_CONNECTION"), "{text}");
    assert!(!text.contains("never-printed"), "{text}");

    // An unparsable value names the variable too, never the value.
    unsafe { std::env::set_var("T7_TARGET_URL", "not a connection string") };
    let err = run_history(HistoryArgs {
        project: project.clone(),
    })
    .await
    .unwrap_err();
    assert!(err.to_string().contains("T7_TARGET_URL"), "{}", err);
    assert!(
        !err.to_string().contains("connection string: not"),
        "{}",
        err
    );

    unsafe {
        std::env::remove_var("T7_TARGET_URL");
        std::env::remove_var("DATABASE_CONNECTION");
    }
}

/// Without `[database.target]` the legacy `DATABASE_CONNECTION`
/// resolution is kept: an exported variable (always beating `.env`)
/// aimed at loopback port 1 proves the legacy branch was taken without
/// any real server being reached, and the error carries the redacted
/// address, never the credential.
#[tokio::test]
async fn unconfigured_target_uses_legacy_env() {
    let _guard = env_lock();
    let project = temp_project("legacy-env");
    write_config(&project, "");

    unsafe { std::env::set_var("DATABASE_CONNECTION", REFUSED) };
    let err = run_status(StatusArgs {
        project: project.clone(),
        exit_code: false,
        quiet: true,
    })
    .await
    .unwrap_err();
    let text = err.to_string();
    // The legacy branch connected (a configured profile would have
    // errored on T7_TARGET_URL instead), and the refusal names the
    // redacted address only.
    assert!(text.contains("127.0.0.1:1"), "{text}");
    assert!(!text.contains("never-printed"), "{text}");

    unsafe { std::env::remove_var("DATABASE_CONNECTION") };
}

/// Project commands report the redacted `host,port/database` label; no
/// credential can appear on stdout or stderr. Driven through the real
/// CLI binary against a configured target that refuses instantly.
#[test]
fn project_commands_report_redacted_label() {
    let _guard = env_lock();
    let project = temp_project("label");
    write_config(
        &project,
        "[database.target]\nconnection_env = \"T7_TARGET_URL\"\n",
    );
    unsafe {
        std::env::set_var(
            "T7_TARGET_URL",
            "Server=127.0.0.1,1;Database=tgt;User Id=sa;Password=hush-token-123;",
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_tsql-util-tool-v2"))
        .args(["migrate", "status", "-C"])
        .arg(&project)
        .output()
        .expect("failed to run the CLI binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("target database: 127.0.0.1,1/tgt"),
        "stdout missing the redacted label: {stdout}"
    );
    assert!(!stdout.contains("hush-token-123"), "{stdout}");
    assert!(stderr.contains("127.0.0.1:1"), "{stderr}");
    assert!(!stderr.contains("hush-token-123"), "{stderr}");
    assert!(!output.status.success());

    unsafe { std::env::remove_var("T7_TARGET_URL") };
}

/// `migrate new` never connects: with a syntactically valid but
/// unreachable `DATABASE_CONNECTION` exported, a blank scaffold still
/// succeeds — a connection attempt would have failed the command.
#[tokio::test]
async fn migrate_new_never_connects() {
    let _guard = env_lock();
    let project = temp_project("new-offline");
    write_config(&project, "");
    unsafe { std::env::set_var("DATABASE_CONNECTION", REFUSED) };

    let outcome = run_new(NewArgs {
        project: project.clone(),
        name: "add note".to_string(),
        from_source: None,
        from_target: None,
        author: Some("tester".to_string()),
        blank: true,
    })
    .unwrap();
    match &outcome {
        NewOutcome::Blank { sql } => assert!(sql.exists(), "{}", sql.display()),
        other => panic!("expected Blank, got {other:?}"),
    }

    unsafe { std::env::remove_var("DATABASE_CONNECTION") };
}

// ---------------------------------------------------------------------------
// Opt-in live gate: requires TSQL_TEST_DATABASE_URL and
// --features live-tests, pointing at a DISPOSABLE SQL Server database.
// ---------------------------------------------------------------------------

#[cfg(feature = "live-tests")]
mod live {
    use super::*;

    /// Capture the source profile into the target slot against a real
    /// (disposable) server: the description tree is written schema-only
    /// with no manifest and no data, and the capture reports no
    /// credential anywhere in its output.
    #[tokio::test]
    async fn capture_source_into_target_slot() {
        let url = std::env::var("TSQL_TEST_DATABASE_URL")
            .expect("live-tests require TSQL_TEST_DATABASE_URL (disposable SQL Server)");
        let project = temp_project("live-capture");
        write_config(
            &project,
            "[database.source]\nconnection_env = \"T7_LIVE_SOURCE\"\n\n[snapshots]\ntarget = \"snap/after\"\n",
        );
        unsafe { std::env::set_var("T7_LIVE_SOURCE", url) };

        let dest = run_snapshot(SnapshotArgs {
            project: project.clone(),
            from: SnapshotSlot::Source,
            into: SnapshotSlot::Target,
        })
        .await
        .unwrap();
        assert!(dest.join("meta.toml").exists());
        // Schema only: no manifest, no data files, for the full catalog.
        assert!(!dest.join("manifest.toml").exists());
        assert!(!dest.join("data").exists());
        let set = read_description(&dest).unwrap();
        assert!(set.engine().is_ok());
        // An unscoped capture keeps the legacy full-schema output: no
        // [coverage] section.
        assert!(set.meta.as_ref().and_then(|m| m.coverage.clone()).is_none());

        unsafe { std::env::remove_var("T7_LIVE_SOURCE") };
    }
}

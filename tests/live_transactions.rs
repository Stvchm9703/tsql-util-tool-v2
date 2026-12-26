//! Live transaction and session-SQL behavior against a DISPOSABLE SQL
//! Server 2017: plain-batch transaction control, session settings that
//! outlive the call (temp tables, IDENTITY_INSERT), the exclusive
//! application lock, and a full apply / rerun-refusal / rollback cycle.
//!
//! Opt-in: `--features live-tests` plus `TSQL_TEST_DATABASE_URL` pointing
//! at a DISPOSABLE database (never the server in `.env`; LocalDB does not
//! work with the driver). Run with `--test-threads=1`.

#![cfg(feature = "live-tests")]

use std::fs;
use std::path::PathBuf;

use tsql_util_tool_v2::data::manifest::{SnapshotFormat, SnapshotMode};
use tsql_util_tool_v2::data::plan::{DataPlan, PlannedOp, SnapshotRef, Stamp, TablePolicy};
use tsql_util_tool_v2::data::snapshot::{TypedRow, TypedValue};
use tsql_util_tool_v2::db::{
    DbRow, DbSession, DbValue, SqlServerConfig, SqlServerSession, connect_sqlserver,
};
use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::migration::plan::VersionTarget;
use tsql_util_tool_v2::migration::runner::acquire_applock;
use tsql_util_tool_v2::migration::{
    MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta, RollbackKind, apply_down,
    apply_up, ensure_tracking_schema, read_migration, write_bundle,
};
use tsql_util_tool_v2::usecases::migrate::{
    TrackerState, preview_to_version_with_session, run_to_version_with_session,
};

/// Connect one session from `TSQL_TEST_DATABASE_URL`.
async fn session() -> SqlServerSession {
    let url = std::env::var("TSQL_TEST_DATABASE_URL")
        .expect("live-tests require TSQL_TEST_DATABASE_URL (a disposable SQL Server 2017)");
    let cfg = SqlServerConfig::from_connection_string(&url).expect("valid connection string");
    connect_sqlserver(&cfg).await.expect("connect")
}

/// `SELECT @@TRANCOUNT AS t` through the normal query path.
async fn trancount(s: &mut SqlServerSession) -> i64 {
    let rows = s
        .query("SELECT @@TRANCOUNT AS t", &[])
        .await
        .expect("trancount query");
    match rows.first().and_then(|r| r.get("t")) {
        Some(DbValue::I64(n)) => *n,
        other => panic!("expected an integer @@TRANCOUNT, got {other:?}"),
    }
}

/// Text of one column of the row whose `Id` column holds `id`.
fn row_text(rows: &[DbRow], id: i64, column: &str) -> Option<String> {
    rows.iter()
        .find(|r| matches!(r.get("Id"), Some(DbValue::I64(n)) if *n == id))
        .and_then(|r| match r.get(column) {
            Some(DbValue::Text(s)) => Some(s.clone()),
            _ => None,
        })
}

/// BEGIN/ROLLBACK through the plain-batch path moves the session's
/// @@TRANCOUNT (error 266 through sp_executesql was the old failure).
#[tokio::test]
async fn transaction_round_trip() {
    let mut s = session().await;
    s.begin().await.expect("begin");
    assert_eq!(trancount(&mut s).await, 1);
    s.rollback().await.expect("rollback");
    assert_eq!(trancount(&mut s).await, 0);
}

/// A temp table and IDENTITY_INSERT created by a plain batch stay visible
/// to later sp_executesql calls on the same connection.
#[tokio::test]
async fn temp_table_and_identity_insert_survive_the_call() {
    let mut s = session().await;
    s.execute_batch("CREATE TABLE #t(id int IDENTITY(1,1), v int)")
        .await
        .expect("create temp table");
    s.execute_batch("SET IDENTITY_INSERT #t ON")
        .await
        .expect("identity insert on");

    let n = s
        .execute(
            "INSERT INTO #t(id, v) VALUES (@P1, @P2)",
            &[DbValue::I64(5), DbValue::I64(1)],
        )
        .await
        .expect("insert with an explicit identity value");
    assert_eq!(n, 1);

    let rows = s
        .query("SELECT id, v FROM #t", &[])
        .await
        .expect("read back");
    let value = rows
        .first()
        .and_then(|r| match (r.get("id"), r.get("v")) {
            (Some(DbValue::I64(id)), Some(DbValue::I64(v))) => Some((*id, *v)),
            _ => None,
        })
        .expect("one readable row");
    assert_eq!(value, (5, 1));
}

/// While one runner's transaction holds the exclusive application lock, a
/// second session's acquire is refused with the lock-held error.
#[tokio::test]
async fn second_runner_cannot_take_the_lock() {
    let mut a = session().await;
    let mut b = session().await;
    a.begin().await.expect("a begins");
    acquire_applock(&mut a).await.expect("a takes the lock");

    b.begin().await.expect("b begins");
    let err = acquire_applock(&mut b)
        .await
        .expect_err("the held lock is not grantable");
    assert!(
        err.to_string().contains("holds the application lock"),
        "unexpected error: {err}"
    );

    let _ = a.rollback().await;
    let _ = b.rollback().await;
}

/// The in-lock re-check primitive: while one runner's transaction holds
/// the exclusive application lock, a `SELECT ... WITH (UPDLOCK, HOLDLOCK)`
/// on the tracker under that transaction succeeds and sees a tracker row
/// committed by another session after the transaction opened — exactly
/// what the runner's applied-version re-check must observe to refuse a
/// racing apply.
#[tokio::test]
async fn lock_rechecks_stop_a_racing_apply() {
    let mut a = session().await;
    let mut b = session().await;
    let cfg = live_config();
    ensure_tracking_schema(&mut a, &cfg)
        .await
        .expect("tracking schema");

    // A clean probe version, removed outside any transaction.
    let version = "20991231_235959";
    for session in [&mut a, &mut b] {
        session
            .execute(
                "DELETE FROM dbo.__migrations WHERE version = @P1",
                &[DbValue::Text(version.to_string())],
            )
            .await
            .expect("probe row cleanup");
    }

    // Runner A holds the application lock inside its transaction.
    a.begin().await.expect("a begins");
    acquire_applock(&mut a).await.expect("a takes the lock");

    // Runner B commits the same version's tracker row while A holds the
    // lock (B never needs that lock to write the row).
    b.begin().await.expect("b begins");
    b.execute(
        "INSERT INTO dbo.__migrations (version, name, applied_at, checksum, checksum_kind) \
         VALUES (@P1, @P2, SYSUTCDATETIME(), @P3, @P4)",
        &[
            DbValue::Text(version.to_string()),
            DbValue::Text("probe".to_string()),
            DbValue::Text("0".repeat(64)),
            DbValue::Text("bundle-sha256".to_string()),
        ],
    )
    .await
    .expect("b records the racing apply");
    b.commit().await.expect("b commits");

    // A's in-lock re-check: the hinted SELECT succeeds under A's open
    // transaction and sees B's committed row.
    let rows = a
        .query(
            "SELECT 1 FROM dbo.__migrations WITH (UPDLOCK, HOLDLOCK) WHERE version = @P1",
            &[DbValue::Text(version.to_string())],
        )
        .await
        .expect("the in-lock re-check reads the tracker under the row lock");
    assert_eq!(
        rows.len(),
        1,
        "the racing apply's committed tracker row is visible under the lock"
    );

    let _ = a.rollback().await;
    a.execute(
        "DELETE FROM dbo.__migrations WHERE version = @P1",
        &[DbValue::Text(version.to_string())],
    )
    .await
    .expect("probe row cleanup");
}

// ---------------------------------------------------------------------------
// The full data-bundle cycle: apply, refused rerun, exact down.
// ---------------------------------------------------------------------------

fn typed_row(pairs: &[(&str, TypedValue)]) -> TypedRow {
    TypedRow {
        values: pairs
            .iter()
            .map(|(c, v)| (c.to_string(), v.clone()))
            .collect(),
    }
}

fn snapshot_ref(sha: &str, rows: u64) -> SnapshotRef {
    SnapshotRef {
        root: PathBuf::from("synthetic"),
        path: "dbo.LiveGizmo.parquet".to_string(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        row_count: rows,
        sha256: sha.to_string(),
    }
}

/// Update + soft-delete (no inserts) against `dbo.LiveGizmo`: the down is
/// exact, so the table returns to its starting rows.
fn live_plan() -> DataPlan {
    DataPlan {
        table: "dbo.LiveGizmo".to_string(),
        before: Some(snapshot_ref(&"b".repeat(64), 2)),
        after: snapshot_ref(&"a".repeat(64), 2),
        ops: vec![
            PlannedOp::Update {
                key: vec![TypedValue::Int(10)],
                before_image: typed_row(&[
                    ("Id", TypedValue::Int(10)),
                    ("Name", TypedValue::Text("old-alpha".to_string())),
                    ("RecordStatus", TypedValue::Text("A".to_string())),
                ]),
                changes: vec![("Name".to_string(), TypedValue::Text("alpha".to_string()))],
            },
            PlannedOp::SoftDelete {
                key: vec![TypedValue::Int(20)],
                before_image: typed_row(&[
                    ("Id", TypedValue::Int(20)),
                    ("Name", TypedValue::Text("beta".to_string())),
                    ("RecordStatus", TypedValue::Text("A".to_string())),
                ]),
                stamps: vec![(
                    "RecordStatus".to_string(),
                    Stamp::Literal(TypedValue::Text("D".to_string())),
                )],
            },
        ],
    }
}

fn live_config() -> MigrationConfig {
    MigrationConfig {
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        tracking_schema: "dbo".to_string(),
        tracking_table: "__migrations".to_string(),
        history_table: "__migration_history".to_string(),
        migrations_dir: PathBuf::from("migrations"),
        data_tables: vec![TablePolicy {
            table: "dbo.LiveGizmo".to_string(),
            key_columns: vec!["Id".to_string()],
            collation: "SQL_Latin1_General_CP1_CI_AS".to_string(),
            soft_delete: None,
        }],
        soft_delete_defaults: None,
        default_author: "migrator".to_string(),
        objects: Default::default(),
        snapshots: Default::default(),
        databases: Default::default(),
        generation: Default::default(),
    }
}

fn bundle_for(plan: &DataPlan) -> MigrationBundle {
    let root = std::env::temp_dir().join(format!("t6p2a-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let meta = MigrationMeta {
        version: "20261224_120000".to_string(),
        author: "migrator".to_string(),
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        kind: MigrationKind::Data,
        rollback: RollbackKind::Logical,
    };
    let written = write_bundle(plan, &root, &meta).expect("write_bundle");
    read_migration(&written.sql_path).expect("read_migration")
}

/// One data bundle against a scratch table with an identity key: apply
/// commits, a rerun is refused at preflight, and the down restores the
/// table to its starting rows.
#[tokio::test]
async fn migration_applies_refuses_rerun_and_rolls_back() {
    let mut s = session().await;
    for sql in [
        "IF OBJECT_ID('dbo.LiveGizmo') IS NOT NULL DROP TABLE dbo.LiveGizmo",
        "IF OBJECT_ID('dbo.__migrations') IS NOT NULL DROP TABLE dbo.__migrations",
        "IF OBJECT_ID('dbo.__migration_history') IS NOT NULL DROP TABLE dbo.__migration_history",
    ] {
        s.execute_batch(sql).await.expect("cleanup");
    }
    s.execute_batch(
        "CREATE TABLE dbo.LiveGizmo (\
         Id INT IDENTITY(1,1) NOT NULL PRIMARY KEY, \
         Name NVARCHAR(200) NULL, RecordStatus NVARCHAR(10) NULL)",
    )
    .await
    .expect("create scratch table");
    // Seed the starting rows through the identity-insert batch path.
    s.execute_batch("SET IDENTITY_INSERT dbo.LiveGizmo ON")
        .await
        .expect("identity insert on");
    for (id, name) in [(10i64, "old-alpha"), (20, "beta")] {
        s.execute(
            "INSERT INTO dbo.LiveGizmo (Id, Name, RecordStatus) VALUES (@P1, @P2, @P3)",
            &[
                DbValue::I64(id),
                DbValue::Text(name.to_string()),
                DbValue::Text("A".to_string()),
            ],
        )
        .await
        .expect("seed row");
    }
    s.execute_batch("SET IDENTITY_INSERT dbo.LiveGizmo OFF")
        .await
        .expect("identity insert off");

    let cfg = live_config();
    ensure_tracking_schema(&mut s, &cfg)
        .await
        .expect("tracking schema");

    let bundle = bundle_for(&live_plan());
    let report = apply_up(&mut s, &bundle, &cfg).await.expect("apply up");
    assert_eq!(report.phase, "commit");

    // The up really moved the values.
    let rows = s
        .query(
            "SELECT Id, Name, RecordStatus FROM dbo.LiveGizmo ORDER BY Id",
            &[],
        )
        .await
        .expect("read after up");
    assert_eq!(row_text(&rows, 10, "Name").as_deref(), Some("alpha"));
    assert_eq!(row_text(&rows, 20, "RecordStatus").as_deref(), Some("D"));

    // A rerun of the applied version is refused before any DML.
    let refusal = apply_up(&mut s, &bundle, &cfg)
        .await
        .expect_err("rerun refused");
    assert_eq!(refusal.report.phase, "preflight");

    // The down restores the before images: the table is back to its
    // starting rows.
    let down = apply_down(&mut s, &bundle, &cfg).await.expect("apply down");
    assert_eq!(down.phase, "commit");
    let rows = s
        .query(
            "SELECT Id, Name, RecordStatus FROM dbo.LiveGizmo ORDER BY Id",
            &[],
        )
        .await
        .expect("read after down");
    assert_eq!(rows.len(), 2);
    assert_eq!(row_text(&rows, 10, "Name").as_deref(), Some("old-alpha"));
    assert_eq!(row_text(&rows, 10, "RecordStatus").as_deref(), Some("A"));
    assert_eq!(row_text(&rows, 20, "Name").as_deref(), Some("beta"));
    assert_eq!(row_text(&rows, 20, "RecordStatus").as_deref(), Some("A"));
}

/// T7-P3C live contract: a preview on a fresh target creates nothing,
/// a confirmed through-plan applies its steps one at a time, and a
/// confirmed revert-to plan rolls the newest step back — each step
/// through the real per-migration runner with the in-lock
/// expected-next guard.
#[tokio::test]
async fn apply_through_then_revert_to() {
    let mut s = session().await;
    for sql in [
        "IF OBJECT_ID('dbo.__migrations') IS NOT NULL DROP TABLE dbo.__migrations",
        "IF OBJECT_ID('dbo.__migration_history') IS NOT NULL DROP TABLE dbo.__migration_history",
        "IF OBJECT_ID('dbo.LiveRangeA') IS NOT NULL DROP TABLE dbo.LiveRangeA",
        "IF OBJECT_ID('dbo.LiveRangeB') IS NOT NULL DROP TABLE dbo.LiveRangeB",
    ] {
        s.execute_batch(sql).await.expect("cleanup");
    }

    // A two-step schema project.
    let root = std::env::temp_dir().join(format!("t7p3c-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("migrations")).unwrap();
    fs::write(
        root.join("migrate.toml"),
        "tracking_schema = \"dbo\"\ntracking_table = \"__migrations\"\n\
         history_table = \"__migration_history\"\ndefault_author = \"migrator\"\n\
         [engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .unwrap();
    fs::write(
        root.join("migrations").join("20261226_010000_live_a.sql"),
        "-- migrate:up\nCREATE TABLE dbo.LiveRangeA (Id INT NOT NULL);\n\n-- migrate:down\nDROP TABLE dbo.LiveRangeA;\n",
    )
    .unwrap();
    fs::write(
        root.join("migrations").join("20261226_020000_live_b.sql"),
        "-- migrate:up\nCREATE TABLE dbo.LiveRangeB (Id INT NOT NULL);\n\n-- migrate:down\nDROP TABLE dbo.LiveRangeB;\n",
    )
    .unwrap();

    // Fresh target: the preview sees no tracker table, plans both steps
    // and creates nothing.
    let preview = preview_to_version_with_session(
        &mut s,
        &root,
        VersionTarget::Through("20261226_020000".to_string()),
    )
    .await
    .expect("preview");
    assert_eq!(preview.tracker_state, TrackerState::FreshTarget);
    assert_eq!(preview.plan.as_ref().expect("fresh plan").steps.len(), 2);

    let report = run_to_version_with_session(&mut s, &preview)
        .await
        .expect("range run");
    assert_eq!(
        report.committed,
        vec!["20261226_010000".to_string(), "20261226_020000".to_string()]
    );
    assert!(report.failed.is_none());
    assert!(report.remaining.is_empty());
    for table in ["dbo.LiveRangeA", "dbo.LiveRangeB"] {
        let rows = s
            .query(
                "SELECT OBJECT_ID(@P1) AS id",
                &[DbValue::Text(table.to_string())],
            )
            .await
            .expect("probe");
        assert!(
            matches!(rows[0].get("id"), Some(DbValue::I64(_))),
            "{table} missing after the through run"
        );
    }

    // Revert to the first version: one step down, newest first.
    let revert = preview_to_version_with_session(
        &mut s,
        &root,
        VersionTarget::RevertTo("20261226_010000".to_string()),
    )
    .await
    .expect("revert preview");
    assert_eq!(revert.tracker_state, TrackerState::Known);
    let down = run_to_version_with_session(&mut s, &revert)
        .await
        .expect("revert run");
    assert_eq!(down.committed, vec!["20261226_020000".to_string()]);
    assert!(down.failed.is_none());
    assert!(down.remaining.is_empty());

    // LiveRangeB is gone, LiveRangeA stays, the tracker holds the base.
    let probe = s
        .query(
            "SELECT OBJECT_ID(@P1) AS id",
            &[DbValue::Text("dbo.LiveRangeB".to_string())],
        )
        .await
        .expect("probe");
    assert!(
        matches!(probe[0].get("id"), Some(DbValue::Null)),
        "LiveRangeB still exists after the revert"
    );
    let tracker = s
        .query("SELECT version FROM dbo.__migrations ORDER BY version", &[])
        .await
        .expect("tracker read");
    assert_eq!(tracker.len(), 1);
    assert!(
        matches!(tracker[0].get("version"), Some(DbValue::Text(t)) if t == "20261226_010000")
    );
}

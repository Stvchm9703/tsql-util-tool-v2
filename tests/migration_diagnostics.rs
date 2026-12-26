//! T3-P7A: local, redacted diagnostics and best-effort failure history.
//!
//! A failed up/down run — after its transaction rollback — persists a
//! redacted JSON trace under `{project}/_diagnostics/<run-id>.json`
//! (atomically) and then attempts a concise `failed` history row in a NEW
//! transaction. The local file is the record; detailed errors never
//! reach the database.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::{Stream, stream};
use tsql_util_tool_v2::data::manifest::{SnapshotFormat, SnapshotMode};
use tsql_util_tool_v2::data::plan::{
    AuditClock, DataPlan, PlannedOp, SnapshotRef, SoftDeletePolicy, Stamp, TablePolicy,
};
use tsql_util_tool_v2::data::snapshot::{TypedRow, TypedValue};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::{
    AttemptReport, Counts, MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta,
    RollbackKind, apply_up_in_project, read_migration, write_bundle, write_diagnostic,
};

// ---------------------------------------------------------------------------
// Fake session: recording, failure-injecting, modeled on the T3-P5A
// harness (same SQL shapes the real bundle writer emits).
// ---------------------------------------------------------------------------

type RowMap = BTreeMap<String, DbValue>;

#[derive(Clone, Debug, PartialEq, Default)]
struct FakeTable {
    keys: Vec<String>,
    identity: Vec<String>,
    columns: Vec<String>,
    rows: Vec<RowMap>,
}

#[derive(Clone, Debug, PartialEq)]
struct HistoryLite {
    run_id: String,
    version: String,
    direction: String,
    outcome: String,
    inserted: i64,
    updated: i64,
    soft_deleted: i64,
}

#[derive(Clone, Debug, PartialEq, Default)]
struct DbModel {
    tables: BTreeMap<String, FakeTable>,
    applied: Vec<String>,
    history: Vec<HistoryLite>,
    stage: BTreeMap<String, Vec<RowMap>>,
}

struct FakeSession {
    calls: Vec<(String, Vec<DbValue>)>,
    fail_at: Option<usize>,
    committed: DbModel,
    pending: Option<DbModel>,
    identity_insert: Option<String>,
}

impl FakeSession {
    fn new(model: DbModel) -> Self {
        Self {
            calls: Vec::new(),
            fail_at: None,
            committed: model,
            pending: None,
            identity_insert: None,
        }
    }

    fn record(&mut self, sql: &str, params: &[DbValue]) -> Result<(), ToolError> {
        self.calls.push((sql.to_string(), params.to_vec()));
        if let Some(n) = self.fail_at
            && n + 1 == self.calls.len()
        {
            return Err(ToolError::Db(format!("injected failure at call {n}")));
        }
        Ok(())
    }

    fn visible_model(&self) -> &DbModel {
        self.pending.as_ref().unwrap_or(&self.committed)
    }

    fn active_model(&mut self) -> &mut DbModel {
        self.pending.as_mut().unwrap_or(&mut self.committed)
    }
}

fn text_of(value: &DbValue) -> String {
    match value {
        DbValue::Text(s) | DbValue::Decimal(s) | DbValue::DateTime(s) => s.clone(),
        DbValue::I64(n) => n.to_string(),
        DbValue::Bool(b) => b.to_string(),
        DbValue::F64(f) => f.to_string(),
        DbValue::Null => "null".to_string(),
        DbValue::Bytes(b) => format!("{:02x?}", b),
    }
}

fn int_of(value: &DbValue) -> i64 {
    match value {
        DbValue::I64(n) => *n,
        other => panic!("expected integer, got {other:?}"),
    }
}

/// `INSERT INTO <target> (c1, c2) ...` -> (target, [c1, c2]).
fn parse_insert_target(sql: &str) -> (String, Vec<String>) {
    let after = &sql["INSERT INTO ".len()..];
    let (target, rest) = after.split_once(" (").expect("insert column list");
    let close = rest.find(')').expect("column list close");
    let columns = rest[..close]
        .split(", ")
        .map(|c| c.trim().to_string())
        .collect();
    (target.trim().to_string(), columns)
}

/// `UPDATE t SET ... FROM <table> AS t ...` -> table.
fn parse_update_table(sql: &str) -> String {
    let from = sql.find(" FROM ").expect("update has FROM") + " FROM ".len();
    let rest = &sql[from..];
    rest.split(" AS t")
        .next()
        .unwrap_or(rest)
        .trim()
        .to_string()
}

/// `... SET c = <literal>, ...` pairs of the soft-delete statement.
fn parse_set_pairs(sql: &str) -> Vec<(String, DbValue)> {
    let start = sql.find("UPDATE t SET ").map(|i| i + "UPDATE t SET ".len());
    let Some(start) = start else {
        return Vec::new();
    };
    let end = sql[start..]
        .find(" FROM ")
        .map(|i| start + i)
        .unwrap_or(sql.len());
    sql[start..end]
        .split(", ")
        .filter_map(|pair| {
            let (column, expr) = pair.split_once(" = ")?;
            Some((column.trim().to_string(), parse_literal(expr.trim())))
        })
        .collect()
}

fn parse_literal(expr: &str) -> DbValue {
    if expr.starts_with("N'") && expr.ends_with('\'') {
        DbValue::Text(expr[2..expr.len() - 1].replace("''", "'"))
    } else if expr == "SYSDATETIME()" || expr == "SYSUTCDATETIME()" {
        DbValue::Text("<server-time>".to_string())
    } else if expr == "NULL" {
        DbValue::Null
    } else if let Ok(n) = expr.parse::<i64>() {
        DbValue::I64(n)
    } else {
        DbValue::Text(expr.to_string())
    }
}

/// `SELECT c1, c2 FROM <table> [WITH (UPDLOCK, HOLDLOCK)] WHERE k = @P1
/// AND ...` -> (cols, table, keys). The runner's in-lock re-checks carry
/// the `WITH (UPDLOCK, HOLDLOCK)` hint; the fake ignores it when matching
/// the table.
fn parse_select(sql: &str) -> (Vec<String>, String, Vec<String>) {
    let after = &sql["SELECT ".len()..];
    let (cols, rest) = after.split_once(" FROM ").expect("select has FROM");
    let (table, predicate) = rest.split_once(" WHERE ").expect("select has WHERE");
    let keys = predicate
        .split(" AND ")
        .map(|p| {
            p.split_once(" = ")
                .expect("key predicate")
                .0
                .trim()
                .to_string()
        })
        .collect();
    let cols = cols.split(", ").map(|c| c.trim().to_string()).collect();
    let table = table
        .trim()
        .strip_suffix(" WITH (UPDLOCK, HOLDLOCK)")
        .unwrap_or(table.trim())
        .to_string();
    (cols, table, keys)
}

fn live_row_matches(row: &RowMap, keys: &[String], key_values: &[DbValue]) -> bool {
    keys.iter()
        .enumerate()
        .all(|(i, k)| row.get(k).cloned().as_ref() == Some(&key_values[i]))
}

impl DbSession for FakeSession {
    async fn begin(&mut self) -> Result<(), ToolError> {
        self.record("BEGIN TRANSACTION", &[])?;
        if self.pending.is_some() {
            return Err(ToolError::Db("transaction already active".into()));
        }
        self.pending = Some(self.committed.clone());
        Ok(())
    }

    async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError> {
        self.record(sql, params)?;
        let upper = sql.to_ascii_uppercase();

        if upper.starts_with("CREATE TABLE #STAGE_") {
            let name = sql["CREATE TABLE ".len()..]
                .split(" (")
                .next()
                .unwrap_or_default()
                .trim()
                .to_string();
            self.active_model().stage.insert(name, Vec::new());
            return Ok(0);
        }

        if upper.starts_with("INSERT INTO #STAGE_") {
            let (target, columns) = parse_insert_target(sql);
            let mut staged = Vec::new();
            for chunk in params.chunks(columns.len().max(1)) {
                let mut row = RowMap::new();
                for (column, value) in columns.iter().zip(chunk) {
                    row.insert(column.clone(), value.clone());
                }
                staged.push(row);
            }
            let count = staged.len() as u64;
            self.active_model()
                .stage
                .entry(target)
                .or_default()
                .extend(staged);
            return Ok(count);
        }

        if upper.starts_with("SET IDENTITY_INSERT ") {
            let rest = &sql["SET IDENTITY_INSERT ".len()..];
            if let Some(table) = rest.strip_suffix(" ON") {
                self.identity_insert = Some(table.trim().to_string());
            } else if let Some(table) = rest.strip_suffix(" OFF")
                && self.identity_insert.as_deref() == Some(table.trim())
            {
                self.identity_insert = None;
            }
            return Ok(0);
        }

        if sql.starts_with("INSERT INTO dbo.__migrations") {
            self.active_model().applied.push(text_of(&params[0]));
            return Ok(1);
        }

        if sql.starts_with("INSERT INTO dbo.__migration_history") {
            // append_history: 12 bound parameters, counts last.
            let model = self.active_model();
            model.history.push(HistoryLite {
                run_id: text_of(&params[0]),
                version: text_of(&params[1]),
                direction: text_of(&params[2]),
                outcome: text_of(&params[3]),
                inserted: int_of(&params[9]),
                updated: int_of(&params[10]),
                soft_deleted: int_of(&params[11]),
            });
            return Ok(1);
        }

        if upper.starts_with("INSERT INTO") {
            let (table, columns) = parse_insert_target(sql);
            let model = self.active_model();
            let staged = model
                .stage
                .get("#stage_upserts")
                .cloned()
                .unwrap_or_default();
            let (keys, _) = model
                .tables
                .get(&table)
                .map(|t| (t.keys.clone(), ()))
                .unwrap_or_default();
            let mut inserted = 0u64;
            for staged_row in staged {
                let key_values: Vec<DbValue> = keys
                    .iter()
                    .map(|k| staged_row.get(k).cloned().unwrap_or(DbValue::Null))
                    .collect();
                let exists = model
                    .tables
                    .get(&table)
                    .map(|t| {
                        t.rows
                            .iter()
                            .any(|r| live_row_matches(r, &keys, &key_values))
                    })
                    .unwrap_or(false);
                if !exists {
                    let mut row = RowMap::new();
                    for column in &columns {
                        if let Some(value) = staged_row.get(column) {
                            row.insert(column.clone(), value.clone());
                        }
                    }
                    model
                        .tables
                        .entry(table.clone())
                        .or_default()
                        .rows
                        .push(row);
                    inserted += 1;
                }
            }
            return Ok(inserted);
        }

        if upper.starts_with("UPDATE") {
            let table = parse_update_table(sql);
            if sql.contains("#stage_removed_keys") {
                let sets = parse_set_pairs(sql);
                let model = self.active_model();
                let staged = model
                    .stage
                    .get("#stage_removed_keys")
                    .cloned()
                    .unwrap_or_default();
                let table_def = model
                    .tables
                    .get_mut(&table)
                    .ok_or_else(|| ToolError::Db(format!("fake: no table {table}")))?;
                let keys = table_def.keys.clone();
                let mut affected = 0u64;
                for staged_row in staged {
                    let key_values: Vec<DbValue> = keys
                        .iter()
                        .map(|k| staged_row.get(k).cloned().unwrap_or(DbValue::Null))
                        .collect();
                    for live_row in &mut table_def.rows {
                        if live_row_matches(live_row, &keys, &key_values) {
                            for (column, value) in &sets {
                                live_row.insert(column.clone(), value.clone());
                            }
                            affected += 1;
                        }
                    }
                }
                return Ok(affected);
            }
            if sql.contains("#stage_upserts") {
                let model = self.active_model();
                let staged = model
                    .stage
                    .get("#stage_upserts")
                    .cloned()
                    .unwrap_or_default();
                let table_def = model
                    .tables
                    .get_mut(&table)
                    .ok_or_else(|| ToolError::Db(format!("fake: no table {table}")))?;
                let keys = table_def.keys.clone();
                let mut affected = 0u64;
                for staged_row in staged {
                    let key_values: Vec<DbValue> = keys
                        .iter()
                        .map(|k| staged_row.get(k).cloned().unwrap_or(DbValue::Null))
                        .collect();
                    for live_row in &mut table_def.rows {
                        if live_row_matches(live_row, &keys, &key_values) {
                            for (column, value) in &staged_row {
                                live_row.insert(column.clone(), value.clone());
                            }
                            affected += 1;
                        }
                    }
                }
                return Ok(affected);
            }
            return Err(ToolError::Db(format!("fake: unhandled update: {sql}")));
        }

        Err(ToolError::Db(format!("fake: unhandled statement: {sql}")))
    }

    async fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        self.record(sql, params)?;

        if sql.contains("sp_getapplock") {
            return Ok(vec![DbRow {
                columns: vec!["code".to_string()],
                values: vec![DbValue::I64(0)],
            }]);
        }

        if sql.starts_with("SELECT name, is_identity FROM sys.columns") {
            let table = text_of(&params[0]);
            let Some(def) = self.visible_model().tables.get(&table) else {
                return Ok(Vec::new());
            };
            let rows = def
                .columns
                .iter()
                .map(|c| DbRow {
                    columns: vec!["name".to_string(), "is_identity".to_string()],
                    values: vec![
                        DbValue::Text(c.clone()),
                        DbValue::Bool(def.identity.iter().any(|i| i == c)),
                    ],
                })
                .collect();
            return Ok(rows);
        }

        if sql.starts_with("SELECT 1 FROM dbo.__migrations") {
            let version = text_of(&params[0]);
            if self.visible_model().applied.contains(&version) {
                return Ok(vec![DbRow {
                    columns: vec!["applied".to_string()],
                    values: vec![DbValue::I64(1)],
                }]);
            }
            return Ok(Vec::new());
        }

        if sql.starts_with("SELECT ") {
            // Before-image lookup against a live table.
            let (columns, table, keys) = parse_select(sql);
            let model = self.visible_model();
            let Some(def) = model.tables.get(&table) else {
                return Ok(Vec::new());
            };
            let mut out = Vec::new();
            for row in &def.rows {
                if keys
                    .iter()
                    .enumerate()
                    .all(|(i, k)| row.get(k).cloned().as_ref() == Some(&params[i]))
                {
                    out.push(DbRow {
                        columns: columns.clone(),
                        values: columns
                            .iter()
                            .map(|c| row.get(c).cloned().unwrap_or(DbValue::Null))
                            .collect(),
                    });
                }
            }
            return Ok(out);
        }

        Err(ToolError::Db(format!("fake: unhandled query: {sql}")))
    }

    async fn commit(&mut self) -> Result<(), ToolError> {
        self.record("COMMIT TRANSACTION", &[])?;
        match self.pending.take() {
            Some(model) => self.committed = model,
            None => return Err(ToolError::Db("no active transaction".into())),
        }
        Ok(())
    }

    async fn rollback(&mut self) -> Result<(), ToolError> {
        self.record("ROLLBACK TRANSACTION", &[])?;
        if self.pending.take().is_none() {
            return Err(ToolError::Db("no active transaction".into()));
        }
        Ok(())
    }

    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        // The apply runner never streams; keep the fake minimal.
        let _ = sql;
        let items: Vec<Result<DbRow, ToolError>> = Vec::new();
        Box::pin(stream::iter(items))
    }
}

// ---------------------------------------------------------------------------
// Fixtures: the same genuine three-op bundle and config as T3-P5A.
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
        path: "dbo.Gizmo.parquet".to_string(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        row_count: rows,
        sha256: sha.to_string(),
    }
}

fn test_plan() -> DataPlan {
    DataPlan {
        table: "dbo.Gizmo".to_string(),
        before: Some(snapshot_ref(&"b".repeat(64), 3)),
        after: snapshot_ref(&"a".repeat(64), 3),
        ops: vec![
            // New key: inserted.
            PlannedOp::Insert {
                key: vec![TypedValue::Int(30)],
                row: typed_row(&[
                    ("Id", TypedValue::Int(30)),
                    ("Name", TypedValue::Text("gamma".to_string())),
                    ("RecordStatus", TypedValue::Text("A".to_string())),
                ]),
            },
            // Existing key: Name updated from the before image.
            PlannedOp::Update {
                key: vec![TypedValue::Int(10)],
                before_image: typed_row(&[
                    ("Id", TypedValue::Int(10)),
                    ("Name", TypedValue::Text("old-alpha".to_string())),
                    ("RecordStatus", TypedValue::Text("A".to_string())),
                ]),
                changes: vec![("Name".to_string(), TypedValue::Text("alpha".to_string()))],
            },
            // Removed key: soft-deleted via the audit stamps.
            PlannedOp::SoftDelete {
                key: vec![TypedValue::Int(20)],
                before_image: typed_row(&[
                    ("Id", TypedValue::Int(20)),
                    ("Name", TypedValue::Text("beta".to_string())),
                    ("RecordStatus", TypedValue::Text("A".to_string())),
                ]),
                stamps: vec![
                    (
                        "RecordStatus".to_string(),
                        Stamp::Literal(TypedValue::Text("D".to_string())),
                    ),
                    (
                        "ModifiedBy".to_string(),
                        Stamp::Literal(TypedValue::Text("migrator".to_string())),
                    ),
                    (
                        "ModifiedOn".to_string(),
                        Stamp::ServerClock(AuditClock::ServerUtc),
                    ),
                ],
            },
        ],
    }
}

fn test_config() -> MigrationConfig {
    MigrationConfig {
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        tracking_schema: "dbo".to_string(),
        tracking_table: "__migrations".to_string(),
        history_table: "__migration_history".to_string(),
        migrations_dir: PathBuf::from("migrations"),
        data_tables: vec![TablePolicy {
            table: "dbo.Gizmo".to_string(),
            key_columns: vec!["Id".to_string()],
            collation: "SQL_Latin1_General_CP1_CI_AS".to_string(),
            soft_delete: Some(SoftDeletePolicy {
                status_column: "RecordStatus".to_string(),
                deleted_value: "D".to_string(),
                created_by: "CreatedBy".to_string(),
                created_on: "CreatedOn".to_string(),
                modified_by: "ModifiedBy".to_string(),
                modified_on: "ModifiedOn".to_string(),
                actor: "migrator".to_string(),
                audit_clock: AuditClock::ServerUtc,
            }),
        }],
        soft_delete_defaults: None,
        default_author: "migrator".to_string(),
        objects: Default::default(),
        snapshots: Default::default(),
        databases: Default::default(),
        generation: Default::default(),
    }
}

/// Unique per-call temp directory (tests run in parallel).
fn unique_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("t3p7a-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bundle_and_config() -> (MigrationBundle, MigrationConfig) {
    let root = unique_dir("bundle");
    let meta = MigrationMeta {
        version: "20261216_120000".to_string(),
        author: "migrator".to_string(),
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        kind: MigrationKind::Data,
        rollback: RollbackKind::Logical,
    };
    let written = write_bundle(&test_plan(), &root, &meta).expect("write_bundle");
    let bundle = read_migration(&written.sql_path).expect("read_migration");
    (bundle, test_config())
}

fn gizmo_row(id: i64, name: &str, status: &str) -> RowMap {
    [
        ("Id", DbValue::I64(id)),
        ("Name", DbValue::Text(name.to_string())),
        ("RecordStatus", DbValue::Text(status.to_string())),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn base_model() -> DbModel {
    DbModel {
        tables: BTreeMap::from([(
            "dbo.Gizmo".to_string(),
            FakeTable {
                keys: vec!["Id".to_string()],
                identity: vec!["Id".to_string()],
                columns: vec![
                    "Id".to_string(),
                    "Name".to_string(),
                    "RecordStatus".to_string(),
                    "ModifiedBy".to_string(),
                    "ModifiedOn".to_string(),
                ],
                rows: vec![
                    gizmo_row(10, "old-alpha", "A"),
                    gizmo_row(20, "beta", "A"),
                    gizmo_row(99, "unrelated", "A"),
                ],
            },
        )]),
        applied: Vec::new(),
        history: Vec::new(),
        stage: BTreeMap::new(),
    }
}

/// First call index matching the predicate, learned from a successful run.
fn index_of(session: &FakeSession, predicate: fn(&str) -> bool) -> usize {
    session
        .calls
        .iter()
        .position(|(sql, _)| predicate(sql))
        .expect("call exists in a successful run")
}

// ---------------------------------------------------------------------------
// Expected tests
// ---------------------------------------------------------------------------

/// A failed up attempt persists the local trace after the rollback: the
/// redacted `_diagnostics/<run-id>.json` exists (atomically, no `.tmp`
/// left behind) with the run id, phase and sanitized message inside, and
/// a concise `failed` history row is attempted afterwards in a NEW
/// transaction — with no error text in it. A successful attempt writes
/// no diagnostic at all.
#[tokio::test]
async fn rollback_failure_persists_local_trace() {
    let (bundle, cfg) = bundle_and_config();
    let project = unique_dir("project");

    // A successful traced run leaves no diagnostic behind.
    let mut probe = FakeSession::new(base_model());
    let report = apply_up_in_project(&project, &mut probe, &bundle, &cfg)
        .await
        .expect("probe run succeeds");
    assert_eq!(report.phase, "commit");
    assert!(
        !project.join("_diagnostics").exists(),
        "a successful run writes no diagnostic"
    );

    // Learn the update-phase call index, then fail exactly there.
    let update_index = index_of(&probe, |sql| {
        sql.starts_with("UPDATE") && sql.contains("#stage_upserts")
    });
    let mut session = FakeSession::new(base_model());
    session.fail_at = Some(update_index);
    let failure = apply_up_in_project(&project, &mut session, &bundle, &cfg)
        .await
        .expect_err("injected update failure");
    assert_eq!(failure.report.phase, "update");
    let run_id = failure.report.run_id.clone();

    // The rollback happened, and only afterwards was the trace persisted.
    let rollback_at = session
        .calls
        .iter()
        .rposition(|(sql, _)| sql == "ROLLBACK TRANSACTION")
        .expect("the failed transaction was rolled back");
    let begin_at = session
        .calls
        .iter()
        .rposition(|(sql, _)| sql == "BEGIN TRANSACTION")
        .expect("fresh transaction for the failure history");
    assert!(
        begin_at > rollback_at,
        "the failure record is attempted only after the rollback"
    );

    // The local trace exists, atomically, with phase and run id inside.
    let path = project.join("_diagnostics").join(format!("{run_id}.json"));
    assert!(path.exists(), "local diagnostic at {}", path.display());
    assert!(
        !project
            .join("_diagnostics")
            .join(format!("{run_id}.json.tmp"))
            .exists(),
        "the atomic write leaves no .tmp behind"
    );
    let text = fs::read_to_string(&path).expect("diagnostic readable");
    assert!(text.contains(&run_id), "run id inside the diagnostic");
    assert!(
        text.contains("\"phase\": \"update\""),
        "failing phase inside the diagnostic"
    );
    assert!(
        text.contains("\"direction\": \"up\""),
        "direction inside the diagnostic"
    );
    assert!(text.contains(&failure.report.version));
    assert!(
        text.contains("injected failure"),
        "the sanitized message is preserved"
    );

    // The best-effort history row: after the rollback, in the fresh
    // transaction, committed, summary fields only.
    let history_call = session
        .calls
        .iter()
        .rev()
        .find(|(sql, _)| sql.starts_with("INSERT INTO dbo.__migration_history"))
        .expect("failure history INSERT recorded");
    assert_eq!(
        history_call.1.len(),
        12,
        "the history row carries only summary fields"
    );
    assert!(
        history_call.1.iter().all(
            |value| !matches!(value, DbValue::Text(text) if text.contains("injected failure"))
        ),
        "no error text ever reaches the history row"
    );
    assert_eq!(
        session.calls.last().expect("calls").0,
        "COMMIT TRANSACTION",
        "the fresh failure-history transaction committed"
    );
    assert_eq!(session.committed.history.len(), 1);
    let history = &session.committed.history[0];
    assert_eq!(history.run_id, run_id);
    assert_eq!(history.version, failure.report.version);
    assert_eq!(history.direction, "up");
    assert_eq!(history.outcome, "failed");

    // The failed attempt itself applied and tracked nothing.
    assert!(session.committed.applied.is_empty(), "no tracker row");
    assert_eq!(
        session.committed.tables,
        base_model().tables,
        "no data change was committed"
    );
}

/// The diagnostic file is redacted by construction and by scrubbing: no
/// connection string, no password-like value, no quoted row value
/// survives in the JSON, while the structured summary, SQLSTATE and
/// native error number do.
#[test]
fn diagnostic_rejects_secret_and_row_value() {
    let project = unique_dir("redact");
    let attempt = AttemptReport {
        run_id: "20261216_130000_000000abc".to_string(),
        version: "20261216_130000".to_string(),
        direction: "up".to_string(),
        started_at: "2026-12-16T13:00:00Z".to_string(),
        finished_at: "2026-12-16T13:00:01Z".to_string(),
        phase: "update".to_string(),
        counts: Counts {
            inserted: 0,
            updated: 2,
            soft_deleted: 0,
        },
        error_category: Some("db".to_string()),
    };
    let detail = "row 'Alice' failed after connect \
        Server=tcp:10.0.0.5;User Id=sa;Password=hunter2; token=abcd1234 \
        (SQLSTATE 23000, Error 2601)";

    let path = write_diagnostic(&project, &attempt, detail).expect("diagnostic written");
    assert_eq!(
        path,
        project
            .join("_diagnostics")
            .join("20261216_130000_000000abc.json")
    );

    let text = fs::read_to_string(&path).expect("diagnostic readable");
    // No credentials or connection-string material survived.
    assert!(!text.contains("hunter2"), "password redacted");
    assert!(!text.contains("abcd1234"), "token redacted");
    assert!(!text.contains("10.0.0.5"), "connection string redacted");
    assert!(!text.contains("User Id"), "connection string redacted");
    // The row value (a quoted literal) is redacted too.
    assert!(!text.contains("Alice"), "row value redacted");
    // Redaction markers are visible.
    assert!(text.contains("[redacted-connection-string]"));
    assert!(text.contains("'[redacted]'"));
    // The structured summary survived.
    assert!(text.contains(&attempt.run_id));
    assert!(text.contains("\"phase\": \"update\""));
    assert!(text.contains("\"error_category\": \"db\""));
    assert!(text.contains("\"updated\": 2"));
    // SQLSTATE / native error number are captured.
    assert!(text.contains("23000"));
    assert!(text.contains("2601"));
    // The sanitized message keeps the non-sensitive diagnosis.
    assert!(text.contains("row"));
    assert!(text.contains("SQLSTATE 23000, Error 2601"));
}

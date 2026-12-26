//! T3-P5A: transactional `apply_up` against a recording, failure-injecting
//! fake [`DbSession`]. Live paths are opt-in (`--features live-tests` plus
//! `TSQL_TEST_DATABASE_URL` pointing at a DISPOSABLE SQL Server 2017
//! database).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::{Stream, stream};
use tsql_util_tool_v2::data::bundle::{BundleManifest, BundleRole};
use tsql_util_tool_v2::data::manifest::{SnapshotFormat, SnapshotMode};
use tsql_util_tool_v2::data::plan::{
    AuditClock, DataPlan, PlannedOp, SnapshotRef, SoftDeletePolicy, Stamp, TablePolicy,
};
use tsql_util_tool_v2::data::snapshot::{TypedRow, TypedValue};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::plan::VersionTarget;
use tsql_util_tool_v2::migration::runner::{apply_schema_down, apply_schema_up};
use tsql_util_tool_v2::migration::{
    AttemptReport, Counts, MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta,
    RollbackKind, apply_up, discover_migrations, read_migration, write_bundle,
};
use tsql_util_tool_v2::usecases::migrate::{
    TrackerState, preview_to_version_with_session, run_to_version_with_session,
};

// ---------------------------------------------------------------------------
// Fake session: models live tables, the tracker/history rows and session
// temp stage tables, with failure injection at the Nth call.
// ---------------------------------------------------------------------------

type RowMap = BTreeMap<String, DbValue>;

#[derive(Clone, Debug, PartialEq, Default)]
struct FakeTable {
    /// Key columns used to match rows, as configured by the table policy.
    keys: Vec<String>,
    /// Identity column names (drives the runner's IDENTITY_INSERT wrap).
    identity: Vec<String>,
    /// Live column names (serves the sys.columns metadata query).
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
    /// Applied versions recorded in the tracker table.
    applied: Vec<String>,
    /// Rows appended to the history table.
    history: Vec<HistoryLite>,
    /// Session temp stage tables.
    stage: BTreeMap<String, Vec<RowMap>>,
    /// Checksum recorded per applied version (the read side of
    /// `read_applied`).
    tracker_checksums: BTreeMap<String, String>,
}

struct FakeSession {
    /// Every attempted call, in order: (sql, bound params).
    calls: Vec<(String, Vec<DbValue>)>,
    /// SQL text of every `query` call, in order (query-vs-execute evidence).
    queried: Vec<String>,
    /// When set, the call with this 0-based index fails.
    fail_at: Option<usize>,
    /// Optional hook run when the applock SQL is seen, before the lock is
    /// answered: models a racing writer that committed while this runner
    /// waited for the lock. It receives the committed model; its change
    /// is mirrored into the open transaction, so the in-lock re-checks
    /// see it and it survives this runner's rollback.
    applock_hook: Option<Box<dyn FnOnce(&mut DbModel) + Send>>,
    /// Committed state.
    committed: DbModel,
    /// Transaction buffer; writes inside the transaction land here.
    pending: Option<DbModel>,
    /// Table currently in IDENTITY_INSERT ON state.
    identity_insert: Option<String>,
    /// Tracker table existence for the read-only preview probe (T7-P3C):
    /// `Some(id)` = the tracker exists, `None` = fresh target.
    tracker_object_id: Option<i64>,
    /// When set (T7-P3C), a racing actor's second row appears in the
    /// tracker once `trigger` is applied: models a tracker that changes
    /// between the steps of a confirmed range run.
    tracker_race: Option<(String, String)>,
}

impl FakeSession {
    fn new(model: DbModel) -> Self {
        Self {
            calls: Vec::new(),
            queried: Vec::new(),
            fail_at: None,
            applock_hook: None,
            committed: model,
            pending: None,
            identity_insert: None,
            tracker_object_id: None,
            tracker_race: None,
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
        // Mirrors the live session: transaction control is one plain batch.
        self.execute_batch("SET XACT_ABORT ON; BEGIN TRANSACTION")
            .await
    }

    async fn execute(&mut self, sql: &str, params: &[DbValue]) -> Result<u64, ToolError> {
        self.record(sql, params)?;
        let upper = sql.to_ascii_uppercase();

        if sql.contains("SET XACT_ABORT ON") && sql.contains("BEGIN TRANSACTION") {
            // Transaction control as one plain batch, the way the live
            // session sends it.
            if self.pending.is_some() {
                return Err(ToolError::Db("transaction already active".into()));
            }
            self.pending = Some(self.committed.clone());
            return Ok(0);
        }

        if sql.starts_with("IF @@TRANCOUNT <> 1 THROW 51000") {
            // The schema runner's boundary guard: the fake keeps the
            // transaction the runner opened.
            return Ok(0);
        }

        if upper.starts_with("IF ") {
            // Idempotent tracking-schema DDL guards (ensure_tracking_schema
            // of the range runner, T7-P3C): nothing to model.
            return Ok(0);
        }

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
            } else if let Some(table) = rest.strip_suffix(" OFF") {
                if self.identity_insert.as_deref() == Some(table.trim()) {
                    self.identity_insert = None;
                }
            }
            return Ok(0);
        }

        if sql.starts_with("INSERT INTO dbo.__migrations") {
            // record_applied: bound (version, name, checksum, checksum_kind).
            let model = self.active_model();
            let version = text_of(&params[0]);
            model.applied.push(version.clone());
            model.tracker_checksums.insert(version, text_of(&params[2]));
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
            // Target INSERT ... SELECT from #stage_upserts WHERE NOT EXISTS.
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
                // Soft-delete UPDATE limited to the staged removed keys.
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
                // Upsert UPDATE: overlay every staged column on matched rows.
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

        if upper.starts_with("DELETE FROM ") {
            // Tracker-row removal after a successful down; data rows are
            // never DELETE targets.
            let rest = &sql["DELETE FROM ".len()..];
            let table = rest.split(" WHERE ").next().unwrap_or_default().trim();
            if table != "dbo.__migrations" {
                return Err(ToolError::Db(format!(
                    "fake: unexpected DELETE target {table}"
                )));
            }
            let version = text_of(&params[0]);
            let model = self.active_model();
            let before = model.applied.len();
            model.applied.retain(|v| *v != version);
            return Ok((before - model.applied.len()) as u64);
        }

        if upper.starts_with("CREATE TABLE ") || upper.starts_with("DROP TABLE ") {
            // Plain DDL of a schema-migration script (staging tables are
            // handled above); nothing to model.
            return Ok(0);
        }

        Err(ToolError::Db(format!("fake: unhandled statement: {sql}")))
    }

    async fn query(&mut self, sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        self.record(sql, params)?;
        self.queried.push(sql.to_string());

        if sql.contains("sp_getapplock") {
            // A racing writer may have acted while this runner waited for
            // the lock: the hook's change is committed state, visible to
            // the in-lock re-checks inside this transaction and still
            // there after its rollback.
            if let Some(hook) = self.applock_hook.take() {
                hook(&mut self.committed);
                if let Some(pending) = &mut self.pending {
                    *pending = self.committed.clone();
                }
            }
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

        if sql.starts_with("SELECT OBJECT_ID(@P1) AS tracker_id") {
            // Read-only preview probe (T7-P3C): does the tracker exist?
            return Ok(vec![DbRow {
                columns: vec!["tracker_id".to_string()],
                values: vec![match self.tracker_object_id {
                    Some(id) => DbValue::I64(id),
                    None => DbValue::Null,
                }],
            }]);
        }

        if sql.starts_with(
            "SELECT version, name, applied_at, checksum, checksum_kind FROM dbo.__migrations",
        ) {
            // read_applied (T7-P3C range runs), with an optional
            // between-steps race: once `trigger` is applied, a foreign
            // `inject` version appears in the tracker.
            if let Some((trigger, inject)) = self.tracker_race.clone()
                && self.committed.applied.iter().any(|v| *v == trigger)
                && !self.committed.applied.iter().any(|v| *v == inject)
            {
                self.committed.applied.push(inject);
            }
            let model = self.visible_model();
            let mut versions = model.applied.clone();
            versions.sort();
            return Ok(versions
                .iter()
                .map(|version| DbRow {
                    columns: vec![
                        "version".to_string(),
                        "name".to_string(),
                        "applied_at".to_string(),
                        "checksum".to_string(),
                        "checksum_kind".to_string(),
                    ],
                    values: vec![
                        DbValue::Text(version.clone()),
                        DbValue::Text(format!("row-{version}")),
                        DbValue::Text("2026-12-26T00:00:00".to_string()),
                        DbValue::Text(
                            model
                                .tracker_checksums
                                .get(version)
                                .cloned()
                                .unwrap_or_default(),
                        ),
                        DbValue::Text("legacy-up".to_string()),
                    ],
                })
                .collect());
        }

        if sql.starts_with("SELECT 1 FROM dbo.__migrations") && sql.contains("version > @P1") {
            // In-lock expected-next guard (T7-P3C): is any newer version
            // already applied?
            let version = text_of(&params[0]);
            if self.visible_model().applied.iter().any(|v| *v > version) {
                return Ok(vec![DbRow {
                    columns: vec!["ahead".to_string()],
                    values: vec![DbValue::I64(1)],
                }]);
            }
            return Ok(Vec::new());
        }

        if sql.starts_with("SELECT 1 FROM dbo.__migrations") {
            let version = text_of(&params[0]);
            if self.visible_model().applied.iter().any(|v| *v == version) {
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
// Fixtures: a genuine three-op bundle (insert, update, soft-delete) written
// by the real bundle writer, and a matching project config.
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

/// Insert + update only: the plan removes zero keys, so the bundle
/// writer publishes the removed-keys sidecar empty — carrying its
/// synthetic `_row` stub column — and no soft-delete UPDATE is generated.
fn zero_removed_plan() -> DataPlan {
    DataPlan {
        table: "dbo.Gizmo".to_string(),
        before: Some(snapshot_ref(&"b".repeat(64), 2)),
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

fn bundle_and_config() -> (MigrationBundle, MigrationConfig) {
    // Unique per call: tests run in parallel and each builds its own bundle.
    static BUNDLE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = BUNDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("t3p5a-bundle-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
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

/// Bundle written from an arbitrary plan (its own unique temp directory:
/// tests run in parallel and each builds its own bundle).
fn bundle_for_plan(plan: &DataPlan) -> MigrationBundle {
    static PLAN_BUNDLE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = PLAN_BUNDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("t6p4c-bundle-{}-{seq}", std::process::id()));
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

/// One legacy schema-only migration file (no `.data` sidecars) for the
/// schema runner: a plain CREATE TABLE / DROP TABLE script pair.
fn schema_bundle() -> MigrationBundle {
    let root = std::env::temp_dir().join(format!("t6p2a-schema-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let path = root.join("20261216_130000_add_note.sql");
    fs::write(
        &path,
        "-- migrate:up\nCREATE TABLE dbo.Note (Id INT NOT NULL);\n\n-- migrate:down\nDROP TABLE dbo.Note;\n",
    )
    .unwrap();
    read_migration(&path).expect("read_migration")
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

/// Live table matching the bundle's before images, plus an unrelated row
/// (Id 99) that must never be touched.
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
        tracker_checksums: BTreeMap::new(),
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

fn phase_markers() -> Vec<(&'static str, fn(&str) -> bool)> {
    vec![
        ("preflight", |sql| {
            sql.starts_with("SELECT 1 FROM dbo.__migrations")
        }),
        ("lock", |sql| sql.contains("sp_getapplock")),
        ("stage", |sql| sql.starts_with("INSERT INTO #stage_upserts")),
        ("update", |sql| {
            sql.starts_with("UPDATE") && sql.contains("#stage_upserts")
        }),
        ("insert", |sql| sql.starts_with("INSERT INTO dbo.Gizmo")),
        ("soft_delete", |sql| {
            sql.starts_with("UPDATE") && sql.contains("#stage_removed_keys")
        }),
        ("tracker", |sql| {
            sql.starts_with("INSERT INTO dbo.__migrations")
        }),
        ("history", |sql| {
            sql.starts_with("INSERT INTO dbo.__migration_history")
        }),
        ("commit", |sql| sql == "COMMIT TRANSACTION"),
    ]
}

fn insert_call_index(probe: &FakeSession) -> usize {
    index_of(probe, |sql| sql.starts_with("INSERT INTO dbo.Gizmo"))
}

// ---------------------------------------------------------------------------
// Expected tests
// ---------------------------------------------------------------------------

/// A driver failure at any phase rolls everything back: no tracker row, no
/// history row, no data change; the failing phase is reported.
#[tokio::test]
async fn phase_failure_rolls_back() {
    let (bundle, cfg) = bundle_and_config();
    let mut probe = FakeSession::new(base_model());
    apply_up(&mut probe, &bundle, &cfg)
        .await
        .expect("baseline apply succeeds");

    for (phase, predicate) in phase_markers() {
        let index = probe
            .calls
            .iter()
            .position(|(sql, _)| predicate(sql))
            .unwrap_or_else(|| panic!("call for phase {phase} missing"));
        let mut session = FakeSession::new(base_model());
        session.fail_at = Some(index);
        let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
        assert_eq!(
            failure.report.phase, phase,
            "failure injected at call {index}"
        );
        assert_eq!(failure.report.error_category, Some("db".to_string()));
        assert!(
            !failure.report.run_id.is_empty() && !failure.report.version.is_empty(),
            "failure keeps the run id and version"
        );
        assert_eq!(
            session.committed,
            base_model(),
            "nothing committed after {phase} failure"
        );
        assert!(
            session.committed.applied.is_empty(),
            "no tracker row after {phase} failure"
        );
        assert!(
            session.committed.history.is_empty(),
            "no history row after {phase} failure"
        );
        if phase == "preflight" {
            assert!(
                session
                    .calls
                    .iter()
                    .all(|(sql, _)| !sql.contains("BEGIN TRANSACTION")),
                "preflight failure never opens a transaction"
            );
        } else {
            assert_eq!(
                session.calls.last().expect("calls").0,
                "ROLLBACK TRANSACTION",
                "rolled back after {phase} failure"
            );
        }
    }
}

/// The soft-delete UPDATE only touches removed keys; a live row added after
/// the snapshot is never deleted or deactivated, and no hard DELETE runs.
#[tokio::test]
async fn unrelated_live_row_not_deleted() {
    let (bundle, cfg) = bundle_and_config();
    let mut session = FakeSession::new(base_model());
    let report: AttemptReport = apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("apply succeeds");

    assert_eq!(report.phase, "commit");
    assert_eq!(report.version, "20261216_120000");
    assert_eq!(report.direction, "up");
    assert_eq!(
        report.counts,
        Counts {
            inserted: 1,
            updated: 1,
            soft_deleted: 1
        }
    );
    assert_eq!(report.error_category, None);

    let gizmo = &session.committed.tables["dbo.Gizmo"];
    // Updated row took the after image.
    assert_eq!(
        gizmo.rows[0].get("Name"),
        Some(&DbValue::Text("alpha".to_string()))
    );
    // Removed key soft-deleted with the configured stamps.
    assert_eq!(
        gizmo.rows[1].get("RecordStatus"),
        Some(&DbValue::Text("D".to_string()))
    );
    assert_eq!(
        gizmo.rows[1].get("ModifiedBy"),
        Some(&DbValue::Text("migrator".to_string()))
    );
    // Unrelated live row: untouched, still active.
    assert_eq!(
        gizmo.rows[2].get("Name"),
        Some(&DbValue::Text("unrelated".to_string()))
    );
    assert_eq!(
        gizmo.rows[2].get("RecordStatus"),
        Some(&DbValue::Text("A".to_string()))
    );
    assert_eq!(gizmo.rows[2].get("ModifiedBy"), None);
    // New key inserted.
    assert!(
        gizmo
            .rows
            .iter()
            .any(|r| r.get("Id") == Some(&DbValue::I64(30)))
    );

    // Never a hard DELETE.
    assert!(
        session
            .calls
            .iter()
            .all(|(sql, _)| !sql.to_ascii_uppercase().starts_with("DELETE"))
    );

    // Tracker and success-history rows were written.
    assert_eq!(
        session.committed.applied,
        vec!["20261216_120000".to_string()]
    );
    assert_eq!(session.committed.history.len(), 1);
    let history = &session.committed.history[0];
    assert_eq!(history.direction, "up");
    assert_eq!(history.outcome, "succeeded");
    assert_eq!(history.version, "20261216_120000");
    assert_eq!(
        (history.inserted, history.updated, history.soft_deleted),
        (1, 1, 1)
    );
}

/// A bundle whose plan removes zero keys passes preflight against a live
/// table that has no `_row` column: the empty removed-keys sidecar is
/// skipped for the live-column check and the apply runs end to end — no
/// preflight error can name `_row`.
#[tokio::test]
async fn zero_removed_keys_bundle_passes_preflight_without_row_column() {
    let bundle = bundle_for_plan(&zero_removed_plan());
    let cfg = test_config();

    // Both sides are honest: the bundle carries an empty removed-keys
    // sidecar (row count zero across its part files), and the live table
    // has no `_row` column.
    let data_dir = bundle
        .sidecars
        .first()
        .and_then(|sidecar| sidecar.parent())
        .expect("sidecar data directory");
    let manifest: BundleManifest =
        toml::from_str(&fs::read_to_string(data_dir.join("manifest.toml")).expect("manifest file"))
            .expect("manifest parses");
    assert_eq!(manifest.role_row_count(BundleRole::RemovedKeys), 0);
    let mut session = FakeSession::new(base_model());
    let live_columns = &session.committed.tables["dbo.Gizmo"].columns;
    assert!(
        !live_columns.contains(&"_row".to_string()),
        "the live table has no _row column"
    );

    let report: AttemptReport = apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("zero-removed-keys bundle applies without a live _row column");
    assert_eq!(report.phase, "commit");
    assert_eq!(report.error_category, None);
    assert_eq!(
        report.counts,
        Counts {
            inserted: 1,
            updated: 1,
            soft_deleted: 0
        }
    );
    assert_eq!(session.committed.applied, vec![report.version.clone()]);
    let gizmo = &session.committed.tables["dbo.Gizmo"];
    assert_eq!(
        gizmo.rows[0].get("Name"),
        Some(&DbValue::Text("alpha".to_string()))
    );
    assert!(
        gizmo
            .rows
            .iter()
            .any(|r| r.get("Id") == Some(&DbValue::I64(30))),
        "the new key was inserted"
    );
}

/// A bundle WITH removed keys keeps the strict live-column check: when
/// the removed key column is absent from the live table, preflight is
/// refused with the existing message shape, before any write.
#[tokio::test]
async fn removed_keys_with_missing_live_column_still_refused() {
    let bundle = bundle_for_plan(&test_plan());
    let cfg = test_config();

    // The live table exists but does not carry the removed key column.
    let mut model = base_model();
    let table = model.tables.get_mut("dbo.Gizmo").expect("fixture table");
    table.columns.retain(|column| column != "Id");
    table.identity.clear();
    let mut session = FakeSession::new(model);

    let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "preflight");
    assert_eq!(
        failure.report.error_category,
        Some("validation".to_string())
    );
    match &failure.source {
        ToolError::Validation(message) => {
            assert_eq!(message, "table dbo.Gizmo has no column Id");
        }
        other => panic!("expected a validation refusal, got {other:?}"),
    }

    // Refused before any write: no transaction, no DML, no rows touched.
    for (sql, _) in &session.calls {
        let upper = sql.to_ascii_uppercase();
        assert!(
            !upper.contains("BEGIN")
                && !upper.contains("INSERT")
                && !upper.contains("UPDATE")
                && !upper.contains("CREATE")
                && !upper.contains("EXEC"),
            "preflight must not write, saw: {sql}"
        );
    }
    assert!(session.committed.applied.is_empty());
    assert!(session.committed.history.is_empty());
    let gizmo = &session.committed.tables["dbo.Gizmo"];
    assert!(
        gizmo
            .rows
            .iter()
            .all(|row| row.get("RecordStatus") == Some(&DbValue::Text("A".to_string()))),
        "no row was soft-deleted by the refused apply"
    );
}

/// A live row that drifted from the bundle's before image fails preflight
/// before any write: no transaction, no DML, no tracker/history row.
#[tokio::test]
async fn stale_before_snapshot_fails_without_writes() {
    let (bundle, cfg) = bundle_and_config();
    let mut model = base_model();
    model
        .tables
        .get_mut("dbo.Gizmo")
        .expect("fixture table")
        .rows[0]
        .insert("Name".to_string(), DbValue::Text("tampered".to_string()));
    let expected = model.clone();

    let mut session = FakeSession::new(model);
    let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "preflight");
    assert_eq!(
        failure.report.error_category,
        Some("validation".to_string())
    );

    for (sql, _) in &session.calls {
        let upper = sql.to_ascii_uppercase();
        assert!(
            !upper.contains("BEGIN")
                && !upper.contains("INSERT")
                && !upper.contains("UPDATE")
                && !upper.contains("CREATE")
                && !upper.contains("EXEC"),
            "preflight must not write, saw: {sql}"
        );
    }
    assert_eq!(session.committed, expected, "live data unchanged");
    assert!(session.committed.applied.is_empty());
    assert!(session.committed.history.is_empty());
}

/// A version applied by another runner while this one waited for the
/// application lock is refused by the in-lock re-check: phase `preflight`,
/// no DML, and the re-check itself reads the tracker under
/// `WITH (UPDLOCK, HOLDLOCK)`.
#[tokio::test]
async fn version_applied_while_waiting_is_refused() {
    let (bundle, cfg) = bundle_and_config();

    // A first runner applies the version.
    let mut first = FakeSession::new(base_model());
    let applied = apply_up(&mut first, &bundle, &cfg)
        .await
        .expect("first apply");
    assert_eq!(applied.phase, "commit");

    // A second runner passes preflight (the version is not applied yet on
    // its snapshot); the racing apply commits while it waits for the lock.
    let version = applied.version.clone();
    let refused_message = format!("migration {version} is already applied; rerun refused");
    let mut session = FakeSession::new(base_model());
    session.applock_hook = Some(Box::new(move |model: &mut DbModel| {
        model.applied.push(version);
    }));
    let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "preflight");
    assert_eq!(
        failure.report.error_category,
        Some("validation".to_string())
    );
    match &failure.source {
        ToolError::Validation(message) => assert_eq!(message, &refused_message),
        other => panic!("expected a validation refusal, got {other:?}"),
    }

    // The applied-version re-check ran under the row lock, inside the
    // application lock.
    assert!(
        session
            .calls
            .iter()
            .any(|(sql, _)| sql
                .starts_with("SELECT 1 FROM dbo.__migrations WITH (UPDLOCK, HOLDLOCK)")),
        "the in-lock applied-version re-check carries WITH (UPDLOCK, HOLDLOCK)"
    );

    // Refused before any DML: no data write, no tracker or history write of
    // this run, and the racing apply's tracker row survives the rollback.
    assert!(
        session.calls.iter().all(|(sql, _)| {
            !(sql.starts_with("UPDATE")
                || sql.starts_with("INSERT INTO dbo.Gizmo")
                || sql.starts_with("INSERT INTO dbo.__migrations")
                || sql.starts_with("INSERT INTO dbo.__migration_history"))
        }),
        "no DML ran before the refusal"
    );
    assert_eq!(
        session.committed.tables,
        base_model().tables,
        "no data change was committed"
    );
    assert_eq!(
        session.committed.applied,
        vec![applied.version.clone()],
        "only the racing apply's tracker row remains"
    );
    assert!(session.committed.history.is_empty());
    assert_eq!(
        session.calls.last().expect("calls").0,
        "ROLLBACK TRANSACTION"
    );
}

/// A live row changed by another writer after this runner's preflight is
/// caught by the in-lock re-check: phase `preflight`, no DML, and the
/// writer's value is still the live value afterwards.
#[tokio::test]
async fn row_changed_after_preflight_is_refused() {
    let (bundle, cfg) = bundle_and_config();
    let mut session = FakeSession::new(base_model());

    // The racing writer changes the updated row's Name while this runner
    // waits for the lock (preflight already passed on the old value).
    session.applock_hook = Some(Box::new(|model: &mut DbModel| {
        let table = model.tables.get_mut("dbo.Gizmo").expect("fixture table");
        let row = table
            .rows
            .iter_mut()
            .find(|r| r.get("Id") == Some(&DbValue::I64(10)))
            .expect("updated row");
        row.insert(
            "Name".to_string(),
            DbValue::Text("racing-writer".to_string()),
        );
    }));

    let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "preflight");
    assert_eq!(
        failure.report.error_category,
        Some("validation".to_string())
    );
    match &failure.source {
        // Table and column names only; never the row values.
        ToolError::Validation(message) => assert_eq!(
            message,
            "table dbo.Gizmo: column Name no longer equals the snapshot before-image"
        ),
        other => panic!("expected a validation refusal, got {other:?}"),
    }

    // No DML ran: the racing writer's value is still the live value.
    assert!(
        session.calls.iter().all(|(sql, _)| {
            !(sql.starts_with("UPDATE") || sql.starts_with("INSERT INTO dbo.Gizmo"))
        }),
        "no DML ran before the refusal"
    );
    let gizmo = &session.committed.tables["dbo.Gizmo"];
    assert_eq!(
        gizmo.rows[0].get("Name"),
        Some(&DbValue::Text("racing-writer".to_string())),
        "the racing writer's value survived; nothing was overwritten"
    );
    assert!(session.committed.applied.is_empty());
    assert!(session.committed.history.is_empty());
    assert_eq!(
        session.calls.last().expect("calls").0,
        "ROLLBACK TRANSACTION"
    );
}

/// IDENTITY_INSERT is turned OFF after a failed insert and rollback, so the
/// session stays usable.
#[tokio::test]
async fn identity_insert_cleanup_after_rollback() {
    let (bundle, cfg) = bundle_and_config();
    let mut probe = FakeSession::new(base_model());
    apply_up(&mut probe, &bundle, &cfg)
        .await
        .expect("probe run");
    let insert_index = insert_call_index(&probe);

    let mut session = FakeSession::new(base_model());
    session.fail_at = Some(insert_index);
    let failure = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "insert");
    assert_eq!(
        session.identity_insert, None,
        "IDENTITY_INSERT reset after rollback"
    );

    let on = index_of(&session, |sql| {
        sql.contains("IDENTITY_INSERT") && sql.ends_with("ON")
    });
    let off = index_of(&session, |sql| {
        sql.contains("IDENTITY_INSERT") && sql.ends_with("OFF")
    });
    assert!(on < insert_index, "IDENTITY_INSERT ON wraps the insert");
    assert!(
        off > insert_index,
        "IDENTITY_INSERT OFF after the failed insert"
    );
    assert_eq!(
        session.calls.last().expect("calls").0,
        "ROLLBACK TRANSACTION"
    );
    assert_eq!(session.committed, base_model());
}

/// An injected insert failure reports phase "insert" and applies nothing, a
/// retry on a fresh session succeeds, and rerunning the applied version is
/// refused before any DML.
#[tokio::test]
async fn rerun_is_idempotent() {
    let (bundle, cfg) = bundle_and_config();

    // (Per spec) injected insert failure -> phase "insert".
    let mut probe = FakeSession::new(base_model());
    apply_up(&mut probe, &bundle, &cfg)
        .await
        .expect("probe run");
    let insert_index = insert_call_index(&probe);
    let mut failed = FakeSession::new(base_model());
    failed.fail_at = Some(insert_index);
    let failure = apply_up(&mut failed, &bundle, &cfg).await.unwrap_err();
    assert_eq!(failure.report.phase, "insert");
    assert_eq!(
        failed.committed,
        base_model(),
        "failed attempt applied nothing"
    );

    // Retry on a fresh session succeeds.
    let mut session = FakeSession::new(base_model());
    let report = apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("retry applies");
    assert_eq!(report.phase, "commit");
    assert_eq!(session.committed.applied.len(), 1);

    // Rerunning the applied version is refused before any DML.
    let calls_before = session.calls.len();
    let refusal = apply_up(&mut session, &bundle, &cfg).await.unwrap_err();
    assert_eq!(refusal.report.phase, "preflight");
    assert_eq!(
        refusal.report.error_category,
        Some("validation".to_string())
    );
    assert_eq!(
        session.calls.len(),
        calls_before + 1,
        "refused rerun performs only the preflight applied-check"
    );
    assert!(
        session
            .calls
            .last()
            .expect("calls")
            .0
            .starts_with("SELECT 1 FROM dbo.__migrations")
    );
    assert_eq!(session.committed.applied.len(), 1, "no second tracker row");
    assert_eq!(session.committed.history.len(), 1, "no second history row");
}

/// Transaction control, the staging DDL and the application lock travel
/// the way a live session needs them: `begin` is one plain batch carrying
/// XACT_ABORT, the stage tables are created through the batch path, and
/// the applock result code is read through `query`.
#[tokio::test]
async fn transaction_and_lock_sql_travel_as_batches() {
    let (bundle, cfg) = bundle_and_config();
    let mut session = FakeSession::new(base_model());
    apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("apply succeeds");

    assert!(
        session.calls.iter().any(|(sql, params)| {
            sql.contains("SET XACT_ABORT ON")
                && sql.contains("BEGIN TRANSACTION")
                && params.is_empty()
        }),
        "begin is one plain batch: SET XACT_ABORT ON; BEGIN TRANSACTION"
    );
    assert!(
        session.calls.iter().any(
            |(sql, params)| sql.starts_with("CREATE TABLE #stage_upserts") && params.is_empty()
        ),
        "the staging DDL is a plain batch in a successful run"
    );
    assert!(
        session
            .queried
            .iter()
            .any(|sql| sql.contains("DECLARE @r int") && sql.contains("SELECT @r AS result")),
        "the applock result is captured through query"
    );
}

/// The schema paths run the script as plain batches and then verify the
/// script left the transaction boundary intact — after the script, before
/// the tracker write (up) and the tracker removal (down).
#[tokio::test]
async fn schema_paths_check_the_transaction_boundary_before_the_tracker() {
    let bundle = schema_bundle();
    let cfg = test_config();
    let mut session = FakeSession::new(DbModel::default());

    let up = apply_schema_up(&mut session, &bundle, &cfg)
        .await
        .expect("schema up applies");
    assert_eq!(up.phase, "commit");
    let up_calls = session.calls.len();

    let guard_index = |calls: &[(String, Vec<DbValue>)]| {
        calls
            .iter()
            .position(|(sql, _)| sql.starts_with("IF @@TRANCOUNT <> 1 THROW 51000"))
            .expect("the boundary guard runs")
    };
    let up_guard = guard_index(&session.calls[..up_calls]);
    assert!(
        session.calls[..up_guard]
            .iter()
            .any(|(sql, _)| sql.contains("CREATE TABLE dbo.Note")),
        "up: the guard runs after the script batch"
    );
    assert!(
        session.calls[..up_guard]
            .iter()
            .all(|(sql, _)| !sql.starts_with("INSERT INTO dbo.__migrations")),
        "up: the guard runs before the tracker write"
    );

    let down = apply_schema_down(&mut session, &bundle, &cfg)
        .await
        .expect("schema down applies");
    assert_eq!(down.phase, "commit");

    let down_calls = &session.calls[up_calls..];
    let down_guard = guard_index(down_calls);
    assert!(
        down_calls[..down_guard]
            .iter()
            .any(|(sql, _)| sql.contains("DROP TABLE dbo.Note")),
        "down: the guard runs after the script batch"
    );
    assert!(
        down_calls[..down_guard]
            .iter()
            .all(|(sql, _)| !sql.starts_with("DELETE FROM dbo.__migrations")),
        "down: the guard runs before the tracker removal"
    );
}

// ---------------------------------------------------------------------------
// Live (opt-in) tests
// ---------------------------------------------------------------------------

#[cfg(feature = "live-tests")]
mod live {
    use super::*;
    use tsql_util_tool_v2::db::{SqlServerConfig, connect_sqlserver};
    use tsql_util_tool_v2::migration::ensure_tracking_schema;

    fn live_config() -> Result<SqlServerConfig, String> {
        let url = std::env::var("TSQL_TEST_DATABASE_URL")
            .map_err(|_| "TSQL_TEST_DATABASE_URL not set".to_string())?;
        SqlServerConfig::from_connection_string(&url)
            .map_err(|e| format!("invalid TSQL_TEST_DATABASE_URL: {e}"))
    }

    /// Two sessions apply the same bundle concurrently; the exclusive
    /// application lock lets exactly one win, the loser rolls back without
    /// writing anything.
    #[tokio::test]
    async fn concurrent_apply_only_one_wins() {
        let Ok(scfg) = live_config() else {
            eprintln!("TSQL_TEST_DATABASE_URL not set; skipping live test");
            return;
        };
        let (bundle, cfg) = bundle_and_config();

        let mut a = connect_sqlserver(&scfg).await.expect("connect a");
        for sql in [
            "IF OBJECT_ID('dbo.Gizmo') IS NOT NULL DROP TABLE dbo.Gizmo",
            "IF OBJECT_ID('dbo.__migrations') IS NOT NULL DROP TABLE dbo.__migrations",
            "IF OBJECT_ID('dbo.__migration_history') IS NOT NULL DROP TABLE dbo.__migration_history",
        ] {
            a.execute(sql, &[]).await.expect("cleanup");
        }
        a.execute(
            "CREATE TABLE dbo.Gizmo (Id BIGINT NOT NULL, Name NVARCHAR(200) NULL, \
             RecordStatus NVARCHAR(10) NULL, ModifiedBy NVARCHAR(128) NULL, ModifiedOn DATETIME2 NULL)",
            &[],
        )
        .await
        .expect("create table");
        for (id, name) in [(10i64, "old-alpha"), (20, "beta"), (99, "unrelated")] {
            a.execute(
                "INSERT INTO dbo.Gizmo (Id, Name, RecordStatus) VALUES (@P1, @P2, @P3)",
                &[
                    DbValue::I64(id),
                    DbValue::Text(name.to_string()),
                    DbValue::Text("A".to_string()),
                ],
            )
            .await
            .expect("seed");
        }
        ensure_tracking_schema(&mut a, &cfg)
            .await
            .expect("tracking schema");

        let mut b = connect_sqlserver(&scfg).await.expect("connect b");
        let attempt_a = apply_up(&mut a, &bundle, &cfg);
        let attempt_b = apply_up(&mut b, &bundle, &cfg);
        let (attempt_a, attempt_b) = tokio::join!(attempt_a, attempt_b);

        let winners = usize::from(attempt_a.is_ok()) + usize::from(attempt_b.is_ok());
        assert_eq!(winners, 1, "exactly one concurrent apply wins");

        let loser = match (attempt_a, attempt_b) {
            (Ok(_), Err(failure)) | (Err(failure), Ok(_)) => failure,
            _ => panic!("expected exactly one winner"),
        };
        assert!(
            loser.report.phase == "lock" || loser.report.phase == "preflight",
            "loser failed before any DML, phase was {}",
            loser.report.phase
        );

        // The winner's changes are committed, the unrelated row untouched.
        let rows = a
            .query(
                "SELECT Id, Name, RecordStatus FROM dbo.Gizmo ORDER BY Id",
                &[],
            )
            .await
            .expect("read back");
        let row_text = |id: i64| {
            rows.iter()
                .find(|r| matches!(r.get("Id"), Some(DbValue::I64(n)) if *n == id))
                .and_then(|r| match r.get("RecordStatus") {
                    Some(DbValue::Text(s)) => Some(s.clone()),
                    _ => None,
                })
        };
        assert_eq!(
            row_text(20).as_deref(),
            Some("D"),
            "removed key soft-deleted"
        );
        assert_eq!(
            row_text(99).as_deref(),
            Some("A"),
            "unrelated live row untouched"
        );
        assert!(
            rows.iter()
                .any(|r| matches!(r.get("Id"), Some(DbValue::I64(30))))
        );

        let applied = a
            .query(
                "SELECT version FROM dbo.__migrations WHERE version = @P1",
                &[DbValue::Text("20261216_120000".to_string())],
            )
            .await
            .expect("tracker read");
        assert_eq!(applied.len(), 1, "exactly one applied row");
    }
}

// ---------------------------------------------------------------------------
// T7-P3C: range preview / run-to-version against the fake tracker
// ---------------------------------------------------------------------------

const RP1: &str = "20261226_010000";
const RP2: &str = "20261226_020000";
const RP3: &str = "20261226_030000";

/// A migration project with the given schema-only (legacy-format)
/// migrations: `(version, slug, up script, down script)`.
fn range_project(tag: &str, migrations: &[(&str, &str, &str, &str)]) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("t7p3c-{tag}-{}-{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("migrations")).unwrap();
    fs::write(
        root.join("migrate.toml"),
        "tracking_schema = \"dbo\"\ntracking_table = \"__migrations\"\n\
         history_table = \"__migration_history\"\ndefault_author = \"migrator\"\n\
         [engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .unwrap();
    for (version, slug, up, down) in migrations {
        fs::write(
            root.join("migrations").join(format!("{version}_{slug}.sql")),
            format!("-- migrate:up\n{up}\n\n-- migrate:down\n{down}\n"),
        )
        .unwrap();
    }
    root
}

/// Recorded checksum of one project migration file.
fn checksum_of(project: &std::path::Path, version: &str) -> String {
    discover_migrations(&project.join("migrations"))
        .expect("discover migrations")
        .into_iter()
        .find(|bundle| {
            bundle
                .sql_path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(version))
        })
        .expect("migration file exists")
        .checksum
}

/// A fresh target (no tracker table) previews every file as pending and
/// creates nothing: the tracker probe is the one and only call, a query.
#[tokio::test]
async fn preview_creates_nothing() {
    let project = range_project(
        "fresh",
        &[
            (
                RP1,
                "first",
                "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeA;",
            ),
            (
                RP2,
                "second",
                "CREATE TABLE dbo.RangeB (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeB;",
            ),
        ],
    );
    let mut session = FakeSession::new(base_model());
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP2.to_string()),
    )
    .await
    .expect("preview");
    assert_eq!(preview.tracker_state, TrackerState::FreshTarget);
    let plan = preview.plan.expect("fresh target plans every file");
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].version, RP1);
    assert_eq!(plan.steps[1].version, RP2);
    assert!(plan.applied_before.is_empty());
    // Read-only: the tracker probe was the only call, and it is a query.
    assert_eq!(session.calls.len(), 1);
    assert!(session.calls[0].0.starts_with("SELECT OBJECT_ID"));
}

/// An unreachable or unreadable tracker is reported unavailable and no
/// plan is built — unknown is never treated as an empty tracker.
#[tokio::test]
async fn preview_unavailable_tracker_does_not_plan() {
    let project = range_project(
        "unavail",
        &[(
            RP1,
            "first",
            "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
            "DROP TABLE dbo.RangeA;",
        )],
    );
    let mut session = FakeSession::new(base_model());
    session.fail_at = Some(0); // the tracker probe itself fails
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP1.to_string()),
    )
    .await
    .expect("preview still renders");
    match &preview.tracker_state {
        TrackerState::Unavailable(reason) => assert!(reason.contains("injected failure")),
        other => panic!("expected Unavailable, got {other:?}"),
    }
    // No plan was built: the Err carries no blocks, it is simply absent.
    let blocks = preview.plan.expect_err("no plan without a tracker");
    assert!(blocks.is_empty());
    assert_eq!(session.calls.len(), 1);
}

/// A run refuses, with no writes, when the live state no longer matches
/// the confirmed plan.
#[tokio::test]
async fn run_refuses_when_plan_changed_since_preview() {
    let project = range_project(
        "changed",
        &[
            (
                RP1,
                "first",
                "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeA;",
            ),
            (
                RP2,
                "second",
                "CREATE TABLE dbo.RangeB (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeB;",
            ),
        ],
    );
    let mut session = FakeSession::new(base_model());
    session.tracker_object_id = Some(1);
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP2.to_string()),
    )
    .await
    .expect("preview");
    assert_eq!(preview.tracker_state, TrackerState::Known);
    assert_eq!(preview.plan.as_ref().expect("plan").steps.len(), 2);

    // Another actor applies RP1 between the preview and the run.
    session.committed.applied.push(RP1.to_string());
    session
        .committed
        .tracker_checksums
        .insert(RP1.to_string(), checksum_of(&project, RP1));

    let refusal = run_to_version_with_session(&mut session, &preview)
        .await
        .expect_err("refused");
    match refusal {
        ToolError::Validation(message) => assert!(message.contains("changed since preview")),
        other => panic!("expected a validation refusal, got {other:?}"),
    }
    // No migration ran: only the foreign tracker row exists, no history.
    assert_eq!(session.committed.applied, vec![RP1.to_string()]);
    assert!(session.committed.history.is_empty());
}

/// The run stops — never re-plans — when the tracker changes between
/// steps: the committed prefix and the never-attempted step are reported.
#[tokio::test]
async fn run_stops_when_tracker_changes_between_steps() {
    let project = range_project(
        "between",
        &[
            (
                RP1,
                "first",
                "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeA;",
            ),
            (
                RP2,
                "second",
                "CREATE TABLE dbo.RangeB (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeB;",
            ),
        ],
    );
    let mut session = FakeSession::new(base_model());
    session.tracker_object_id = Some(1);
    // A racing actor applies a foreign newer version once RP1 is applied.
    session.tracker_race = Some((RP1.to_string(), "20261226_235959_foreign".to_string()));
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP2.to_string()),
    )
    .await
    .expect("preview");
    let report = run_to_version_with_session(&mut session, &preview)
        .await
        .expect("range run");
    // RP1 committed before the change; RP2 was stopped at its preflight
    // (empty run id: no attempt was made) and stays remaining.
    assert_eq!(report.committed, vec![RP1.to_string()]);
    let (version, phase, run_id) = report.failed.expect("stopped before RP2");
    assert_eq!(version, RP2);
    assert_eq!(phase, "preflight");
    assert_eq!(run_id, "", "no attempt was made");
    assert_eq!(report.remaining, vec![RP2.to_string()]);
    // The run never re-planned: the foreign row is still there and RP2
    // was never executed.
    assert_eq!(
        session.committed.applied,
        vec![RP1.to_string(), "20261226_235959_foreign".to_string()]
    );
}

/// Inside the lock, an up step refuses at preflight when a newer
/// version was applied while the runner waited for the lock.
#[tokio::test]
async fn in_lock_up_refuses_when_later_version_applied() {
    let project = range_project(
        "lockup",
        &[
            (
                RP1,
                "first",
                "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeA;",
            ),
            (
                RP2,
                "second",
                "CREATE TABLE dbo.RangeB (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeB;",
            ),
        ],
    );
    let mut session = FakeSession::new(base_model());
    session.tracker_object_id = Some(1);
    // A racing actor applies a newer version while the first step waits
    // for the application lock.
    session.applock_hook = Some(Box::new(|model| {
        model.applied.push("20261226_235959_racing".to_string());
    }));
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP2.to_string()),
    )
    .await
    .expect("preview");
    let report = run_to_version_with_session(&mut session, &preview)
        .await
        .expect("range run");
    assert!(report.committed.is_empty());
    let (version, phase, run_id) = report.failed.expect("in-lock refusal");
    assert_eq!(version, RP1);
    assert_eq!(phase, "preflight");
    assert!(!run_id.is_empty(), "an attempt was made and recorded");
    assert_eq!(report.remaining, vec![RP2.to_string()]);
    // The racing row survived the rollback; nothing of ours committed —
    // only the concise `failed` history row of the diagnostics contract.
    assert_eq!(
        session.committed.applied,
        vec!["20261226_235959_racing".to_string()]
    );
    assert_eq!(session.committed.history.len(), 1);
    assert_eq!(session.committed.history[0].outcome, "failed");
    assert_eq!(session.committed.history[0].version, RP1);
}

/// A failing middle step reports the committed prefix, the failing step
/// (with phase and run id) and the steps never attempted.
#[tokio::test]
async fn partial_failure_reports_committed_failed_remaining() {
    let project = range_project(
        "partial",
        &[
            (
                RP1,
                "first",
                "CREATE TABLE dbo.RangeA (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeA;",
            ),
            (
                RP2,
                "broken",
                "CREATE SYNONYM dbo.NoWay FOR dbo.Missing;",
                "DROP SYNONYM dbo.NoWay;",
            ),
            (
                RP3,
                "third",
                "CREATE TABLE dbo.RangeC (Id INT NOT NULL);",
                "DROP TABLE dbo.RangeC;",
            ),
        ],
    );
    let mut session = FakeSession::new(base_model());
    session.tracker_object_id = Some(1);
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::Through(RP3.to_string()),
    )
    .await
    .expect("preview");
    let report = run_to_version_with_session(&mut session, &preview)
        .await
        .expect("range run");
    assert_eq!(report.committed, vec![RP1.to_string()]);
    let (version, phase, run_id) = report.failed.expect("failure reported");
    assert_eq!(version, RP2);
    // The script batch itself failed (the fake rejects the synonym DDL).
    assert_eq!(phase, "update");
    assert!(!run_id.is_empty());
    assert_eq!(report.remaining, vec![RP3.to_string()]);
    assert_eq!(session.committed.applied, vec![RP1.to_string()]);
}

//! Offline (fake-session) tests of `apply_down`: logical rollback of
//! up-inserted keys, exact restoration of prior values, and the
//! irreversible refusal that precedes every mutation.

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
use tsql_util_tool_v2::migration::plan::VersionTarget;
use tsql_util_tool_v2::migration::{
    AttemptReport, Counts, MigrationBundle, MigrationConfig, MigrationKind, MigrationMeta,
    RollbackKind, apply_down, apply_up, discover_migrations, read_migration, write_bundle,
};
use tsql_util_tool_v2::usecases::migrate::{
    TrackerState, preview_to_version_with_session, run_to_version_with_session,
};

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
    #[allow(dead_code)]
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

fn live_row_matches(row: &RowMap, keys: &[String], key_values: &[DbValue]) -> bool {
    keys.iter()
        .enumerate()
        .all(|(i, k)| row.get(k).cloned().as_ref() == Some(&key_values[i]))
}

/// Per-row bound UPDATE of one up-inserted key:
/// `UPDATE <table> SET c = @Pn, ... WHERE k = @Pm AND ...`
fn apply_row_update(model: &mut DbModel, sql: &str, params: &[DbValue]) -> u64 {
    let after = &sql["UPDATE ".len()..];
    let (table, rest) = after.split_once(" SET ").expect("row update SET");
    let (sets, predicate) = rest.split_once(" WHERE ").expect("row update WHERE");
    let key_pairs: Vec<(&str, usize)> = predicate
        .split(" AND ")
        .map(|p| {
            let (column, param) = p.split_once(" = ").expect("key predicate");
            let index = param
                .trim()
                .trim_start_matches("@P")
                .parse::<usize>()
                .expect("param index");
            (column.trim(), index)
        })
        .collect();
    let set_values: Vec<(String, DbValue)> = sets
        .split(", ")
        .filter_map(|pair| {
            let (column, expr) = pair.split_once(" = ")?;
            let value = match expr.trim() {
                "SYSUTCDATETIME()" | "SYSDATETIME()" => DbValue::Text("<server-time>".to_string()),
                param => {
                    let index = param
                        .trim()
                        .trim_start_matches("@P")
                        .parse::<usize>()
                        .expect("param index");
                    params[index - 1].clone()
                }
            };
            Some((column.trim().to_string(), value))
        })
        .collect();
    let table_def = model
        .tables
        .get_mut(table.trim())
        .expect("row update table exists");
    let mut affected = 0u64;
    for live_row in &mut table_def.rows {
        let matched = key_pairs
            .iter()
            .all(|(k, index)| live_row.get(*k).cloned().as_ref() == Some(&params[*index - 1]));
        if matched {
            for (column, value) in &set_values {
                live_row.insert(column.clone(), value.clone());
            }
            affected += 1;
        }
    }
    affected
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
            if !sql.contains(" FROM ") {
                // Per-row bound soft-delete of one up-inserted key.
                return Ok(apply_row_update(self.active_model(), sql, params));
            }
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
            if sql.contains("#stage_before") {
                // Down restore: overlay the staged before image on
                // matched rows.
                let model = self.active_model();
                let staged = model
                    .stage
                    .get("#stage_before")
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

        if upper.starts_with("IF OBJECT_ID('tempdb..#stage_before')") {
            // The down stage guard (T6 gate): a leftover staging table
            // from an earlier attempt is dropped before the stage DDL.
            self.active_model().stage.remove("#stage_before");
            return Ok(0);
        }

        if upper.starts_with("IF ") {
            // The schema runner's transaction boundary guard and the
            // idempotent tracking-schema DDL guards (T7-P3C range runs
            // call ensure_tracking_schema): nothing to model.
            return Ok(0);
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
                        DbValue::Text("2026-12-27T00:00:00".to_string()),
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
        // The apply/rollback runners never stream; keep the fake minimal.
        let _ = sql;
        let items: Vec<Result<DbRow, ToolError>> = Vec::new();
        Box::pin(stream::iter(items))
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

// ---------------------------------------------------------------------------
// Fixtures: genuine bundles written by the real bundle writer, and
// matching project configs.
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

/// Insert + update + soft-delete: the logical-rollback fixture.
fn logical_plan() -> DataPlan {
    DataPlan {
        table: "dbo.Gizmo".to_string(),
        before: Some(snapshot_ref(&"b".repeat(64), 3)),
        after: snapshot_ref(&"a".repeat(64), 3),
        ops: vec![
            // New key: inserted by the up migration.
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

/// Update-only with full status/audit columns: the exact-restore fixture.
fn exact_plan() -> DataPlan {
    DataPlan {
        table: "dbo.Exact".to_string(),
        before: Some(snapshot_ref(&"b".repeat(64), 2)),
        after: snapshot_ref(&"a".repeat(64), 2),
        ops: vec![PlannedOp::Update {
            key: vec![TypedValue::Int(10)],
            before_image: typed_row(&[
                ("Id", TypedValue::Int(10)),
                ("Name", TypedValue::Text("old-alpha".to_string())),
                ("RecordStatus", TypedValue::Text("A".to_string())),
                ("ModifiedBy", TypedValue::Text("prior-editor".to_string())),
                (
                    "ModifiedOn",
                    TypedValue::Text("2026-12-01T00:00:00Z".to_string()),
                ),
            ]),
            changes: vec![
                ("Name".to_string(), TypedValue::Text("alpha".to_string())),
                (
                    "RecordStatus".to_string(),
                    TypedValue::Text("B".to_string()),
                ),
                (
                    "ModifiedBy".to_string(),
                    TypedValue::Text("migrator".to_string()),
                ),
                (
                    "ModifiedOn".to_string(),
                    TypedValue::Text("2026-12-16T00:00:00Z".to_string()),
                ),
            ],
        }],
    }
}

fn gizmo_soft_delete() -> SoftDeletePolicy {
    SoftDeletePolicy {
        status_column: "RecordStatus".to_string(),
        deleted_value: "D".to_string(),
        created_by: "CreatedBy".to_string(),
        created_on: "CreatedOn".to_string(),
        modified_by: "ModifiedBy".to_string(),
        modified_on: "ModifiedOn".to_string(),
        actor: "migrator".to_string(),
        audit_clock: AuditClock::ServerUtc,
    }
}

fn config_with(table: &str, soft_delete: Option<SoftDeletePolicy>) -> MigrationConfig {
    MigrationConfig {
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        tracking_schema: "dbo".to_string(),
        tracking_table: "__migrations".to_string(),
        history_table: "__migration_history".to_string(),
        migrations_dir: PathBuf::from("migrations"),
        data_tables: vec![TablePolicy {
            table: table.to_string(),
            key_columns: vec!["Id".to_string()],
            collation: "SQL_Latin1_General_CP1_CI_AS".to_string(),
            soft_delete,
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
    // Unique per call: tests run in parallel and each builds its own bundle.
    static BUNDLE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = BUNDLE_SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("t3p6a-bundle-{}-{seq}", std::process::id()));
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
    let written = write_bundle(plan, &root, &meta).expect("write_bundle");
    read_migration(&written.sql_path).expect("read_migration")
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
fn logical_model() -> DbModel {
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

/// Live table for the exact fixture — a real table: no synthetic `_row`
/// column, because the runner skips the live-column check for the
/// bundle's empty removed-keys sidecar.
fn exact_model() -> DbModel {
    DbModel {
        tables: BTreeMap::from([(
            "dbo.Exact".to_string(),
            FakeTable {
                keys: vec!["Id".to_string()],
                identity: Vec::new(),
                columns: vec![
                    "Id".to_string(),
                    "Name".to_string(),
                    "RecordStatus".to_string(),
                    "ModifiedBy".to_string(),
                    "ModifiedOn".to_string(),
                ],
                rows: vec![
                    [
                        ("Id", DbValue::I64(10)),
                        ("Name", DbValue::Text("old-alpha".to_string())),
                        ("RecordStatus", DbValue::Text("A".to_string())),
                        ("ModifiedBy", DbValue::Text("prior-editor".to_string())),
                        (
                            "ModifiedOn",
                            DbValue::Text("2026-12-01T00:00:00Z".to_string()),
                        ),
                    ]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                    [
                        ("Id", DbValue::I64(99)),
                        ("Name", DbValue::Text("unrelated".to_string())),
                        ("RecordStatus", DbValue::Text("A".to_string())),
                    ]
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v))
                    .collect(),
                ],
            },
        )]),
        applied: Vec::new(),
        history: Vec::new(),
        stage: BTreeMap::new(),
        tracker_checksums: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// Expected tests
// ---------------------------------------------------------------------------

/// A logical down soft-deletes the keys the up migration inserted: the row
/// physically remains with the configured deleted status, creation audit
/// columns are never touched, the history row is visibly labeled
/// `logical`, and the tracker row is removed only after success.
#[tokio::test]
async fn new_insert_down_is_logical_only() {
    let bundle = bundle_for(&logical_plan());
    let cfg = config_with("dbo.Gizmo", Some(gizmo_soft_delete()));
    let mut session = FakeSession::new(logical_model());
    apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("up applies");

    let report: AttemptReport = apply_down(&mut session, &bundle, &cfg)
        .await
        .expect("down applies");
    assert_eq!(report.phase, "commit");
    assert_eq!(report.direction, "down");
    assert_eq!(
        report.counts,
        Counts {
            inserted: 0,
            updated: 2,
            soft_deleted: 1
        }
    );
    assert_eq!(report.error_category, None);

    let gizmo = &session.committed.tables["dbo.Gizmo"];
    // The up-inserted key physically remains, logically deleted.
    let row30 = gizmo
        .rows
        .iter()
        .find(|r| r.get("Id") == Some(&DbValue::I64(30)))
        .expect("inserted row still present after down");
    let status_after_down = text_of(row30.get("RecordStatus").expect("status column"));
    assert_eq!(status_after_down, "D");
    assert_eq!(
        row30.get("ModifiedBy"),
        Some(&DbValue::Text("migrator".to_string()))
    );
    assert_eq!(
        row30.get("Name"),
        Some(&DbValue::Text("gamma".to_string())),
        "down never rewrites non-status values of inserted rows"
    );

    // Creation audit columns are never touched by a down.
    assert!(
        session
            .calls
            .iter()
            .all(|(sql, _)| !sql.contains("CreatedBy") && !sql.contains("CreatedOn"))
    );

    // Never a physical delete of data rows: the only DELETE is the tracker row.
    for (sql, _) in &session.calls {
        if sql.to_ascii_uppercase().starts_with("DELETE") {
            assert!(
                sql.starts_with("DELETE FROM dbo.__migrations"),
                "unexpected DELETE: {sql}"
            );
        }
    }

    // Tracker row removed after success; history visibly labeled logical.
    assert!(
        session.committed.applied.is_empty(),
        "tracker row removed after down"
    );
    let history = session.committed.history.last().expect("down history row");
    assert_eq!(history.direction, "down");
    assert_eq!(history.outcome, "logical");
    assert_eq!(history.version, "20261216_120000");
    assert_eq!(
        (history.inserted, history.updated, history.soft_deleted),
        (0, 2, 1)
    );
}

/// An exact down restores the prior values of existing rows, including
/// status and audit columns, from the bundle's before image.
#[tokio::test]
async fn existing_update_down_restores_prior_values() {
    let bundle = bundle_for(&exact_plan());
    let cfg = config_with("dbo.Exact", Some(gizmo_soft_delete()));
    let mut session = FakeSession::new(exact_model());
    apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("up applies");
    // Sanity: the up really moved the values.
    assert_eq!(
        session.committed.tables["dbo.Exact"].rows[0].get("Name"),
        Some(&DbValue::Text("alpha".to_string()))
    );

    let report = apply_down(&mut session, &bundle, &cfg)
        .await
        .expect("down applies");
    assert_eq!(report.phase, "commit");
    assert_eq!(report.direction, "down");
    assert_eq!(
        report.counts,
        Counts {
            inserted: 0,
            updated: 1,
            soft_deleted: 0
        }
    );

    let row10 = &session.committed.tables["dbo.Exact"].rows[0];
    assert_eq!(
        row10.get("Name"),
        Some(&DbValue::Text("old-alpha".to_string()))
    );
    assert_eq!(
        row10.get("RecordStatus"),
        Some(&DbValue::Text("A".to_string()))
    );
    assert_eq!(
        row10.get("ModifiedBy"),
        Some(&DbValue::Text("prior-editor".to_string()))
    );
    assert_eq!(
        row10.get("ModifiedOn"),
        Some(&DbValue::Text("2026-12-01T00:00:00Z".to_string()))
    );

    // Unrelated row untouched.
    let row99 = &session.committed.tables["dbo.Exact"].rows[1];
    assert_eq!(
        row99.get("Name"),
        Some(&DbValue::Text("unrelated".to_string()))
    );
    assert_eq!(
        row99.get("RecordStatus"),
        Some(&DbValue::Text("A".to_string()))
    );

    // Exact down keeps the plain success label in history.
    let history = session.committed.history.last().expect("down history row");
    assert_eq!(history.direction, "down");
    assert_eq!(history.outcome, "succeeded");
    assert_eq!(history.updated, 1);
    // Tracker row removed after success.
    assert!(session.committed.applied.is_empty());
}

/// With no valid soft-delete policy for the up-inserted keys, the down is
/// irreversible and is refused in preflight: zero DB changes, tracker row
/// and history untouched.
#[tokio::test]
async fn irreversible_down_fails_before_mutation() {
    let bundle = bundle_for(&logical_plan());
    let up_cfg = config_with("dbo.Gizmo", Some(gizmo_soft_delete()));
    let mut session = FakeSession::new(logical_model());
    apply_up(&mut session, &bundle, &up_cfg)
        .await
        .expect("up applies");

    // Same bundle, but the project has no valid soft-delete policy: the
    // inserted keys cannot be logically reverted.
    let down_cfg = config_with("dbo.Gizmo", None);
    let calls_before = session.calls.len();
    let failure = apply_down(&mut session, &bundle, &down_cfg)
        .await
        .unwrap_err();
    assert_eq!(failure.report.phase, "preflight");
    assert_eq!(
        failure.report.error_category,
        Some("validation".to_string())
    );
    assert_eq!(failure.report.direction, "down");
    assert!(!failure.report.run_id.is_empty());

    // Refused before any mutation: only read-only preflight queries ran.
    for (sql, _) in &session.calls[calls_before..] {
        assert!(
            sql.starts_with("SELECT 1 FROM dbo.__migrations")
                || sql.starts_with("SELECT name, is_identity FROM sys.columns"),
            "preflight must not write, saw: {sql}"
        );
    }

    // Tracker row untouched, history untouched, data still in the up state.
    assert_eq!(
        session.committed.applied,
        vec!["20261216_120000".to_string()],
        "tracker row untouched by the refused down"
    );
    assert_eq!(session.committed.history.len(), 1);
    let gizmo = &session.committed.tables["dbo.Gizmo"];
    let row30 = gizmo
        .rows
        .iter()
        .find(|r| r.get("Id") == Some(&DbValue::I64(30)))
        .expect("inserted row still present");
    assert_eq!(
        row30.get("RecordStatus"),
        Some(&DbValue::Text("A".to_string())),
        "inserted row was not logically deleted by the refused down"
    );
    assert_eq!(
        gizmo.rows[0].get("Name"),
        Some(&DbValue::Text("alpha".to_string())),
        "updated row was not restored by the refused down"
    );
}

/// A row the up migration wrote that a later writer changed is caught by
/// the down path's in-lock re-check of the upserts sidecar: phase
/// `preflight`, nothing staged or restored, and the later writer's value
/// is still the live value.
#[tokio::test]
async fn rollback_refuses_rows_changed_since_apply() {
    let bundle = bundle_for(&logical_plan());
    let cfg = config_with("dbo.Gizmo", Some(gizmo_soft_delete()));
    let mut session = FakeSession::new(logical_model());
    apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("up applies");

    // A later writer changes a row the up migration upserted, directly
    // against the live table.
    let later_name = DbValue::Text("later-writer".to_string());
    {
        let table = session
            .committed
            .tables
            .get_mut("dbo.Gizmo")
            .expect("fixture table");
        let row = table
            .rows
            .iter_mut()
            .find(|r| r.get("Id") == Some(&DbValue::I64(10)))
            .expect("upserted row");
        row.insert("Name".to_string(), later_name.clone());
    }

    let calls_before = session.calls.len();
    let failure = apply_down(&mut session, &bundle, &cfg).await.unwrap_err();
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

    // Nothing was staged or restored: no DML of any kind ran after the
    // lock, and the transaction was rolled back.
    for (sql, _) in &session.calls[calls_before..] {
        assert!(
            !(sql.starts_with("UPDATE")
                || sql.starts_with("INSERT")
                || sql.starts_with("CREATE TABLE #stage")
                || sql.starts_with("DELETE")),
            "the refused down wrote nothing, saw: {sql}"
        );
    }
    assert_eq!(
        session.calls.last().expect("calls").0,
        "ROLLBACK TRANSACTION"
    );

    // The later writer's value is still the live value; the tracker row is
    // untouched by the refused down.
    let gizmo = &session.committed.tables["dbo.Gizmo"];
    let row10 = gizmo
        .rows
        .iter()
        .find(|r| r.get("Id") == Some(&DbValue::I64(10)))
        .expect("upserted row");
    assert_eq!(
        row10.get("Name"),
        Some(&later_name),
        "nothing was restored over the later writer's value"
    );
    assert_eq!(
        session.committed.applied,
        vec!["20261216_120000".to_string()],
        "tracker row untouched by the refused down"
    );
    assert_eq!(
        session.committed.history.len(),
        1,
        "no second history row by the refused down"
    );
}

// ---------------------------------------------------------------------------
// T7-P3C: confirmed range runs (revert-to) against the fake tracker
// ---------------------------------------------------------------------------

const RD1: &str = "20261227_010000";
const RD2: &str = "20261227_020000";
const RD3: &str = "20261227_030000";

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

/// Seed the fake tracker with the given applied versions, checksummed
/// from the project's files.
fn seed_tracker(session: &mut FakeSession, project: &std::path::Path, versions: &[&str]) {
    session.tracker_object_id = Some(1);
    for version in versions {
        session.committed.applied.push(version.to_string());
        session
            .committed
            .tracker_checksums
            .insert(version.to_string(), checksum_of(project, version));
    }
}

/// A revert-to plan runs its steps one at a time, newest first, through
/// the per-migration down runner; the tracker ends at the target.
#[tokio::test]
async fn revert_to_runs_steps_descending() {
    let project = range_project(
        "revert",
        &[
            (
                RD1,
                "first",
                "CREATE TABLE dbo.DownA (Id INT NOT NULL);",
                "DROP TABLE dbo.DownA;",
            ),
            (
                RD2,
                "second",
                "CREATE TABLE dbo.DownB (Id INT NOT NULL);",
                "DROP TABLE dbo.DownB;",
            ),
            (
                RD3,
                "third",
                "CREATE TABLE dbo.DownC (Id INT NOT NULL);",
                "DROP TABLE dbo.DownC;",
            ),
        ],
    );
    let mut session = FakeSession::new(DbModel::default());
    seed_tracker(&mut session, &project, &[RD1, RD2, RD3]);
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::RevertTo(RD1.to_string()),
    )
    .await
    .expect("preview");
    assert_eq!(preview.tracker_state, TrackerState::Known);
    let plan = preview.plan.as_ref().expect("revert plan");
    assert_eq!(
        plan.steps.iter().map(|s| s.version.as_str()).collect::<Vec<_>>(),
        vec![RD3, RD2]
    );
    let report = run_to_version_with_session(&mut session, &preview)
        .await
        .expect("range run");
    assert_eq!(report.committed, vec![RD3.to_string(), RD2.to_string()]);
    assert!(report.failed.is_none());
    assert!(report.remaining.is_empty());
    assert_eq!(session.committed.applied, vec![RD1.to_string()]);
}

/// Inside the lock, a down step refuses at preflight unless it is the
/// newest applied version: a racing newer version stops the revert
/// before any script batch runs.
#[tokio::test]
async fn in_lock_down_refuses_when_not_newest_applied() {
    let project = range_project(
        "lockdown",
        &[
            (
                RD1,
                "first",
                "CREATE TABLE dbo.DownA (Id INT NOT NULL);",
                "DROP TABLE dbo.DownA;",
            ),
            (
                RD2,
                "second",
                "CREATE TABLE dbo.DownB (Id INT NOT NULL);",
                "DROP TABLE dbo.DownB;",
            ),
        ],
    );
    let mut session = FakeSession::new(DbModel::default());
    seed_tracker(&mut session, &project, &[RD1, RD2]);
    let preview = preview_to_version_with_session(
        &mut session,
        &project,
        VersionTarget::RevertTo(RD1.to_string()),
    )
    .await
    .expect("preview");
    let plan = preview.plan.as_ref().expect("revert plan");
    assert_eq!(plan.steps.len(), 1);
    assert_eq!(plan.steps[0].version, RD2);
    // A racing actor applies a newer version while the step waits for
    // the application lock.
    session.applock_hook = Some(Box::new(|model| {
        model.applied.push("20261227_030000_racing".to_string());
    }));
    let report = run_to_version_with_session(&mut session, &preview)
        .await
        .expect("range run");
    assert!(report.committed.is_empty());
    let (version, phase, run_id) = report.failed.expect("in-lock refusal");
    assert_eq!(version, RD2);
    assert_eq!(phase, "preflight");
    assert!(!run_id.is_empty(), "an attempt was made and recorded");
    assert!(report.remaining.is_empty());
    // Nothing was rolled back: both original rows (plus the racing one)
    // survive the refusal.
    assert_eq!(
        session.committed.applied,
        vec![
            RD1.to_string(),
            RD2.to_string(),
            "20261227_030000_racing".to_string()
        ]
    );
}

/// T6 gate regression: a #stage_before left on the session by an earlier
/// attempt (session temp tables outlive the transaction rollback) is
/// dropped before the down stage recreates it.
#[tokio::test]
async fn down_drops_stale_stage_before_before_recreating() {
    let bundle = bundle_for(&exact_plan());
    let cfg = config_with("dbo.Exact", Some(gizmo_soft_delete()));
    let mut session = FakeSession::new(exact_model());
    apply_up(&mut session, &bundle, &cfg)
        .await
        .expect("up applies");
    // A leftover staging table from an earlier attempt on this session,
    // carrying a marker row that must never survive the down.
    session.committed.stage.insert(
        "#stage_before".to_string(),
        vec![RowMap::from([(
            "stale-marker".to_string(),
            DbValue::Text("leftover".to_string()),
        )])],
    );
    let report = apply_down(&mut session, &bundle, &cfg)
        .await
        .expect("down applies");
    assert_eq!(report.phase, "commit");
    let guard = session
        .calls
        .iter()
        .position(|(sql, _)| sql.starts_with("IF OBJECT_ID('tempdb..#stage_before')"))
        .expect("stage guard executed");
    // The up run already created #stage_before once; what matters is
    // that the down recreates it AFTER the guard, within this run.
    let create_after_guard = session.calls[guard..]
        .iter()
        .any(|(sql, _)| sql.starts_with("CREATE TABLE #stage_before"));
    assert!(create_after_guard, "the staging DDL ran after the guard");
    // The stale marker row is gone: the guard dropped the leftover
    // table, and the fresh staging holds only this run's rows.
    let staged_now = session
        .committed
        .stage
        .get("#stage_before")
        .expect("the down restaged #stage_before");
    assert!(
        staged_now.iter().all(|row| !row.contains_key("stale-marker")),
        "the stale leftover was dropped before restaging"
    );
}

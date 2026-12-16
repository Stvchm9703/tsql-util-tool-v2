//! Offline contract tests for `backup_database` against a fake [`DbSession`].
//! Live paths are opt-in (`--features live-tests` plus `TSQL_TEST_DATABASE_URL`
//! pointing at a DISPOSABLE SQL Server 2017 database); without a database the
//! live gate is reported blocked rather than passed.

use std::pin::Pin;

use futures::{Stream, stream};
use tsql_util_tool_v2::backup::{BackupOptions, backup_database};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::error::ToolError;

/// Fake session: `query` answers catalog queries by SQL substring marker
/// (most-specific first); `stream_rows` answers data queries the same way,
/// yielding the canned results in order — including deliberate mid-stream
/// errors.
/// One canned stream item: a row or a mid-stream failure.
#[derive(Clone)]
enum FakeItem {
    Row(DbRow),
    Fail(&'static str),
}

struct BackupFake {
    responses: Vec<(&'static str, Vec<DbRow>)>,
    streams: Vec<(&'static str, Vec<FakeItem>)>,
}

impl BackupFake {
    fn new(
        responses: Vec<(&'static str, Vec<DbRow>)>,
        streams: Vec<(&'static str, Vec<FakeItem>)>,
    ) -> Self {
        Self { responses, streams }
    }
}

impl DbSession for BackupFake {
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
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        for (marker, rows) in &self.streams {
            if sql.contains(marker) {
                let items = rows.iter().map(|item| match item {
                    FakeItem::Row(r) => Ok(r.clone()),
                    FakeItem::Fail(msg) => Err(ToolError::Db(msg.to_string())),
                });
                return Box::pin(stream::iter(items));
            }
        }
        Box::pin(stream::empty())
    }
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

/// Catalog rows for the small table `dbo.items` (int id, nvarchar name).
fn items_column_rows() -> Vec<DbRow> {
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
    ]
}

fn opts() -> BackupOptions {
    BackupOptions {
        skip_data: false,
        table_prefix: String::new(),
        emit_sql: false,
        db_name: "contract".to_string(),
        jobs: 1,
    }
}

/// Fresh scratch directory per test.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tsql_backup_contract_{}/{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn interrupted_backup_has_no_complete_manifest() {
    let dest = scratch("interrupted");
    let fake = BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![(
            "[dbo].[items]",
            vec![
                FakeItem::Row(row(&[("id", int(1)), ("name", text("a"))])),
                FakeItem::Row(row(&[("id", int(2)), ("name", text("b"))])),
                // The connection dies mid-stream, after rows were written.
                FakeItem::Fail("connection lost mid-stream"),
            ],
        )],
    );
    let result = backup_database(&mut [fake], &dest, &opts()).await;
    assert!(result.is_err());
    // No manifest may exist: the backup never became complete.
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn unsupported_or_lossy_value_fails() {
    let dest = scratch("lossy");
    let fake = BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![(
            "[dbo].[items]",
            // A malformed decimal cannot be stored losslessly; it must
            // error rather than be silently rounded or coerced.
            vec![FakeItem::Row(row(&[
                ("id", int(1)),
                ("name", DbValue::Decimal("1.2.3.4".to_string())),
            ]))],
        )],
    );
    let result = backup_database(&mut [fake], &dest, &opts()).await;
    assert!(result.is_err());
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn format_failed_backup_sql_is_raw() {
    let dest = scratch("format_failed");
    // Unterminated string literal: the formatter cannot parse this, so the
    // fallback must keep the entire raw definition.
    let raw = "CREATE PROCEDURE bad\nAS\nSELECT 'unterminated\n";
    let fake = BackupFake::new(
        vec![(
            "object_kind",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("bad")),
                ("object_kind", text("P")),
                ("body", text(raw)),
            ])],
        )],
        vec![],
    );
    let mut options = opts();
    options.emit_sql = true;
    options.skip_data = true;
    backup_database(&mut [fake], &dest, &options).await.unwrap();
    let sidecar = dest.join("sql/dbo.bad.sql");
    assert!(sidecar.exists(), "sql sidecar must exist");
    let content = std::fs::read_to_string(&sidecar).unwrap();
    assert_eq!(content, raw);
    // skip_data: descriptions only, no complete manifest.
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn empty_table_complete_has_valid_manifest() {
    let dest = scratch("empty_table");
    let fake = BackupFake::new(vec![("computed_definition", items_column_rows())], vec![]);
    let manifest = backup_database(&mut [fake], &dest, &opts()).await.unwrap();
    assert_eq!(manifest.tables.len(), 1);
    let entry = &manifest.tables[0];
    assert_eq!(entry.table, "dbo.items");
    assert_eq!(entry.row_count, 0);
    assert_eq!(entry.mode, tsql_util_tool_v2::data::SnapshotMode::Complete);

    let data_file = dest.join("data/dbo.items.parquet");
    assert!(data_file.exists(), "empty table still has a data file");

    // The recorded digest must match the published file bytes.
    let bytes = std::fs::read(&data_file).unwrap();
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(entry.sha256, digest);
    assert_eq!(digest.len(), 64);

    // The on-disk manifest is valid TOML with the documented shape.
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&raw).unwrap();
    assert_eq!(
        parsed["snapshot_format_version"].as_integer(),
        Some(1),
        "{raw}"
    );
    let tables = parsed["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0]["name"].as_str(), Some("dbo.items"));
    assert_eq!(tables[0]["mode"].as_str(), Some("complete"));
    assert_eq!(tables[0]["format"].as_str(), Some("parquet"));
    assert_eq!(tables[0]["path"].as_str(), Some("data/dbo.items.parquet"));
    assert_eq!(tables[0]["row_count"].as_integer(), Some(0));
    assert_eq!(tables[0]["sha256"].as_str(), Some(digest.as_str()));
    assert_eq!(parsed["consistency"].as_str(), Some("per-table"));
}

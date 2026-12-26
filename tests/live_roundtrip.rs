//! Live round-trip acceptance: every type the tool supports must survive a
//! backup of one scratch database and a restore into a second, empty one.
//!
//! Opt-in: `--features live-tests` plus `TSQL_TEST_DATABASE_URL` pointing
//! at a DISPOSABLE SQL Server 2017 (never the server in `.env`; the test
//! drops and creates databases by name). The two scratch database names
//! are built from the process id, so they cannot collide with a real
//! database. Run with `--test-threads=1`.

#![cfg(feature = "live-tests")]

use std::path::Path;

use tsql_util_tool_v2::backup::{BackupOptions, SnapshotGuard, backup_database, create_snapshot};
use tsql_util_tool_v2::object_selector::ObjectSelector;
use tsql_util_tool_v2::data::SnapshotManifest;
use tsql_util_tool_v2::db::{
    DbSession, DbValue, SqlServerConfig, SqlServerSession, connect_sqlserver,
};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::restore::{RestoreOptions, restore_descriptions};

/// Scratch alias type in the source database: types have no
/// `CREATE OR ALTER`, so the restore exercises the guarded `TYPE_ID` DDL.
const ALIAS_TYPE: &str = "RtCode";

/// Scratch synonym for `dbo.every_type`: restored through the guarded
/// `OBJECT_ID(..., 'SN')` DDL.
const SYNONYM: &str = "RtEveryType";

/// One nullable column of `dbo.every_type`: its SQL type plus the cells of
/// the minimum-values and maximum-values rows. `rowversion` carries no
/// cells: the server generates it, so it is never inserted and never
/// compared.
struct TypeColumn {
    name: &'static str,
    sql_type: &'static str,
    min: Option<DbValue>,
    max: Option<DbValue>,
}

/// The connection settings of `TSQL_TEST_DATABASE_URL`, retargeted at one
/// database: the connection string's Database entry is per-session, so
/// every phase connects with its own copy.
fn config_for(database: &str) -> SqlServerConfig {
    let url = std::env::var("TSQL_TEST_DATABASE_URL")
        .expect("live-tests require TSQL_TEST_DATABASE_URL (disposable SQL Server 2017)");
    let mut cfg = SqlServerConfig::from_connection_string(&url).expect("valid connection string");
    cfg.database = database.to_string();
    cfg
}

/// A failed expectation as an error, so the scratch databases are cleaned
/// up before the test reports the failure.
fn failed(message: &str) -> ToolError {
    ToolError::Validation(message.to_string())
}

/// A truthy cell: BIT expressions decode as `Bool`, integer 1/0 as `I64`.
fn is_true(value: Option<&DbValue>) -> bool {
    match value {
        Some(DbValue::Bool(b)) => *b,
        Some(DbValue::I64(n)) => *n != 0,
        _ => false,
    }
}

/// The 24 supported types, one column each, with the cells of the
/// minimum-values and maximum-values rows: bit, tinyint, smallint, int,
/// bigint, decimal(38,10), money, smallmoney, float, real, date, time(7),
/// datetime, datetime2(7), smalldatetime, datetimeoffset(7), char(10),
/// varchar(max), nvarchar(max), binary(16), varbinary(max),
/// uniqueidentifier, xml, rowversion.
fn every_type_columns() -> Vec<TypeColumn> {
    // Long strings past the 4000-code-point NVARCHAR / 8000-byte VARBINARY
    // row limit, so the real `(max)` storage paths are exercised; the
    // NVARCHAR one carries non-ASCII code points for the UTF-16 decode.
    let long_varchar = "v".repeat(9000);
    let long_nvarchar = format!("{}end", "round-trip αβγ 漢字 ".repeat(300));
    let big_varbinary: Vec<u8> = (0u8..=255).cycle().take(9000).collect();
    vec![
        TypeColumn {
            name: "c_bit",
            sql_type: "bit",
            min: Some(DbValue::Bool(false)),
            max: Some(DbValue::Bool(true)),
        },
        TypeColumn {
            name: "c_tinyint",
            sql_type: "tinyint",
            min: Some(DbValue::I64(0)),
            max: Some(DbValue::I64(255)),
        },
        TypeColumn {
            name: "c_smallint",
            sql_type: "smallint",
            min: Some(DbValue::I64(-32768)),
            max: Some(DbValue::I64(32767)),
        },
        TypeColumn {
            name: "c_int",
            sql_type: "int",
            min: Some(DbValue::I64(i32::MIN as i64)),
            max: Some(DbValue::I64(i32::MAX as i64)),
        },
        TypeColumn {
            name: "c_bigint",
            sql_type: "bigint",
            min: Some(DbValue::I64(i64::MIN)),
            max: Some(DbValue::I64(i64::MAX)),
        },
        TypeColumn {
            name: "c_decimal",
            sql_type: "decimal(38,10)",
            min: Some(DbValue::Decimal(
                "-9999999999999999999999999999.9999999999".into(),
            )),
            max: Some(DbValue::Decimal(
                "9999999999999999999999999999.9999999999".into(),
            )),
        },
        TypeColumn {
            name: "c_money",
            sql_type: "money",
            min: Some(DbValue::Decimal("-922337203685477.5808".into())),
            max: Some(DbValue::Decimal("922337203685477.5807".into())),
        },
        TypeColumn {
            name: "c_smallmoney",
            sql_type: "smallmoney",
            min: Some(DbValue::Decimal("-214748.3648".into())),
            max: Some(DbValue::Decimal("214748.3647".into())),
        },
        TypeColumn {
            name: "c_float",
            sql_type: "float",
            min: Some(DbValue::F64(f64::MIN)),
            max: Some(DbValue::F64(f64::MAX)),
        },
        TypeColumn {
            name: "c_real",
            sql_type: "real",
            min: Some(DbValue::F64(f32::MIN as f64)),
            max: Some(DbValue::F64(f32::MAX as f64)),
        },
        TypeColumn {
            name: "c_date",
            sql_type: "date",
            min: Some(DbValue::DateTime("0001-01-01".into())),
            max: Some(DbValue::DateTime("9999-12-31".into())),
        },
        TypeColumn {
            name: "c_time",
            sql_type: "time(7)",
            min: Some(DbValue::DateTime("00:00:00.0000000".into())),
            max: Some(DbValue::DateTime("23:59:59.9999999".into())),
        },
        TypeColumn {
            // The maximum datetime ends on the .997 edge: .998/.999 do not
            // exist in the 1/300-second tick grid.
            name: "c_datetime",
            sql_type: "datetime",
            min: Some(DbValue::DateTime("1753-01-01T00:00:00.000".into())),
            max: Some(DbValue::DateTime("9999-12-31T23:59:59.997".into())),
        },
        TypeColumn {
            name: "c_datetime2",
            sql_type: "datetime2(7)",
            min: Some(DbValue::DateTime("0001-01-01T00:00:00.0000000".into())),
            max: Some(DbValue::DateTime("9999-12-31T23:59:59.9999999".into())),
        },
        TypeColumn {
            name: "c_smalldatetime",
            sql_type: "smalldatetime",
            min: Some(DbValue::DateTime("1900-01-01T00:00:00".into())),
            max: Some(DbValue::DateTime("2079-06-06T23:59:00".into())),
        },
        TypeColumn {
            // One negative and one positive UTC offset at the calendar
            // extremes.
            name: "c_datetimeoffset",
            sql_type: "datetimeoffset(7)",
            min: Some(DbValue::DateTime(
                "0001-01-01T00:00:00.0000000-14:00".into(),
            )),
            max: Some(DbValue::DateTime(
                "9999-12-31T23:59:59.9999999+14:00".into(),
            )),
        },
        TypeColumn {
            name: "c_char",
            sql_type: "char(10)",
            min: Some(DbValue::Text("aaaaaaaaaa".into())),
            max: Some(DbValue::Text("zzzzzzzzzz".into())),
        },
        TypeColumn {
            name: "c_varchar_max",
            sql_type: "varchar(max)",
            min: Some(DbValue::Text("a".into())),
            max: Some(DbValue::Text(long_varchar)),
        },
        TypeColumn {
            name: "c_nvarchar_max",
            sql_type: "nvarchar(max)",
            min: Some(DbValue::Text("a".into())),
            max: Some(DbValue::Text(long_nvarchar)),
        },
        TypeColumn {
            name: "c_binary",
            sql_type: "binary(16)",
            min: Some(DbValue::Bytes(vec![0u8; 16])),
            max: Some(DbValue::Bytes(vec![255u8; 16])),
        },
        TypeColumn {
            name: "c_varbinary_max",
            sql_type: "varbinary(max)",
            min: Some(DbValue::Bytes(Vec::new())),
            max: Some(DbValue::Bytes(big_varbinary)),
        },
        TypeColumn {
            name: "c_uniqueidentifier",
            sql_type: "uniqueidentifier",
            min: Some(DbValue::Text("00000000-0000-0000-0000-000000000000".into())),
            max: Some(DbValue::Text("FFFFFFFF-FFFF-FFFF-FFFF-FFFFFFFFFFFF".into())),
        },
        TypeColumn {
            name: "c_xml",
            sql_type: "xml",
            min: Some(DbValue::Text("<r a=\"min\"/>".into())),
            max: Some(DbValue::Text(
                "<r a=\"max\"><child>round trip</child></r>".into(),
            )),
        },
        TypeColumn {
            name: "c_rowversion",
            sql_type: "rowversion",
            min: None,
            max: None,
        },
    ]
}

/// `CREATE TABLE dbo.every_type`: an identity int key column, then one
/// nullable column per supported type. `rowversion` gets no nullability
/// marker: it is server-generated and never null.
fn create_table_sql(columns: &[TypeColumn]) -> String {
    let mut lines = vec!["  [id] int IDENTITY(1,1) NOT NULL PRIMARY KEY".to_string()];
    for c in columns {
        let line = if c.sql_type == "rowversion" {
            format!("  [{}] {}", c.name, c.sql_type)
        } else {
            format!("  [{}] {} NULL", c.name, c.sql_type)
        };
        lines.push(line);
    }
    format!("CREATE TABLE dbo.every_type (\n{}\n)", lines.join(",\n"))
}

/// One INSERT through bound parameters, the restore loader's convention:
/// the literal `NULL` for null cells (a bound NULL is a typed NVARCHAR
/// parameter, which SQL Server refuses to convert to binary) and `@P{n}`
/// for every other cell. The rowversion column is absent from the
/// statement: the server generates it.
async fn insert_row(
    session: &mut SqlServerSession,
    columns: &[TypeColumn],
    row: &[Option<DbValue>],
) -> Result<(), ToolError> {
    let mut cells: Vec<String> = Vec::new();
    let mut params: Vec<DbValue> = Vec::new();
    for (column, cell) in columns.iter().zip(row) {
        if column.sql_type == "rowversion" {
            continue;
        }
        match cell {
            None => cells.push("NULL".to_string()),
            Some(value) => {
                cells.push(format!("@P{}", params.len() + 1));
                params.push(value.clone());
            }
        }
    }
    let names = columns
        .iter()
        .filter(|c| c.sql_type != "rowversion")
        .map(|c| format!("[{}]", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    session
        .execute(
            &format!(
                "INSERT INTO dbo.every_type ({names}) VALUES ({})",
                cells.join(", ")
            ),
            &params,
        )
        .await?;
    Ok(())
}

/// The comparison projection shared by both EXCEPT queries: the identity
/// key plus every type column, except rowversion (each database generates
/// its own values); xml is cast to nvarchar(max) so the comparison is over
/// the document text.
fn except_projection(columns: &[TypeColumn]) -> String {
    let mut parts = vec!["[id]".to_string()];
    for c in columns {
        if c.sql_type == "rowversion" {
            continue;
        }
        if c.sql_type == "xml" {
            parts.push(format!(
                "CAST([{}] AS nvarchar(max)) AS [{}]",
                c.name, c.name
            ));
        } else {
            parts.push(format!("[{}]", c.name));
        }
    }
    parts.join(", ")
}

/// Row count of the EXCEPT between two `dbo.every_type` projections:
/// 0 means that direction survived the round trip unchanged.
async fn except_count(
    session: &mut SqlServerSession,
    projection: &str,
    left: &str,
    right: &str,
) -> Result<i64, ToolError> {
    let sql = format!(
        "SELECT COUNT(*) AS n FROM (SELECT {projection} FROM {left} \
         EXCEPT SELECT {projection} FROM {right}) d"
    );
    let rows = session.query(&sql, &[]).await?;
    match rows.first().and_then(|r| r.get("n")) {
        Some(DbValue::I64(n)) => Ok(*n),
        _ => Err(ToolError::Db(
            "the EXCEPT count query returned no count".into(),
        )),
    }
}

/// The destination-side object checks: the alias type exists, the synonym
/// resolves, and the rowversion column was recreated with its type (its
/// values cannot be compared: each database generates its own).
fn object_check_sql() -> String {
    format!(
        "SELECT CASE WHEN TYPE_ID(N'dbo.{ALIAS_TYPE}') IS NOT NULL THEN 1 ELSE 0 END AS alias_type_ok, \
         CASE WHEN OBJECT_ID(N'dbo.{SYNONYM}', 'SN') IS NOT NULL THEN 1 ELSE 0 END AS synonym_ok, \
         CASE WHEN (SELECT COUNT(*) FROM sys.columns WHERE object_id = \
         OBJECT_ID(N'dbo.every_type') AND name = N'c_rowversion' AND \
         TYPE_NAME(system_type_id) IN ('rowversion', 'timestamp')) = 1 \
         THEN 1 ELSE 0 END AS rowversion_ok"
    )
}

/// DROP DATABASE when it exists, after kicking lingering sessions out
/// (`SET SINGLE_USER WITH ROLLBACK IMMEDIATE`), so a connection that is
/// closed but not yet processed by the server cannot keep the drop from
/// succeeding.
fn drop_database_sql(name: &str) -> String {
    let mut sql = format!("IF DB_ID(N'{name}') IS NOT NULL BEGIN ");
    sql.push_str(&format!(
        "ALTER DATABASE [{name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; "
    ));
    sql.push_str(&format!("DROP DATABASE [{name}]; END"));
    sql
}

/// Best-effort DROP DATABASE for the scratch names, on success and on
/// failure alike. The round-trip sessions are closed when this runs, so
/// nothing holds the databases; a failing drop never fails the test.
async fn drop_scratch_databases(names: &[&str]) {
    let Ok(mut master) = connect_sqlserver(&config_for("master")).await else {
        return;
    };
    for name in names {
        let _ = master.execute_batch(&drop_database_sql(name)).await;
    }
}

/// The round trip itself, as a `Result` so the caller can clean up the
/// scratch databases before unwrapping the outcome.
async fn round_trip(src_name: &str, dst_name: &str, backup_dir: &Path) -> Result<(), ToolError> {
    let columns = every_type_columns();

    // Phase 1 — two empty scratch databases, created through a
    // master-connected session (`CREATE DATABASE` cannot run inside a
    // transaction, hence the plain batches). A crashed earlier run may
    // have left them behind, so drop first.
    let mut master = connect_sqlserver(&config_for("master")).await?;
    for name in [src_name, dst_name] {
        master.execute_batch(&drop_database_sql(name)).await?;
    }
    for name in [src_name, dst_name] {
        master
            .execute_batch(&format!("CREATE DATABASE [{name}]"))
            .await?;
    }

    // Phase 2 — the source schema: the every-type table, one alias type
    // and one synonym, so the restore exercises the guarded DDL paths.
    let mut src = [connect_sqlserver(&config_for(src_name)).await?];
    src[0].execute_batch(&create_table_sql(&columns)).await?;
    src[0]
        .execute_batch(&format!(
            "CREATE TYPE dbo.{ALIAS_TYPE} FROM varchar(20) NULL"
        ))
        .await?;
    src[0]
        .execute_batch(&format!("CREATE SYNONYM dbo.{SYNONYM} FOR dbo.every_type"))
        .await?;

    // Phase 3 — three rows: all NULLs, minimum values, maximum values.
    // The identity key generates 1, 2, 3; rowversion generates itself.
    let rows: Vec<Vec<Option<DbValue>>> = vec![
        columns.iter().map(|_| None).collect(),
        columns.iter().map(|c| c.min.clone()).collect(),
        columns.iter().map(|c| c.max.clone()).collect(),
    ];
    for row in &rows {
        insert_row(&mut src[0], &columns, row).await?;
    }

    // Phase 4 — back the source database up into a fresh directory (a
    // destination holding a backup is refused).
    let opts = BackupOptions {
        skip_data: false,
        selector: ObjectSelector::all(),
        explicit_selection: false,
        exclude_tables: Vec::new(),
        emit_sql: false,
        db_name: src_name.to_string(),
        jobs: 1,
        chunk_rows: 0,
        split_tables: false,
        from_db_snapshot: false,
    };
    let _ = std::fs::remove_dir_all(backup_dir);
    let manifest = backup_database(&mut src, backup_dir, &opts).await?;
    if manifest.tables.len() != 1 {
        return Err(failed("the backup did not dump exactly one table"));
    }
    if manifest.tables[0].row_count != 3 {
        return Err(failed("the backup did not dump all three rows"));
    }

    // Phase 5 — restore into the empty destination database.
    let mut dst = [connect_sqlserver(&config_for(dst_name)).await?];
    restore_descriptions(
        &mut dst,
        backup_dir,
        &RestoreOptions {
            strict: true,
            load_data: true,
            exclude_tables: Vec::new(),
        },
    )
    .await?;

    // Phase 6 — both EXCEPT directions must be empty, run on the source
    // session against the restored copy.
    let projection = except_projection(&columns);
    let dst_table = format!("[{dst_name}].dbo.every_type");
    let lost = except_count(&mut src[0], &projection, "dbo.every_type", &dst_table).await?;
    if lost != 0 {
        return Err(failed("the restore lost or changed rows of dbo.every_type"));
    }
    let invented = except_count(&mut src[0], &projection, &dst_table, "dbo.every_type").await?;
    if invented != 0 {
        return Err(failed(
            "the restore changed rows or invented rows in dbo.every_type",
        ));
    }

    // Phase 7 — the guarded-DDL objects and the rowversion column exist in
    // the destination.
    let checks = dst[0].query(&object_check_sql(), &[]).await?;
    let row = checks
        .first()
        .ok_or_else(|| ToolError::Db("the object check query returned no rows".into()))?;
    if !is_true(row.get("alias_type_ok")) {
        return Err(failed("the alias type was not restored"));
    }
    if !is_true(row.get("synonym_ok")) {
        return Err(failed("the synonym was not restored"));
    }
    if !is_true(row.get("rowversion_ok")) {
        return Err(failed("the rowversion column was not restored"));
    }

    Ok(())
}

/// The `--split-tables` round trip, as a `Result` so the caller can
/// clean up the scratch databases before unwrapping the outcome.
///
/// The source table holds 100,000 rows when `UPDATE STATISTICS` fixes
/// the ranges; 500 more rows with higher keys are inserted AFTER that,
/// so the last range is stale and only its missing upper bound can
/// capture them. The backup runs with four workers and 10,000 rows per
/// chunk file, so the table is cut into ranges; a restore into a
/// second scratch database must then match the source in both EXCEPT
/// directions.
async fn split_round_trip(
    src_name: &str,
    dst_name: &str,
    backup_dir: &Path,
) -> Result<(), ToolError> {
    // Two empty scratch databases (drop first: a crashed earlier run may
    // have left them behind).
    let mut master = connect_sqlserver(&config_for("master")).await?;
    for name in [src_name, dst_name] {
        master.execute_batch(&drop_database_sql(name)).await?;
    }
    for name in [src_name, dst_name] {
        master
            .execute_batch(&format!("CREATE DATABASE [{name}]"))
            .await?;
    }

    // The source table: a clustered int key (identity) plus a payload.
    // `jobs` sessions, exactly as the run opens them.
    let mut src: Vec<SqlServerSession> = Vec::with_capacity(4);
    for _ in 0..4 {
        src.push(connect_sqlserver(&config_for(src_name)).await?);
    }
    src[0]
        .execute_batch(
            "CREATE TABLE dbo.split_rows (\
             [id] int IDENTITY(1,1) NOT NULL PRIMARY KEY, \
             [payload] int NOT NULL)",
        )
        .await?;

    // 100,000 rows in one set-based insert (no per-row round trips).
    src[0]
        .execute_batch(
            "WITH n AS (SELECT TOP (100000) ROW_NUMBER() OVER \
             (ORDER BY (SELECT NULL)) AS rn FROM sys.all_columns a \
             CROSS JOIN sys.all_columns b) \
             INSERT INTO dbo.split_rows ([payload]) SELECT rn FROM n",
        )
        .await?;

    // The ranges are cut from the statistics HERE. The next 500 rows get
    // higher identity keys, so only the open last range can catch them.
    src[0]
        .execute_batch("UPDATE STATISTICS dbo.split_rows")
        .await?;
    src[0]
        .execute_batch(
            "WITH n AS (SELECT TOP (500) ROW_NUMBER() OVER \
             (ORDER BY (SELECT NULL)) AS rn FROM sys.all_columns a \
             CROSS JOIN sys.all_columns b) \
             INSERT INTO dbo.split_rows ([payload]) SELECT 500000 + rn FROM n",
        )
        .await?;

    // Back the source up into a fresh directory: the table is far larger
    // than one chunk file and is split into key ranges, one job each.
    let opts = BackupOptions {
        skip_data: false,
        selector: ObjectSelector::all(),
        explicit_selection: false,
        exclude_tables: Vec::new(),
        emit_sql: false,
        db_name: src_name.to_string(),
        jobs: 4,
        chunk_rows: 10_000,
        split_tables: true,
        from_db_snapshot: false,
    };
    let _ = std::fs::remove_dir_all(backup_dir);
    let manifest = backup_database(&mut src, backup_dir, &opts).await?;
    if manifest.tables.len() != 1 {
        return Err(failed("the split backup did not dump exactly one table"));
    }
    let entry = &manifest.tables[0];
    // The 500 rows newer than the statistics were captured by the open
    // last range.
    if entry.row_count != 100_500 {
        return Err(failed(
            "the split backup did not capture the rows newer than the statistics",
        ));
    }
    if !entry.is_chunked() {
        return Err(failed("the split backup did not publish chunked parts"));
    }
    // A run that split a table records per-range consistency.
    let raw = std::fs::read_to_string(backup_dir.join("manifest.toml"))?;
    let parsed: toml::Value = toml::from_str(&raw).map_err(|e| ToolError::Toml(e.to_string()))?;
    if parsed["consistency"].as_str() != Some("per-range") {
        return Err(failed(
            "the split manifest does not record per-range consistency",
        ));
    }

    // Restore into the empty destination database; restore needs no
    // change of its own (the parts list is the chunked layout).
    let mut dst = [connect_sqlserver(&config_for(dst_name)).await?];
    restore_descriptions(
        &mut dst,
        backup_dir,
        &RestoreOptions {
            strict: true,
            load_data: true,
            exclude_tables: Vec::new(),
        },
    )
    .await?;

    // Both EXCEPT directions over the restored copy must be empty.
    let projection = "[id], [payload]";
    let dst_table = format!("[{dst_name}].dbo.split_rows");
    let lost = except_count(&mut src[0], projection, "dbo.split_rows", &dst_table).await?;
    if lost != 0 {
        return Err(failed(
            "the split restore lost or changed rows of dbo.split_rows",
        ));
    }
    let invented = except_count(&mut src[0], projection, &dst_table, "dbo.split_rows").await?;
    if invented != 0 {
        return Err(failed(
            "the split restore changed rows or invented rows in dbo.split_rows",
        ));
    }
    Ok(())
}

/// `--split-tables`: a 100,000-row table backed up with four workers and
/// 10,000 rows per chunk file is cut into clustered-key ranges; 500 rows
/// inserted AFTER `UPDATE STATISTICS` must still be captured by the open
/// last range, and a restore into a second scratch database must match
/// the source in both EXCEPT directions. The scratch databases are
/// dropped on success AND on failure.
#[tokio::test]
async fn split_backup_restores_every_row() {
    let pid = std::process::id();
    let src_name = format!("tsql_split_src_{pid}");
    let dst_name = format!("tsql_split_dst_{pid}");
    let backup_dir = std::env::temp_dir().join(format!("tsql-split-backup-{pid}"));

    let outcome = split_round_trip(&src_name, &dst_name, &backup_dir).await;

    // Best-effort cleanup before the outcome is unwrapped, so a failure
    // still leaves no scratch databases behind on the disposable server.
    drop_scratch_databases(&[src_name.as_str(), dst_name.as_str()]).await;
    let _ = std::fs::remove_dir_all(&backup_dir);

    outcome.expect("the split round trip failed");
}

/// Back up a scratch database holding one row of every supported type and
/// restore it into a second, empty scratch database: both directions of a
/// cross-database EXCEPT over `dbo.every_type` must return 0 rows, and the
/// guarded-DDL objects (one alias type, one synonym) must exist in the
/// destination. The scratch databases are dropped on success AND on
/// failure.
#[tokio::test]
async fn every_type_survives_backup_and_restore() {
    let pid = std::process::id();
    let src_name = format!("tsql_rt_src_{pid}");
    let dst_name = format!("tsql_rt_dst_{pid}");
    let backup_dir = std::env::temp_dir().join(format!("tsql-rt-backup-{pid}"));

    let outcome = round_trip(&src_name, &dst_name, &backup_dir).await;

    // Best-effort cleanup before the outcome is unwrapped, so a failure
    // still leaves no scratch databases behind on the disposable server.
    drop_scratch_databases(&[src_name.as_str(), dst_name.as_str()]).await;
    let _ = std::fs::remove_dir_all(&backup_dir);

    outcome.expect("the every-type round trip failed");
}

// ---------------------------------------------------------------------------
// Point-in-time backup from a database snapshot (`--db-snapshot`).
// ---------------------------------------------------------------------------

/// A fresh scratch source database holding `dbo.snap_rows` with one row,
/// plus a session connected to it (the session `create_snapshot` needs:
/// `sys.database_files` describes the session's own database).
async fn snapshot_source(src_name: &str) -> Result<SqlServerSession, ToolError> {
    let mut master = connect_sqlserver(&config_for("master")).await?;
    master.execute_batch(&drop_database_sql(src_name)).await?;
    master
        .execute_batch(&format!("CREATE DATABASE [{src_name}]"))
        .await?;
    let mut src = connect_sqlserver(&config_for(src_name)).await?;
    src.execute_batch(
        "CREATE TABLE dbo.snap_rows (\
         [id] int IDENTITY(1,1) NOT NULL PRIMARY KEY, \
         [payload] int NOT NULL)",
    )
    .await?;
    src.execute_batch("INSERT INTO dbo.snap_rows ([payload]) VALUES (1)")
        .await?;
    Ok(src)
}

/// The `--db-snapshot` body after the snapshot exists: one more row is
/// written to the SOURCE, the backup reads the SNAPSHOT (exactly where
/// `run_backup` opens its worker sessions), and the frozen state is
/// asserted — the new row must be absent, and the manifest must record
/// `consistency = "snapshot"`. The result is returned, so the caller
/// drops the snapshot on failure too.
async fn snapshot_backup_body(
    src: &mut SqlServerSession,
    src_name: &str,
    snap_name: &str,
    backup_dir: &Path,
) -> Result<(), ToolError> {
    // Rows written to the source AFTER the snapshot was created ...
    src.execute_batch("INSERT INTO dbo.snap_rows ([payload]) VALUES (2)")
        .await?;
    let rows = src
        .query("SELECT COUNT(*) AS n FROM dbo.snap_rows", &[])
        .await?;
    match rows.first().and_then(|r| r.get("n")) {
        Some(DbValue::I64(2)) => {}
        _ => return Err(failed("the source table does not hold the two rows")),
    }
    // ... must be absent from a backup that reads the snapshot.
    let mut snap = [connect_sqlserver(&config_for(snap_name)).await?];
    let opts = BackupOptions {
        skip_data: false,
        selector: ObjectSelector::all(),
        explicit_selection: false,
        exclude_tables: Vec::new(),
        emit_sql: false,
        db_name: src_name.to_string(),
        jobs: 1,
        chunk_rows: 0,
        split_tables: false,
        from_db_snapshot: true,
    };
    let _ = std::fs::remove_dir_all(backup_dir);
    let manifest = backup_database(&mut snap, backup_dir, &opts).await?;
    if manifest.tables.len() != 1 {
        return Err(failed("the snapshot backup did not dump exactly one table"));
    }
    if manifest.tables[0].row_count != 1 {
        return Err(failed(
            "the snapshot backup saw rows written after the snapshot was created",
        ));
    }
    let raw = std::fs::read_to_string(backup_dir.join("manifest.toml"))?;
    let parsed: toml::Value = toml::from_str(&raw).map_err(|e| ToolError::Toml(e.to_string()))?;
    if parsed["consistency"].as_str() != Some("snapshot") {
        return Err(failed(
            "the snapshot manifest does not record snapshot consistency",
        ));
    }
    Ok(())
}

/// The failing `--db-snapshot` body: the destination already holds a
/// backup, so `backup_database` refuses (the existing-backup guard)
/// before reading anything. The result is returned, never unwrapped, so
/// the caller can drop the snapshot afterwards exactly as `run_backup`
/// does on a failure path.
async fn failing_snapshot_backup(
    src_name: &str,
    snap_name: &str,
    backup_dir: &Path,
) -> Result<SnapshotManifest, ToolError> {
    let _ = std::fs::remove_dir_all(backup_dir);
    std::fs::create_dir_all(backup_dir.join("data"))?;
    std::fs::write(backup_dir.join("manifest.toml"), "old manifest bytes\n")?;
    let mut snap = [connect_sqlserver(&config_for(snap_name)).await?];
    let opts = BackupOptions {
        skip_data: false,
        selector: ObjectSelector::all(),
        explicit_selection: false,
        exclude_tables: Vec::new(),
        emit_sql: false,
        db_name: src_name.to_string(),
        jobs: 1,
        chunk_rows: 0,
        split_tables: false,
        from_db_snapshot: true,
    };
    backup_database(&mut snap, backup_dir, &opts).await
}

/// `sys.databases` holds no `%_bkp_%` entry: no snapshot leaked.
async fn assert_no_snapshot_left() -> Result<(), ToolError> {
    let mut master = connect_sqlserver(&config_for("master")).await?;
    let rows = master
        .query(
            "SELECT name FROM sys.databases WHERE name LIKE N'%_bkp_%'",
            &[],
        )
        .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = rows
        .iter()
        .filter_map(|r| match r.get("name") {
            Some(DbValue::Text(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    Err(failed(&format!(
        "snapshot databases were left behind: {names:?}"
    )))
}

/// Best-effort drop of every `%_bkp_%` database left on the server (a
/// leaked snapshot holds the source's pages). Runs after a test's
/// outcome is fixed, so it can never mask an assertion failure.
async fn drop_leftover_snapshots() {
    let Ok(mut master) = connect_sqlserver(&config_for("master")).await else {
        return;
    };
    let Ok(rows) = master
        .query(
            "SELECT name FROM sys.databases WHERE name LIKE N'%_bkp_%'",
            &[],
        )
        .await
    else {
        return;
    };
    for row in rows {
        if let Some(DbValue::Text(name)) = row.get("name") {
            let _ = master.execute_batch(&drop_database_sql(name)).await;
        }
    }
}

/// `--db-snapshot`: rows inserted into the source database AFTER the
/// snapshot was created are invisible to a backup that reads the
/// snapshot — the run sees the one point in time the snapshot froze —
/// and the manifest records `consistency = "snapshot"`. The scratch
/// database and any leftover snapshot are dropped on success AND on
/// failure.
#[tokio::test]
async fn db_snapshot_backup_ignores_later_writes() {
    let pid = std::process::id();
    let src_name = format!("tsql_snap_src_{pid}");
    let backup_dir = std::env::temp_dir().join(format!("tsql-snap-backup-{pid}"));

    // The whole run — snapshot creation, backup, snapshot drop — is one
    // captured outcome, so an early failure still drops the snapshot.
    let outcome = async {
        let mut src = snapshot_source(&src_name).await?;
        let snap_name = create_snapshot(&mut src, &src_name).await?;
        let guard = SnapshotGuard::new(config_for(&src_name), snap_name.clone());
        let result = snapshot_backup_body(&mut src, &src_name, &snap_name, &backup_dir).await;
        guard.finish().await;
        result
    }
    .await;

    // Best-effort cleanup before the outcome is unwrapped, so a failure
    // still leaves nothing behind on the disposable server.
    drop_scratch_databases(&[src_name.as_str()]).await;
    drop_leftover_snapshots().await;
    let _ = std::fs::remove_dir_all(&backup_dir);

    outcome.expect("the --db-snapshot backup failed");
}

/// `--db-snapshot` cleanup on failure: a backup that fails after the
/// snapshot was created — the destination already holds a backup, the
/// refusal guard — still drops the snapshot, so afterwards
/// `sys.databases` holds no `%_bkp_%` entry. The scratch database and
/// any leftover snapshot are dropped on success AND on failure.
#[tokio::test]
async fn db_snapshot_is_dropped_after_failure() {
    let pid = std::process::id();
    let src_name = format!("tsql_snapfail_src_{pid}");
    let backup_dir = std::env::temp_dir().join(format!("tsql-snapfail-backup-{pid}"));

    // The failing run and the drop are sequenced exactly as `run_backup`
    // does on a failure path; the assertions run after the drop.
    let outcome = async {
        let mut src = snapshot_source(&src_name).await?;
        let snap_name = create_snapshot(&mut src, &src_name).await?;
        let guard = SnapshotGuard::new(config_for(&src_name), snap_name.clone());
        let result = failing_snapshot_backup(&src_name, &snap_name, &backup_dir).await;
        guard.finish().await;
        // The snapshot must be gone although the run failed.
        assert_no_snapshot_left().await?;
        match result {
            Err(e) if e.to_string().contains("already holds a backup") => Ok(()),
            Err(e) => Err(failed(&format!(
                "the snapshot backup failed unexpectedly: {e}"
            ))),
            Ok(_) => Err(failed(
                "the backup into a destination that already holds one must fail",
            )),
        }
    }
    .await;

    // Best-effort cleanup before the outcome is unwrapped.
    drop_scratch_databases(&[src_name.as_str()]).await;
    drop_leftover_snapshots().await;
    let _ = std::fs::remove_dir_all(&backup_dir);

    outcome.expect("the --db-snapshot failure cleanup failed");
}

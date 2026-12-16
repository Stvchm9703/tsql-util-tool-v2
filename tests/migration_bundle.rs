//! T3-P3A contract tests: immutable SQL + data-sidecar migration bundle.
//! All fixtures are tiny synthetic rows written by this test itself.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tsql_util_tool_v2::data::{
    AuditClock, DataPlan, PlannedOp, SnapshotFormat, SnapshotMode, SnapshotRef, Stamp, TypedRow,
    TypedValue,
};
use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::migration::{
    MigrationKind, MigrationMeta, RollbackKind, read_migration, write_bundle,
};

/// `dbo.Gizmo`: Id int key, Name nvarchar, default audit profile.
fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t3p3a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn meta() -> MigrationMeta {
    MigrationMeta {
        version: "20261216_120000".to_string(),
        author: "migrator".to_string(),
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        kind: MigrationKind::Data,
        rollback: RollbackKind::Logical,
    }
}

/// Synthetic plan: 1 insert, 1 update, 1 soft delete. The insert and the
/// update carry a sensitive fixture value that must never appear in SQL.
fn synthetic_plan() -> DataPlan {
    DataPlan {
        table: "dbo.Gizmo".to_string(),
        before: Some(SnapshotRef {
            root: PathBuf::from("before-root"),
            path: "data/dbo.Gizmo.parquet".to_string(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            row_count: 3,
            sha256: "beef".to_string(),
        }),
        after: SnapshotRef {
            root: PathBuf::from("after-root"),
            path: "data/dbo.Gizmo.parquet".to_string(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            row_count: 3,
            sha256: "face".to_string(),
        },
        ops: vec![
            PlannedOp::Insert {
                key: vec![TypedValue::Int(4)],
                row: TypedRow {
                    values: vec![
                        ("Id".to_string(), TypedValue::Int(4)),
                        (
                            "Name".to_string(),
                            TypedValue::Text("SECRETFIXTURE-8817".into()),
                        ),
                    ],
                },
            },
            PlannedOp::Update {
                key: vec![TypedValue::Int(3)],
                before_image: TypedRow {
                    values: vec![
                        ("Id".to_string(), TypedValue::Int(3)),
                        ("Name".to_string(), TypedValue::Text("C".into())),
                    ],
                },
                changes: vec![(
                    "Name".to_string(),
                    TypedValue::Text("SECRETFIXTURE-8817".into()),
                )],
            },
            PlannedOp::SoftDelete {
                key: vec![TypedValue::Int(2)],
                before_image: TypedRow {
                    values: vec![
                        ("Id".to_string(), TypedValue::Int(2)),
                        ("Name".to_string(), TypedValue::Text("B".into())),
                    ],
                },
                stamps: vec![
                    (
                        "RecordStatus".to_string(),
                        Stamp::Literal(TypedValue::Text("D".into())),
                    ),
                    (
                        "ModifiedBy".to_string(),
                        Stamp::Literal(TypedValue::Text("migrator".into())),
                    ),
                    (
                        "ModifiedOn".to_string(),
                        Stamp::ServerClock(AuditClock::ServerLocal),
                    ),
                ],
            },
        ],
    }
}

/// The generated SQL text contains typed staging tables and the three DML
/// statements, and NEVER a row payload value.
#[test]
fn sql_file_contains_no_row_values() {
    let root = temp_root("norows");
    let bundle = write_bundle(&synthetic_plan(), &root, &meta()).unwrap();
    let text = fs::read_to_string(&bundle.sql_path).unwrap();

    assert!(text.contains("-- migration-format: 2"));
    assert!(text.contains("-- version: 20261216_120000"));
    assert!(text.contains("-- engine: sqlserver"));
    assert!(text.contains("-- dialect: tsql"));
    assert!(text.contains("-- kind: data"));
    assert!(text.contains("-- rollback: logical"));
    assert!(text.contains("-- requires: tsql-util runner and .data bundle"));

    // Typed staging tables and the three DML statements are present.
    assert!(text.contains("#stage_upserts"));
    assert!(text.contains("#stage_removed_keys"));
    assert!(text.contains("#stage_before"));
    assert!(text.contains("UPDATE"));
    assert!(text.contains("INSERT INTO dbo.Gizmo"));

    // No row value ever enters the SQL (file text and up section both).
    assert!(!text.contains("SECRETFIXTURE-8817"));
    assert!(!bundle.up_sql.contains("SECRETFIXTURE-8817"));

    // All sidecars exist next to the SQL file.
    for sidecar in &bundle.sidecars {
        assert!(sidecar.is_file(), "missing sidecar {}", sidecar.display());
    }
    assert!(
        root.join("20261216_120000_dbo_gizmo.data")
            .join("manifest.toml")
            .is_file()
    );
}

/// Header `version` must equal the file-name timestamp; duplicate versions
/// are rejected at write time.
#[test]
fn header_must_match_filename() {
    let root = temp_root("header");
    let plan = synthetic_plan();

    // Baseline bundle reads back fine.
    let written = write_bundle(&plan, &root, &meta()).unwrap();
    let read = read_migration(&written.sql_path).unwrap();
    assert_eq!(read.sql_path, written.sql_path);
    assert_eq!(read.checksum, written.checksum);
    assert_eq!(read.up_sql, written.up_sql);

    // Duplicate version in the same directory -> Err.
    assert!(write_bundle(&plan, &root, &meta()).is_err());

    // A header version that disagrees with the file-name timestamp -> Err
    // before any DB call.
    let text = fs::read_to_string(&written.sql_path)
        .unwrap()
        .replace("-- version: 20261216_120000", "-- version: 20250101_000000");
    let mismatched = root.join("20250101_000001_dbo_gizmo.sql");
    fs::write(&mismatched, &text).unwrap();
    assert!(read_migration(&mismatched).is_err());
}

/// One flipped sidecar byte is detected by `read_migration` (digest
/// mismatch) before any DB call.
#[test]
fn bundle_checksum_detects_change() {
    let root = temp_root("tamper");
    let plan = synthetic_plan();
    let written = write_bundle(&plan, &root, &meta()).unwrap();
    assert!(read_migration(&written.sql_path).is_ok());

    // Flip one byte in a sidecar file.
    let upserts = root
        .join("20261216_120000_dbo_gizmo.data")
        .join("upserts.parquet");
    let mut bytes = fs::read(&upserts).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xFF;
    fs::write(&upserts, &bytes).unwrap();

    assert!(read_migration(&written.sql_path).is_err());
}

/// Legacy `-- migrate:up/down` files still parse, and their checksum stays
/// the SHA-256 of the up section only.
#[test]
fn legacy_file_still_parses() {
    let root = temp_root("legacy");
    let path = root.join("20250101_000000_legacy_demo.sql");
    fs::write(
        &path,
        "-- migrate:up\nCREATE TABLE dbo.Users (Id INT);\n\n-- migrate:down\nDROP TABLE dbo.Users;\n",
    )
    .unwrap();

    let bundle = read_migration(&path).unwrap();
    assert_eq!(bundle.up_sql, "CREATE TABLE dbo.Users (Id INT);");
    assert_eq!(bundle.down_sql.as_deref(), Some("DROP TABLE dbo.Users;"));
    assert_eq!(
        bundle.checksum,
        Sha256::digest(bundle.up_sql.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    assert!(bundle.sidecars.is_empty());
}

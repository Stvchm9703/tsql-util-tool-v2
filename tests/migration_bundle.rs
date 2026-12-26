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
use tsql_util_tool_v2::migration::file::write_schema_migration;
use tsql_util_tool_v2::migration::{
    MANUAL_MARKER, MigrationKind, MigrationMeta, RollbackKind, manual_markers, read_migration,
    write_bundle,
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

/// A manual-work marker in the up section of a published file is a parse
/// error naming the file and the change id; ids are extracted in order
/// and near-miss tokens stay plain comments.
#[test]
fn up_manual_marker_is_rejected_with_change_id() {
    let root = temp_root("upmarker");
    let path = root.join("20250101_000000_manual_pending.sql");
    fs::write(
        &path,
        format!(
            "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n{MANUAL_MARKER} 0003 reconcile balances by hand\n\n-- migrate:down\nDROP TABLE dbo.T;\n"
        ),
    )
    .unwrap();

    let err = read_migration(&path).unwrap_err();
    let message = err.to_string();
    assert!(message.contains("unresolved manual step"), "{message}");
    assert!(message.contains("0003"), "{message}");
    assert!(
        message.contains(path.file_name().unwrap().to_string_lossy().as_ref()),
        "{message}"
    );

    // Id extraction: in order, only from real marker lines.
    assert_eq!(
        manual_markers(&format!(
            "{MANUAL_MARKER} 0003 reason\n-- plain comment\n{MANUAL_MARKER} 0007 other"
        )),
        vec!["0003".to_string(), "0007".to_string()]
    );
    assert_eq!(
        manual_markers("-- tsql-util:manualize 5"),
        Vec::<String>::new()
    );
    assert_eq!(
        manual_markers(&MANUAL_MARKER.to_string()),
        Vec::<String>::new()
    );
}

/// A down section with no executable content — line comments, block
/// comments, blank lines, a lone GO — is not a rollback: `down_sql` is
/// `None` and the class is `Irreversible`, so the runner refuses instead
/// of executing a no-op and deleting the tracker row.
#[test]
fn comment_only_down_is_none() {
    let root = temp_root("commentdown");
    let path = root.join("20250102_000000_comment_down.sql");
    fs::write(
        &path,
        "-- migrate:up\nCREATE TABLE dbo.Audit (Id INT);\n\n-- migrate:down\n-- nothing automatic here\n/* requires manual review */\n\nGO\n",
    )
    .unwrap();

    let bundle = read_migration(&path).unwrap();
    assert!(bundle.down_sql.is_none());
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);
}

/// A down section carrying a manual marker is not a rollback either —
/// the class is forced to `Irreversible` and the down text is dropped —
/// for legacy and format-2 files alike.
#[test]
fn down_manual_marker_makes_bundle_irreversible() {
    // Legacy: executable down text + marker -> Irreversible, no down.
    let root = temp_root("downmarker");
    let path = root.join("20250103_000000_down_marker.sql");
    fs::write(
        &path,
        format!(
            "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n\n-- migrate:down\n{MANUAL_MARKER} 0007 verify stamps first\nDELETE FROM dbo.T WHERE Id = 1;\n"
        ),
    )
    .unwrap();
    let bundle = read_migration(&path).unwrap();
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);
    assert!(bundle.down_sql.is_none());

    // Format-2: the header class is overridden by a down marker. The
    // sidecar manifest of the written bundle is reused verbatim; only
    // the version (file name + header) and the down section change.
    let root2 = temp_root("downmarker-f2");
    let written = write_bundle(&synthetic_plan(), &root2, &meta()).unwrap();
    let text = fs::read_to_string(&written.sql_path)
        .unwrap()
        .replace("-- version: 20261216_120000", "-- version: 20261216_130000")
        .replace(
            "\n\n-- migrate:down\n",
            &format!("\n\n-- migrate:down\n{MANUAL_MARKER} 0009 finish the inverse by hand\n"),
        );
    let marked = root2.join("20261216_130000_dbo_gizmo.sql");
    fs::write(&marked, &text).unwrap();
    let bundle = read_migration(&marked).unwrap();
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);
    assert!(bundle.down_sql.is_none());
}

/// Legacy files: `Exact` only when the down section has executable
/// content and no manual marker; a file with no down section at all is
/// `Irreversible` with `down_sql = None`.
#[test]
fn legacy_rollback_class_exact_when_down_present() {
    let root = temp_root("legacyclass");
    let with_down = root.join("20250104_000000_has_down.sql");
    fs::write(
        &with_down,
        "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n-- migrate:down\nDROP TABLE dbo.T;\n",
    )
    .unwrap();
    let bundle = read_migration(&with_down).unwrap();
    assert_eq!(bundle.rollback, RollbackKind::Exact);
    assert_eq!(bundle.down_sql.as_deref(), Some("DROP TABLE dbo.T;"));

    let no_down = root.join("20250104_000001_no_down.sql");
    fs::write(&no_down, "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n").unwrap();
    let bundle = read_migration(&no_down).unwrap();
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);
    assert!(bundle.down_sql.is_none());
}

/// Format-2 bundles carry the header rollback class — both the written
/// in-memory bundle and its read-back — and an executable down section
/// survives as a real down.
#[test]
fn format_two_rollback_class_from_header() {
    let root = temp_root("f2class");
    let written = write_bundle(&synthetic_plan(), &root, &meta()).unwrap();
    assert_eq!(written.rollback, RollbackKind::Logical);
    assert!(written.down_sql.is_some());

    let read = read_migration(&written.sql_path).unwrap();
    assert_eq!(read.rollback, RollbackKind::Logical);
    assert!(read.down_sql.is_some());
}

/// Checksums are unchanged by the new rules: the legacy checksum is
/// still the SHA-256 of the up section only (a comment-only down costs
/// nothing), and a format-2 bundle still reads back with the exact
/// checksum it was written with.
#[test]
fn checksums_unchanged_for_existing_files() {
    let root = temp_root("checksums");
    let up = "CREATE TABLE dbo.Keep (Id INT);";
    let with_comments = root.join("20250105_000000_comments_down.sql");
    fs::write(
        &with_comments,
        format!("-- migrate:up\n{up}\n\n-- migrate:down\n-- authored by hand later\n"),
    )
    .unwrap();
    let without_down = root.join("20250105_000001_no_down.sql");
    fs::write(&without_down, format!("-- migrate:up\n{up}\n")).unwrap();

    let a = read_migration(&with_comments).unwrap();
    let b = read_migration(&without_down).unwrap();
    assert_eq!(a.checksum, b.checksum);
    let expected: String = Sha256::digest(up.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(a.checksum, expected);

    let root2 = temp_root("checksums-f2");
    let written = write_bundle(&synthetic_plan(), &root2, &meta()).unwrap();
    let read = read_migration(&written.sql_path).unwrap();
    assert_eq!(read.checksum, written.checksum);
}

/// `migrate new` refuses to publish an up section that still carries a
/// manual marker; the same input without the marker publishes.
#[test]
fn write_schema_migration_rejects_up_marker() {
    let root = temp_root("schemamarker");
    let up = format!("{MANUAL_MARKER} 0003 finish me\nCREATE TABLE dbo.T (Id INT);");
    let err = write_schema_migration(
        &root,
        "20250106_000000",
        "marked",
        "author",
        &up,
        "DROP TABLE dbo.T;",
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("tsql-util:manual"), "{message}");
    assert!(!root.join("20250106_000000_marked.sql").exists());

    let ok = write_schema_migration(
        &root,
        "20250106_000001",
        "clean",
        "author",
        "CREATE TABLE dbo.T (Id INT);",
        "DROP TABLE dbo.T;",
    );
    assert!(ok.is_ok());
}

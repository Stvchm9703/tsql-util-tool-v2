//! Streaming datasync contract tests: the bounded-memory planner
//! (`write_bundle_streaming`) must classify keys exactly like the
//! in-memory planner, emit the same bundle format (chunked sidecar part
//! files tagged by role), round-trip through the real bundle reader, and
//! fail closed on the same inputs. Limits are shrunk so small fixtures
//! exercise the sorted-run, merge-pass and part-rotation paths.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tsql_util_tool_v2::data::bundle::{BundleManifest, BundleRole};
use tsql_util_tool_v2::data::manifest::{
    SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot,
};
use tsql_util_tool_v2::data::plan::{TablePolicy, plan_data_change};
use tsql_util_tool_v2::data::snapshot::{TypedRow, TypedValue, open_table_rows};
use tsql_util_tool_v2::data::{StreamLimits, write_bundle_streaming_with_limits};
use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::migration::{MigrationKind, MigrationMeta, RollbackKind, read_migration};

/// Limits that force every bounded path: one row per sorted run, two runs
/// per merge pass, one row per sidecar part file.
fn tiny_limits() -> StreamLimits {
    StreamLimits {
        sort_buffer_rows: 1,
        merge_fan_in: 2,
        sidecar_part_rows: 1,
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock post-epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "datasync-stream-{tag}-{}-{stamp}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Write the table description `dbo.t` (Id int key, Name nvarchar).
fn write_desc(root: &Path) {
    fs::create_dir_all(root.join("tables")).unwrap();
    fs::write(
        root.join("tables/dbo.t.toml"),
        "schema = \"dbo\"\nname = \"t\"\n\
         \n[[columns]]\nname = \"Id\"\ndata_type = \"int\"\nnullable = false\n\
         \n[[columns]]\nname = \"Name\"\ndata_type = \"nvarchar(50)\"\nnullable = true\n",
    )
    .unwrap();
}

/// Write one complete Parquet snapshot of `dbo.t` and return its manifest
/// entry. `rows` are `(Id, Name)` pairs.
fn write_snapshot(root: &Path, rows: &[(i64, &str)]) -> TableSnapshot {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;

    write_desc(root);
    fs::create_dir_all(root.join("data")).unwrap();
    let rel = "data/dbo.t.parquet".to_string();
    let path = root.join(&rel);
    let schema = std::sync::Arc::new(Schema::new(vec![
        arrow::datatypes::Field::new("Id", DataType::Int64, false),
        arrow::datatypes::Field::new("Name", DataType::Utf8, true),
    ]));
    let ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();
    let names: Vec<Option<&str>> = rows.iter().map(|(_, name)| Some(*name)).collect();
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            std::sync::Arc::new(Int64Array::from(ids)),
            std::sync::Arc::new(StringArray::from(names)),
        ],
    )
    .expect("record batch");
    let file = fs::File::create(&path).unwrap();
    let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let digest = sha_hex(&fs::read(&path).unwrap());

    let manifest = SnapshotManifest {
        snapshot_format_version: 1,
        engine: "sqlserver".into(),
        dialect: "tsql".into(),
        tables: vec![TableSnapshot {
            table: "dbo.t".into(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            path: rel,
            row_count: rows.len() as u64,
            sha256: digest,
            provenance: None,
            files: Vec::new(),
        }],
    };
    fs::write(
        root.join("manifest.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    manifest.tables.into_iter().next().unwrap()
}

fn policy(soft_delete: bool) -> TablePolicy {
    TablePolicy {
        table: "dbo.t".into(),
        key_columns: vec!["Id".into()],
        collation: "SQL_Latin1_General_CP1_CI_AS".into(),
        soft_delete: soft_delete.then(|| tsql_util_tool_v2::data::SoftDeletePolicy {
            status_column: "RecordStatus".into(),
            deleted_value: "D".into(),
            created_by: "CreatedBy".into(),
            created_on: "CreatedOn".into(),
            modified_by: "ModifiedBy".into(),
            modified_on: "ModifiedOn".into(),
            actor: "streamer".into(),
            audit_clock: tsql_util_tool_v2::data::AuditClock::ServerUtc,
        }),
    }
}

fn meta(version: &str) -> MigrationMeta {
    MigrationMeta {
        version: version.into(),
        author: "streamer".into(),
        engine: Engine::SqlServer {
            compatibility_level: 140,
        },
        kind: MigrationKind::Data,
        rollback: RollbackKind::Logical,
    }
}

/// Id -> Name pairs of one sidecar stream, reading every part file.
fn sidecar_rows(
    data_dir: &Path,
    manifest: &BundleManifest,
    role: BundleRole,
) -> BTreeMap<i64, String> {
    let mut out = BTreeMap::new();
    for file in manifest.files_for_role(role) {
        let entry = TableSnapshot {
            table: String::new(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            path: file.path.clone(),
            row_count: 0,
            sha256: String::new(),
            provenance: None,
            files: Vec::new(),
        };
        for row in open_table_rows(data_dir, &entry).unwrap() {
            let row: TypedRow = row.unwrap();
            let id = match row.get("Id") {
                Some(TypedValue::Int(i)) => *i,
                other => panic!("unexpected Id cell {other:?}"),
            };
            let name = match row.get("Name") {
                Some(TypedValue::Text(s)) => s.clone(),
                Some(TypedValue::Null) | None => String::new(),
                other => panic!("unexpected Name cell {other:?}"),
            };
            out.insert(id, name);
        }
    }
    out
}

/// Same inputs through the in-memory planner: expected op classification
/// as `(key -> (op, Name))`.
fn in_memory_ops(
    before: Option<(&Path, &TableSnapshot)>,
    after: (&Path, &TableSnapshot),
    pol: &TablePolicy,
) -> BTreeMap<i64, (&'static str, String)> {
    use tsql_util_tool_v2::data::PlannedOp;
    let plan = plan_data_change(before, after, pol).unwrap();
    let mut out = BTreeMap::new();
    for op in &plan.ops {
        match op {
            PlannedOp::Insert { key, row } => {
                out.insert(key_int(key), ("insert", row_name(row)));
            }
            PlannedOp::Update { key, changes, .. } => {
                out.insert(key_int(key), ("update", change_name(changes)));
            }
            PlannedOp::SoftDelete { key, .. } => {
                out.insert(key_int(key), ("delete", String::new()));
            }
        }
    }
    out
}

fn key_int(key: &[TypedValue]) -> i64 {
    match key.first() {
        Some(TypedValue::Int(i)) => *i,
        other => panic!("unexpected key {other:?}"),
    }
}

fn row_name(row: &TypedRow) -> String {
    match row.get("Name") {
        Some(TypedValue::Text(s)) => s.clone(),
        _ => String::new(),
    }
}

fn change_name(changes: &[(String, TypedValue)]) -> String {
    changes
        .iter()
        .find(|(c, _)| c == "Name")
        .map(|(_, v)| match v {
            TypedValue::Text(s) => s.clone(),
            other => panic!("unexpected change {other:?}"),
        })
        .unwrap_or_default()
}

#[test]
fn streaming_classifies_like_the_in_memory_planner() {
    let before_dir = temp_root("parity_before");
    let after_dir = temp_root("parity_after");
    let out = temp_root("parity_out");
    let before_entry = write_snapshot(&before_dir, &[(1, "old1"), (2, "keep"), (5, "gone")]);
    let after_entry = write_snapshot(&after_dir, &[(1, "new1"), (2, "keep"), (3, "ins3")]);
    let pol = policy(true);

    // Expected classification from the in-memory planner (the contract).
    let expected = in_memory_ops(
        Some((&before_dir, &before_entry)),
        (&after_dir, &after_entry),
        &pol,
    );
    assert_eq!(expected.len(), 3, "{expected:?}");

    let (bundle, counts) = write_bundle_streaming_with_limits(
        Some((&before_dir, &before_entry)),
        (&after_dir, &after_entry),
        &pol,
        &out,
        &meta("20261218_010101"),
        &|_| {},
        tiny_limits(),
    )
    .expect("streaming plan");

    assert_eq!(
        (counts.inserts, counts.updates, counts.soft_deletes),
        (1, 1, 1)
    );

    // Sidecar contents: upserts carry after images (update overlaid),
    // before images carry the pre-change values, removed the deleted key.
    let data_dir = bundle.sql_path.with_extension("data");
    let manifest: BundleManifest =
        toml::from_str(&fs::read_to_string(data_dir.join("manifest.toml")).unwrap()).unwrap();
    let upserts = sidecar_rows(&data_dir, &manifest, BundleRole::Upserts);
    assert_eq!(
        upserts,
        BTreeMap::from([(1, "new1".to_string()), (3, "ins3".to_string())])
    );
    let before = sidecar_rows(&data_dir, &manifest, BundleRole::Before);
    assert_eq!(
        before,
        BTreeMap::from([(1, "old1".to_string()), (5, "gone".to_string())])
    );
    // The removed-keys stream carries KEYS only (the in-memory writer's
    // contract); the deleted row's before image lives in the before stream.
    let removed = sidecar_rows(&data_dir, &manifest, BundleRole::RemovedKeys);
    assert_eq!(removed, BTreeMap::from([(5, String::new())]));

    // The classification matches the in-memory plan key for key.
    for (key, (op, name)) in &expected {
        match *op {
            "insert" | "update" => {
                assert_eq!(upserts.get(key).map(String::as_str), Some(name.as_str()))
            }
            "delete" => assert!(removed.contains_key(key)),
            _ => panic!("unexpected op {op}"),
        }
    }
}

#[test]
fn streaming_bundle_round_trips_through_the_reader() {
    let before_dir = temp_root("roundtrip_before");
    let after_dir = temp_root("roundtrip_after");
    let out = temp_root("roundtrip_out");
    let before_entry = write_snapshot(&before_dir, &[(1, "old1"), (2, "keep"), (5, "gone")]);
    let after_entry = write_snapshot(&after_dir, &[(1, "new1"), (2, "keep"), (3, "ins3")]);

    let (bundle, counts) = write_bundle_streaming_with_limits(
        Some((&before_dir, &before_entry)),
        (&after_dir, &after_entry),
        &policy(true),
        &out,
        &meta("20261218_010202"),
        &|_| {},
        tiny_limits(),
    )
    .expect("streaming plan");
    assert_eq!(
        (counts.inserts, counts.updates, counts.soft_deletes),
        (1, 1, 1)
    );

    // Chunked sidecars: one part per row at these limits, tagged by role.
    let manifest: BundleManifest = toml::from_str(
        &fs::read_to_string(bundle.sql_path.with_extension("data").join("manifest.toml")).unwrap(),
    )
    .unwrap();
    manifest.validate_version().unwrap();
    assert_eq!(manifest.files_for_role(BundleRole::Upserts).len(), 2);
    assert_eq!(manifest.files_for_role(BundleRole::Before).len(), 2);
    assert_eq!(manifest.files_for_role(BundleRole::RemovedKeys).len(), 1);
    assert!(manifest.files.iter().all(|f| f.role.is_some()));

    // The real bundle reader verifies every part digest and the checksum.
    let read = read_migration(&bundle.sql_path).expect("bundle round-trips");
    assert_eq!(read.checksum, bundle.checksum);
    assert_eq!(read.sidecars.len(), manifest.files.len());
    assert!(read.up_sql.contains("#stage_upserts"));
    assert!(read.up_sql.contains("#stage_removed_keys"));
    assert!(
        read.down_sql
            .as_deref()
            .unwrap_or_default()
            .contains("#stage_before")
    );
}

#[test]
fn streaming_without_before_snapshot_is_all_inserts() {
    let after_dir = temp_root("nobefore_after");
    let out = temp_root("nobefore_out");
    let after_entry = write_snapshot(&after_dir, &[(7, "seven"), (8, "eight")]);

    let (bundle, counts) = write_bundle_streaming_with_limits(
        None,
        (&after_dir, &after_entry),
        &policy(true),
        &out,
        &meta("20261218_010203"),
        &|_| {},
        tiny_limits(),
    )
    .expect("streaming plan");
    assert_eq!(
        (counts.inserts, counts.updates, counts.soft_deletes),
        (2, 0, 0)
    );
    // Every declared stream still exists on disk, empty ones included.
    let manifest: BundleManifest = toml::from_str(
        &fs::read_to_string(bundle.sql_path.with_extension("data").join("manifest.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.role_row_count(BundleRole::Upserts), 2);
    assert_eq!(manifest.role_row_count(BundleRole::Before), 0);
    assert_eq!(manifest.role_row_count(BundleRole::RemovedKeys), 0);
    read_migration(&bundle.sql_path).expect("bundle round-trips");
}

#[test]
fn streaming_fails_closed_without_a_soft_delete_policy() {
    let before_dir = temp_root("nosoft_before");
    let after_dir = temp_root("nosoft_after");
    let out = temp_root("nosoft_out");
    let before_entry = write_snapshot(&before_dir, &[(1, "a"), (5, "gone")]);
    let after_entry = write_snapshot(&after_dir, &[(1, "a")]);

    let err = write_bundle_streaming_with_limits(
        Some((&before_dir, &before_entry)),
        (&after_dir, &after_entry),
        &policy(false),
        &out,
        &meta("20261218_010204"),
        &|_| {},
        tiny_limits(),
    )
    .expect_err("removal without a policy must fail closed");
    assert!(err.to_string().contains("soft-delete policy"), "{err}");
    // Fail-closed cleanup: no bundle, no temp data dir, no sort runs.
    assert!(fs::read_dir(&out).unwrap().next().is_none(), "no output");
    assert!(
        !std::env::temp_dir()
            .join("tsql-datasync-sort-20261218_010204_dbo_t")
            .exists()
    );
}

#[test]
fn streaming_fails_closed_on_duplicate_keys() {
    let after_dir = temp_root("dup_after");
    let out = temp_root("dup_out");
    let after_entry = write_snapshot(&after_dir, &[(1, "a"), (1, "again")]);
    let err = write_bundle_streaming_with_limits(
        None,
        (&after_dir, &after_entry),
        &policy(true),
        &out,
        &meta("20261218_010205"),
        &|_| {},
        tiny_limits(),
    )
    .expect_err("duplicate keys must fail closed");
    assert!(err.to_string().contains("duplicate key"), "{err}");
    assert!(fs::read_dir(&out).unwrap().next().is_none(), "no output");
}

#[test]
fn streaming_fails_closed_on_null_keys() {
    use arrow::array::{Int64Array, new_null_array};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;

    let after_dir = temp_root("nullkey_after");
    let out = temp_root("nullkey_out");
    write_desc(&after_dir);
    fs::create_dir_all(after_dir.join("data")).unwrap();
    let rel = "data/dbo.t.parquet";
    let schema = std::sync::Arc::new(Schema::new(vec![
        Field::new("Id", DataType::Int64, true),
        Field::new("Name", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            std::sync::Arc::new(Int64Array::from(vec![Some(1), None])),
            std::sync::Arc::new(new_null_array(&DataType::Utf8, 2)),
        ],
    )
    .unwrap();
    let file = fs::File::create(after_dir.join(rel)).unwrap();
    let mut writer = ArrowWriter::try_new(file, schema, None).unwrap();
    writer.write(&batch).unwrap();
    writer.close().unwrap();
    let digest = sha_hex(&fs::read(after_dir.join(rel)).unwrap());
    let manifest = SnapshotManifest {
        snapshot_format_version: 1,
        engine: "sqlserver".into(),
        dialect: "tsql".into(),
        tables: vec![TableSnapshot {
            table: "dbo.t".into(),
            mode: SnapshotMode::Complete,
            format: SnapshotFormat::Parquet,
            path: rel.into(),
            row_count: 2,
            sha256: digest,
            provenance: None,
            files: Vec::new(),
        }],
    };
    fs::write(
        after_dir.join("manifest.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();

    let err = write_bundle_streaming_with_limits(
        None,
        (&after_dir, &manifest.tables[0]),
        &policy(true),
        &out,
        &meta("20261218_010206"),
        &|_| {},
        tiny_limits(),
    )
    .expect_err("NULL keys must fail closed");
    assert!(err.to_string().contains("NULL key"), "{err}");
}

#[test]
fn streaming_cleans_its_temp_sort_runs_on_success() {
    let after_dir = temp_root("clean_after");
    let out = temp_root("clean_out");
    let after_entry = write_snapshot(&after_dir, &[(4, "four"), (2, "two")]);

    let (bundle, counts) = write_bundle_streaming_with_limits(
        None,
        (&after_dir, &after_entry),
        &policy(true),
        &out,
        &meta("20261218_010207"),
        &|_| {},
        tiny_limits(),
    )
    .expect("streaming plan");
    assert_eq!(counts.inserts, 2);
    // Sort runs removed; the published data directory exists and no
    // `.data.tmp` remains.
    assert!(
        !std::env::temp_dir()
            .join("tsql-datasync-sort-20261218_010207_dbo_t")
            .exists()
    );
    assert!(bundle.sql_path.with_extension("data").is_dir());
    assert!(
        !bundle
            .sql_path
            .with_extension("data")
            .with_extension("data.tmp")
            .exists()
    );
    let names: Vec<String> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}"); // the .sql and the .data dir
}

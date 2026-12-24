//! T3-P2A contract tests: deterministic keyed data plan with a soft-delete
//! policy. All fixtures are tiny synthetic rows written by this test itself.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tsql_util_tool_v2::data::{
    AuditClock, PlannedOp, SnapshotFormat, SnapshotMode, SoftDeletePolicy, Stamp, TablePolicy,
    TableSnapshot, TypedValue, convert_legacy_csv, plan_data_change,
};
use tsql_util_tool_v2::description::{Column, TableDescription};

/// `dbo.Gizmo`: Id int key, Name nvarchar, plus the default audit profile
/// RecordStatus/CreatedBy/CreatedOn/ModifiedBy/ModifiedOn.
const GIZMO_COLS: &[(&str, &str, bool)] = &[
    ("Id", "int", false),
    ("Name", "nvarchar", true),
    ("RecordStatus", "nvarchar", true),
    ("CreatedBy", "nvarchar", true),
    ("CreatedOn", "nvarchar", true),
    ("ModifiedBy", "nvarchar", true),
    ("ModifiedOn", "nvarchar", true),
];

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t3p2a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn sha_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn gizmo_desc() -> TableDescription {
    TableDescription {
        schema: "dbo".to_string(),
        name: "Gizmo".to_string(),
        columns: GIZMO_COLS
            .iter()
            .map(|(n, t, nullable)| Column {
                name: n.to_string(),
                data_type: t.to_string(),
                nullable: *nullable,
                ..Column::default()
            })
            .collect(),
        ..TableDescription::default()
    }
}

fn write_gizmo_description(root: &Path) {
    let mut text = String::from("schema = \"dbo\"\nname = \"Gizmo\"\n");
    for (name, dtype, nullable) in GIZMO_COLS {
        text.push_str(&format!(
            "\n[[columns]]\nname = \"{name}\"\ndata_type = \"{dtype}\"\nnullable = {nullable}\n"
        ));
    }
    write_file(root, "tables/dbo.Gizmo.toml", &text);
}

/// `dbo.Gizmo` plus a `Ver` rowversion (`timestamp`) column: the server
/// generates a new value on every write, so a plan must never stage it.
const GIZMO_RV_COLS: &[(&str, &str, bool)] = &[
    ("Id", "int", false),
    ("Name", "nvarchar", true),
    ("RecordStatus", "nvarchar", true),
    ("CreatedBy", "nvarchar", true),
    ("CreatedOn", "nvarchar", true),
    ("ModifiedBy", "nvarchar", true),
    ("ModifiedOn", "nvarchar", true),
    ("Ver", "rowversion", true),
];

fn rowversion_gizmo_desc() -> TableDescription {
    TableDescription {
        schema: "dbo".to_string(),
        name: "Gizmo".to_string(),
        columns: GIZMO_RV_COLS
            .iter()
            .map(|(n, t, nullable)| Column {
                name: n.to_string(),
                data_type: t.to_string(),
                nullable: *nullable,
                ..Column::default()
            })
            .collect(),
        ..TableDescription::default()
    }
}

fn write_rowversion_gizmo_description(root: &Path) {
    let mut text = String::from("schema = \"dbo\"\nname = \"Gizmo\"\n");
    for (name, dtype, nullable) in GIZMO_RV_COLS {
        text.push_str(&format!(
            "\n[[columns]]\nname = \"{name}\"\ndata_type = \"{dtype}\"\nnullable = {nullable}\n"
        ));
    }
    write_file(root, "tables/dbo.Gizmo.toml", &text);
}

/// One complete Parquet snapshot of the rowversion-flavoured `dbo.Gizmo`
/// (the legacy CSV carries the generated `Ver` values, as a real backup
/// does). `rows` are `(Id, Name)` pairs; audit columns are constant.
fn make_rowversion_snapshot(root: &Path, rows: &[(i64, &str)]) -> TableSnapshot {
    write_rowversion_gizmo_description(root);
    let mut csv =
        String::from("Id,Name,RecordStatus,CreatedBy,CreatedOn,ModifiedBy,ModifiedOn,Ver\n");
    for (id, name) in rows {
        csv.push_str(&format!(
            "{id},{name},A,seed,2026-01-01,seed,2026-01-01,0x00000000000007D1\n"
        ));
    }
    write_file(root, "legacy.csv", &csv);
    convert_legacy_csv(
        &root.join("legacy.csv"),
        &rowversion_gizmo_desc(),
        root,
        true,
    )
    .unwrap()
}

/// One complete Parquet snapshot built through the confirmed legacy
/// conversion. `rows` are `(Id, Name)` pairs; audit columns are constant.
fn make_complete_snapshot(root: &Path, rows: &[(i64, &str)]) -> TableSnapshot {
    write_gizmo_description(root);
    let mut csv = String::from("Id,Name,RecordStatus,CreatedBy,CreatedOn,ModifiedBy,ModifiedOn\n");
    for (id, name) in rows {
        csv.push_str(&format!("{id},{name},A,seed,2026-01-01,seed,2026-01-01\n"));
    }
    write_file(root, "legacy.csv", &csv);
    convert_legacy_csv(&root.join("legacy.csv"), &gizmo_desc(), root, true).unwrap()
}

/// One partial CSV snapshot (a keyed patch; omitted keys are unchanged).
fn make_partial_snapshot(root: &Path, csv: &str, row_count: u64) -> TableSnapshot {
    write_gizmo_description(root);
    write_file(root, "data/dbo.Gizmo.csv", csv);
    let manifest = format!(
        "snapshot_format_version = 1\nengine = \"sqlserver\"\ndialect = \"tsql\"\n\
         [[tables]]\nname = \"dbo.Gizmo\"\nmode = \"partial\"\nformat = \"csv\"\n\
         path = \"data/dbo.Gizmo.csv\"\nrow_count = {row_count}\nsha256 = \"{}\"\n",
        sha_hex(csv)
    );
    write_file(root, "manifest.toml", &manifest);
    TableSnapshot {
        table: "dbo.Gizmo".to_string(),
        mode: SnapshotMode::Partial,
        format: SnapshotFormat::Csv,
        path: "data/dbo.Gizmo.csv".to_string(),
        row_count,
        sha256: sha_hex(csv),
        provenance: None,
        files: Vec::new(),
    }
}

fn soft_delete_policy(clock: AuditClock) -> SoftDeletePolicy {
    SoftDeletePolicy {
        status_column: "RecordStatus".to_string(),
        deleted_value: "D".to_string(),
        created_by: "CreatedBy".to_string(),
        created_on: "CreatedOn".to_string(),
        modified_by: "ModifiedBy".to_string(),
        modified_on: "ModifiedOn".to_string(),
        actor: "migrator".to_string(),
        audit_clock: clock,
    }
}

fn table_policy(keys: &[&str], collation: &str, soft: Option<SoftDeletePolicy>) -> TablePolicy {
    TablePolicy {
        table: "dbo.Gizmo".to_string(),
        key_columns: keys.iter().map(|k| k.to_string()).collect(),
        collation: collation.to_string(),
        soft_delete: soft,
    }
}

fn soft_delete_op(plan: &tsql_util_tool_v2::data::DataPlan) -> &tsql_util_tool_v2::data::PlannedOp {
    plan.ops
        .iter()
        .find(|op| matches!(op, PlannedOp::SoftDelete { .. }))
        .expect("one soft delete planned")
}

/// A complete-to-complete diff yields inserts, updates and soft deletes for
/// exactly the before-only keys, with the configured status and actor and
/// the creation audit columns untouched.
#[test]
fn complete_diff_soft_deletes_only_before_only_keys() {
    let before_root = temp_root("sd-before");
    let after_root = temp_root("sd-after");
    // 1 unchanged, 2 removed, 3 updated; 4 inserted.
    let before = make_complete_snapshot(&before_root, &[(1, "A"), (2, "B"), (3, "C")]);
    let after = make_complete_snapshot(&after_root, &[(1, "A"), (3, "C2"), (4, "D")]);
    let policy = table_policy(
        &["Id"],
        "Latin1_General_CI_AS",
        Some(soft_delete_policy(AuditClock::ServerLocal)),
    );

    let plan = plan_data_change(
        Some((&before_root, &before)),
        (&after_root, &after),
        &policy,
    )
    .unwrap();
    assert_eq!(plan.insert_count(), 1);
    assert_eq!(plan.update_count(), 1);
    assert_eq!(plan.soft_deleted_count(), 1);

    let PlannedOp::SoftDelete {
        key,
        before_image,
        stamps,
    } = soft_delete_op(&plan)
    else {
        panic!("soft delete op");
    };
    assert_eq!(key, &vec![TypedValue::Int(2)]);
    assert_eq!(
        before_image.get("Name"),
        Some(&TypedValue::Text("B".into()))
    );
    assert_eq!(
        stamps,
        &vec![
            (
                "RecordStatus".to_string(),
                Stamp::Literal(TypedValue::Text("D".into()))
            ),
            (
                "ModifiedBy".to_string(),
                Stamp::Literal(TypedValue::Text("migrator".into()))
            ),
            (
                "ModifiedOn".to_string(),
                Stamp::ServerClock(AuditClock::ServerLocal)
            ),
        ]
    );
    // Creation audit columns are never touched by a soft delete.
    for (column, _) in stamps {
        assert_ne!(column, "CreatedBy");
        assert_ne!(column, "CreatedOn");
    }
}

/// A partial CSV `after` is a patch: omitted keys are "leave unchanged", so
/// no deletions are ever planned, regardless of the soft-delete policy.
#[test]
fn csv_patch_never_deletes_omitted_keys() {
    let before_root = temp_root("csv-before");
    let after_root = temp_root("csv-after");
    let before = make_complete_snapshot(&before_root, &[(1, "A"), (2, "B"), (3, "C")]);
    // Only key 1 appears in the patch; keys 2 and 3 are omitted.
    let csv = "Id,Name\n1,A2\n";
    let after = make_partial_snapshot(&after_root, csv, 1);
    let policy = table_policy(
        &["Id"],
        "Latin1_General_CI_AS",
        Some(soft_delete_policy(AuditClock::ServerLocal)),
    );

    let patch_plan = plan_data_change(
        Some((&before_root, &before)),
        (&after_root, &after),
        &policy,
    )
    .unwrap();
    assert_eq!(patch_plan.soft_deleted_count(), 0);
    assert_eq!(patch_plan.insert_count(), 0);
    assert_eq!(patch_plan.update_count(), 1);
}

/// Keys that are different strings but equal under the table's
/// case-insensitive collation are duplicates and must fail.
#[test]
fn duplicate_collated_key_fails() {
    let root = temp_root("dup");
    let after = make_complete_snapshot(&root, &[(1, "abc"), (2, "ABC")]);
    let policy = table_policy(
        &["Name"],
        "Latin1_General_CI_AS",
        Some(soft_delete_policy(AuditClock::ServerLocal)),
    );

    let err = plan_data_change(None, (&root, &after), &policy);
    assert!(err.is_err(), "case-insensitive duplicate keys must fail");
}

/// Removed keys with no soft-delete policy are a preflight error: never a
/// silent skip, never a hard delete.
#[test]
fn missing_audit_policy_fails() {
    let before_root = temp_root("miss-before");
    let after_root = temp_root("miss-after");
    let before = make_complete_snapshot(&before_root, &[(1, "A"), (2, "B")]);
    let after = make_complete_snapshot(&after_root, &[(1, "A")]);
    let policy = table_policy(&["Id"], "Latin1_General_CI_AS", None);

    assert!(
        plan_data_change(
            Some((&before_root, &before)),
            (&after_root, &after),
            &policy
        )
        .is_err()
    );
}

/// `modified_on` defers to the CONFIGURED server clock, never client time:
/// ServerUtc plans a ServerUtc stamp.
#[test]
fn modified_on_uses_configured_clock() {
    let before_root = temp_root("utc-before");
    let after_root = temp_root("utc-after");
    let before = make_complete_snapshot(&before_root, &[(1, "A"), (2, "B")]);
    let after = make_complete_snapshot(&after_root, &[(1, "A")]);
    let policy = table_policy(
        &["Id"],
        "Latin1_General_CI_AS",
        Some(soft_delete_policy(AuditClock::ServerUtc)),
    );

    let plan = plan_data_change(
        Some((&before_root, &before)),
        (&after_root, &after),
        &policy,
    )
    .unwrap();
    let PlannedOp::SoftDelete { stamps, .. } = soft_delete_op(&plan) else {
        panic!("soft delete op");
    };
    assert_eq!(
        stamps.iter().find(|(c, _)| c == "ModifiedOn"),
        Some(&(
            "ModifiedOn".to_string(),
            Stamp::ServerClock(AuditClock::ServerUtc)
        ))
    );
    // No client timestamp is ever baked into the plan.
    for (_, stamp) in stamps {
        assert!(matches!(stamp, Stamp::ServerClock(_) | Stamp::Literal(_)));
    }
}

/// A rowversion (`timestamp`) column is never staged: no planned row image
/// (insert rows, update before-images, update changes) contains it, so the
/// upsert/stage column set derived from those images excludes it too —
/// staging it would make the generated UPDATE/INSERT write a column the
/// server generates itself.
#[test]
fn rowversion_is_never_staged() {
    let before_root = temp_root("rv-before");
    let after_root = temp_root("rv-after");
    let before = make_rowversion_snapshot(&before_root, &[(1, "A")]);
    let after = make_rowversion_snapshot(&after_root, &[(1, "A2"), (3, "C")]);
    let policy = table_policy(&["Id"], "Latin1_General_CI_AS", None);

    let plan = plan_data_change(
        Some((&before_root, &before)),
        (&after_root, &after),
        &policy,
    )
    .unwrap();
    assert_eq!(plan.update_count(), 1);
    assert_eq!(plan.insert_count(), 1);

    for op in &plan.ops {
        let mut columns: Vec<&str> = Vec::new();
        match op {
            PlannedOp::Insert { row, .. } => {
                columns.extend(row.values.iter().map(|(c, _)| c.as_str()));
            }
            PlannedOp::Update {
                before_image,
                changes,
                ..
            } => {
                columns.extend(before_image.values.iter().map(|(c, _)| c.as_str()));
                columns.extend(changes.iter().map(|(c, _)| c.as_str()));
            }
            PlannedOp::SoftDelete { before_image, .. } => {
                columns.extend(before_image.values.iter().map(|(c, _)| c.as_str()));
            }
        }
        assert!(
            !columns.contains(&"Ver"),
            "the rowversion column must never be staged: {columns:?}"
        );
    }
}

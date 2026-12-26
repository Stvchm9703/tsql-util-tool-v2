//! Schema change calculation tests: fail-closed loading, table-type swaps
//! with dependent procedures, auto-generated constraint-name tolerance, and
//! description-version gating.

use std::path::PathBuf;

use tsql_util_tool_v2::diff::{
    ObjectKind, SchemaChange, check_description_versions, diff_dirs, diff_sets,
};
use tsql_util_tool_v2::{
    Column, DESCRIPTION_SCHEMA_VERSION, DescriptionSet, MetaDescription, ProcedureDescription,
    TableDescription, TableTypeDescription, TypeDescription, ViewColumn, ViewColumnsOrigin,
    ViewDescription, write_description,
};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tsql_diff_test_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn v2_meta() -> MetaDescription {
    MetaDescription {
        schema_version: DESCRIPTION_SCHEMA_VERSION,
        ..Default::default()
    }
}

/// A one-table set (no constraints, so the canonical writer round-trips it).
fn simple_users_set() -> DescriptionSet {
    DescriptionSet {
        meta: Some(v2_meta()),
        tables: vec![TableDescription {
            schema: "dbo".to_string(),
            name: "Users".to_string(),
            columns: vec![Column {
                name: "Id".to_string(),
                data_type: "int".to_string(),
                nullable: false,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// A table type with one routine that depends on it.
fn type_swap_set(extra_label_column: bool) -> DescriptionSet {
    let mut columns = vec![Column {
        name: "Id".to_string(),
        data_type: "int".to_string(),
        ..Default::default()
    }];
    if extra_label_column {
        columns.push(Column {
            name: "Label".to_string(),
            data_type: "nvarchar(50)".to_string(),
            ..Default::default()
        });
    }
    DescriptionSet {
        meta: Some(v2_meta()),
        types: vec![TypeDescription::Table(TableTypeDescription {
            schema: "dbo".to_string(),
            name: "ItemList".to_string(),
            columns,
            ..Default::default()
        })],
        procedures: vec![ProcedureDescription {
            schema: "dbo".to_string(),
            name: "CalcTotal".to_string(),
            body: "CREATE PROCEDURE dbo.CalcTotal @items dbo.ItemList READONLY AS RETURN 0"
                .to_string(),
            dependencies_references: vec!["dbo.ItemList".to_string()],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// Write a v2 description tree whose only table carries a PRIMARY KEY
/// constraint with the given (auto-generated-looking) name.
fn write_users_tree(root: &std::path::Path, constraint_name: &str) {
    std::fs::create_dir_all(root.join("tables")).expect("mkdir");
    std::fs::write(
        root.join("meta.toml"),
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .expect("write meta");
    let table_toml = format!(
        "[table]\n\
         schema = \"dbo\"\n\
         name = \"Users\"\n\
         \n\
         [[table.columns]]\n\
         name = \"Id\"\n\
         data_type = \"int\"\n\
         nullable = false\n\
         \n\
         [[table.constraints]]\n\
         type = \"PRIMARY KEY\"\n\
         name = \"{constraint_name}\"\n\
         columns = [\"Id\"]\n"
    );
    std::fs::write(root.join("tables").join("dbo.Users.toml"), table_toml).expect("write table");
}

#[test]
fn bad_input_cannot_become_drop() {
    let good = temp_root("bad_good");
    write_description(&good, &simple_users_set()).expect("write good tree");

    let bad = temp_root("bad_bad");
    write_description(&bad, &simple_users_set()).expect("write bad tree");
    std::fs::write(
        bad.join("tables").join("dbo.Users.toml"),
        "table = this is not valid toml {{{",
    )
    .expect("corrupt object file");

    // Strict mode fails closed and produces no changes at all.
    assert!(diff_dirs(&bad, &good, true).is_err());

    // Non-strict mode excludes the unreadable file from BOTH sides, so the
    // unreadable table can never be reported as dropped.
    let changes = diff_dirs(&bad, &good, false).expect("non-strict diff succeeds");
    assert!(
        !changes
            .iter()
            .any(|c| matches!(c, SchemaChange::Drop { .. })),
        "unreadable input must never become a drop: {changes:?}"
    );
}

#[test]
fn changed_table_type_is_swap() {
    let before = temp_root("swap_before");
    write_description(&before, &type_swap_set(false)).expect("write before tree");
    let after = temp_root("swap_after");
    write_description(&after, &type_swap_set(true)).expect("write after tree");

    let changes = diff_dirs(&before, &after, true).expect("diff succeeds");
    match changes
        .iter()
        .find(|c| matches!(c, SchemaChange::TypeSwap { .. }))
    {
        Some(SchemaChange::TypeSwap { dependents, .. }) => {
            assert!(
                dependents.contains(&"dbo.CalcTotal".to_string()),
                "dependent procedure must be listed in the TypeSwap: {dependents:?}"
            );
        }
        other => panic!("expected a TypeSwap change, got {other:?}"),
    }
}

#[test]
fn auto_named_constraint_is_not_noisy() {
    let before = temp_root("auto_before");
    write_users_tree(&before, "PK__Users__3213E83F");
    let after = temp_root("auto_after");
    write_users_tree(&after, "PK__Users__9ABCDEF0");

    let changes = diff_dirs(&before, &after, true).expect("diff succeeds");
    assert!(
        changes.is_empty(),
        "an auto-generated name difference alone must not produce changes: {changes:?}"
    );
}

#[test]
fn version_mismatch_blocks_diff() {
    let v2 = temp_root("ver_v2");
    write_description(&v2, &simple_users_set()).expect("write v2 tree");

    let v1 = temp_root("ver_v1");
    std::fs::create_dir_all(v1.join("tables")).expect("mkdir");
    std::fs::write(
        v1.join("meta.toml"),
        "schema_version = 1\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .expect("write v1 meta");
    std::fs::copy(
        v2.join("tables").join("dbo.Users.toml"),
        v1.join("tables").join("dbo.Users.toml"),
    )
    .expect("copy object file");

    assert!(check_description_versions(&v1, &v2).is_err());
    assert!(diff_dirs(&v1, &v2, true).is_err());
}

// ---------------------------------------------------------------------------
// View comparison rule (T7-P3A): metadata only when both sides are catalog
// ---------------------------------------------------------------------------

/// A one-view set: legacy descriptions carry the exported name only,
/// catalog-verified ones the full field metadata.
fn view_set(
    origin: Option<ViewColumnsOrigin>,
    data_type: Option<&str>,
    nullable: Option<bool>,
) -> DescriptionSet {
    DescriptionSet {
        meta: Some(v2_meta()),
        views: vec![ViewDescription {
            schema: "dbo".to_string(),
            name: "V1".to_string(),
            body: "CREATE VIEW dbo.V1 AS SELECT 1 AS Id".to_string(),
            columns_origin: origin,
            columns: vec![ViewColumn {
                name: "Id".to_string(),
                ordinal: Some(1),
                data_type: data_type.map(str::to_string),
                nullable,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn legacy_vs_enriched_view_is_not_a_change() {
    // Same body and exported names; only the verified metadata differs.
    let before = view_set(None, None, None);
    let after = view_set(Some(ViewColumnsOrigin::Catalog), Some("int"), Some(false));
    let changes = diff_sets(&before, &after).expect("diff succeeds");
    assert!(
        changes.is_empty(),
        "a legacy-vs-enriched pair with the same names and body is no change: {changes:?}"
    );
}

#[test]
fn two_catalog_views_with_type_change_are_a_change() {
    let before = view_set(Some(ViewColumnsOrigin::Catalog), Some("int"), Some(false));
    let after = view_set(
        Some(ViewColumnsOrigin::Catalog),
        Some("bigint"),
        Some(false),
    );
    let changes = diff_sets(&before, &after).expect("diff succeeds");
    match changes.as_slice() {
        [
            SchemaChange::Replace {
                kind: ObjectKind::View,
                qualified_name,
            },
        ] => {
            assert_eq!(qualified_name, "dbo.V1");
        }
        other => panic!("expected one view Replace, got {other:?}"),
    }
}

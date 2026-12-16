//! T3-P1A contract tests: validated complete/partial snapshots and the
//! confirmed legacy CSV conversion. All fixtures are tiny synthetic rows
//! written by this test itself.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tsql_util_tool_v2::data::{
    SnapshotFormat, SnapshotMode, TableSnapshot, TypedValue, convert_legacy_csv, open_table_rows,
    validate_snapshot,
};
use tsql_util_tool_v2::description::{Column, TableDescription};

/// `dbo.Widget`: Id int, Name nvarchar, Status nvarchar, Data varbinary.
const WIDGET_COLS: &[(&str, &str, bool)] = &[
    ("Id", "int", false),
    ("Name", "nvarchar", true),
    ("Status", "nvarchar", true),
    ("Data", "varbinary", true),
];

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t3p1a-{tag}-{}", std::process::id()));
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

fn widget_desc() -> TableDescription {
    TableDescription {
        schema: "dbo".to_string(),
        name: "Widget".to_string(),
        columns: WIDGET_COLS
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

/// Write `<root>/tables/dbo.Widget.toml` (the description-tree contract).
fn write_widget_description(root: &Path) {
    let mut text = String::from("schema = \"dbo\"\nname = \"Widget\"\n");
    for (name, dtype, nullable) in WIDGET_COLS {
        text.push_str(&format!(
            "\n[[columns]]\nname = \"{name}\"\ndata_type = \"{dtype}\"\nnullable = {nullable}\n"
        ));
    }
    write_file(root, "tables/dbo.Widget.toml", &text);
}

fn manifest_text(entries: &str) -> String {
    format!("snapshot_format_version = 1\nengine = \"sqlserver\"\ndialect = \"tsql\"\n{entries}")
}

fn table_entry(mode: &str, format: &str, path: &str, row_count: u64, sha256: &str) -> String {
    format!(
        "\n[[tables]]\nname = \"dbo.Widget\"\nmode = \"{mode}\"\nformat = \"{format}\"\npath = \"{path}\"\nrow_count = {row_count}\nsha256 = \"{sha256}\"\n"
    )
}

/// Build a valid complete Parquet snapshot of `dbo.Widget` via the confirmed
/// legacy conversion; returns the published entry.
fn make_complete_snapshot(root: &Path) -> TableSnapshot {
    write_widget_description(root);
    let csv = "Id,Name,Status,Data\n1,Alpha,OK,aGVsbG8=\n2,__NULL__,__NULL__,__NULL__\n";
    write_file(root, "legacy.csv", csv);
    convert_legacy_csv(&root.join("legacy.csv"), &widget_desc(), root, true).unwrap()
}

/// Missing manifest, a CSV tagged `complete`, or a checksum mismatch must
/// each fail validation: an unpublished or wrongly tagged input can never be
/// treated as an authoritative (possibly empty) table.
#[test]
fn wrong_mode_or_unpublished_data_fails() {
    // (a) data file without any manifest: unpublished snapshot.
    let root = temp_root("miss");
    write_widget_description(&root);
    let csv = "Id,Name,Data\n1,Alpha,aGVsbG8=\n";
    write_file(&root, "data/dbo.Widget.csv", csv);
    assert!(validate_snapshot(&root).is_err());

    // (b) CSV tagged complete: mode/format disagree.
    let root = temp_root("mode");
    write_widget_description(&root);
    let csv = "Id,Name,Data\n1,Alpha,aGVsbG8=\n";
    write_file(&root, "data/dbo.Widget.csv", csv);
    write_file(
        &root,
        "manifest.toml",
        &manifest_text(&table_entry(
            "complete",
            "csv",
            "data/dbo.Widget.csv",
            1,
            &sha_hex(csv),
        )),
    );
    assert!(validate_snapshot(&root).is_err());

    // (c) checksum mismatch on a real converted Parquet snapshot.
    let root = temp_root("sha");
    make_complete_snapshot(&root);
    let manifest = fs::read_to_string(root.join("manifest.toml")).unwrap();
    let tampered = manifest.replacen("sha256 = \"", "sha256 = \"ff", 1);
    assert_ne!(manifest, tampered);
    fs::write(root.join("manifest.toml"), tampered).unwrap();
    assert!(validate_snapshot(&root).is_err());
}

/// In the new partial CSV contract an absent column means "leave unchanged"
/// (it never appears in a TypedRow) while an explicit NULL cell sets NULL;
/// a literal `__NULL__` text is NOT NULL in the new format.
#[test]
fn partial_csv_omitted_columns_are_unchanged() {
    let root = temp_root("part");
    write_widget_description(&root);
    // Status exists in the description but is absent from the CSV header;
    // row 2 sets Name to explicit NULL; row 3 carries literal `__NULL__`.
    let csv = "Id,Name,Data\n1,Alpha,aGVsbG8=\n2,,\n3,__NULL__,\n".to_string();
    write_file(&root, "data/dbo.Widget.csv", &csv);
    write_file(
        &root,
        "manifest.toml",
        &manifest_text(&table_entry(
            "partial",
            "csv",
            "data/dbo.Widget.csv",
            3,
            &sha_hex(&csv),
        )),
    );

    let manifest = validate_snapshot(&root).unwrap();
    assert_eq!(manifest.tables.len(), 1);
    let entry = &manifest.tables[0];
    assert_eq!(entry.mode, SnapshotMode::Partial);
    assert_eq!(entry.format, SnapshotFormat::Csv);

    let rows: Vec<_> = open_table_rows(&root, entry)
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 3);

    // Absent description column "Status" is unchanged: never in a TypedRow.
    for row in &rows {
        assert!(row.get("Status").is_none(), "absent column must not appear");
    }

    // Row 1: text and base64 binary decoded via the description type tag.
    assert_eq!(rows[0].get("Id"), Some(&TypedValue::Int(1)));
    assert_eq!(rows[0].get("Name"), Some(&TypedValue::Text("Alpha".into())));
    assert_eq!(
        rows[0].get("Data"),
        Some(&TypedValue::Bytes(b"hello".to_vec()))
    );

    // Row 2: empty cells are explicit NULLs, distinct from absent columns.
    assert_eq!(rows[1].get("Id"), Some(&TypedValue::Int(2)));
    assert_eq!(rows[1].get("Name"), Some(&TypedValue::Null));
    assert_eq!(rows[1].get("Data"), Some(&TypedValue::Null));

    // Row 3: literal `__NULL__` is plain text in the new format.
    assert_eq!(rows[2].get("Id"), Some(&TypedValue::Int(3)));
    assert_eq!(
        rows[2].get("Name"),
        Some(&TypedValue::Text("__NULL__".into()))
    );
}

/// The legacy conversion is refused without explicit confirmation and then
/// writes nothing; with confirmation it publishes validated Parquet plus a
/// manifest entry recording provenance.
#[test]
fn legacy_conversion_requires_confirmation() {
    let root = temp_root("legacy");
    write_widget_description(&root);
    let csv = "Id,Name,Status,Data\n1,Alpha,OK,aGVsbG8=\n2,__NULL__,__NULL__,__NULL__\n";
    let source = root.join("legacy.csv");
    fs::write(&source, csv).unwrap();

    // Refused: no Parquet and no manifest are created.
    assert!(convert_legacy_csv(&source, &widget_desc(), &root, false).is_err());
    assert!(!root.join("data/dbo.Widget.parquet").exists());
    assert!(!root.join("manifest.toml").exists());
    assert!(!root.join("data/dbo.Widget.parquet.tmp").exists());

    // Confirmed: validated, readable back, provenance recorded.
    let entry = convert_legacy_csv(&source, &widget_desc(), &root, true).unwrap();
    assert_eq!(entry.mode, SnapshotMode::Complete);
    assert_eq!(entry.format, SnapshotFormat::Parquet);
    assert_eq!(entry.row_count, 2);
    let provenance = entry.provenance.as_ref().unwrap();
    assert_eq!(provenance.source_file, "legacy.csv");
    assert_eq!(provenance.source_sha256, sha_hex(csv));

    let manifest = validate_snapshot(&root).unwrap();
    assert_eq!(manifest.tables.len(), 1);
    let rows: Vec<_> = open_table_rows(&root, &manifest.tables[0])
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(rows.len(), 2);
    // Legacy `__NULL__` decoded to NULL; legacy base64 decoded to bytes.
    assert_eq!(rows[0].get("Name"), Some(&TypedValue::Text("Alpha".into())));
    assert_eq!(
        rows[0].get("Data"),
        Some(&TypedValue::Bytes(b"hello".to_vec()))
    );
    assert_eq!(rows[1].get("Name"), Some(&TypedValue::Null));
    assert_eq!(rows[1].get("Data"), Some(&TypedValue::Null));
}

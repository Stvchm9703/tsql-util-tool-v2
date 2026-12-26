//! T4-P1A contract tests: explicit JSON/YAML description interchange and
//! Excel/JSON data adapters. All fixtures are tiny synthetic values written
//! by this test itself.

use std::fs;
use std::path::PathBuf;

use rust_xlsxwriter::{ExcelDateTime, Workbook};
use tsql_util_tool_v2::data::{
    DataInterchange, NullPolicy, SnapshotFormat, SnapshotMode, TypedValue, import_patch,
    open_table_rows, validate_snapshot,
};
use tsql_util_tool_v2::description::{
    AliasTypeDescription, Column, DescriptionExport, DescriptionSet, FunctionDescription,
    IndexColumn, IndexDescription, MetaDescription, Parameter, ProcedureDescription,
    SynonymDescription, TableDescription, TableTypeDescription, TypeDescription, ViewColumn,
    ViewDescription, export_descriptions, import_descriptions,
};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t4p1a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// `dbo.Widget`: Id int, Name nvarchar, Data varbinary.
fn widget_desc() -> TableDescription {
    TableDescription {
        schema: "dbo".into(),
        name: "Widget".into(),
        columns: vec![
            Column {
                name: "Id".into(),
                data_type: "int".into(),
                nullable: false,
                ..Column::default()
            },
            Column {
                name: "Name".into(),
                data_type: "nvarchar".into(),
                nullable: true,
                ..Column::default()
            },
            Column {
                name: "Data".into(),
                data_type: "varbinary".into(),
                nullable: true,
                ..Column::default()
            },
        ],
        ..TableDescription::default()
    }
}

/// An Excel blank cell is ambiguous; with `BlankIsError` the import must
/// fail naming sheet/row/column, and with an explicit policy it imports as
/// a partial snapshot. There is no default policy.
#[test]
fn excel_blank_requires_null_policy() {
    let dir = temp_dir("blank");
    let xlsx = dir.join("blank.xlsx");
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.write(0, 0, "Id").unwrap();
    ws.write(0, 1, "Name").unwrap();
    ws.write(1, 0, 1_i64).unwrap();
    // (1, 1) stays blank on purpose.
    wb.save(&xlsx).unwrap();

    let table = widget_desc();
    let dest = dir.join("err-dest");
    fs::create_dir_all(&dest).unwrap();
    let err = import_patch(
        &xlsx,
        DataInterchange::Excel,
        &table,
        NullPolicy::BlankIsError,
        &dest,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("Sheet1"), "error must name the sheet: {msg}");
    assert!(msg.contains("row"), "error must name the row: {msg}");
    assert!(msg.contains("Name"), "error must name the column: {msg}");

    // Explicit policies import fine and always stay partial.
    for policy in [NullPolicy::BlankIsNull, NullPolicy::BlankIsEmptyString] {
        let dest = dir.join(format!("ok-{:?}-dest", policy));
        fs::create_dir_all(&dest).unwrap();
        let entry = import_patch(&xlsx, DataInterchange::Excel, &table, policy, &dest).unwrap();
        assert_eq!(entry.mode, SnapshotMode::Partial);
        assert_eq!(entry.format, SnapshotFormat::Csv);
    }
}

/// Imported data is ALWAYS a partial snapshot, even when every row of the
/// table is present: it can never become complete by file extension.
#[test]
fn json_import_remains_partial() {
    let dir = temp_dir("json");
    let json_file = dir.join("patch.json");
    fs::write(
        &json_file,
        concat!(
            r#"{"table":"dbo.Widget","mode":"partial","columns":["Id","Name","Data"],"#,
            r#""rows":[{"Id":1,"Name":"Alpha","Data":{"base64":"aGVsbG8="}},"#,
            r#"{"Id":2,"Name":null,"Data":null}]}"#,
        ),
    )
    .unwrap();

    let table = widget_desc();
    let dest = dir.join("dest");
    fs::create_dir_all(&dest).unwrap();
    let entry = import_patch(
        &json_file,
        DataInterchange::Json,
        &table,
        NullPolicy::BlankIsNull,
        &dest,
    )
    .unwrap();
    assert_eq!(entry.mode, SnapshotMode::Partial);
    assert_eq!(entry.row_count, 2);

    // The destination is a valid snapshot and stays partial.
    let manifest = validate_snapshot(&dest).unwrap();
    assert_eq!(manifest.tables[0].mode, SnapshotMode::Partial);

    // Typed values round-trip through the published partial CSV.
    let stream = open_table_rows(&dest, &entry).unwrap();
    let rows: Vec<_> = stream.map(|r| r.unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].get("Data"),
        Some(&TypedValue::Bytes(b"hello".to_vec()))
    );
    assert_eq!(rows[1].get("Name"), Some(&TypedValue::Null));
}

/// JSON and YAML description round trips preserve raw SQL bodies
/// byte-for-byte, schema_version 2 and view provenance.
#[test]
fn json_yaml_description_round_trip() {
    let set = sample_set();
    for format in [DescriptionExport::Json, DescriptionExport::Yaml] {
        let bytes = export_descriptions(&set, format).unwrap();
        let back = import_descriptions(&bytes, format).unwrap();
        assert_eq!(back.meta.as_ref().unwrap().schema_version, 2);
        assert_eq!(
            back.views[0].body,
            "CREATE VIEW dbo.vwWidget\r\nAS\r\nSELECT Id FROM dbo.Widget\r\nGO\r\n"
        );
        assert_eq!(back, set);
    }
}

/// Excel cell types that cannot be represented losslessly in the column's
/// SQL type are explicit errors; no silent precision loss.
#[test]
fn unsupported_excel_type_is_explicit_error() {
    let dir = temp_dir("types");

    // (a) float cell for a decimal(38,10) column.
    let xlsx = dir.join("float.xlsx");
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.write(0, 0, "Id").unwrap();
    ws.write(0, 1, "Amount").unwrap();
    ws.write(1, 0, 1_i64).unwrap();
    ws.write(1, 1, 12.75_f64).unwrap();
    wb.save(&xlsx).unwrap();
    let table = TableDescription {
        schema: "dbo".into(),
        name: "Amounts".into(),
        columns: vec![
            Column {
                name: "Id".into(),
                data_type: "int".into(),
                nullable: false,
                ..Column::default()
            },
            Column {
                name: "Amount".into(),
                data_type: "decimal(38,10)".into(),
                nullable: true,
                ..Column::default()
            },
        ],
        ..TableDescription::default()
    };
    let dest = dir.join("float-dest");
    fs::create_dir_all(&dest).unwrap();
    let err = import_patch(
        &xlsx,
        DataInterchange::Excel,
        &table,
        NullPolicy::BlankIsNull,
        &dest,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("Amount"),
        "error must name the column: {err}"
    );

    // (b) typed date cell for a datetime column: Excel dates are
    // float-backed and could silently lose precision.
    let xlsx = dir.join("date.xlsx");
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.write(0, 0, "Id").unwrap();
    ws.write(0, 1, "When").unwrap();
    ws.write(1, 0, 1_i64).unwrap();
    ws.write(1, 1, ExcelDateTime::from_ymd(2026, 1, 1).unwrap())
        .unwrap();
    wb.save(&xlsx).unwrap();
    let table = TableDescription {
        schema: "dbo".into(),
        name: "Events".into(),
        columns: vec![
            Column {
                name: "Id".into(),
                data_type: "int".into(),
                nullable: false,
                ..Column::default()
            },
            Column {
                name: "When".into(),
                data_type: "datetime".into(),
                nullable: true,
                ..Column::default()
            },
        ],
        ..TableDescription::default()
    };
    let dest = dir.join("date-dest");
    fs::create_dir_all(&dest).unwrap();
    assert!(
        import_patch(
            &xlsx,
            DataInterchange::Excel,
            &table,
            NullPolicy::BlankIsNull,
            &dest,
        )
        .is_err()
    );
}

fn sample_set() -> DescriptionSet {
    DescriptionSet {
        meta: Some(MetaDescription::default()),
        tables: vec![widget_desc()],
        views: vec![ViewDescription {
            schema: "dbo".into(),
            name: "vwWidget".into(),
            body: "CREATE VIEW dbo.vwWidget\r\nAS\r\nSELECT Id FROM dbo.Widget\r\nGO\r\n".into(),
            columns: vec![ViewColumn {
                name: "Id".into(),
                source_schema: "dbo".into(),
                source_object: "Widget".into(),
                source_column: "Id".into(),
                source_kind: "table".into(),
                ..Default::default()
            }],
            ..ViewDescription::default()
        }],
        procedures: vec![ProcedureDescription {
            schema: "dbo".into(),
            name: "uspGetWidget".into(),
            body: "CREATE PROCEDURE dbo.uspGetWidget\r\nAS\r\nSELECT Id FROM dbo.Widget\r\nGO\r\n"
                .into(),
            parameters: vec![Parameter {
                name: "@Id".into(),
                data_type: "int".into(),
                ..Parameter::default()
            }],
            ..ProcedureDescription::default()
        }],
        functions: vec![FunctionDescription {
            schema: "dbo".into(),
            name: "fnOne".into(),
            body: "CREATE FUNCTION dbo.fnOne () RETURNS INT AS BEGIN RETURN 1 END".into(),
            parameters: Vec::new(),
            return_type: Some("int".into()),
            ..FunctionDescription::default()
        }],
        indexes: vec![IndexDescription {
            schema: "dbo".into(),
            table: "Widget".into(),
            name: "IX_Widget_Id".into(),
            unique: true,
            columns: vec![IndexColumn {
                name: "Id".into(),
                ..IndexColumn::default()
            }],
            ..IndexDescription::default()
        }],
        types: vec![
            TypeDescription::Alias(AliasTypeDescription {
                schema: "dbo".into(),
                name: "Code".into(),
                base_type: "varchar".into(),
                nullable: false,
            }),
            TypeDescription::Table(TableTypeDescription {
                schema: "dbo".into(),
                name: "IdTable".into(),
                columns: vec![Column {
                    name: "Id".into(),
                    data_type: "int".into(),
                    nullable: false,
                    ..Column::default()
                }],
                ..TableTypeDescription::default()
            }),
        ],
        synonyms: vec![SynonymDescription {
            schema: "dbo".into(),
            name: "synWidget".into(),
            target_schema: "dbo".into(),
            target_name: "Widget".into(),
            ..SynonymDescription::default()
        }],
    }
}

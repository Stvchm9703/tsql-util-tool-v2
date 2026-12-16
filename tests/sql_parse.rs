//! Contract tests for GO-aware batch splitting and DDL directory parsing.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::sql::{parse_ddl_dir, split_go_batches};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_root(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("tsql_parse_test_{tag}_{}_{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

#[test]
fn go_inside_string_or_comment() {
    // Baseline (MDX example): the GO inside the string literal is not a break.
    let batches = split_go_batches("SELECT 'GO';\nGO\nSELECT 2;").unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].sql, "SELECT 'GO';");
    assert_eq!(batches[1].sql, "SELECT 2;");

    // GO inside a -- comment on its own line: not a break.
    let batches = split_go_batches("SELECT 1 -- GO\nGO\nSELECT 3").unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].sql, "SELECT 1 -- GO");
    assert_eq!(batches[1].sql, "SELECT 3");

    // GO inside a /* */ block comment spanning lines: not a break.
    let batches = split_go_batches("SELECT 1\n/* GO\nGO\n*/\nSELECT 2\nGO\nSELECT 3").unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].sql, "SELECT 1\n/* GO\nGO\n*/\nSELECT 2");
    assert_eq!(batches[1].sql, "SELECT 3");

    // GO inside a string opened on a previous line: not a break.
    let batches = split_go_batches("SELECT 'a\nGO\nb' AS x;\nGO\nSELECT 9;").unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].sql, "SELECT 'a\nGO\nb' AS x;");
    assert_eq!(batches[1].sql, "SELECT 9;");

    // Case-insensitive separator; a trailing -- comment still separates.
    let batches = split_go_batches("select 1\ngo -- next batch\nselect 2").unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[0].sql, "select 1");
    assert_eq!(batches[1].sql, "select 2");

    // GO not alone on its line is plain SQL, not a separator.
    let batches = split_go_batches("SELECT 1 GO\nSELECT 2").unwrap();
    assert_eq!(batches.len(), 1);
}

#[test]
fn unsupported_directive_fails() {
    // GO with a batch count: rejected with the offending line number.
    let err = split_go_batches("SELECT 1;\nGO 3\nSELECT 2;").unwrap_err();
    assert!(matches!(err, ToolError::Unsupported(_)), "{err:?}");
    assert!(err.to_string().contains("line 2"), "{err}");

    // sqlcmd directive: rejected with the offending line number.
    let err = split_go_batches(":r file.sql\nSELECT 1;").unwrap_err();
    assert!(matches!(err, ToolError::Unsupported(_)), "{err:?}");
    assert!(err.to_string().contains("line 1"), "{err}");

    // A directory containing such a script yields no partial result.
    let dir = temp_root("unsupported");
    write(
        &dir.join("batch.sql"),
        "CREATE TABLE dbo.T (Id INT);\nGO 3\nCREATE TABLE dbo.U (Id INT);\n",
    );
    let err = parse_ddl_dir(&dir, "TestDb").unwrap_err();
    assert!(matches!(err, ToolError::Unsupported(_)), "{err:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn view_alias_provenance() {
    let dir = temp_root("provenance");

    write(
        &dir.join("01_tables.sql"),
        "CREATE TABLE dbo.ItemPriceCategory (
    ItemPriceCategoryId INT NOT NULL PRIMARY KEY,
    Name NVARCHAR(100) NOT NULL,
    Price DECIMAL(18, 2) NULL
);
GO
CREATE TABLE dbo.Product (
    ProductId INT NOT NULL PRIMARY KEY,
    ItemPriceCategoryId INT NULL
);
",
    );

    write(
        &dir.join("02_synonym.sql"),
        "CREATE SYNONYM dbo.ItemPriceCategorySyn FOR dbo.ItemPriceCategory;\n",
    );

    write(
        &dir.join("03_views.sql"),
        "CREATE VIEW dbo.StarView AS
SELECT ipc.*
FROM dbo.ItemPriceCategory AS ipc;
GO
CREATE VIEW dbo.NamedView AS
SELECT ipc.Name AS ProductName, ipc.Price
FROM dbo.ItemPriceCategory AS ipc;
GO
CREATE VIEW dbo.SynonymView AS
SELECT s.ItemPriceCategoryId, s.Name
FROM dbo.ItemPriceCategorySyn AS s;
GO
CREATE VIEW dbo.OverView AS
SELECT v.ProductName
FROM dbo.NamedView AS v;
",
    );

    write(
        &dir.join("04_procs.sql"),
        "CREATE PROCEDURE dbo.GetPrice
    @id INT,
    @name NVARCHAR(50) = N'x'
AS
SELECT Price FROM dbo.ItemPriceCategory WHERE ItemPriceCategoryId = @id;
GO
CREATE FUNCTION dbo.Double(@x INT) RETURNS INT AS
BEGIN
    RETURN @x * 2;
END
",
    );

    let set = parse_ddl_dir(&dir, "TestDb").unwrap();

    // ---- tables interpreted structurally
    assert_eq!(set.tables.len(), 2);
    let t = set
        .tables
        .iter()
        .find(|t| t.name == "ItemPriceCategory")
        .unwrap();
    assert_eq!(t.schema, "dbo");
    let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["ItemPriceCategoryId", "Name", "Price"]);
    assert!(!t.columns[0].nullable);
    assert!(!t.columns[1].nullable);
    assert!(t.columns[2].nullable);
    assert!(t.columns[0].data_type.eq_ignore_ascii_case("INT"));
    assert!(
        t.columns[1]
            .data_type
            .to_uppercase()
            .starts_with("NVARCHAR")
    );
    assert!(t.columns[2].data_type.to_uppercase().starts_with("DECIMAL"));
    assert_eq!(t.constraints.len(), 1);
    assert_eq!(t.constraints[0].constraint_type, "PRIMARY KEY");
    assert_eq!(t.constraints[0].columns, ["ItemPriceCategoryId"]);

    // ---- alias `ipc.*` expands to ordered resolved columns
    let star = set.views.iter().find(|v| v.name == "StarView").unwrap();
    assert_eq!(star.columns.len(), 3);
    assert_eq!(star.columns[0].name, "ItemPriceCategoryId");
    assert_eq!(star.columns[0].source_schema, "dbo");
    assert_eq!(star.columns[0].source_object, "ItemPriceCategory");
    assert_eq!(star.columns[0].source_column, "ItemPriceCategoryId");
    assert_eq!(star.columns[0].source_kind, "table");
    assert_eq!(star.columns[2].name, "Price");
    assert_eq!(star.columns[2].source_column, "Price");

    // ---- aliased columns keep provenance under the alias name
    let named = set.views.iter().find(|v| v.name == "NamedView").unwrap();
    assert_eq!(named.columns.len(), 2);
    assert_eq!(named.columns[0].name, "ProductName");
    assert_eq!(named.columns[0].source_schema, "dbo");
    assert_eq!(named.columns[0].source_object, "ItemPriceCategory");
    assert_eq!(named.columns[0].source_column, "Name");
    assert_eq!(named.columns[0].source_kind, "table");
    assert_eq!(named.columns[1].name, "Price");
    assert_eq!(named.columns[1].source_column, "Price");

    // ---- view over a synonym records the resolved base table
    let syn = set.views.iter().find(|v| v.name == "SynonymView").unwrap();
    assert_eq!(syn.columns.len(), 2);
    for c in &syn.columns {
        assert_eq!(c.source_schema, "dbo");
        assert_eq!(c.source_object, "ItemPriceCategory");
        assert_eq!(c.source_kind, "table");
    }
    assert_eq!(syn.columns[0].source_column, "ItemPriceCategoryId");
    assert_eq!(syn.columns[1].source_column, "Name");

    // ---- view-of-view provenance
    let over = set.views.iter().find(|v| v.name == "OverView").unwrap();
    assert_eq!(over.columns.len(), 1);
    assert_eq!(over.columns[0].name, "ProductName");
    assert_eq!(over.columns[0].source_schema, "dbo");
    assert_eq!(over.columns[0].source_object, "NamedView");
    assert_eq!(over.columns[0].source_column, "ProductName");
    assert_eq!(over.columns[0].source_kind, "view");

    // ---- dependency order: base views before the view built on them
    let pos = |name: &str| set.views.iter().position(|v| v.name == name).unwrap();
    assert!(pos("NamedView") < pos("OverView"));
    assert!(pos("StarView") < pos("OverView"));

    // ---- bodies stay verbatim
    assert_eq!(
        named.body,
        "CREATE VIEW dbo.NamedView AS\nSELECT ipc.Name AS ProductName, ipc.Price\nFROM dbo.ItemPriceCategory AS ipc;"
    );

    // ---- procedure body verbatim + parameters
    assert_eq!(set.procedures.len(), 1);
    let p = &set.procedures[0];
    assert_eq!(p.schema, "dbo");
    assert_eq!(p.name, "GetPrice");
    assert!(p.body.contains("CREATE PROCEDURE dbo.GetPrice"));
    assert!(
        p.body
            .contains("SELECT Price FROM dbo.ItemPriceCategory WHERE ItemPriceCategoryId = @id;")
    );
    assert_eq!(p.parameters.len(), 2);
    assert_eq!(p.parameters[0].name, "@id");
    assert!(p.parameters[0].data_type.eq_ignore_ascii_case("INT"));
    assert_eq!(p.parameters[0].direction, "in");
    assert_eq!(p.parameters[1].name, "@name");
    assert!(
        p.parameters[1]
            .data_type
            .to_uppercase()
            .starts_with("NVARCHAR")
    );
    assert_eq!(p.parameters[1].default.as_deref(), Some("N'x'"));

    // ---- function body verbatim + return type
    assert_eq!(set.functions.len(), 1);
    let f = &set.functions[0];
    assert_eq!(f.name, "Double");
    assert_eq!(f.return_type.as_deref(), Some("INT"));
    assert!(f.body.contains("RETURN @x * 2;"));
    assert_eq!(f.parameters.len(), 1);
    assert_eq!(f.parameters[0].name, "@x");

    // ---- synonym recorded with its target
    assert_eq!(set.synonyms.len(), 1);
    assert_eq!(set.synonyms[0].name, "ItemPriceCategorySyn");
    assert_eq!(set.synonyms[0].target_schema, "dbo");
    assert_eq!(set.synonyms[0].target_name, "ItemPriceCategory");

    let _ = fs::remove_dir_all(&dir);
}

//! Typed diff detail tests: the legacy `diff_sets` output must equal the
//! `ChangeRecord` projection element-for-element over every schema-change
//! fixture, column alters keep before/after detail, procedure bodies carry
//! line-numbered hunks, CRLF-only differences normalize away, and ids are
//! deterministic.

use tsql_util_tool_v2::diff::{
    ChangeAction, ChangeRecord, HunkLine, ObjectDetail, ObjectKind, SchemaChange, diff_sets,
    diff_sets_detailed,
};
use tsql_util_tool_v2::{
    AliasTypeDescription, Column, Constraint, DESCRIPTION_SCHEMA_VERSION, DescriptionSet,
    FunctionDescription, IndexColumn, IndexDescription, MetaDescription, Parameter,
    ProcedureDescription, SynonymDescription, TableDescription, TableTypeDescription,
    TypeDescription, ViewColumn, ViewColumnsOrigin, ViewDescription,
};

const VIEW_BODY_A: &str = "CREATE VIEW dbo.V1 AS SELECT Id FROM dbo.Users";
const VIEW_BODY_B: &str = "CREATE VIEW dbo.V1 AS SELECT Id, Name FROM dbo.Users";

fn v2_meta() -> MetaDescription {
    MetaDescription {
        schema_version: DESCRIPTION_SCHEMA_VERSION,
        ..Default::default()
    }
}

/// A v2 description set with objects added by the closure.
fn fixture(build: impl FnOnce(&mut DescriptionSet)) -> DescriptionSet {
    let mut set = DescriptionSet {
        meta: Some(v2_meta()),
        ..Default::default()
    };
    build(&mut set);
    set
}

fn column(name: &str, data_type: &str) -> Column {
    Column {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable: false,
        ..Default::default()
    }
}

fn pk_constraint(name: &str) -> Constraint {
    Constraint {
        constraint_type: "PRIMARY KEY".to_string(),
        name: name.to_string(),
        columns: vec!["Id".to_string()],
        ..Default::default()
    }
}

fn table(name: &str, columns: Vec<Column>, constraints: Vec<Constraint>) -> TableDescription {
    TableDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        columns,
        constraints,
        ..Default::default()
    }
}

fn view(name: &str, body: &str, columns: Vec<&str>) -> ViewDescription {
    ViewDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        body: body.to_string(),
        columns: columns
            .iter()
            .map(|c| ViewColumn {
                name: c.to_string(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// A catalog-verified view: full field metadata with `columns_origin`.
fn catalog_view(name: &str, body: &str, columns: Vec<(&str, &str, bool)>) -> ViewDescription {
    ViewDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        body: body.to_string(),
        columns_origin: Some(ViewColumnsOrigin::Catalog),
        columns: columns
            .iter()
            .enumerate()
            .map(|(i, (n, ty, nullable))| ViewColumn {
                name: n.to_string(),
                ordinal: Some(i as u32 + 1),
                data_type: Some(ty.to_string()),
                nullable: Some(*nullable),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn procedure(name: &str, body: &str) -> ProcedureDescription {
    ProcedureDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        body: body.to_string(),
        ..Default::default()
    }
}

fn function(name: &str, body: &str, return_type: &str) -> FunctionDescription {
    FunctionDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        body: body.to_string(),
        return_type: Some(return_type.to_string()),
        ..Default::default()
    }
}

fn index(name: &str, table_name: &str, unique: bool) -> IndexDescription {
    IndexDescription {
        schema: "dbo".to_string(),
        table: table_name.to_string(),
        name: name.to_string(),
        unique,
        columns: vec![IndexColumn {
            name: "Id".to_string(),
            direction: "ASC".to_string(),
        }],
        ..Default::default()
    }
}

fn synonym(name: &str, target: &str) -> SynonymDescription {
    SynonymDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        target_schema: "dbo".to_string(),
        target_name: target.to_string(),
        ..Default::default()
    }
}

fn alias_type(name: &str, base_type: &str) -> TypeDescription {
    TypeDescription::Alias(AliasTypeDescription {
        schema: "dbo".to_string(),
        name: name.to_string(),
        base_type: base_type.to_string(),
        nullable: false,
    })
}

fn table_type(columns: Vec<Column>) -> TypeDescription {
    TypeDescription::Table(TableTypeDescription {
        schema: "dbo".to_string(),
        name: "ItemList".to_string(),
        columns,
        ..Default::default()
    })
}

/// A procedure whose `dependencies.references` mention `dbo.ItemList`.
fn dependent_procedure() -> ProcedureDescription {
    ProcedureDescription {
        schema: "dbo".to_string(),
        name: "CalcTotal".to_string(),
        body: "CREATE PROCEDURE dbo.CalcTotal @items dbo.ItemList READONLY AS RETURN 0".to_string(),
        dependencies_references: vec!["dbo.ItemList".to_string()],
        ..Default::default()
    }
}

/// Every schema-change fixture shape (mirroring `tests/schema_changes.rs`)
/// plus one pair per object kind and action.
fn projection_fixtures() -> Vec<(&'static str, DescriptionSet, DescriptionSet)> {
    let mut out: Vec<(&'static str, DescriptionSet, DescriptionSet)> = Vec::new();

    // identical sets: no changes at all (simple_users_set fixture)
    out.push((
        "identical sets",
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
    ));

    // column add / drop / alter
    out.push((
        "column add",
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int"), column("Name", "nvarchar(50)")],
                vec![],
            ))
        }),
    ));
    out.push((
        "column drop",
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int"), column("Name", "nvarchar(50)")],
                vec![],
            ))
        }),
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
    ));
    out.push((
        "column alter",
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "bigint")], vec![]))
        }),
    ));

    // constraints (write_users_tree fixtures): a manual rename is a change,
    // auto-generated name noise is not
    out.push((
        "manual constraint rename",
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int")],
                vec![pk_constraint("PK_Users")],
            ))
        }),
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int")],
                vec![pk_constraint("PK_Users_2")],
            ))
        }),
    ));
    out.push((
        "auto-named constraint noise",
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int")],
                vec![pk_constraint("PK__Users__3213E83F")],
            ))
        }),
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int")],
                vec![pk_constraint("PK__Users__9ABCDEF0")],
            ))
        }),
    ));
    out.push((
        "column and constraint change together",
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "int")],
                vec![pk_constraint("PK_Users")],
            ))
        }),
        fixture(|s| {
            s.tables.push(table(
                "Users",
                vec![column("Id", "bigint")],
                vec![pk_constraint("PK_Users_2")],
            ))
        }),
    ));

    // table add / drop
    out.push((
        "table add",
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]));
            s.tables
                .push(table("Orders", vec![column("Id", "int")], vec![]));
        }),
    ));
    out.push((
        "table drop",
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]));
            s.tables
                .push(table("Orders", vec![column("Id", "int")], vec![]));
        }),
        fixture(|s| {
            s.tables
                .push(table("Users", vec![column("Id", "int")], vec![]))
        }),
    ));

    // views: add, drop, body alter, column alter
    out.push((
        "view add",
        fixture(|_| {}),
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]))),
    ));
    out.push((
        "view drop",
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]))),
        fixture(|_| {}),
    ));
    out.push((
        "view body alter",
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]))),
        fixture(|s| s.views.push(view("V1", VIEW_BODY_B, vec!["Id"]))),
    ));
    out.push((
        "view columns alter",
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]))),
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id", "Name"]))),
    ));

    // views: a legacy parser-only description vs a catalog-enriched one
    // with the same names and body is no change; two catalog-verified views
    // whose field metadata changed are
    out.push((
        "view legacy vs enriched no change",
        fixture(|s| s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]))),
        fixture(|s| {
            s.views
                .push(catalog_view("V1", VIEW_BODY_A, vec![("Id", "int", false)]))
        }),
    ));
    out.push((
        "view catalog metadata alter",
        fixture(|s| {
            s.views
                .push(catalog_view("V1", VIEW_BODY_A, vec![("Id", "int", false)]))
        }),
        fixture(|s| {
            s.views.push(catalog_view(
                "V1",
                VIEW_BODY_A,
                vec![("Id", "bigint", false)],
            ))
        }),
    ));

    // procedures: add, drop, body alter, parameter alter
    out.push((
        "procedure add",
        fixture(|_| {}),
        fixture(|s| {
            s.procedures
                .push(procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 1"))
        }),
    ));
    out.push((
        "procedure drop",
        fixture(|s| {
            s.procedures
                .push(procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 1"))
        }),
        fixture(|_| {}),
    ));
    out.push((
        "procedure body alter",
        fixture(|s| {
            s.procedures
                .push(procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 1"))
        }),
        fixture(|s| {
            s.procedures
                .push(procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 2"))
        }),
    ));
    out.push((
        "procedure parameter alter",
        fixture(|s| {
            s.procedures
                .push(procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 1"))
        }),
        fixture(|s| {
            s.procedures.push(ProcedureDescription {
                parameters: vec![Parameter {
                    name: "@a".to_string(),
                    data_type: "int".to_string(),
                    direction: "in".to_string(),
                    ..Default::default()
                }],
                ..procedure("P1", "CREATE PROCEDURE dbo.P1 AS SELECT 1")
            })
        }),
    ));

    // CRLF-only body difference: still a byte-level change today
    let lf_body = "CREATE PROCEDURE dbo.P\nAS\nBEGIN\n    SELECT 1;\nEND\n";
    let crlf_body = lf_body.replace('\n', "\r\n");
    out.push((
        "crlf-only body difference",
        fixture(|s| s.procedures.push(procedure("P", &crlf_body))),
        fixture(|s| s.procedures.push(procedure("P", lf_body))),
    ));

    // functions: add, drop, return type alter
    out.push((
        "function add",
        fixture(|_| {}),
        fixture(|s| {
            s.functions.push(function(
                "F1",
                "CREATE FUNCTION dbo.F1() RETURNS int AS BEGIN RETURN 1 END",
                "int",
            ))
        }),
    ));
    out.push((
        "function drop",
        fixture(|s| {
            s.functions.push(function(
                "F1",
                "CREATE FUNCTION dbo.F1() RETURNS int AS BEGIN RETURN 1 END",
                "int",
            ))
        }),
        fixture(|_| {}),
    ));
    out.push((
        "function return type alter",
        fixture(|s| {
            s.functions.push(function(
                "F1",
                "CREATE FUNCTION dbo.F1() RETURNS int AS BEGIN RETURN 1 END",
                "int",
            ))
        }),
        fixture(|s| {
            s.functions.push(function(
                "F1",
                "CREATE FUNCTION dbo.F1() RETURNS bigint AS BEGIN RETURN 1 END",
                "bigint",
            ))
        }),
    ));

    // indexes: add, drop, alter
    out.push((
        "index add",
        fixture(|_| {}),
        fixture(|s| s.indexes.push(index("IX_Users_Id", "Users", false))),
    ));
    out.push((
        "index drop",
        fixture(|s| s.indexes.push(index("IX_Users_Id", "Users", false))),
        fixture(|_| {}),
    ));
    out.push((
        "index alter",
        fixture(|s| s.indexes.push(index("IX_Users_Id", "Users", false))),
        fixture(|s| s.indexes.push(index("IX_Users_Id", "Users", true))),
    ));

    // synonyms: add, drop, alter
    out.push((
        "synonym add",
        fixture(|_| {}),
        fixture(|s| s.synonyms.push(synonym("S1", "Users"))),
    ));
    out.push((
        "synonym drop",
        fixture(|s| s.synonyms.push(synonym("S1", "Users"))),
        fixture(|_| {}),
    ));
    out.push((
        "synonym alter",
        fixture(|s| s.synonyms.push(synonym("S1", "Users"))),
        fixture(|s| s.synonyms.push(synonym("S1", "Customers"))),
    ));

    // alias types: add, drop, alter
    out.push((
        "alias type add",
        fixture(|_| {}),
        fixture(|s| s.types.push(alias_type("Code", "nvarchar(50)"))),
    ));
    out.push((
        "alias type drop",
        fixture(|s| s.types.push(alias_type("Code", "nvarchar(50)"))),
        fixture(|_| {}),
    ));
    out.push((
        "alias type alter",
        fixture(|s| s.types.push(alias_type("Code", "nvarchar(50)"))),
        fixture(|s| s.types.push(alias_type("Code", "nvarchar(100)"))),
    ));

    // table types (type_swap_set fixture): swap with a dependent routine,
    // replace without one
    out.push((
        "table type swap with dependent",
        fixture(|s| {
            s.types.push(table_type(vec![column("Id", "int")]));
            s.procedures.push(dependent_procedure());
        }),
        fixture(|s| {
            s.types.push(table_type(vec![
                column("Id", "int"),
                column("Label", "nvarchar(50)"),
            ]));
            s.procedures.push(dependent_procedure());
        }),
    ));
    out.push((
        "table type replace without dependent",
        fixture(|s| s.types.push(table_type(vec![column("Id", "int")]))),
        fixture(|s| {
            s.types.push(table_type(vec![
                column("Id", "int"),
                column("Label", "nvarchar(50)"),
            ]))
        }),
    ));

    out
}

#[test]
fn projection_equals_legacy_diff_for_every_fixture() {
    for (label, before, after) in projection_fixtures() {
        let legacy = diff_sets(&before, &after).expect("legacy diff succeeds");
        let projected: Vec<SchemaChange> = diff_sets_detailed(&before, &after)
            .iter()
            .map(ChangeRecord::to_schema_change)
            .collect();
        assert_eq!(
            legacy, projected,
            "detailed projection must equal the legacy diff for fixture {label}"
        );
    }
}

#[test]
fn column_alter_keeps_before_and_after() {
    let before = fixture(|s| {
        s.tables
            .push(table("Users", vec![column("Id", "int")], vec![]))
    });
    let after = fixture(|s| {
        s.tables
            .push(table("Users", vec![column("Id", "bigint")], vec![]))
    });

    let records = diff_sets_detailed(&before, &after);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.id, "0001");
    assert_eq!(record.kind, ObjectKind::Column);
    assert_eq!(record.object, "dbo.Users.Id");
    assert_eq!(record.parent.as_deref(), Some("dbo.Users"));
    assert_eq!(record.action, ChangeAction::Alter);
    assert_eq!(
        record.before,
        Some(ObjectDetail::Column(column("Id", "int")))
    );
    assert_eq!(
        record.after,
        Some(ObjectDetail::Column(column("Id", "bigint")))
    );
    assert!(record.hunks.is_empty());
    assert!(record.depends_on.is_empty());
}

#[test]
fn procedure_change_has_line_numbered_hunk() {
    let before_body = "CREATE PROCEDURE dbo.Calc @a int\nAS\nBEGIN\n    SELECT @a;\nEND\n";
    let after_body = "CREATE PROCEDURE dbo.Calc @a int\nAS\nBEGIN\n    SELECT @a + 1;\nEND\n";
    let before = fixture(|s| s.procedures.push(procedure("Calc", before_body)));
    let after = fixture(|s| s.procedures.push(procedure("Calc", after_body)));

    let records = diff_sets_detailed(&before, &after);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.action, ChangeAction::Alter);
    assert_eq!(record.hunks.len(), 1, "one hunk for one changed line");
    let hunk = &record.hunks[0];
    assert_eq!(hunk.before_start, 1, "1-based before-side line numbers");
    assert_eq!(hunk.after_start, 1, "1-based after-side line numbers");
    assert_eq!(
        hunk.lines,
        vec![
            HunkLine::Context("CREATE PROCEDURE dbo.Calc @a int".to_string()),
            HunkLine::Context("AS".to_string()),
            HunkLine::Context("BEGIN".to_string()),
            HunkLine::Removed("    SELECT @a;".to_string()),
            HunkLine::Added("    SELECT @a + 1;".to_string()),
            HunkLine::Context("END".to_string()),
        ]
    );
}

#[test]
fn crlf_only_bodies_produce_no_hunk_lines_beyond_normalization() {
    let lf_body = "CREATE PROCEDURE dbo.P\nAS\nBEGIN\n    SELECT 1;\nEND\n";
    let crlf_body = lf_body.replace('\n', "\r\n");
    let before = fixture(|s| s.procedures.push(procedure("P", &crlf_body)));
    let after = fixture(|s| s.procedures.push(procedure("P", lf_body)));

    let records = diff_sets_detailed(&before, &after);
    assert_eq!(records.len(), 1, "bodies are still byte-compared today");
    assert_eq!(records[0].action, ChangeAction::Alter);
    assert!(
        records[0].hunks.is_empty(),
        "after CRLF->LF normalization the bodies are identical, so no hunk lines"
    );
    assert_eq!(
        records[0].to_schema_change(),
        SchemaChange::Replace {
            kind: ObjectKind::Procedure,
            qualified_name: "dbo.P".to_string(),
        }
    );
}

#[test]
fn ids_are_stable_across_runs() {
    let before = fixture(|s| {
        s.tables
            .push(table("Users", vec![column("Id", "int")], vec![]));
        s.views.push(view("V1", VIEW_BODY_A, vec!["Id"]));
        s.synonyms.push(synonym("S1", "Users"));
    });
    let after = fixture(|s| {
        s.tables.push(table(
            "Users",
            vec![column("Id", "int"), column("Name", "nvarchar(50)")],
            vec![],
        ));
        s.tables
            .push(table("Orders", vec![column("Id", "int")], vec![]));
        s.views.push(view("V1", VIEW_BODY_B, vec!["Id"]));
        s.procedures
            .push(procedure("P2", "CREATE PROCEDURE dbo.P2 AS SELECT 1"));
    });

    let first = diff_sets_detailed(&before, &after);
    let second = diff_sets_detailed(&before, &after);
    assert_eq!(
        first, second,
        "identical inputs must give identical records"
    );

    let ids: Vec<&str> = first.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, vec!["0001", "0002", "0003", "0004", "0005"]);

    // ids follow the sort: kind name, then object, then action
    let objects: Vec<&str> = first.iter().map(|r| r.object.as_str()).collect();
    assert_eq!(
        objects,
        vec![
            "dbo.Users.Name", // column add
            "dbo.P2",         // procedure add
            "dbo.S1",         // synonym drop
            "dbo.Orders",     // table add
            "dbo.V1",         // view alter
        ]
    );
}

#[test]
fn type_swap_record_lists_dependents() {
    let before = fixture(|s| {
        s.types.push(table_type(vec![column("Id", "int")]));
        s.procedures.push(dependent_procedure());
    });
    let after = fixture(|s| {
        s.types.push(table_type(vec![
            column("Id", "int"),
            column("Label", "nvarchar(50)"),
        ]));
        s.procedures.push(dependent_procedure());
    });

    let records = diff_sets_detailed(&before, &after);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.action, ChangeAction::TypeSwap);
    assert_eq!(record.kind, ObjectKind::Type);
    assert_eq!(record.object, "dbo.ItemList");
    assert_eq!(
        record.type_swap_dependents,
        vec!["dbo.CalcTotal".to_string()]
    );
    assert_eq!(
        record.to_schema_change(),
        SchemaChange::TypeSwap {
            qualified_name: "dbo.ItemList".to_string(),
            dependents: vec!["dbo.CalcTotal".to_string()],
        }
    );
    assert_eq!(
        record.before,
        Some(ObjectDetail::Type(table_type(vec![column("Id", "int")])))
    );
    assert_eq!(
        record.after,
        Some(ObjectDetail::Type(table_type(vec![
            column("Id", "int"),
            column("Label", "nvarchar(50)"),
        ])))
    );
}

//! Emitter tests: ALTER VIEW batch validity, staged type-swap order, and
//! identifier bracket-quoting.

use tsql_util_tool_v2::diff::{ObjectKind, SchemaChange, emit_schema_sql};

#[test]
fn view_alter_uses_valid_batch() {
    let changes = vec![
        SchemaChange::Drop {
            kind: ObjectKind::Table,
            qualified_name: "dbo.Users".to_string(),
        },
        SchemaChange::Replace {
            kind: ObjectKind::View,
            qualified_name: "dbo.StatusView".to_string(),
        },
    ];
    let script = emit_schema_sql(&changes).expect("emit");
    let lines: Vec<&str> = script.lines().collect();
    let idx = lines
        .iter()
        .position(|l| l.starts_with("ALTER VIEW "))
        .expect("ALTER VIEW statement emitted");
    assert!(
        lines[idx].starts_with("ALTER VIEW [dbo].[StatusView]"),
        "unexpected statement: {}",
        lines[idx]
    );
    // A GO line precedes the statement, so it is the FIRST statement of its
    // batch; the following GO line closes the batch so nothing else shares it.
    assert_eq!(lines[idx - 1], "GO", "a GO line precedes ALTER VIEW");
    assert_eq!(lines[idx + 1], "GO", "ALTER VIEW is alone in its batch");
}

#[test]
fn type_swap_preserves_dependents() {
    let changes = vec![SchemaChange::TypeSwap {
        qualified_name: "dbo.ItemList".to_string(),
        dependents: vec!["dbo.SumThings".to_string(), "dbo.CalcTotal".to_string()],
    }];
    let script = emit_schema_sql(&changes).expect("emit");
    let stmts: Vec<&str> = script
        .lines()
        .filter(|l| !l.trim().is_empty() && *l != "GO")
        .collect();

    // Every staged statement lives in its own GO-terminated batch.
    for pair in script.lines().collect::<Vec<&str>>().windows(2) {
        let a = pair[0].trim();
        let b = pair[1].trim();
        let a_is_stmt = !a.is_empty() && a != "GO";
        let b_is_stmt = !b.is_empty() && b != "GO";
        assert!(
            !(a_is_stmt && b_is_stmt),
            "statements {a:?} and {b:?} share one batch"
        );
    }

    let pos = |needle: &str| {
        stmts
            .iter()
            .position(|s| s.contains(needle))
            .unwrap_or_else(|| panic!("missing statement containing {needle:?} in:\n{script}"))
    };

    // Staged order: create temp type, ALTER dependents to the temp type,
    // drop the old type, create the new type, ALTER dependents back, drop
    // the temp type. Dependents are handled in sorted order in both phases.
    let create_tmp = pos("CREATE TYPE [dbo].[ItemList__migtmp]");
    let calc_to_tmp = pos("ALTER PROCEDURE [dbo].[CalcTotal]; -- TODO: use");
    let sum_to_tmp = pos("ALTER PROCEDURE [dbo].[SumThings]; -- TODO: use");
    let drop_old = pos("DROP TYPE [dbo].[ItemList];");
    let create_new = pos("CREATE TYPE [dbo].[ItemList];");
    let calc_back = pos("ALTER PROCEDURE [dbo].[CalcTotal]; -- TODO: restore");
    let sum_back = pos("ALTER PROCEDURE [dbo].[SumThings]; -- TODO: restore");
    let drop_tmp = pos("DROP TYPE [dbo].[ItemList__migtmp];");

    assert!(create_tmp < calc_to_tmp, "temp type created before alters");
    assert!(
        calc_to_tmp < sum_to_tmp,
        "dependents altered in sorted order"
    );
    assert!(
        sum_to_tmp < drop_old,
        "old type dropped only after dependents moved to the temp type"
    );
    assert!(
        drop_old < create_new,
        "new type created only after the old name is free"
    );
    assert!(
        create_new < calc_back,
        "dependents restored only after the new type exists"
    );
    assert!(calc_back < sum_back, "dependents restored in sorted order");
    assert!(sum_back < drop_tmp, "temp type dropped last");

    // Both dependents are preserved: each is altered twice (to the temp
    // type, then back).
    assert_eq!(
        script.matches("ALTER PROCEDURE [dbo].[CalcTotal]").count(),
        2
    );
    assert_eq!(
        script.matches("ALTER PROCEDURE [dbo].[SumThings]").count(),
        2
    );
}

#[test]
fn quote_identifier_escapes_bracket() {
    let changes = vec![SchemaChange::Drop {
        kind: ObjectKind::Table,
        qualified_name: "a]b".to_string(),
    }];
    assert!(emit_schema_sql(&changes).expect("emit").contains("[a]]b]"));
}

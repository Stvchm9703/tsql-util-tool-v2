//! T7-P4A contract tests: default SQL renderers, dependency ordering,
//! strict operation templates, the generation policy (error stops, warn
//! continues with blocked dependents), manual markers instead of
//! placeholder DDL, down completeness and assembled-file validation.
//! All fixtures are small synthetic snapshot directories written by this
//! test itself.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::migration::authoring::{ScopedDiff, render_changes, validate_assembled};
use tsql_util_tool_v2::migration::config::{GenerationConfig, OnGenerationError, TemplateBinding};
use tsql_util_tool_v2::migration::manual_markers;
use tsql_util_tool_v2::object_selector::ObjectSelector;
use tsql_util_tool_v2::sql::split_go_batches;

/// One column spec: (name, data_type, nullable, default).
type Col = (&'static str, &'static str, bool, Option<&'static str>);

/// A named PRIMARY KEY on column `a`, appended to a table doc.
const PK_ON_A: &str = "\n[[table.constraints]]\ntype = \"PRIMARY KEY\"\nname = \"pk_t\"\ncolumns = [\"a\"]\n";

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p4a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// One synthetic snapshot directory with a v2 `meta.toml` (no coverage
/// record: operator-supplied, both sides compared as-is).
fn snapshot(root: &Path, name: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("meta.toml"),
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .unwrap();
    dir
}

/// One `dbo.<name>` table doc with the given columns and a raw
/// constraints TOML fragment.
fn write_table(dir: &Path, name: &str, columns: &[Col], constraints: &str) {
    let tables = dir.join("tables");
    fs::create_dir_all(&tables).unwrap();
    let mut doc = format!("[table]\nschema = \"dbo\"\nname = \"{name}\"\n");
    for (col, data_type, nullable, default) in columns {
        doc.push_str(&format!(
            "\n[[table.columns]]\nname = \"{col}\"\ndata_type = \"{data_type}\"\nnullable = {nullable}\n"
        ));
        if let Some(default) = default {
            doc.push_str(&format!("default = \"{default}\"\n"));
        }
    }
    doc.push_str(constraints);
    fs::write(tables.join(format!("{name}.toml")), doc).unwrap();
}

/// One `dbo.<name>` procedure whose body references `dbo.table_a`.
fn write_procedure(dir: &Path, name: &str, body: &str) {
    let procedures = dir.join("procedures");
    fs::create_dir_all(&procedures).unwrap();
    fs::write(
        procedures.join(format!("{name}.toml")),
        format!(
            "[procedure]\nschema = \"dbo\"\nname = \"{name}\"\nbody = '''\n{body}'''\n\n[dependencies]\nreferences = [\"dbo.table_a\"]\n"
        ),
    )
    .unwrap();
}

/// One `dbo.<name>` synonym for `dbo.<target>`.
fn write_synonym(dir: &Path, name: &str, target: &str) {
    let synonyms = dir.join("synonyms");
    fs::create_dir_all(&synonyms).unwrap();
    fs::write(
        synonyms.join(format!("{name}.toml")),
        format!("[synonym]\nschema = \"dbo\"\nname = \"{name}\"\ntarget_schema = \"dbo\"\ntarget_table = \"{target}\"\n"),
    )
    .unwrap();
}

fn diff_of(root: &Path) -> ScopedDiff {
    ScopedDiff::load(
        &root.join("before"),
        &root.join("after"),
        &ObjectSelector::new(&[], &[]).unwrap(),
    )
    .unwrap()
}

fn error_config() -> GenerationConfig {
    GenerationConfig::default()
}

fn warn_config() -> GenerationConfig {
    GenerationConfig {
        on_generation_error: OnGenerationError::Warn,
        templates: BTreeMap::new(),
    }
}

// ---------------------------------------------------------------------------
// default renderers
// ---------------------------------------------------------------------------

#[test]
fn alter_column_states_nullability() {
    let root = temp_root("alter-null");
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("code", "nvarchar(20)", false, None)], "");
    write_table(&before, "u", &[("note", "nvarchar(5)", true, None)], "");
    let after = snapshot(&root, "after");
    write_table(&after, "t", &[("code", "nvarchar(25)", true, None)], "");
    write_table(&after, "u", &[("note", "nvarchar(5)", false, None)], "");

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    assert_eq!(
        out.up.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] ALTER COLUMN [code] nvarchar(25) NULL;\nGO\n"
    );
    assert_eq!(
        out.up.get("0002").unwrap(),
        "ALTER TABLE [dbo].[u] ALTER COLUMN [note] nvarchar(5) NOT NULL;\nGO\n"
    );
    assert!(out.up_complete);
    // Without templates, the down of the widening alter (nvarchar(25) back
    // to nvarchar(20)) narrows and is not reversible; the nullability-only
    // alter alone would be.
    assert!(!out.down_complete);
    assert!(out.down.is_empty());
}

#[test]
fn procedure_change_renders_create_or_alter_in_own_batch() {
    let root = temp_root("proc-batch");
    let before = snapshot(&root, "before");
    write_procedure(
        &before,
        "report",
        "CREATE PROCEDURE dbo.report\nAS\nselect * from table_a;\nselect 2;",
    );
    let after = snapshot(&root, "after");
    write_procedure(
        &after,
        "report",
        "CREATE PROCEDURE dbo.report\nAS\nselect id from table_a;\nselect 2;",
    );

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    let sql = out.up.get("0001").unwrap();
    assert!(
        sql.starts_with("CREATE OR ALTER PROCEDURE dbo.report"),
        "{sql}"
    );
    // Alone in its own GO batch.
    let batches = split_go_batches(sql).unwrap();
    assert_eq!(batches.len(), 1, "{sql}");
    assert!(batches[0].sql.starts_with("CREATE OR ALTER"));
    // The down recreates the before body, also as one batch.
    assert!(out.down_complete, "{:?}", out.failures);
    let down = out.down.get("0001").unwrap();
    assert!(
        down.starts_with("CREATE OR ALTER PROCEDURE dbo.report\nAS\nselect * from table_a;"),
        "{down}"
    );
    assert_eq!(split_go_batches(down).unwrap().len(), 1, "{down}");
}

#[test]
fn not_null_add_without_default_is_manual() {
    let root = temp_root("manual-add");
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("a", "int", false, None)], "");
    let after = snapshot(&root, "after");
    write_table(
        &after,
        "t",
        &[("a", "int", false, None), ("b", "nvarchar(10)", false, None)],
        "",
    );

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert!(!out.up_complete);
    assert_eq!(out.failures.len(), 1, "{:?}", out.failures);
    assert_eq!(out.failures[0].change_id, "0001");
    assert!(out.failures[0].message.contains("NOT NULL"));
    let marker = out.up.get("0001").unwrap();
    assert!(marker.starts_with("-- tsql-util:manual 0001 "), "{marker}");
    assert_eq!(manual_markers(marker), vec!["0001".to_string()]);
    assert!(out.down.is_empty());
    assert!(!out.down_complete);
}

// ---------------------------------------------------------------------------
// generation policy
// ---------------------------------------------------------------------------

#[test]
fn error_policy_stops_and_lists_skipped() {
    let root = temp_root("policy-error");
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("a", "int", false, None)], "");
    let after = snapshot(&root, "after");
    write_table(
        &after,
        "t",
        &[
            ("a", "int", false, None),
            ("b", "nvarchar(10)", false, None), // fails: NOT NULL, no default
            ("c", "int", true, None),           // never attempted
        ],
        "",
    );

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert_eq!(out.failures.len(), 1, "{:?}", out.failures);
    assert_eq!(out.failures[0].change_id, "0001");
    assert_eq!(out.skipped, vec!["0002".to_string()]);
    assert!(!out.up.contains_key("0002"));
    assert!(out.up.get("0001").unwrap().starts_with("-- tsql-util:manual 0001"));
    assert!(!out.up_complete);
}

#[test]
fn warn_policy_continues_and_blocks_dependents() {
    let root = temp_root("policy-warn");
    let before = snapshot(&root, "before");
    write_table(&before, "t1", &[("a", "int", true, None)], "");
    write_table(&before, "t2", &[("b", "int", true, None)], "");
    let after = snapshot(&root, "after");
    // A constraint change on dbo.t1 fails under the default renderer; the
    // new dbo.t1 column is blocked by it; the independent dbo.t2 column
    // still renders.
    write_table(&after, "t1", &[("a", "int", true, None), ("c", "int", true, None)], PK_ON_A);
    write_table(&after, "t2", &[("b", "int", true, None), ("d", "int", true, None)], "");

    let out = render_changes(&diff_of(&root), &warn_config(), &root);
    assert_eq!(out.failures.len(), 2, "{:?}", out.failures);
    assert_eq!(out.failures[0].change_id, "0003"); // table alter dbo.t1
    assert_eq!(out.failures[1].change_id, "0001"); // column dbo.t1.c
    assert_eq!(out.failures[1].blocked_by, Some("0003".to_string()));
    // The blocked change carries a manual marker in place of SQL.
    assert!(out.up.get("0001").unwrap().starts_with("-- tsql-util:manual 0001"));
    assert!(out.up.get("0003").unwrap().starts_with("-- tsql-util:manual 0003"));
    // The independent change rendered.
    assert_eq!(
        out.up.get("0002").unwrap(),
        "ALTER TABLE [dbo].[t2] ADD [d] int NULL;\nGO\n"
    );
    assert!(!out.up_complete);
    assert!(out.skipped.is_empty());
    assert!(out.down.is_empty());
}

// ---------------------------------------------------------------------------
// templates
// ---------------------------------------------------------------------------

#[test]
fn sql_template_replaces_default() {
    let root = temp_root("tmpl-sql");
    fs::create_dir_all(root.join("templates")).unwrap();
    let template = root.join("templates").join("alter_column.sql.j2");
    fs::write(
        &template,
        "ALTER TABLE {{ quoted.parent }} ALTER COLUMN {{ quoted.name }} {{ after.data_type }}{% if after.nullable %} NULL{% else %} NOT NULL{% endif %} -- via template",
    )
    .unwrap();
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("code", "nvarchar(20)", true, None)], "");
    let after = snapshot(&root, "after");
    write_table(&after, "t", &[("code", "nvarchar(25)", true, None)], "");

    let mut templates = BTreeMap::new();
    templates.insert(
        "alter_column".to_string(),
        TemplateBinding {
            sql: Some(template),
            message: None,
        },
    );
    let generation = GenerationConfig {
        on_generation_error: OnGenerationError::Error,
        templates,
    };

    let out = render_changes(&diff_of(&root), &generation, &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    assert_eq!(
        out.up.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] ALTER COLUMN [code] nvarchar(25) NULL -- via template\nGO\n"
    );
    // The binding applies to the operation key in both directions, so the
    // down inverse is the template's too (templates are trusted project
    // code), not the default narrowing check.
    assert!(out.down_complete);
    assert_eq!(
        out.down.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] ALTER COLUMN [code] nvarchar(25) NULL -- via template\nGO\n"
    );
}

#[test]
fn message_template_adds_generation_message() {
    let root = temp_root("tmpl-msg");
    fs::create_dir_all(root.join("templates")).unwrap();
    let template = root.join("templates").join("add_column.msg.j2");
    fs::write(
        &template,
        "generation note: {{ quoted.object }} is now {{ after.data_type }}",
    )
    .unwrap();
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("a", "int", false, None)], "");
    let after = snapshot(&root, "after");
    write_table(
        &after,
        "t",
        &[("a", "int", false, None), ("b", "nvarchar(10)", true, Some("'x'"))],
        "",
    );

    let mut templates = BTreeMap::new();
    templates.insert(
        "add_column".to_string(),
        TemplateBinding {
            sql: None,
            message: Some(template),
        },
    );
    let generation = GenerationConfig {
        on_generation_error: OnGenerationError::Error,
        templates,
    };

    let out = render_changes(&diff_of(&root), &generation, &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    assert_eq!(
        out.messages,
        vec!["generation note: [dbo].[t].[b] is now nvarchar(10)".to_string()]
    );
    // The SQL itself is the default renderer's, with the default.
    assert_eq!(
        out.up.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] ADD [b] nvarchar(10) NULL DEFAULT 'x';\nGO\n"
    );
    assert!(out.up_complete);
    // Adding a column inverts to dropping it.
    assert!(out.down_complete);
    assert_eq!(
        out.down.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] DROP COLUMN [b];\nGO\n"
    );
}

#[test]
fn template_error_follows_policy() {
    let root = temp_root("tmpl-err");
    fs::create_dir_all(root.join("templates")).unwrap();
    // Strict undefined: `missing_thing` does not exist in the context.
    let template = root.join("templates").join("alter_column.bad.j2");
    fs::write(&template, "ALTER TABLE {{ quoted.parent }} {{ missing_thing }}").unwrap();
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("code", "nvarchar(20)", true, None)], "");
    write_table(&before, "u", &[("x", "int", true, None)], "");
    let after = snapshot(&root, "after");
    write_table(&after, "t", &[("code", "nvarchar(25)", true, None)], "");
    write_table(&after, "u", &[("x", "int", true, None), ("y", "int", true, None)], "");

    let mut templates = BTreeMap::new();
    templates.insert(
        "alter_column".to_string(),
        TemplateBinding {
            sql: Some(template),
            message: None,
        },
    );
    let generation = GenerationConfig {
        on_generation_error: OnGenerationError::Error,
        templates,
    };

    let out = render_changes(&diff_of(&root), &generation, &root);
    assert_eq!(out.failures.len(), 1, "{:?}", out.failures);
    assert_eq!(out.failures[0].change_id, "0001");
    assert!(
        out.failures[0].message.contains("alter_column"),
        "{:?}",
        out.failures[0].message
    );
    // Error policy: the remaining change is listed as skipped, not rendered.
    assert_eq!(out.skipped, vec!["0002".to_string()]);
    assert!(out.up.get("0001").unwrap().starts_with("-- tsql-util:manual 0001"));
    assert!(!out.up.contains_key("0002"));
    assert!(!out.up_complete);
}

// ---------------------------------------------------------------------------
// down completeness
// ---------------------------------------------------------------------------

#[test]
fn dropped_column_makes_down_incomplete() {
    let root = temp_root("down-drop");
    let before = snapshot(&root, "before");
    write_table(
        &before,
        "t",
        &[("a", "int", true, None), ("b", "int", true, None)],
        "",
    );
    let after = snapshot(&root, "after");
    write_table(&after, "t", &[("a", "int", true, None)], "");

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    assert!(out.up_complete);
    assert_eq!(
        out.up.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] DROP COLUMN [b];\nGO\n"
    );
    // Re-adding the dropped column would lose its data: no down SQL.
    assert!(!out.down_complete);
    assert!(out.down.is_empty());
}

#[test]
fn fully_reversible_change_set_has_complete_down() {
    let root = temp_root("down-full");
    let before = snapshot(&root, "before");
    write_table(&before, "t", &[("code", "nvarchar(20)", true, None)], "");
    write_procedure(
        &before,
        "report",
        "CREATE PROCEDURE dbo.report\nAS\nselect * from table_a;\nselect 2;",
    );
    let after = snapshot(&root, "after");
    // Nullability-only widening of the down; procedure body change; new
    // synonym: every change has a safe inverse.
    write_table(&after, "t", &[("code", "nvarchar(20)", false, None)], "");
    write_procedure(
        &after,
        "report",
        "CREATE PROCEDURE dbo.report\nAS\nselect id from table_a;\nselect 2;",
    );
    write_synonym(&after, "syn", "t");

    let out = render_changes(&diff_of(&root), &error_config(), &root);
    assert!(out.failures.is_empty(), "{:?}", out.failures);
    assert!(out.up_complete);
    assert!(out.down_complete);
    assert_eq!(out.down.len(), 3);
    assert_eq!(
        out.down.get("0001").unwrap(),
        "ALTER TABLE [dbo].[t] ALTER COLUMN [code] nvarchar(20) NULL;\nGO\n"
    );
    let down_proc = out.down.get("0002").unwrap();
    assert!(
        down_proc.starts_with("CREATE OR ALTER PROCEDURE dbo.report")
            && down_proc.contains("select * from table_a;"),
        "{down_proc}"
    );
    assert_eq!(
        out.down.get("0003").unwrap(),
        "DROP SYNONYM [dbo].[syn];\nGO\n"
    );
}

// ---------------------------------------------------------------------------
// assembled-file validation
// ---------------------------------------------------------------------------

#[test]
fn validate_rejects_manual_marker_in_complete_up() {
    let good = "-- migrate:up\nSELECT 1;\nGO\n-- migrate:down\nSELECT 2;\nGO\n";
    assert!(validate_assembled(good, true).is_ok());

    let manual = "-- migrate:up\n-- tsql-util:manual 0001 needs a human\nSELECT 1;\nGO\n-- migrate:down\nSELECT 2;\nGO\n";
    let err = validate_assembled(manual, true).unwrap_err();
    assert!(err.to_string().contains("0001"), "{err}");
    // An incomplete up may carry markers.
    assert!(validate_assembled(manual, false).is_ok());

    let two_ups = "-- migrate:up\nSELECT 1;\nGO\n-- migrate:up\nSELECT 2;\nGO\n-- migrate:down\nSELECT 3;\nGO\n";
    assert!(validate_assembled(two_ups, true).is_err());

    let no_down = "-- migrate:up\nSELECT 1;\nGO\n";
    assert!(validate_assembled(no_down, true).is_err());

    let reversed = "-- migrate:down\nSELECT 2;\nGO\n-- migrate:up\nSELECT 1;\nGO\n";
    assert!(validate_assembled(reversed, true).is_err());

    let sqlcmd = "-- migrate:up\n:r load.sql\nGO\n-- migrate:down\nSELECT 2;\nGO\n";
    assert!(validate_assembled(sqlcmd, true).is_err());
}

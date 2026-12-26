//! T7-P2B contract tests for the optional `migrate.toml` sections:
//! `[objects]`, `[snapshots]`, `[database.source|target]` and
//! `[generation]`. Every section is optional — legacy projects must load
//! unchanged with defaults. All fixtures are written by this test itself.

use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::config::{
    OnGenerationError, TEMPLATE_OPERATIONS, read_migration_config,
};

/// Unique per-tag temp project directory.
fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p2b-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Project whose `migrate.toml` is the minimal legacy shape plus `extra`
/// sections. Top-level keys precede the first table header.
fn project_with(tag: &str, extra: &str) -> PathBuf {
    let root = temp_root(tag);
    let text = format!(
        "default_author = \"migrator\"\n\
         [engine]\n\
         kind = \"sqlserver\"\n\
         dialect = \"tsql\"\n\
         compatibility_level = 140\n\
         {extra}"
    );
    fs::write(root.join("migrate.toml"), text).unwrap();
    root
}

/// Create a template file (and its parent directory) inside the project.
fn write_template(root: &Path, rel: &str) {
    if let Some(parent) = root.join(rel).parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(root.join(rel), "-- template stub\n").unwrap();
}

#[test]
fn spec_example_parses() {
    let root = project_with(
        "spec",
        r#"
[objects]
include = ['re:^dbo\.(FMS_|usp_|vw_)']
exclude = ['re:_bak$']

[snapshots]
source = '_snap/before'
target = '_snap/after'

[database.source]
connection_env = 'TSQL_SOURCE_CONNECTION'

[database.target]
connection_env = 'TSQL_TARGET_CONNECTION'

[generation]
on_generation_error = 'error'

[generation.templates.alter_column]
sql = 'templates/alter_column.sql.j2'

[generation.templates.alter_procedure]
message = 'templates/alter_procedure.message.j2'
"#,
    );
    write_template(&root, "templates/alter_column.sql.j2");
    write_template(&root, "templates/alter_procedure.message.j2");

    let cfg = read_migration_config(&root).expect("spec example must load");

    assert_eq!(
        cfg.objects.include,
        vec!["re:^dbo\\.(FMS_|usp_|vw_)".to_string()]
    );
    assert_eq!(cfg.objects.exclude, vec!["re:_bak$".to_string()]);
    let selector = cfg.objects.selector().expect("object patterns compile");
    assert!(selector.matches("dbo", "FMS_Order"));
    assert!(selector.matches("dbo", "usp_Load"));
    assert!(!selector.matches("dbo", "Other"));
    // Excludes always win.
    assert!(!selector.matches("dbo", "FMS_Order_bak"));

    // Resolved against the project; existence is not checked at load
    // (the `_snap` directories were never created above).
    assert_eq!(cfg.snapshots.source, Some(root.join("_snap/before")));
    assert_eq!(cfg.snapshots.target, Some(root.join("_snap/after")));

    assert_eq!(
        cfg.databases.source.as_deref(),
        Some("TSQL_SOURCE_CONNECTION")
    );
    assert_eq!(
        cfg.databases.target.as_deref(),
        Some("TSQL_TARGET_CONNECTION")
    );

    assert_eq!(cfg.generation.on_generation_error, OnGenerationError::Error);
    assert_eq!(cfg.generation.templates.len(), 2);
    assert_eq!(
        cfg.generation.templates["alter_column"].sql,
        Some(root.join("templates/alter_column.sql.j2"))
    );
    assert_eq!(cfg.generation.templates["alter_column"].message, None);
    assert_eq!(
        cfg.generation.templates["alter_procedure"].message,
        Some(root.join("templates/alter_procedure.message.j2"))
    );
    assert_eq!(cfg.generation.templates["alter_procedure"].sql, None);
}

#[test]
fn legacy_config_loads_with_defaults() {
    // The snapshots/fms_migrate shape: engine + author + data tables only,
    // plus keys the loader does not know (today's behavior: ignored).
    let root = temp_root("legacy");
    fs::write(
        root.join("migrate.toml"),
        "default_author = \"stvchm\"\n\
         unknown_top_level = \"ignored today\"\n\
         [engine]\n\
         kind = \"sqlserver\"\n\
         dialect = \"tsql\"\n\
         compatibility_level = 140\n\
         [[data_tables]]\n\
         table = \"dbo.FMS_Comcode\"\n\
         key_columns = [\"CompanyCode\", \"CatCode\", \"CodeCode\"]\n\
         [some_unknown_section]\n\
         value = 1\n",
    )
    .unwrap();
    let cfg = read_migration_config(&root).expect("legacy config loads");

    assert_eq!(cfg.data_tables.len(), 1);
    assert_eq!(cfg.objects, Default::default());
    assert!(cfg.objects.selector().unwrap().is_all());
    assert_eq!(cfg.snapshots, Default::default());
    assert_eq!(cfg.databases, Default::default());
    assert_eq!(cfg.generation, Default::default());
    assert_eq!(cfg.generation.on_generation_error, OnGenerationError::Error);
}

#[test]
fn invalid_object_regex_names_the_key() {
    for (tag, toml, key) in [
        (
            "include",
            "[objects]\ninclude = ['re:(unclosed']\n",
            "objects.include",
        ),
        (
            "exclude",
            "[objects]\nexclude = ['re:*bad']\n",
            "objects.exclude",
        ),
    ] {
        let root = project_with(&format!("bad-re-{tag}"), toml);
        match read_migration_config(&root) {
            Err(ToolError::Validation(msg)) => {
                assert!(msg.contains(key), "error must name {key}: {msg}");
            }
            other => panic!("expected validation error for {key}, got {other:?}"),
        }
    }
}

#[test]
fn snapshot_path_escape_is_rejected() {
    let absolute = std::env::temp_dir().join("t7p2b-outside-snap");
    for (tag, toml, field) in [
        (
            "src",
            "[snapshots]\nsource = '../outside'\n".to_string(),
            "snapshots.source",
        ),
        (
            "tgt",
            format!("[snapshots]\ntarget = '{}'\n", absolute.display()),
            "snapshots.target",
        ),
    ] {
        let root = project_with(&format!("esc-{tag}"), &toml);
        match read_migration_config(&root) {
            Err(ToolError::PathEscape(msg)) => {
                assert!(msg.contains(field), "error must name {field}: {msg}");
            }
            other => panic!("expected path escape for {field}, got {other:?}"),
        }
    }

    // A `..` that only cancels components inside the project stays legal.
    let root = project_with("esc-inside", "[snapshots]\nsource = 'sub/../in'\n");
    let cfg = read_migration_config(&root).expect("inner .. stays inside the project");
    assert_eq!(cfg.snapshots.source, Some(root.join("sub/../in")));
}

#[test]
fn connection_env_must_be_a_variable_name() {
    for name in ["9TSQL", "TSQL-SOURCE", "has space", ""] {
        let root = project_with(
            "bad-env",
            &format!("[database.source]\nconnection_env = '{name}'\n"),
        );
        match read_migration_config(&root) {
            Err(ToolError::Validation(msg)) => assert!(
                msg.contains("connection_env"),
                "error must name connection_env: {msg}"
            ),
            other => panic!("expected validation error for '{name}', got {other:?}"),
        }
    }

    // A well-formed name loads; the untouched profile stays unset.
    let root = project_with(
        "good-env",
        "[database.source]\nconnection_env = 'TSQL_SOURCE_CONNECTION'\n",
    );
    let cfg = read_migration_config(&root).expect("valid env name loads");
    assert_eq!(
        cfg.databases.source.as_deref(),
        Some("TSQL_SOURCE_CONNECTION")
    );
    assert_eq!(cfg.databases.target, None);
}

#[test]
fn unknown_template_operation_is_rejected() {
    // The template file exists, so the operation KEY is the only problem.
    let root = project_with(
        "bad-op",
        "[generation.templates.recreate_table]\nsql = 'templates/recreate_table.sql.j2'\n",
    );
    write_template(&root, "templates/recreate_table.sql.j2");
    match read_migration_config(&root) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("recreate_table"), "{msg}");
            for op in TEMPLATE_OPERATIONS {
                assert!(msg.contains(op), "allowed key {op} must be listed: {msg}");
            }
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn missing_template_file_is_rejected() {
    let root = project_with(
        "missing-tpl",
        "[generation.templates.add_table]\nsql = 'templates/missing.j2'\n",
    );
    match read_migration_config(&root) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("add_table"), "{msg}");
            assert!(msg.contains("templates/missing.j2"), "{msg}");
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn template_binding_requires_sql_or_message() {
    let root = project_with("empty-binding", "[generation.templates.add_table]\n");
    match read_migration_config(&root) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("add_table"), "{msg}");
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn on_generation_error_defaults_to_error() {
    let root = project_with("gen-default", "");
    let cfg = read_migration_config(&root).expect("loads without [generation]");
    assert_eq!(cfg.generation.on_generation_error, OnGenerationError::Error);

    let root = project_with("gen-warn", "[generation]\non_generation_error = 'warn'\n");
    let cfg = read_migration_config(&root).expect("'warn' loads");
    assert_eq!(cfg.generation.on_generation_error, OnGenerationError::Warn);

    let root = project_with("gen-bad", "[generation]\non_generation_error = 'ignore'\n");
    match read_migration_config(&root) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("on_generation_error"), "{msg}");
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

//! T7-P7A contract tests: `migrate init` scaffolds a README explaining
//! the migration workflow and every `migrate.toml` setting, the config
//! template gains commented examples of the T7 sections, and an existing
//! README is never overwritten — not even with `--force`. No database is
//! ever connected to.

use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::description::Engine;
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::config::TEMPLATE_OPERATIONS;
use tsql_util_tool_v2::migration::read_migration_config;
use tsql_util_tool_v2::usecases::migrate::{InitArgs, README_TEMPLATE, run_init};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p7a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn init_args(project: &Path, force: bool) -> InitArgs {
    InitArgs {
        project: project.to_path_buf(),
        force,
    }
}

#[test]
fn init_writes_readme() {
    let root = temp_root("readme");
    let project = root.join("proj");
    run_init(init_args(&project, false)).unwrap();

    let readme = fs::read_to_string(project.join("README.md")).unwrap();
    assert_eq!(readme, README_TEMPLATE, "scaffolded README must be the static template verbatim");
    assert!(project.join("migrate.toml").is_file());
    assert!(project.join("migrations").is_dir());
    assert!(project.join(".gitignore").is_file());

    // A second init without --force is still refused on the config.
    let err = run_init(init_args(&project, false)).unwrap_err();
    assert!(
        matches!(err, ToolError::Validation(ref msg) if msg.contains("--force")),
        "expected a --force refusal, got: {err:?}"
    );
}

#[test]
fn init_force_keeps_existing_readme() {
    let root = temp_root("force");
    let project = root.join("proj");
    fs::create_dir_all(&project).unwrap();
    let custom = "# Our project\n\nHand-written operator notes; must survive `migrate init --force`.\n";
    fs::write(project.join("README.md"), custom).unwrap();
    fs::write(project.join("migrate.toml"), "stale config").unwrap();

    run_init(init_args(&project, true)).unwrap();

    let readme = fs::read_to_string(project.join("README.md")).unwrap();
    assert_eq!(readme, custom, "an existing README must never be overwritten, even with --force");
    let config = fs::read_to_string(project.join("migrate.toml")).unwrap();
    assert!(
        config.contains("[generation.templates.alter_column]"),
        "--force must still overwrite migrate.toml with the template, got: {config}"
    );
}

#[test]
fn init_config_template_loads_with_t7_sections_commented() {
    let root = temp_root("config");
    let project = root.join("proj");
    run_init(init_args(&project, false)).unwrap();

    // The generated config still loads with default values.
    let cfg = read_migration_config(&project).unwrap();
    assert_eq!(cfg.default_author, "");
    assert!(matches!(
        cfg.engine,
        Engine::SqlServer {
            compatibility_level: 140
        }
    ));
    assert!(cfg.objects.include.is_empty() && cfg.objects.exclude.is_empty());
    assert!(cfg.snapshots.source.is_none() && cfg.snapshots.target.is_none());
    assert!(cfg.databases.source.is_none() && cfg.databases.target.is_none());

    // The T7 sections appear as commented examples only.
    let config = fs::read_to_string(project.join("migrate.toml")).unwrap();
    for section in [
        "# [objects]",
        "# [snapshots]",
        "# [database.source]",
        "# [database.target]",
        "# [generation]",
        "# [generation.templates.alter_column]",
    ] {
        assert!(
            config.contains(section),
            "config template must show a commented {section} example"
        );
    }
    for active in ["\n[objects]", "\n[snapshots]", "\n[database.", "\n[generation]"] {
        assert!(
            !config.contains(active),
            "T7 sections must stay commented so the generated config keeps default behavior: {active}"
        );
    }
    // Today's active keys are unchanged.
    for key in ["default_author", "[engine]", "kind = \"sqlserver\"", "dialect = \"tsql\"", "compatibility_level = 140"] {
        assert!(config.contains(key), "active template keys must be kept: {key}");
    }
}

#[test]
fn readme_documents_every_template_operation_and_section() {
    let readme = README_TEMPLATE;

    // Every [generation.templates.<op>] operation key is documented.
    for operation in TEMPLATE_OPERATIONS {
        assert!(
            readme.contains(&format!("`{operation}`")),
            "README must document the {operation} template operation"
        );
    }

    // Required sections and project layout.
    for section in [
        "## Purpose",
        "## Project layout",
        "source is the before state",
        "## Authoring: `migrate snapshot` and `migrate new`",
        "## Finishing a draft",
        "## Generation policy: `error` or `warn`",
        "## Templates",
        "## Object selectors",
        "## Database profiles and credentials",
        "## Applying: `up`, `down --steps`, apply-through and revert-to",
        "## History: generation log vs DB history",
        "## `migrate.toml` reference",
    ] {
        assert!(readme.contains(section), "README must have a section: {section}");
    }
    for dir in ["migrations/", "_snap/", "_diff/", "_drafts/", "_generation/", "_diagnostics/"] {
        assert!(readme.contains(dir), "README project layout must list {dir}");
    }

    // Workflow vocabulary pinned by the spec.
    for token in [
        "-- tsql-util:manual",
        "migrate snapshot",
        "--from-source",
        "--from-target",
        "--blank",
        "Published",
        "Draft",
        "NoChanges",
        "on_generation_error",
        "excludes always win",
        "re:",
        "connection_env",
        "down --steps",
        "apply-through",
        "revert-to",
        "TUI",
    ] {
        assert!(readme.contains(token), "README must document: {token}");
    }

    // Every config key documented in the annotated reference exists in
    // config.rs (pinned here so the README cannot drift from the loader).
    for key in [
        "default_author",
        "tracking_schema",
        "tracking_table",
        "history_table",
        "migrations_dir",
        "[engine]",
        "kind",
        "dialect",
        "compatibility_level",
        "[soft_delete_defaults]",
        "deleted_value",
        "actor",
        "audit_clock",
        "[[data_tables]]",
        "table",
        "key_columns",
        "collation",
        "status_column",
        "created_by",
        "created_on",
        "modified_by",
        "modified_on",
        "[objects]",
        "include",
        "exclude",
        "[snapshots]",
        "source",
        "target",
        "[database.source]",
        "[database.target]",
        "[generation]",
        "on_generation_error",
        "[generation.templates.alter_column]",
        "sql",
        "message",
    ] {
        assert!(readme.contains(key), "README migrate.toml reference must document the {key} key");
    }
}

//! T7-P3B contract tests: scoped diff loading under the coverage rules,
//! the deterministic Markdown report, the annotation-only SQL draft in
//! the user's comment-block format, injection-neutralized comment lines
//! and the atomic artifact writer. All fixtures are small synthetic
//! snapshot directories written by this test itself.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::diff::{ChangeAction, ObjectKind};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::authoring::{
    ReportContext, ScopedDiff, assemble_draft, comment_line, draft_skeleton, render_report,
    write_report_and_draft,
};
use tsql_util_tool_v2::migration::{RollbackKind, manual_markers, read_migration};
use tsql_util_tool_v2::object_selector::ObjectSelector;
use tsql_util_tool_v2::sql::split_go_batches;

const PROC_BEFORE: &str = "select * from table_a;\nselect 2;";
const PROC_AFTER: &str = "select id from table_a;\nselect 2;";
/// Injection fixture: every dangerous line (bare `GO`, section marker,
/// sqlcmd `:r`, `$(x)`, manual marker) sits within the 3-line hunk context
/// window of the changed line, so each one appears inside the drafted
/// hunk. (Lines further than 3 from a change are dropped as trailing
/// context by the unified-diff hunk builder — by design.)
const INJECT_BEFORE: &str =
    "GO\n-- migrate:down\n:r load.sql\nselect 1;\n$(x)\n-- tsql-util:manual 9 finish it";
const INJECT_AFTER: &str =
    "GO\n-- migrate:down\n:r load.sql\nselect 9;\n$(x)\n-- tsql-util:manual 9 finish it";

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p3b-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// One synthetic snapshot directory with a v2 `meta.toml`; the optional
/// coverage argument writes the `[coverage]` table of a scoped snapshot.
fn snapshot(root: &Path, name: &str, coverage: Option<(&[&str], &[&str])>) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let mut meta = String::from(
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    );
    if let Some((include, exclude)) = coverage {
        let list = |items: &[&str]| {
            items
                .iter()
                .map(|p| format!("\"{p}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        meta.push_str(&format!(
            "\n[coverage]\ninclude = [{}]\nexclude = [{}]\n",
            list(include),
            list(exclude)
        ));
    }
    fs::write(dir.join("meta.toml"), meta).unwrap();
    dir
}

/// One single-column `dbo.<name>` table in a snapshot.
fn write_table(dir: &Path, name: &str, column: &str, data_type: &str, nullable: bool) {
    let tables = dir.join("tables");
    fs::create_dir_all(&tables).unwrap();
    fs::write(
        tables.join(format!("{name}.toml")),
        format!(
            "[table]\nschema = \"dbo\"\nname = \"{name}\"\n\n[[table.columns]]\nname = \"{column}\"\ndata_type = \"{data_type}\"\nnullable = {nullable}\n"
        ),
    )
    .unwrap();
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

fn all_selector() -> ObjectSelector {
    ObjectSelector::new(&[], &[]).unwrap()
}

fn selector_of(include: &[&str]) -> ObjectSelector {
    let include: Vec<String> = include.iter().map(|p| p.to_string()).collect();
    ObjectSelector::new(&include, &[]).unwrap()
}

fn ctx() -> ReportContext {
    ReportContext {
        version: "20261225_120000".to_string(),
        slug: "widen_code".to_string(),
        author: "han".to_string(),
        source_label: "snapshot/source".to_string(),
        target_label: "snapshot/target".to_string(),
        generated_at: "2026-12-25T12:00:00Z".to_string(),
    }
}

// ---------------------------------------------------------------------------
// coverage rules
// ---------------------------------------------------------------------------

#[test]
fn scoped_vs_full_does_not_report_out_of_scope_drops() {
    let root = temp_root("scopedfull");
    // Before: scoped to dbo.Log* with the selection recorded.
    let before = snapshot(&root, "before", Some((&["dbo.Log*"], &[])));
    write_table(&before, "log", "AccountCode", "nvarchar(20)", false);
    // After: a full snapshot that also widens the column and holds an
    // out-of-scope table that must never surface as a drop.
    let after = snapshot(&root, "after", None);
    write_table(&after, "log", "AccountCode", "nvarchar(25)", true);
    write_table(&after, "other", "Id", "int", false);

    let diff = ScopedDiff::load(&before, &after, &selector_of(&["dbo.Log*"])).unwrap();
    assert_eq!(diff.records.len(), 1, "{:?}", diff.records);
    let record = &diff.records[0];
    assert_eq!(record.kind, ObjectKind::Column);
    assert_eq!(record.action, ChangeAction::Alter);
    assert_eq!(record.object, "dbo.log.AccountCode");
    assert!(
        !diff.records.iter().any(|r| r.action == ChangeAction::Drop),
        "out-of-scope object reported as a drop: {:?}",
        diff.records
    );
    // The effective selector is the one recorded by the scoped side.
    assert_eq!(diff.selector_include, ["dbo.Log*"]);
    assert!(diff.coverage_note.contains("operator-supplied"));
}

#[test]
fn mismatched_scoped_coverages_are_refused() {
    let root = temp_root("mismatch");
    let before = snapshot(&root, "before", Some((&["dbo.Log*"], &[])));
    write_table(&before, "log", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", Some((&["dbo.Other*"], &[])));
    write_table(&after, "other", "Id", "int", false);

    match ScopedDiff::load(&before, &after, &all_selector()) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("dbo.Log*"), "{msg}");
            assert!(msg.contains("dbo.Other*"), "{msg}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
}

#[test]
fn full_vs_scoped_with_wrong_selector_is_refused() {
    let root = temp_root("wrongsel");
    let before = snapshot(&root, "before", None);
    write_table(&before, "log", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", Some((&["dbo.Log*"], &[])));
    write_table(&after, "log", "AccountCode", "nvarchar(25)", true);

    // The requested selector neither equals the recorded one nor is all.
    match ScopedDiff::load(&before, &after, &selector_of(&["dbo.Other*"])) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("dbo.Log*"), "{msg}");
            assert!(msg.contains("dbo.Other*"), "{msg}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    // The recorded selector (or all) is accepted.
    ScopedDiff::load(&before, &after, &selector_of(&["dbo.Log*"])).unwrap();
    ScopedDiff::load(&before, &after, &all_selector()).unwrap();
}

#[test]
fn scoped_pair_with_identical_records_is_verified() {
    let root = temp_root("verified");
    let before = snapshot(&root, "before", Some((&["dbo.Log*"], &[])));
    write_table(&before, "log", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", Some((&["dbo.Log*"], &[])));
    write_table(&after, "log", "AccountCode", "nvarchar(25)", true);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    assert_eq!(diff.coverage_note, "verified");
    assert_eq!(diff.records.len(), 1);
    assert!(diff.selector_include.is_empty());
}

#[test]
fn legacy_snapshots_marked_operator_supplied() {
    let root = temp_root("legacy");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(20)", false);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    assert_eq!(diff.coverage_note, "operator-supplied (legacy snapshot)");
    assert!(diff.records.is_empty());
}

#[test]
fn description_version_mismatch_is_refused() {
    let root = temp_root("versions");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(25)", true);
    // Downgrade one side's schema version.
    let bad_meta = fs::read_to_string(after.join("meta.toml"))
        .unwrap()
        .replace("schema_version = 2", "schema_version = 1");
    fs::write(after.join("meta.toml"), bad_meta).unwrap();

    assert!(ScopedDiff::load(&before, &after, &all_selector()).is_err());
}

// ---------------------------------------------------------------------------
// draft blocks
// ---------------------------------------------------------------------------

#[test]
fn column_block_matches_user_format() {
    let root = temp_root("column");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(25)", true);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    assert_eq!(skeleton.up.len(), 1);
    assert_eq!(skeleton.up[0].change_id, "0001");
    assert_eq!(
        skeleton.up[0].header,
        [
            "-- 0001 [dbo.table1][AccountCode]",
            "---- [source] :",
            "----    name = \"AccountCode\"",
            "----    data_type = \"nvarchar(20)\"",
            "----    nullable = false",
            "---- [target] :",
            "----    name = \"AccountCode\"",
            "----    data_type = \"nvarchar(25)\"",
            "----    nullable = true",
        ]
    );
}

#[test]
fn procedure_block_has_line_hunk() {
    let root = temp_root("proc");
    let before = snapshot(&root, "before", None);
    write_procedure(&before, "usp_r", PROC_BEFORE);
    let after = snapshot(&root, "after", None);
    write_procedure(&after, "usp_r", PROC_AFTER);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    assert_eq!(skeleton.up.len(), 1);
    let block = &skeleton.up[0];
    assert_eq!(block.header[0], "-- 0001 [dbo.procedure][usp_r]");
    for expected in [
        "---- line 1:",
        "---- - select * from table_a;",
        "---- + select id from table_a;",
        "----   select 2;",
    ] {
        assert!(
            block.header.contains(&expected.to_string()),
            "missing {expected} in {:?}",
            block.header
        );
    }
}

#[test]
fn down_blocks_are_reversed() {
    let root = temp_root("reverse");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    write_table(&before, "table2", "Code", "nvarchar(10)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(25)", true);
    write_table(&after, "table2", "Code", "nvarchar(20)", true);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    let up_ids: Vec<&str> = skeleton.up.iter().map(|b| b.change_id.as_str()).collect();
    let down_ids: Vec<&str> = skeleton.down.iter().map(|b| b.change_id.as_str()).collect();
    assert_eq!(up_ids, ["0001", "0002"]);
    assert_eq!(down_ids, ["0002", "0001"]);
    // The reversed down blocks are the very same annotations.
    assert_eq!(skeleton.down[0], skeleton.up[1]);
    assert_eq!(skeleton.down[1], skeleton.up[0]);

    // And in the assembled draft: up in record order, down reversed.
    let empty = BTreeMap::new();
    let draft = assemble_draft(&ctx(), &skeleton, &empty, &empty);
    let down_at = draft.find("-- migrate:down").expect("down marker");
    let (up_part, down_part) = draft.split_at(down_at);
    let first_up = up_part.find("-- 0001").expect("0001 up");
    let second_up = up_part.find("-- 0002").expect("0002 up");
    assert!(first_up < second_up);
    let first_down = down_part.find("-- 0002").expect("0002 down");
    let second_down = down_part.find("-- 0001").expect("0001 down");
    assert!(first_down < second_down);
}

#[test]
fn rendered_sql_lands_after_its_annotation_block() {
    let root = temp_root("sqlmap");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(25)", true);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    let mut up_sql = BTreeMap::new();
    up_sql.insert(
        "0001".to_string(),
        "ALTER TABLE dbo.table1 ALTER COLUMN AccountCode nvarchar(25) NULL;".to_string(),
    );
    let down_sql = BTreeMap::new();
    let draft = assemble_draft(&ctx(), &skeleton, &up_sql, &down_sql);

    let up_at = draft.find("-- migrate:up").unwrap();
    let down_at = draft.find("-- migrate:down").unwrap();
    let up_section = &draft[up_at..down_at];
    let block_at = up_section.find("-- 0001").unwrap();
    let sql_at = up_section
        .find("ALTER TABLE dbo.table1 ALTER COLUMN AccountCode")
        .expect("rendered up SQL");
    assert!(block_at < sql_at);
    // Without a down entry the down section stays annotation-only.
    assert!(!draft[down_at..].contains("ALTER TABLE"));
}

// ---------------------------------------------------------------------------
// injection safety
// ---------------------------------------------------------------------------

#[test]
fn comment_line_neutralizes_go_markers_and_sqlcmd() {
    // The comment_line contract.
    assert_eq!(comment_line("GO"), "---- GO");
    assert_eq!(comment_line("-- migrate:down"), "---- -- migrate:down");
    assert_eq!(comment_line("$(x)"), "---- $ (x)");
    assert_eq!(comment_line(":r load.sql"), "---- : r load.sql");
    assert_eq!(
        comment_line("-- tsql-util:manual 9 finish"),
        "---- -- tsql-util:manual 9 finish"
    );
    // An embedded line break can never drop the comment prefix.
    assert_eq!(comment_line("a\r\nb"), "---- a b");

    // End to end: a procedure body full of batch separators, section
    // markers, SQLCMD tokens and manual markers, diffed and drafted.
    let root = temp_root("injection");
    let before = snapshot(&root, "before", None);
    write_procedure(&before, "usp_r", INJECT_BEFORE);
    let after = snapshot(&root, "after", None);
    write_procedure(&after, "usp_r", INJECT_AFTER);
    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    let empty = BTreeMap::new();
    let draft = assemble_draft(&ctx(), &skeleton, &empty, &empty);

    assert!(!draft.contains("$("));
    assert!(!draft.lines().any(|l| l.trim_start().starts_with(":r")));
    // No batch boundary from the body's GO line: one single batch.
    assert_eq!(split_go_batches(&draft).unwrap().len(), 1);

    // read_migration keeps every dangerous line inside the up section.
    let migration_path = root.join("20261225_120000_dbo_usp.sql");
    fs::write(&migration_path, &draft).unwrap();
    let bundle = read_migration(&migration_path).unwrap();
    assert!(bundle.up_sql.contains("-- migrate:down"));
    assert!(bundle.up_sql.contains("$ (x)"));
    assert!(bundle.up_sql.contains(": r load.sql"));
    assert!(bundle.up_sql.contains("GO"));
    assert!(bundle.down_sql.is_none());
    assert!(manual_markers(&bundle.up_sql).is_empty());

    // The report retains the original evidence verbatim.
    let report = render_report(&diff, &ctx());
    assert!(report.contains("$(x)"));
    assert!(report.contains(":r load.sql"));
    assert!(report.contains("-- tsql-util:manual 9 finish it"));
}

#[test]
fn annotation_only_draft_parses() {
    let root = temp_root("annotate");
    let before = snapshot(&root, "before", None);
    write_table(&before, "table1", "AccountCode", "nvarchar(20)", false);
    let after = snapshot(&root, "after", None);
    write_table(&after, "table1", "AccountCode", "nvarchar(25)", true);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    let empty = BTreeMap::new();
    let draft = assemble_draft(&ctx(), &skeleton, &empty, &empty);
    // Deterministic for identical inputs.
    assert_eq!(draft, assemble_draft(&ctx(), &skeleton, &empty, &empty));

    let publish_dir = root.join("publish");
    fs::create_dir_all(&publish_dir).unwrap();
    let migration_path = publish_dir.join("20261225_120000_widen_code.sql");
    fs::write(&migration_path, &draft).unwrap();
    let bundle = read_migration(&migration_path).unwrap();
    assert!(!bundle.up_sql.is_empty());
    for line in bundle.up_sql.lines() {
        let trimmed = line.trim();
        assert!(
            trimmed.is_empty() || trimmed.starts_with("--"),
            "executable line in annotation-only up section: {line}"
        );
    }
    assert!(bundle.down_sql.is_none());
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);

    // The `.draft.sql` artifact name is never a runnable migration.
    let draft_named = publish_dir.join("20261225_120000_widen_code.draft.sql");
    assert!(read_migration(&draft_named).is_err());
}

// ---------------------------------------------------------------------------
// report and writer
// ---------------------------------------------------------------------------

#[test]
fn report_renders_context_summary_and_hunks() {
    let root = temp_root("report");
    let before = snapshot(&root, "before", None);
    write_procedure(&before, "usp_r", PROC_BEFORE);
    let after = snapshot(&root, "after", None);
    write_procedure(&after, "usp_r", PROC_AFTER);

    let diff = ScopedDiff::load(&before, &after, &all_selector()).unwrap();
    let report = render_report(&diff, &ctx());
    assert_eq!(report, render_report(&diff, &ctx()));

    assert!(report.contains("# Schema diff: 20261225_120000_widen_code"));
    assert!(report.contains("- source: snapshot/source"));
    assert!(report.contains("- target: snapshot/target"));
    assert!(report.contains("- generated: 2026-12-25T12:00:00Z"));
    assert!(report.contains("- selector include: (all)"));
    assert!(report.contains("- selector exclude: (none)"));
    assert!(report.contains("- coverage: operator-supplied (legacy snapshot)"));
    assert!(report.contains("## Summary"));
    assert!(report.contains("| procedure | alter | 1 |"));
    assert!(report.contains("## Missing prerequisites"));
    assert!(report.contains("- `dbo.usp_r` requires `dbo.table_a`"));
    assert!(report.contains("## 0001 - alter procedure dbo.usp_r"));
    assert!(report.contains("### source"));
    assert!(report.contains("| name | \"dbo.usp_r\" |"));
    assert!(report.contains("```diff"));
    assert!(report.contains("@@ -1 +1 @@"));
    assert!(report.contains("-select * from table_a;"));
    assert!(report.contains("+select id from table_a;"));
}

#[test]
fn writer_refuses_existing_artifact() {
    let root = temp_root("writer");
    let project = root.join("project");
    fs::create_dir_all(&project).unwrap();
    let snap_before = snapshot(&root, "before", None);
    write_table(&snap_before, "table1", "AccountCode", "nvarchar(20)", false);
    let snap_after = snapshot(&root, "after", None);
    write_table(&snap_after, "table1", "AccountCode", "nvarchar(25)", true);
    let diff = ScopedDiff::load(&snap_before, &snap_after, &all_selector()).unwrap();
    let skeleton = draft_skeleton(&diff);
    let empty = BTreeMap::new();
    let report = render_report(&diff, &ctx());
    let draft = assemble_draft(&ctx(), &skeleton, &empty, &empty);

    let paths = write_report_and_draft(&project, &ctx(), &report, &draft).unwrap();
    assert_eq!(
        paths.report,
        project
            .join("_diff")
            .join("20261225_120000_widen_code.schema-diff.md")
    );
    assert_eq!(
        paths.draft,
        project
            .join("_drafts")
            .join("20261225_120000_widen_code.draft.sql")
    );
    assert_eq!(fs::read_to_string(&paths.report).unwrap(), report);
    assert_eq!(fs::read_to_string(&paths.draft).unwrap(), draft);

    // Refuses to overwrite the existing artifacts.
    match write_report_and_draft(&project, &ctx(), &report, &draft) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("already exists"), "{msg}");
        }
        other => panic!("expected refusal, got {other:?}"),
    }

    // No `.tmp` leftovers from the atomic writes.
    for dir in [project.join("_diff"), project.join("_drafts")] {
        for entry in fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().ends_with(".tmp"),
                "leftover tmp file {name:?}"
            );
        }
    }

    // A different slug still writes; an invalid version is refused before
    // any write.
    let mut other_ctx = ctx();
    other_ctx.slug = "other".to_string();
    write_report_and_draft(&project, &other_ctx, &report, &draft).unwrap();
    let mut bad = ctx();
    bad.version = "not-a-stamp".to_string();
    assert!(write_report_and_draft(&project, &bad, &report, &draft).is_err());
}

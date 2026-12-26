//! T7-P5A contract tests: the `migrate new` authoring flow and the
//! local generation log. All fixtures are tiny synthetic snapshot
//! directories and migration projects written by this test itself; no
//! database is ever connected to.

use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::authoring::{
    GenerationRecord, read_generation_log, write_generation_record,
};
use tsql_util_tool_v2::migration::{RollbackKind, discover_migrations, read_migration};
use tsql_util_tool_v2::usecases::migrate::{NewArgs, NewOutcome, run_new};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t7p5a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// One synthetic snapshot directory with a v2 `meta.toml` (no coverage
/// record: the operator-supplied legacy path, valid with any selector).
fn snapshot(base: &Path, rel: &str) -> PathBuf {
    let dir = base.join(rel);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("meta.toml"),
        "schema_version = 2\nengine = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .unwrap();
    dir
}

/// One `dbo.<name>` table with the given columns in a snapshot.
fn write_columns(dir: &Path, table: &str, columns: &[(&str, &str, bool)]) {
    let tables = dir.join("tables");
    fs::create_dir_all(&tables).unwrap();
    let mut text = format!("[table]\nschema = \"dbo\"\nname = \"{table}\"\n");
    for (name, data_type, nullable) in columns {
        text.push_str(&format!(
            "\n[[table.columns]]\nname = \"{name}\"\ndata_type = \"{data_type}\"\nnullable = {nullable}\n"
        ));
    }
    fs::write(tables.join(format!("{table}.toml")), text).unwrap();
}

/// A migration project with a `[snapshots]` pair (`snap/before` /
/// `snap/after`, created empty inside the project) and an optional
/// `[generation]` policy. Returns (project, before dir, after dir).
fn setup(tag: &str, generation: Option<&str>) -> (PathBuf, PathBuf, PathBuf) {
    let root = temp_root(tag);
    let proj = root.join("proj");
    fs::create_dir_all(proj.join("migrations")).unwrap();
    let mut toml = String::from(
        "default_author = \"han\"\n\n[engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n\n[snapshots]\nsource = \"snap/before\"\ntarget = \"snap/after\"\n",
    );
    if let Some(mode) = generation {
        toml.push_str(&format!(
            "\n[generation]\non_generation_error = \"{mode}\"\n"
        ));
    }
    fs::write(proj.join("migrate.toml"), toml).unwrap();
    let before = snapshot(&proj, "snap/before");
    let after = snapshot(&proj, "snap/after");
    (proj, before, after)
}

/// Default `migrate new` arguments: config pair, no flags, author from
/// `default_author`.
fn new_args(project: &Path, name: &str) -> NewArgs {
    NewArgs {
        project: project.to_path_buf(),
        name: name.to_string(),
        from_source: None,
        from_target: None,
        author: None,
        blank: false,
    }
}

/// Override the snapshot pair with explicit flags.
fn with_pair(args: NewArgs, source: &Path, target: &Path) -> NewArgs {
    NewArgs {
        from_source: Some(source.to_path_buf()),
        from_target: Some(target.to_path_buf()),
        ..args
    }
}

/// Every `.sql` file directly under `dir`, sorted.
fn sql_files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("sql"))
        .collect();
    out.sort();
    out
}

/// The single file directly under `dir` (any extension except `.tmp`).
fn only_file(dir: &Path) -> PathBuf {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) != Some("tmp"))
        .collect();
    files.sort();
    assert_eq!(
        files.len(),
        1,
        "expected exactly one file in {}: {files:?}",
        dir.display()
    );
    files.pop().unwrap()
}

/// The project's single generation record.
fn record_of(project: &Path) -> GenerationRecord {
    let (records, unreadable) = read_generation_log(project);
    assert!(unreadable.is_empty(), "unreadable: {unreadable:?}");
    assert_eq!(records.len(), 1, "records: {records:?}");
    records.into_iter().next().unwrap()
}

/// Before/after fixture widening `dbo.table1.AccountCode`
/// `nvarchar(20) NOT NULL` -> `nvarchar(25) NULL`.
fn widen(before: &Path, after: &Path) {
    write_columns(before, "table1", &[("AccountCode", "nvarchar(20)", false)]);
    write_columns(after, "table1", &[("AccountCode", "nvarchar(25)", true)]);
}

/// Before/after fixture adding a `NOT NULL` column without a default
/// (unrenderable: existing rows cannot be backfilled).
fn add_not_null(before: &Path, after: &Path) {
    write_columns(before, "table1", &[("Id", "int", false)]);
    write_columns(
        after,
        "table1",
        &[("Id", "int", false), ("Note", "nvarchar(50)", false)],
    );
}

// ---------------------------------------------------------------------------
// input resolution
// ---------------------------------------------------------------------------

#[test]
fn cli_pair_wins_over_config_pair() {
    let (proj, cfg_before, cfg_after) = setup("pairwins", None);
    // The config pair is identical (no changes); the flag pair widens a
    // column. A Published outcome proves the flags were used.
    write_columns(&cfg_before, "table1", &[("Id", "int", false)]);
    write_columns(&cfg_after, "table1", &[("Id", "int", false)]);
    let flag_before = snapshot(&proj, "snap/flag_before");
    let flag_after = snapshot(&proj, "snap/flag_after");
    widen(&flag_before, &flag_after);

    let outcome = run_new(with_pair(
        new_args(&proj, "widen code"),
        &flag_before,
        &flag_after,
    ))
    .unwrap();
    assert!(
        matches!(outcome, NewOutcome::Published { .. }),
        "expected Published, got {outcome:?}"
    );
    assert_eq!(sql_files(&proj.join("migrations")).len(), 1);

    let rec = record_of(&proj);
    assert_eq!(rec.source, "snap/flag_before");
    assert_eq!(rec.target, "snap/flag_after");
    assert_eq!(rec.outcome, "published");
}

#[test]
fn blank_flag_forces_scaffold() {
    let (proj, before, after) = setup("blank", None);
    // The config pair carries a real change; --blank must ignore it.
    widen(&before, &after);

    let outcome = run_new(NewArgs {
        blank: true,
        ..new_args(&proj, "scratch")
    })
    .unwrap();
    let NewOutcome::Blank { sql } = outcome else {
        panic!("expected Blank, got {outcome:?}")
    };
    assert!(sql.is_file());
    assert!(!proj.join("_diff").exists());
    assert!(!proj.join("_drafts").exists());
    assert!(!proj.join("_generation").exists());
    let (records, _) = read_generation_log(&proj);
    assert!(records.is_empty(), "blank scaffold writes no record");

    // --blank with an explicit pair is invalid.
    let err = run_new(NewArgs {
        blank: true,
        ..with_pair(new_args(&proj, "scratch two"), &before, &after)
    })
    .unwrap_err();
    assert!(err.to_string().contains("--blank"), "{err}");
}

#[test]
fn missing_snapshot_is_error_without_connecting() {
    let (proj, _before, _after) = setup("missing", None);
    let args = with_pair(
        new_args(&proj, "widen code"),
        &proj.join("snap/nope_before"),
        &proj.join("snap/nope_after"),
    );
    // A Validation error (never a Db error): this path never connects.
    match run_new(args) {
        Err(ToolError::Validation(msg)) => {
            assert!(msg.contains("does not exist"), "{msg}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(!proj.join("_diff").exists());
    assert!(!proj.join("_drafts").exists());
    assert!(!proj.join("_generation").exists());
    assert!(sql_files(&proj.join("migrations")).is_empty());
}

// ---------------------------------------------------------------------------
// outcomes
// ---------------------------------------------------------------------------

#[test]
fn complete_up_is_published_and_draft_removed() {
    let (proj, before, after) = setup("published", None);
    widen(&before, &after);

    let outcome = run_new(new_args(&proj, "widen code")).unwrap();
    let NewOutcome::Published {
        sql,
        report,
        record,
    } = outcome
    else {
        panic!("expected Published, got {outcome:?}")
    };
    assert!(sql.is_file() && report.is_file() && record.is_file());
    // The draft was removed after publication.
    assert!(
        fs::read_dir(&proj.join("_drafts"))
            .unwrap()
            .next()
            .is_none()
    );

    // The published file parses; the widening has no safe inverse, so
    // the down is a commented inverse plus a manual marker and the
    // bundle reads as irreversible.
    let bundle = read_migration(&sql).unwrap();
    assert!(
        bundle.up_sql.contains("ALTER TABLE")
            && bundle.up_sql.contains("ALTER COLUMN")
            && bundle.up_sql.contains("nvarchar(25)"),
        "{}",
        bundle.up_sql
    );
    assert_eq!(bundle.rollback, RollbackKind::Irreversible);
    assert!(bundle.down_sql.is_none());

    assert_eq!(
        discover_migrations(&proj.join("migrations")).unwrap().len(),
        1
    );

    let rec = record_of(&proj);
    assert_eq!(rec.outcome, "published");
    assert_eq!(rec.mode, "error");
    assert_eq!(rec.changes, 1);
    assert_eq!(rec.failures, 0);
    assert!(rec.artifacts.iter().any(|a| a.contains("widen_code.sql")));
    assert!(rec.artifacts.iter().any(|a| a.contains("schema-diff.md")));
}

#[test]
fn down_complete_publishes_executable_down() {
    let (proj, before, after) = setup("downcomplete", None);
    // Adding a nullable column has a safe inverse (DROP COLUMN): the
    // down section carries real SQL and the bundle reads as Exact.
    write_columns(&before, "table1", &[("Id", "int", false)]);
    write_columns(
        &after,
        "table1",
        &[("Id", "int", false), ("Code", "nvarchar(10)", true)],
    );

    let outcome = run_new(new_args(&proj, "add code")).unwrap();
    let NewOutcome::Published { sql, .. } = outcome else {
        panic!("expected Published, got {outcome:?}")
    };
    let bundle = read_migration(&sql).unwrap();
    assert_eq!(bundle.rollback, RollbackKind::Exact);
    let down = bundle.down_sql.expect("executable down section");
    assert!(down.contains("DROP COLUMN"), "{down}");
}

#[test]
fn no_changes_publishes_nothing() {
    let (proj, before, after) = setup("nochanges", None);
    write_columns(&before, "table1", &[("Id", "int", false)]);
    write_columns(&after, "table1", &[("Id", "int", false)]);

    let outcome = run_new(new_args(&proj, "noop")).unwrap();
    let NewOutcome::NoChanges { report, record } = outcome else {
        panic!("expected NoChanges, got {outcome:?}")
    };
    assert!(report.is_file() && record.is_file());
    assert!(sql_files(&proj.join("migrations")).is_empty());
    assert!(!proj.join("_drafts").exists());

    let rec = record_of(&proj);
    assert_eq!(rec.outcome, "no_changes");
    assert_eq!(rec.changes, 0);
    assert_eq!(rec.artifacts.len(), 1);
    assert!(rec.artifacts[0].contains("schema-diff.md"));
}

#[test]
fn warn_policy_returns_draft_with_markers() {
    let (proj, before, after) = setup("warndraft", Some("warn"));
    add_not_null(&before, &after);

    let outcome = run_new(new_args(&proj, "add note")).unwrap();
    let NewOutcome::Draft {
        draft,
        report,
        record,
        failures,
    } = outcome
    else {
        panic!("expected Draft, got {outcome:?}")
    };
    assert_eq!(failures, 1);
    assert!(draft.is_file() && report.is_file() && record.is_file());
    let text = fs::read_to_string(&draft).unwrap();
    assert!(text.contains("-- tsql-util:manual"), "{text}");
    assert!(sql_files(&proj.join("migrations")).is_empty());

    let rec = record_of(&proj);
    assert_eq!(rec.outcome, "draft");
    assert_eq!(rec.mode, "warn");
    assert_eq!(rec.failures, 1);
    assert_eq!(rec.changes, 1);
}

#[test]
fn error_policy_fails_but_keeps_report_and_draft() {
    let (proj, before, after) = setup("errorfail", None);
    // Two changes: 0001 adds a NOT NULL column (fails to render),
    // 0002 widens a column on another table (would render, but the
    // error policy skips it after the first failure).
    write_columns(&before, "table1", &[("Id", "int", false)]);
    write_columns(&before, "table2", &[("Code", "nvarchar(20)", false)]);
    write_columns(
        &after,
        "table1",
        &[("Id", "int", false), ("Note", "nvarchar(50)", false)],
    );
    write_columns(&after, "table2", &[("Code", "nvarchar(25)", true)]);

    match run_new(new_args(&proj, "add note")) {
        Err(ToolError::Validation(msg)) => {
            let report = only_file(&proj.join("_diff"));
            let draft = only_file(&proj.join("_drafts"));
            assert!(report.is_file() && draft.is_file());
            assert!(
                msg.contains(&report.display().to_string()),
                "message must list the report path: {msg}"
            );
            assert!(
                msg.contains(&draft.display().to_string()),
                "message must list the draft path: {msg}"
            );
            let text = fs::read_to_string(&draft).unwrap();
            assert!(text.contains("-- tsql-util:manual"), "{text}");
            assert!(text.contains("skipped"), "{text}");
            assert!(text.contains("0002"), "{text}");
            assert!(!text.contains("ALTER COLUMN"), "{text}");
        }
        other => panic!("expected Validation, got {other:?}"),
    }
    assert!(sql_files(&proj.join("migrations")).is_empty());

    let rec = record_of(&proj);
    assert_eq!(rec.outcome, "failed");
    assert_eq!(rec.failures, 1);
    assert_eq!(rec.changes, 2);
}

// ---------------------------------------------------------------------------
// discovery isolation
// ---------------------------------------------------------------------------

#[test]
fn drafts_are_not_discovered() {
    let (proj, before, after) = setup("discover", Some("warn"));
    add_not_null(&before, &after);
    assert!(matches!(
        run_new(new_args(&proj, "add note")).unwrap(),
        NewOutcome::Draft { .. }
    ));

    // Decoy files with a perfectly valid migration file name in every
    // artifact directory: none of them may ever run.
    for dir in ["_drafts", "_diff", "_generation"] {
        fs::write(
            proj.join(dir).join("20260101_000000_decoy.sql"),
            "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n-- migrate:down\nDROP TABLE dbo.T;\n",
        )
        .unwrap();
    }
    let found = discover_migrations(&proj.join("migrations")).unwrap();
    assert!(
        found.is_empty(),
        "{:?}",
        found.iter().map(|b| b.sql_path.clone()).collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// generation log
// ---------------------------------------------------------------------------

#[test]
fn generation_record_written_for_every_outcome() {
    // published
    let (proj, before, after) = setup("rec-published", None);
    widen(&before, &after);
    run_new(new_args(&proj, "widen code")).unwrap();
    let rec = record_of(&proj);
    assert_eq!(rec.outcome, "published");
    let sql = only_file(&proj.join("migrations"));
    let name = sql.file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(rec.version, name[..15]);

    // no_changes
    let (proj, before, after) = setup("rec-nochanges", None);
    write_columns(&before, "table1", &[("Id", "int", false)]);
    write_columns(&after, "table1", &[("Id", "int", false)]);
    run_new(new_args(&proj, "noop")).unwrap();
    assert_eq!(record_of(&proj).outcome, "no_changes");

    // draft (warn policy)
    let (proj, before, after) = setup("rec-draft", Some("warn"));
    add_not_null(&before, &after);
    run_new(new_args(&proj, "add note")).unwrap();
    assert_eq!(record_of(&proj).outcome, "draft");

    // failed (error policy): the record is written even though the
    // command returns Err.
    let (proj, before, after) = setup("rec-failed", None);
    add_not_null(&before, &after);
    assert!(run_new(new_args(&proj, "add note")).is_err());
    assert_eq!(record_of(&proj).outcome, "failed");
}

#[test]
fn generation_record_has_no_credentials() {
    // A configured connection string must never leak into the record;
    // `migrate new` is fully offline and never reads it.
    unsafe {
        std::env::set_var(
            "DATABASE_CONNECTION",
            "Server=tcp:127.0.0.1,1433;User Id=sa;Password=topsecret-token;",
        );
    }
    let (proj, before, after) = setup("creds", None);
    widen(&before, &after);
    let outcome = run_new(new_args(&proj, "widen code")).unwrap();
    let NewOutcome::Published { record, .. } = outcome else {
        panic!("expected Published, got {outcome:?}")
    };
    let json = fs::read_to_string(&record).unwrap();
    assert!(!json.contains("topsecret"), "{json}");
    assert!(!json.contains("Password"), "{json}");
    assert!(!json.contains("DATABASE_CONNECTION"), "{json}");

    let (records, _) = read_generation_log(&proj);
    assert!(!Path::new(&records[0].source).is_absolute());
    assert!(records[0].source.contains("snap"));
    assert!(!Path::new(&records[0].target).is_absolute());
    unsafe { std::env::remove_var("DATABASE_CONNECTION") };
}

#[test]
fn unreadable_record_does_not_break_log() {
    let (proj, _before, _after) = setup("logread", None);
    let record = |run_id: &str, started_at: &str| GenerationRecord {
        run_id: run_id.to_string(),
        started_at: started_at.to_string(),
        finished_at: started_at.to_string(),
        duration_ms: 1,
        version: "20261225_120000".to_string(),
        slug: "x".to_string(),
        mode: "error".to_string(),
        outcome: "published".to_string(),
        source: "snap/before".to_string(),
        target: "snap/after".to_string(),
        artifacts: Vec::new(),
        changes: 0,
        failures: 0,
        diagnostics: Vec::new(),
    };
    write_generation_record(&proj, &record("r-late", "2026-02-02T00:00:00Z")).unwrap();
    write_generation_record(&proj, &record("r-early", "2026-01-01T00:00:00Z")).unwrap();
    fs::write(proj.join("_generation").join("broken.json"), "{ not json").unwrap();

    let (records, unreadable) = read_generation_log(&proj);
    // Sorted by started_at, not by file name.
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].run_id, "r-early");
    assert_eq!(records[1].run_id, "r-late");
    // The broken file is reported by name, never fatal.
    assert_eq!(unreadable, vec!["broken.json".to_string()]);

    // Records are never overwritten.
    assert!(
        write_generation_record(&proj, &record("r-late", "2026-02-02T00:00:00Z")).is_err(),
        "an existing record must never be overwritten"
    );
}

//! T7-P8A opt-in smoke test: author a migration from a real FMS
//! snapshot pair (SIT source vs UAT target) inside a temporary project
//! OUTSIDE the repository. Skipped unless `TSQL_FMS_SNAPSHOT_DIR` is
//! set; that directory is only ever read, never written. No database
//! is connected to: `migrate new` from snapshots is fully offline.
//!
//! The temp project copies the two snapshot directories inside itself
//! because `[snapshots]` paths must stay project-relative; nothing is
//! copied into the repo and the source snapshots stay untouched.

use std::fs;
use std::path::{Path, PathBuf};

use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::migration::MANUAL_MARKER;
use tsql_util_tool_v2::usecases::migrate::{NewArgs, NewOutcome, run_new};

/// First directory under `base` whose file name starts with `prefix`.
fn find_snapshot_dir(base: &Path, prefix: &str) -> PathBuf {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(base) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && name.starts_with(prefix)
                && entry.path().is_dir()
            {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found
        .into_iter()
        .next()
        .unwrap_or_else(|| panic!("no {prefix}* directory under {}", base.display()))
}

/// Recursive directory copy (the snapshot trees are small: a few MB of
/// text files each).
fn copy_tree(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap().flatten() {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_tree(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
}

/// One temp project with the snapshot pair copied in and the given
/// generation error policy. Returns the project directory.
fn fms_project(root: &Path, label: &str, policy: &str, source: &Path, target: &Path) -> PathBuf {
    let project = root.join(label);
    let snap = project.join("_snap");
    copy_tree(source, &snap.join("source"));
    copy_tree(target, &snap.join("target"));
    fs::create_dir_all(project.join("migrations")).unwrap();
    fs::write(
        project.join("migrate.toml"),
        format!(
            "# T7-P8A FMS smoke project ({label}); fully offline.\n\
             default_author = \"t7-acceptance\"\n\n\
             [engine]\n\
             kind = \"sqlserver\"\n\
             dialect = \"tsql\"\n\
             compatibility_level = 140\n\n\
             [snapshots]\n\
             source = \"_snap/source\"\n\
             target = \"_snap/target\"\n\n\
             [generation]\n\
             on_generation_error = \"{policy}\"\n"
        ),
    )
    .unwrap();
    project
}

/// Sum the report's `## Summary` counts for one object kind. The table
/// rows look like `| table | add | 3 |`.
fn summary_count(report_text: &str, kind: &str) -> usize {
    let mut total = 0;
    for line in report_text.lines() {
        let line = line.trim();
        if !line.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() == 3 && cells[0] == kind {
            total += cells[2].parse::<usize>().unwrap_or(0);
        }
    }
    total
}

/// The up section of an assembled migration text (before the
/// `-- migrate:down` marker).
fn up_section(text: &str) -> String {
    let mut up = String::new();
    for line in text.lines() {
        if line.trim().eq_ignore_ascii_case("-- migrate:down") {
            break;
        }
        up.push_str(line);
        up.push('\n');
    }
    up
}

/// Credential-shaped text (connection-string fragments); a column named
/// `Password` without a `key=value` shape never matches.
const CREDENTIAL_PATTERNS: &[&str] = &[
    "password=",
    "pwd=",
    "user id=",
    "uid=",
    "data source=",
    "initial catalog=",
    "integrated security",
    "persist security info",
    "trusted_connection",
];

/// Scan every file under `root` for credential-like text; returns the
/// offending (path, pattern) pairs.
fn scan_credentials(root: &Path) -> Vec<(PathBuf, &'static str)> {
    let mut hits = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(text) = fs::read_to_string(&path) {
                let lower = text.to_ascii_lowercase();
                for pattern in CREDENTIAL_PATTERNS {
                    if lower.contains(pattern) {
                        hits.push((path.clone(), *pattern));
                    }
                }
            }
        }
    }
    hits
}

/// No published migration may carry a manual marker in its up section.
fn scan_published_migrations(project: &Path) -> usize {
    let mut offenders = 0;
    let root = project.join("migrations");
    if let Ok(entries) = fs::read_dir(&root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "sql") {
                let text = fs::read_to_string(&path).unwrap();
                if up_section(&text).contains(MANUAL_MARKER) {
                    offenders += 1;
                }
            }
        }
    }
    offenders
}

/// The single report file of a fresh project's `_diff` directory.
fn only_report(project: &Path) -> PathBuf {
    let dir = project.join("_diff");
    let reports: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect();
    assert_eq!(
        reports.len(),
        1,
        "expected exactly one report under {}",
        dir.display()
    );
    reports.into_iter().next().unwrap()
}

/// The single draft file of a fresh project's `_drafts` directory.
fn only_draft(project: &Path) -> PathBuf {
    let dir = project.join("_drafts");
    let drafts: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    assert_eq!(
        drafts.len(),
        1,
        "expected exactly one draft under {}",
        dir.display()
    );
    drafts.into_iter().next().unwrap()
}

#[test]
fn fms_snapshot_pair_authoring_smoke() {
    let Ok(env_dir) = std::env::var("TSQL_FMS_SNAPSHOT_DIR") else {
        eprintln!("TSQL_FMS_SNAPSHOT_DIR not set; skipping FMS smoke test");
        return;
    };
    let snap_dir = PathBuf::from(env_dir);
    let source = find_snapshot_dir(&snap_dir, "FMS_SIT__");
    let target = find_snapshot_dir(&snap_dir, "FMS_UAT__");

    // Temp root OUTSIDE the repo; the snapshot directory is only read.
    let root = std::env::temp_dir().join(format!("t7p8a-fms-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();

    // ------------------------------------------------------------------
    // Warn policy: the incomplete up lands as a draft next to the
    // report and the generation record; nothing is published.
    // ------------------------------------------------------------------
    let warn_project = fms_project(&root, "warn", "warn", &source, &target);
    let outcome = run_new(NewArgs {
        project: warn_project.clone(),
        name: "fms sit to uat".to_string(),
        from_source: None,
        from_target: None,
        author: Some("t7-acceptance".to_string()),
        blank: false,
    });
    match outcome {
        Ok(NewOutcome::Draft {
            draft,
            report,
            record,
            failures,
        }) => {
            assert!(report.is_file(), "report missing: {}", report.display());
            assert!(draft.is_file(), "draft missing: {}", draft.display());
            assert!(record.is_file(), "record missing: {}", record.display());
            eprintln!("fms smoke (warn): {} manual step(s)", failures);
            let report_text = fs::read_to_string(&report).unwrap();
            assert!(
                summary_count(&report_text, "table") > 0,
                "no table changes in the FMS report"
            );
            assert!(
                summary_count(&report_text, "procedure") > 0,
                "no procedure changes in the FMS report"
            );
        }
        other => panic!("warn policy: expected a draft outcome, got {other:?}"),
    }

    // ------------------------------------------------------------------
    // Error policy: the same inputs must refuse, naming the report and
    // draft as the review artifacts, and both must exist on disk.
    // ------------------------------------------------------------------
    let error_project = fms_project(&root, "error", "error", &source, &target);
    let outcome = run_new(NewArgs {
        project: error_project.clone(),
        name: "fms sit to uat".to_string(),
        from_source: None,
        from_target: None,
        author: Some("t7-acceptance".to_string()),
        blank: false,
    });
    match outcome {
        Err(ToolError::Validation(message)) => {
            assert!(
                message.contains("report:") && message.contains("draft:"),
                "error policy must name the report and draft: {message}"
            );
            let report = only_report(&error_project);
            let draft = only_draft(&error_project);
            assert!(report.is_file());
            assert!(draft.is_file());
        }
        other => panic!("error policy: expected a refusal, got {other:?}"),
    }

    // ------------------------------------------------------------------
    // Hygiene: no manual marker in any published up section (there
    // should be no published files at all) and no credential-like text
    // in any artifact of either project.
    // ------------------------------------------------------------------
    for project in [&warn_project, &error_project] {
        let offenders = scan_published_migrations(project);
        assert_eq!(
            offenders, 0,
            "published migration with a manual up marker under {}",
            project.display()
        );
        let credentials = scan_credentials(project);
        assert!(
            credentials.is_empty(),
            "credential-like text in artifacts: {credentials:?}"
        );
    }

    // The snapshot directory itself was never written to: the copies
    // are inside the temp project and nothing else changed.
    fs::remove_dir_all(&root).unwrap();
}

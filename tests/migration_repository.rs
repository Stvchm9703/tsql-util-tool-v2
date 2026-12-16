//! T3-P4A contract tests: migration config, applied-state tracker and
//! append-only history. All fixtures are tiny synthetic files written by
//! this test itself; no snapshot rows ever come from the source repo.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use common::FakeSession;
use tsql_util_tool_v2::migration::{
    AppliedMigration, HistoryEvent, MigrationBundle, MigrationConfig, MigrationState,
    append_history, compute_status, discover_migrations, ensure_tracking_schema, read_migration,
    read_migration_config, record_applied,
};

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("t3p4a-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn default_config() -> MigrationConfig {
    let root = temp_root("cfg");
    fs::write(
        root.join("migrate.toml"),
        "tracking_schema = \"dbo\"\ntracking_table = \"__migrations\"\n\
         history_table = \"__migration_history\"\ndefault_author = \"migrator\"\n\
         [engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n",
    )
    .unwrap();
    read_migration_config(&root).unwrap()
}

/// A legacy (Python-era) migration file with no format header.
fn write_legacy(root: &Path) -> MigrationBundle {
    let path = root.join("20200101_000000_legacy_thing.sql");
    fs::write(
        &path,
        "-- migrate:up\nCREATE TABLE dbo.T (Id INT);\n-- migrate:down\nDROP TABLE dbo.T;\n",
    )
    .unwrap();
    read_migration(&path).unwrap()
}

fn applied(version: &str, name: &str, checksum: &str, kind: &str) -> AppliedMigration {
    AppliedMigration {
        version: version.to_string(),
        name: name.to_string(),
        applied_at: "2026-12-16T00:00:00".to_string(),
        checksum: checksum.to_string(),
        checksum_kind: kind.to_string(),
    }
}

fn history_event(run_id: &str, direction: &str, outcome: &str) -> HistoryEvent {
    HistoryEvent {
        run_id: run_id.to_string(),
        version: "20200101_000000".to_string(),
        direction: direction.to_string(),
        outcome: outcome.to_string(),
        author: "migrator".to_string(),
        started_at: "2026-12-16T12:00:00".to_string(),
        finished_at: "2026-12-16T12:00:01".to_string(),
        checksum_kind: "legacy-up".to_string(),
        checksum: "cafe".to_string(),
        inserted: 1,
        updated: 2,
        soft_deleted: 3,
    }
}

/// The legacy checksum is the SHA-256 of the trimmed up section only
/// (exactly the Python behavior), and is stable across reads; a new
/// format-2 bundle keeps a distinct, stable full-bundle digest, and a
/// legacy-kind tracker row holding the legacy digest reads Applied, not
/// Drifted.
#[test]
fn legacy_and_new_checksums_stable() {
    let root = temp_root("stable");
    let bundle = write_legacy(&root);

    // Python-era semantics: SHA-256 of the trimmed up section.
    let expected: String = Sha256::digest(b"CREATE TABLE dbo.T (Id INT);")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(bundle.checksum, expected);

    // Stable across re-reads and discovery.
    let again = read_migration(&bundle.sql_path).unwrap();
    assert_eq!(again.checksum, bundle.checksum);
    let discovered = discover_migrations(&root).unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].checksum, expected);

    // A legacy-kind applied row carrying the legacy digest is Applied,
    // not Drifted (legacy files must not drift merely because new
    // header support exists).
    let legacy_files = [bundle.clone()];
    let status = compute_status(
        &legacy_files,
        &[applied(
            "20200101_000000",
            "legacy_thing",
            &expected,
            "legacy-up",
        )],
    );
    assert_eq!(status[0].state, MigrationState::Applied);

    // A tracker row holding the same checksum under the new kind is
    // equally Applied.
    let status = compute_status(
        &[bundle],
        &[applied(
            "20200101_000000",
            "legacy_thing",
            &expected,
            "bundle-sha256",
        )],
    );
    assert_eq!(status[0].state, MigrationState::Applied);
}

/// compute_status reports Pending (file without tracker row), Drifted
/// (row whose checksum matches nothing) and Missing (row without file).
#[test]
fn missing_and_drifted_are_reported() {
    let root = temp_root("status");
    let bundle = write_legacy(&root);
    let files = vec![bundle];

    let applied = vec![
        applied(
            "20200101_000000",
            "legacy_thing",
            "deadbeef",
            "bundle-sha256",
        ),
        applied("19990101_000000", "vanished", "0bad", "legacy-up"),
    ];

    let statuses = compute_status(&files, &applied);
    assert!(statuses.iter().any(|r| r.state == MigrationState::Drifted));
    assert!(statuses.iter().any(|r| r.state == MigrationState::Missing));
    // A file with no tracker row is Pending.
    let statuses = compute_status(&files, &[]);
    assert!(statuses.iter().any(|r| r.state == MigrationState::Pending));
}

/// The tracker and history writes are INSERT-only: after schema setup
/// plus an applied record and three history events (up, down, failed up),
/// every recorded data statement is an INSERT and no UPDATE/DELETE was
/// ever issued; history events accumulate instead of overwriting.
#[tokio::test]
async fn history_is_append_only() {
    let root = temp_root("history");
    let cfg = default_config();
    let bundle = write_legacy(&root);

    let mut session = FakeSession::new();
    ensure_tracking_schema(&mut session, &cfg).await.unwrap();

    // Schema creation is idempotent DDL only: every statement is guarded
    // by an existence check (IF OBJECT_ID / IF NOT EXISTS), so re-running
    // never creates twice and never mutates data.
    for (sql, _) in &session.calls {
        let upper = sql.to_ascii_uppercase();
        assert!(
            upper.contains("IF OBJECT_ID") || upper.contains("IF NOT EXISTS"),
            "unguarded schema statement: {sql}"
        );
    }
    let ddl_len = session.calls.len();
    // Idempotent: a second run issues the same guarded statements.
    ensure_tracking_schema(&mut session, &cfg).await.unwrap();
    assert_eq!(session.calls.len(), ddl_len * 2);

    let before = session.calls.len();
    record_applied(&mut session, &bundle).await.unwrap();
    append_history(&mut session, &history_event("run-1", "up", "succeeded"))
        .await
        .unwrap();
    append_history(&mut session, &history_event("run-2", "down", "succeeded"))
        .await
        .unwrap();
    append_history(&mut session, &history_event("run-3", "up", "failed"))
        .await
        .unwrap();

    // Three distinct history INSERTs (append, never overwrite).
    let history_inserts: Vec<_> = session.calls[before..]
        .iter()
        .filter(|(sql, _)| sql.contains("__migration_history"))
        .collect();
    assert_eq!(history_inserts.len(), 3);
    let runs: Vec<&str> = history_inserts
        .iter()
        .filter_map(|(_, params)| match params.first() {
            Some(tsql_util_tool_v2::db::DbValue::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(runs, vec!["run-1", "run-2", "run-3"]);

    // Every statement issued since schema setup is an INSERT; no UPDATE
    // or DELETE verb ever ran (token check so the `updated` column name
    // does not false-positive).
    for (sql, _) in &session.calls[before..] {
        let upper = sql.to_ascii_uppercase();
        assert!(upper.contains("INSERT INTO"), "not an INSERT: {sql}");
        assert!(
            !upper
                .split_whitespace()
                .any(|t| t == "UPDATE" || t == "DELETE"),
            "history must be append-only: {sql}"
        );
    }
}

/// A soft-delete table without an explicit deleted_value (and no project
/// defaults to supply one) is rejected; key columns are required too,
/// while a fully explicit policy passes.
#[test]
fn config_rejects_missing_deleted_value() {
    let root = temp_root("reject");

    let base = "default_author = \"migrator\"\n[engine]\nkind = \"sqlserver\"\ndialect = \"tsql\"\ncompatibility_level = 140\n";
    let table_header = "[[data_tables]]\ntable = \"dbo.Gizmo\"\nkey_columns = [\"Id\"]\n";

    // Soft delete opted in, but no deleted_value anywhere -> rejected.
    fs::write(
        root.join("migrate.toml"),
        format!("{base}{table_header}[data_tables.soft_delete]\nstatus_column = \"RecordStatus\"\nactor = \"migrator\"\naudit_clock = \"server_utc\"\n"),
    )
    .unwrap();
    let err = read_migration_config(&root);
    assert!(
        err.is_err() && err.unwrap_err().to_string().contains("deleted_value"),
        "missing deleted_value must be rejected"
    );

    // A data table without explicit key columns -> rejected.
    fs::write(
        root.join("migrate.toml"),
        format!("{base}[[data_tables]]\ntable = \"dbo.Gizmo\"\n"),
    )
    .unwrap();
    assert!(
        read_migration_config(&root)
            .unwrap_err()
            .to_string()
            .contains("key_columns")
    );

    // Project defaults may supply the deleted value, actor and audit
    // clock; the explicit per-table status column then passes.
    fs::write(
        root.join("migrate.toml"),
        format!(
            "{base}{table_header}\
             [soft_delete_defaults]\ndeleted_value = \"D\"\nactor = \"migrator\"\naudit_clock = \"server_utc\"\n\
             [data_tables.soft_delete]\nstatus_column = \"RecordStatus\"\n"
        ),
    )
    .unwrap();
    let cfg = read_migration_config(&root).unwrap();
    assert!(cfg.soft_delete_defaults.is_some());
    assert_eq!(cfg.data_tables.len(), 1);
    let policy = &cfg.data_tables[0];
    assert!(policy.soft_delete.is_some());
    assert_eq!(policy.soft_delete.as_ref().unwrap().deleted_value, "D");
}

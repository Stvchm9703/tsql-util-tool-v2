//! Restore contract tests: dependency-ordered object creation through a
//! recording [`DbSession`] fake. Live paths are opt-in via
//! `--features live-tests` plus `TSQL_TEST_DATABASE_URL` (a DISPOSABLE
//! SQL Server 2017 database); without them these tests stay offline.

mod common;

use std::path::PathBuf;

use common::FakeSession;
use tsql_util_tool_v2::description::{
    Column, DescriptionSet, MetaDescription, ProcedureDescription, TableDescription,
    ViewDescription, write_description,
};
use tsql_util_tool_v2::restore::{RestoreOptions, restore_descriptions};

/// Restore options with the given strictness and data loading enabled
/// (the field has no effect until data loading lands).
fn opts(strict: bool) -> RestoreOptions {
    RestoreOptions {
        strict,
        load_data: true,
    }
}

/// A fresh temp directory for one test's description tree.
fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("restore_contract_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp description root");
    dir
}

/// One table plus one procedure whose body carries a SET batch and a
/// CREATE PROCEDURE batch separated by GO.
fn batch_set() -> DescriptionSet {
    DescriptionSet {
        meta: Some(MetaDescription::default()),
        tables: vec![TableDescription {
            schema: "dbo".into(),
            name: "users".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    data_type: "int".into(),
                    nullable: false,
                    ..Column::default()
                },
                Column {
                    name: "name".into(),
                    data_type: "nvarchar(50)".into(),
                    ..Column::default()
                },
            ],
            ..TableDescription::default()
        }],
        procedures: vec![ProcedureDescription {
            schema: "dbo".into(),
            name: "get_users".into(),
            body: "SET QUOTED_IDENTIFIER ON;\nGO\nCREATE PROCEDURE dbo.get_users\nAS\nSELECT id, name FROM dbo.users;\nGO\n"
                .into(),
            ..ProcedureDescription::default()
        }],
        ..DescriptionSet::default()
    }
}

#[tokio::test]
async fn restore_modules_in_valid_batches() {
    let root = temp_root("batches");
    write_description(&root, &batch_set()).expect("write description tree");

    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("restore must succeed");

    assert_eq!(report.failed, Vec::new());
    assert_eq!(
        report.created,
        vec!["dbo.users".to_string(), "dbo.get_users".to_string()]
    );

    let sqls: Vec<&str> = sessions[0].calls.iter().map(|(q, _)| q.as_str()).collect();
    let table_at = sqls
        .iter()
        .position(|q| q.contains("CREATE TABLE") && q.contains("[users]"))
        .expect("table DDL executed");
    let set_at = sqls
        .iter()
        .position(|q| q.contains("SET QUOTED_IDENTIFIER"))
        .expect("SET options batch executed");
    let proc_at = sqls
        .iter()
        .position(|q| q.contains("CREATE PROCEDURE"))
        .expect("procedure DDL executed");

    assert!(
        table_at < proc_at,
        "tables must be created before procedures"
    );
    assert!(
        set_at < proc_at,
        "SET options must run before the CREATE PROCEDURE batch"
    );
    assert!(
        !sqls[proc_at].contains("SET QUOTED_IDENTIFIER"),
        "CREATE PROCEDURE must start its own batch"
    );
}

#[tokio::test]
async fn strict_restore_aborts_on_error() {
    let root = temp_root("strict");
    write_description(&root, &batch_set()).expect("write description tree");

    let mut sessions = [FakeSession::new()];
    sessions[0].fail_at = Some(0); // the first call (table DDL) fails

    let err = restore_descriptions(&mut sessions, &root, &opts(true))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("dbo.users"),
        "strict error must name the failing object: {msg}"
    );
    // Aborted at the first failure: the procedure is never attempted.
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("CREATE PROCEDURE"))
    );
}

#[tokio::test]
async fn cycle_is_reported() {
    let root = temp_root("cycle");
    let v1 = ViewDescription {
        schema: "dbo".into(),
        name: "v1".into(),
        body: "CREATE OR ALTER VIEW dbo.v1 AS SELECT 1 AS one;".into(),
        columns: Vec::new(),
        dependencies_references: vec!["dbo.v2".into()],
    };
    let v2 = ViewDescription {
        schema: "dbo".into(),
        name: "v2".into(),
        body: "CREATE OR ALTER VIEW dbo.v2 AS SELECT 1 AS one;".into(),
        columns: Vec::new(),
        dependencies_references: vec!["dbo.v1".into()],
    };
    let set = DescriptionSet {
        meta: Some(MetaDescription::default()),
        views: vec![v1, v2],
        ..DescriptionSet::default()
    };
    write_description(&root, &set).expect("write description tree");

    let session = FakeSession::new();
    assert!(
        restore_descriptions(&mut [session], &root, &opts(true))
            .await
            .is_err()
    );
}

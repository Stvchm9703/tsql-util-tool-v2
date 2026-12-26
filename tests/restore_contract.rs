//! Restore contract tests: dependency-ordered object creation through a
//! recording [`DbSession`] fake. Live paths are opt-in via
//! `--features live-tests` plus `TSQL_TEST_DATABASE_URL` (a DISPOSABLE
//! SQL Server 2017 database); without them these tests stay offline.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::FakeSession;
use tsql_util_tool_v2::db::DbValue;
use tsql_util_tool_v2::description::{
    AliasTypeDescription, Column, DescriptionSet, Identity, MetaDescription, ProcedureDescription,
    SynonymDescription, TableDescription, TableTypeDescription, TypeDescription, ViewDescription,
    write_description,
};
use tsql_util_tool_v2::restore::{RestoreOptions, restore_descriptions};

/// Restore options with the given strictness and data loading enabled.
fn opts(strict: bool) -> RestoreOptions {
    RestoreOptions {
        strict,
        load_data: true,
        exclude_tables: Vec::new(),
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
        ..Default::default()
    };
    let v2 = ViewDescription {
        schema: "dbo".into(),
        name: "v2".into(),
        body: "CREATE OR ALTER VIEW dbo.v2 AS SELECT 1 AS one;".into(),
        columns: Vec::new(),
        dependencies_references: vec!["dbo.v1".into()],
        ..Default::default()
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

// ---------------------------------------------------------------------------
// Data-load phase
// ---------------------------------------------------------------------------

/// `dbo.users` with an identity `id` column, so the data phase must bracket
/// the inserts with SET IDENTITY_INSERT ON/OFF.
fn identity_users_set() -> DescriptionSet {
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
                    identity: Some(Identity {
                        seed: 1,
                        increment: 1,
                    }),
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
        ..DescriptionSet::default()
    }
}

/// Two tables (`dbo.users`, `dbo.logs`), both with `id`/`name` columns.
fn two_table_set() -> DescriptionSet {
    let mut set = identity_users_set();
    set.tables.push(TableDescription {
        schema: "dbo".into(),
        name: "logs".into(),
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
    });
    set
}

/// `dbo.users` with an identity `id`, `name`, and a `ver` rowversion
/// (`timestamp`) column: the server generates `ver` on every write, so it
/// must never be inserted.
fn rowversion_users_set() -> DescriptionSet {
    let mut set = identity_users_set();
    set.tables[0].columns.push(Column {
        name: "ver".into(),
        data_type: "timestamp".into(),
        nullable: true,
        ..Column::default()
    });
    set
}

/// Write a two-column (`id` Int64, `name` Utf8) Parquet snapshot with `rows`
/// rows (`id = i`, `name = "row{i}"`) at `path`; returns the file's SHA-256
/// hex digest.
fn write_snapshot_parquet(path: &Path, rows: i64) -> String {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use sha2::{Digest, Sha256};

    let ids: Vec<i64> = (0..rows).collect();
    let names: Vec<String> = (0..rows).map(|i| format!("row{i}")).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(names)),
        ],
    )
    .expect("record batch");
    let file = std::fs::File::create(path).expect("create parquet file");
    let mut writer = ArrowWriter::try_new(file, schema, None).expect("parquet writer");
    writer.write(&batch).expect("write parquet batch");
    writer.close().expect("close parquet writer");

    let bytes = std::fs::read(path).expect("read parquet back");
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Three-column (`id` Int64, `name` Utf8, `ver` Utf8) Parquet snapshot
/// with `rows` rows (`id = i`, `name = "row{i}"`, `ver` = a dummy
/// generated value) — the shape a real backup of a table with a rowversion
/// column has (the load must never expect the `ver` cells); returns the
/// file's SHA-256 hex digest.
fn write_snapshot_parquet_with_rowversion(path: &Path, rows: i64) -> String {
    use arrow::array::{Int64Array, StringArray};
    use arrow::datatypes::{DataType, Field, Schema};
    use arrow::record_batch::RecordBatch;
    use parquet::arrow::ArrowWriter;
    use sha2::{Digest, Sha256};

    let ids: Vec<i64> = (0..rows).collect();
    let names: Vec<String> = (0..rows).map(|i| format!("row{i}")).collect();
    let vers: Vec<String> = (0..rows).map(|i| format!("{i:016X}")).collect();
    let schema = Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int64, false),
        Field::new("name", DataType::Utf8, false),
        Field::new("ver", DataType::Utf8, true),
    ]));
    let batch = RecordBatch::try_new(
        schema.clone(),
        vec![
            Arc::new(Int64Array::from(ids)),
            Arc::new(StringArray::from(names)),
            Arc::new(StringArray::from(vers)),
        ],
    )
    .expect("record batch");
    let file = std::fs::File::create(path).expect("create parquet file");
    let mut writer = ArrowWriter::try_new(file, schema, None).expect("parquet writer");
    writer.write(&batch).expect("write parquet batch");
    writer.close().expect("close parquet writer");

    let bytes = std::fs::read(path).expect("read parquet back");
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Write one table's data file under `<root>/data/` and return the
/// `(qualified name, sha256, row count)` manifest entry for it.
fn snapshot_entry(root: &Path, table: &str, rows: i64) -> (String, String, u64) {
    std::fs::create_dir_all(root.join("data")).expect("create data dir");
    let sha = write_snapshot_parquet(&root.join("data").join(format!("{table}.parquet")), rows);
    (table.to_string(), sha, rows as u64)
}

/// Like [`snapshot_entry`], for a snapshot that still carries the
/// rowversion column's generated values.
fn snapshot_entry_with_ver(root: &Path, table: &str, rows: i64) -> (String, String, u64) {
    std::fs::create_dir_all(root.join("data")).expect("create data dir");
    let sha = write_snapshot_parquet_with_rowversion(
        &root.join("data").join(format!("{table}.parquet")),
        rows,
    );
    (table.to_string(), sha, rows as u64)
}

/// Write `<root>/manifest.toml` listing the given complete Parquet snapshots.
fn write_manifest(root: &Path, entries: &[(String, String, u64)]) {
    let mut text =
        String::from("snapshot_format_version = 1\nengine = \"sqlserver\"\ndialect = \"tsql\"\n");
    for (name, sha, rows) in entries {
        text.push_str(&format!(
            "\n[[tables]]\nname = \"{name}\"\nmode = \"complete\"\nformat = \"parquet\"\
             \npath = \"data/{name}.parquet\"\nrow_count = {rows}\nsha256 = \"{sha}\"\n"
        ));
    }
    std::fs::write(root.join("manifest.toml"), text).expect("write manifest");
}

#[tokio::test]
async fn restore_loads_complete_snapshots_with_bound_chunks() {
    let root = temp_root("dataload");
    write_description(&root, &identity_users_set()).expect("write description tree");
    let entry = snapshot_entry(&root, "dbo.users", 2500);
    write_manifest(&root, &[entry]);

    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("restore with data load must succeed");

    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.loaded, vec![("dbo.users".to_string(), 2500)]);
    assert_eq!(data.skipped, Vec::new());
    assert_eq!(data.failed, Vec::new());

    let calls = &sessions[0].calls;
    let nocheck = calls
        .iter()
        .position(|(q, _)| q.contains("NOCHECK CONSTRAINT ALL"))
        .expect("constraints disabled before loading");
    let inserts: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, (q, _))| q.contains("INSERT INTO [dbo].[users]"))
        .map(|(i, _)| i)
        .collect();
    // 2500 rows, 2 columns -> chunk size max(1, min(1000, 2000 / 2)) = 1000
    // rows per statement: three statements, at most 2000 bound params each.
    assert_eq!(inserts.len(), 3, "expected 3 chunked INSERT statements");
    let rows_per_stmt: Vec<usize> = inserts.iter().map(|&i| calls[i].1.len() / 2).collect();
    assert_eq!(rows_per_stmt, vec![1000, 1000, 500]);
    for &i in &inserts {
        assert!(
            calls[i].1.len() <= 2100,
            "at most 2100 bound parameters per statement"
        );
    }
    assert!(nocheck < inserts[0], "NOCHECK runs before the first insert");

    // Bound parameters only: placeholders in SQL, values in the param list.
    assert!(calls[inserts[0]].0.contains("@P1"));
    assert!(
        !calls[inserts[0]].0.contains("row1"),
        "no literal row values"
    );
    assert!(matches!(calls[inserts[0]].1[0], DbValue::I64(0)));

    // Identity insert is bracketed ON ... OFF around the inserts.
    let on = calls
        .iter()
        .position(|(q, _)| q.contains("SET IDENTITY_INSERT") && q.contains("ON"))
        .expect("identity insert ON");
    let off = calls
        .iter()
        .position(|(q, _)| q.contains("SET IDENTITY_INSERT") && q.contains("OFF"))
        .expect("identity insert OFF");
    assert!(on < inserts[0]);
    assert!(off > *inserts.last().expect("at least one insert"));

    // Constraints are re-validated (trusted again) after the commit.
    let commit = calls
        .iter()
        .position(|(q, _)| q == "COMMIT TRANSACTION")
        .expect("per-table transaction commit");
    let recheck = calls
        .iter()
        .position(|(q, _)| q.contains("WITH CHECK CHECK CONSTRAINT ALL"))
        .expect("constraint re-validation");
    assert!(recheck > commit);

    // Never any DELETE.
    assert!(
        !calls
            .iter()
            .any(|(q, _)| q.to_ascii_uppercase().contains("DELETE"))
    );
}

#[tokio::test]
async fn restore_never_loads_into_preexisting_table() {
    let root = temp_root("preexisting");
    write_description(&root, &two_table_set()).expect("write description tree");
    let users = snapshot_entry(&root, "dbo.users", 5);
    let logs = snapshot_entry(&root, "dbo.logs", 3);
    write_manifest(&root, &[users, logs]);

    let mut sessions = [FakeSession::new()];
    // The first CREATE TABLE fails ("exists"). read_description returns
    // tables alphabetically, so the first CREATE is dbo.logs.
    sessions[0].fail_at = Some(0);

    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("non-strict restore continues past the failure");
    assert!(
        report.failed.iter().any(|(name, _)| name == "dbo.logs"),
        "the preexisting table's CREATE is a reported object failure: \
         failed={:?} first_call={:?}",
        report.failed,
        sessions[0].calls.first().map(|(q, _)| q.clone())
    );

    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.loaded, vec![("dbo.users".to_string(), 5)]);
    assert!(
        data.skipped
            .iter()
            .any(|(name, reason)| name == "dbo.logs" && reason.contains("not created")),
        "the table this run did not create is skipped with a reason: {data:?}"
    );
    assert_eq!(data.failed, Vec::new());

    // No INSERT (and no DELETE) ever touches the table that was not created.
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("INSERT INTO [dbo].[logs]"))
    );
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.to_ascii_uppercase().contains("DELETE"))
    );
}

#[tokio::test]
async fn restore_skip_data_loads_nothing() {
    let root = temp_root("skipdata");
    write_description(&root, &identity_users_set()).expect("write description tree");
    let entry = snapshot_entry(&root, "dbo.users", 5);
    write_manifest(&root, &[entry]);

    let mut sessions = [FakeSession::new()];
    let skip = RestoreOptions {
        strict: false,
        load_data: false,
        exclude_tables: Vec::new(),
    };
    let report = restore_descriptions(&mut sessions, &root, &skip)
        .await
        .expect("restore without data loading must succeed");

    assert!(
        report.data.is_none(),
        "--skip-data leaves no data phase in the report"
    );
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("INSERT INTO"))
    );
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("CONSTRAINT"))
    );
}

#[tokio::test]
async fn restore_exclude_table_creates_but_does_not_load() {
    let root = temp_root("exclude");
    write_description(&root, &identity_users_set()).expect("write description tree");
    let entry = snapshot_entry(&root, "dbo.users", 5);
    write_manifest(&root, &[entry]);

    let mut sessions = [FakeSession::new()];
    let opts = RestoreOptions {
        strict: false,
        load_data: true,
        exclude_tables: vec!["re:^dbo\\.USERS$".to_string()],
    };
    let report = restore_descriptions(&mut sessions, &root, &opts)
        .await
        .expect("restore with an excluded table must succeed");

    assert!(report.created.contains(&"dbo.users".to_string()));
    let data = report.data.expect("data phase ran");
    assert!(data.loaded.is_empty(), "{data:?}");
    assert!(
        data.skipped
            .iter()
            .any(|(n, r)| n == "dbo.users" && r.contains("excluded")),
        "{data:?}"
    );
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("INSERT INTO"))
    );

    let bad = RestoreOptions {
        strict: false,
        load_data: true,
        exclude_tables: vec!["re:(".to_string()],
    };
    assert!(
        restore_descriptions(&mut sessions, &root, &bad)
            .await
            .is_err()
    );
}

/// Two-chunk snapshot of `dbo.users`: chunk files of 1500 and 1000 rows are
/// streamed as one 2500-row table, so INSERT chunks span the file boundary.
#[tokio::test]
async fn restore_loads_a_table_stored_as_several_chunk_files() {
    use sha2::{Digest, Sha256};
    use tsql_util_tool_v2::data::manifest::combined_digest;
    use tsql_util_tool_v2::data::{
        DataFile, SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot,
    };

    let root = temp_root("dataload_chunked");
    write_description(&root, &identity_users_set()).expect("write description tree");
    std::fs::create_dir_all(root.join("data")).unwrap();
    let mut files = Vec::new();
    for (i, rows) in [1500i64, 1000].into_iter().enumerate() {
        let rel = format!("data/dbo.users.part{:05}.parquet", i + 1);
        let sha = write_snapshot_parquet(&root.join(&rel), rows);
        files.push(DataFile {
            path: rel,
            row_count: rows as u64,
            sha256: sha,
        });
    }
    let entry = TableSnapshot {
        table: "dbo.users".into(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: files[0].path.clone(),
        row_count: 2500,
        sha256: combined_digest(&files),
        provenance: None,
        files: files.clone(),
    };
    let manifest = SnapshotManifest {
        snapshot_format_version: 1,
        engine: "sqlserver".into(),
        dialect: "tsql".into(),
        tables: vec![entry],
    };
    std::fs::write(
        root.join("manifest.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let _ = Sha256::new();

    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("restore of a chunked snapshot");
    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.loaded, vec![("dbo.users".to_string(), 2500)]);
    assert_eq!(data.failed, Vec::new());

    // One transaction per chunk: statements stay inside their chunk, so
    // chunk 1 (1500 rows) splits 1000 + 500 and chunk 2 (1000 rows) is one
    // statement. Each chunk is committed on its own.
    let rows_per_stmt: Vec<usize> = sessions[0]
        .calls
        .iter()
        .filter(|(q, _)| q.contains("INSERT INTO [dbo].[users]"))
        .map(|(_, p)| p.len() / 2)
        .collect();
    assert_eq!(rows_per_stmt, vec![1000, 500, 1000]);
    let begins = sessions[0]
        .calls
        .iter()
        .filter(|(q, _)| q == "BEGIN TRANSACTION")
        .count();
    let commits = sessions[0]
        .calls
        .iter()
        .filter(|(q, _)| q == "COMMIT TRANSACTION")
        .count();
    assert_eq!((begins, commits), (2, 2), "one transaction per chunk file");

    // A tampered chunk is refused before the table's transaction starts.
    let victim = root.join(&files[1].path);
    let mut bytes = std::fs::read(&victim).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&victim, bytes).unwrap();
    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("non-strict restore reports the failure");
    let data = report.data.as_ref().unwrap();
    assert_eq!(data.failed.len(), 1, "{data:?}");
    assert!(data.failed[0].1.contains("SHA-256"));
    assert!(
        !sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q == "BEGIN TRANSACTION"),
        "no transaction for a corrupt snapshot"
    );
}

/// A chunk that fails mid-load commits the EARLIER chunks and rolls only
/// its own transaction back: the failure names the committed prefix, the
/// identity bracket still closes, and no half chunk is left in the table.
#[tokio::test]
async fn restore_chunked_failure_commits_prefix_and_reports_it() {
    use sha2::{Digest, Sha256};
    use tsql_util_tool_v2::data::manifest::combined_digest;
    use tsql_util_tool_v2::data::{
        DataFile, SnapshotFormat, SnapshotManifest, SnapshotMode, TableSnapshot,
    };

    let root = temp_root("dataload_chunked_fail");
    write_description(&root, &identity_users_set()).expect("write description tree");
    std::fs::create_dir_all(root.join("data")).unwrap();
    let mut files = Vec::new();
    for (i, rows) in [1500i64, 1000].into_iter().enumerate() {
        let rel = format!("data/dbo.users.part{:05}.parquet", i + 1);
        let sha = write_snapshot_parquet(&root.join(&rel), rows);
        files.push(DataFile {
            path: rel,
            row_count: rows as u64,
            sha256: sha,
        });
    }
    let entry = TableSnapshot {
        table: "dbo.users".into(),
        mode: SnapshotMode::Complete,
        format: SnapshotFormat::Parquet,
        path: files[0].path.clone(),
        row_count: 2500,
        sha256: combined_digest(&files),
        provenance: None,
        files: files.clone(),
    };
    let manifest = SnapshotManifest {
        snapshot_format_version: 1,
        engine: "sqlserver".into(),
        dialect: "tsql".into(),
        tables: vec![entry],
    };
    std::fs::write(
        root.join("manifest.toml"),
        toml::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let _ = Sha256::new();

    // First run without failure: learn where chunk 2's first INSERT sits.
    let mut probe = [FakeSession::new()];
    restore_descriptions(&mut probe, &root, &opts(false))
        .await
        .expect("probe run succeeds");
    let probe = &probe[0];
    let nth_insert = |n: usize| {
        probe
            .calls
            .iter()
            .filter(|(q, _)| q.contains("INSERT INTO [dbo].[users]"))
            .nth(n)
            .expect("enough inserts")
    };
    // Chunk 1 splits 1000 + 500 rows (2000 then 1000 bound params); chunk
    // 2's single statement is the 3rd INSERT (index 2, 1000 rows).
    assert_eq!(
        nth_insert(1).1.len(),
        1000,
        "probe layout: 1000/500 then 1000"
    );
    assert_eq!(nth_insert(2).1.len(), 2000);
    // The 1000-row statements share identical SQL text, so locate the 3rd
    // INSERT by enumeration, not by text match.
    let fail_at = probe
        .calls
        .iter()
        .enumerate()
        .filter(|(_, (q, _))| q.contains("INSERT INTO [dbo].[users]"))
        .nth(2)
        .map(|(i, _)| i)
        .expect("call index of chunk 2's only insert");

    let mut sessions = [FakeSession::new()];
    sessions[0].fail_at = Some(fail_at);
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("non-strict restore reports the failure");
    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.failed.len(), 1, "{data:?}");
    let message = &data.failed[0].1;
    assert!(message.contains("partially loaded"), "{message}");
    assert!(message.contains("1500 row(s)"), "{message}");
    assert!(message.contains("chunk 2/2"), "{message}");

    // Chunk 1's two INSERT statements committed; the failing chunk's
    // transaction was rolled back (its insert never became pending).
    // Exactly one COMMIT (chunk 1) and one ROLLBACK (the failed chunk 2).
    let commits = sessions[0]
        .calls
        .iter()
        .filter(|(q, _)| q == "COMMIT TRANSACTION")
        .count();
    let rollbacks = sessions[0]
        .calls
        .iter()
        .filter(|(q, _)| q == "ROLLBACK TRANSACTION")
        .count();
    assert_eq!((commits, rollbacks), (1, 1));
    let calls: Vec<&String> = sessions[0].calls.iter().map(|(q, _)| q).collect();
    let last_insert = calls
        .iter()
        .rposition(|q| q.contains("INSERT INTO [dbo].[users]"))
        .expect("the failing insert was attempted");
    assert!(calls[last_insert..].iter().any(|q| q.contains("ROLLBACK")));
    // The identity bracket still closes after the failure.
    assert!(
        calls[last_insert..]
            .iter()
            .any(|q| q.contains("IDENTITY_INSERT") && q.contains("OFF"))
    );
    // The partially loaded table HAD its constraints switched off, so it
    // is re-verified with WITH CHECK after the failure: the committed
    // rows are re-scanned, and a violation would be reported for this
    // table, never hidden.
    assert!(
        calls
            .iter()
            .any(|q| q.contains("WITH CHECK CHECK CONSTRAINT ALL")),
        "a table whose load failed must not keep its constraints switched off"
    );
}

/// A rowversion (`timestamp`) column is never inserted: the server
/// generates it, and an explicit insert is rejected with error 273.
#[tokio::test]
async fn rowversion_column_is_not_inserted() {
    let root = temp_root("rowversion");
    write_description(&root, &rowversion_users_set()).expect("write description tree");
    // The snapshot carries the generated rowversion values, as a real
    // backup does; the load must simply never expect them.
    let entry = snapshot_entry_with_ver(&root, "dbo.users", 5);
    write_manifest(&root, &[entry]);

    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("restore of a table with a rowversion column must succeed");

    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.failed, Vec::new(), "{data:?}");
    assert_eq!(data.loaded, vec![("dbo.users".to_string(), 5)]);

    let inserts: Vec<&String> = sessions[0]
        .calls
        .iter()
        .map(|(q, _)| q)
        .filter(|q| q.contains("INSERT INTO [dbo].[users]"))
        .collect();
    assert!(!inserts.is_empty(), "the table must still be loaded");
    for q in &inserts {
        assert!(
            !q.contains("[ver]"),
            "rowversion column must not be inserted: {q}"
        );
        assert!(
            q.contains("([id], [name])"),
            "identity stays insertable: {q}"
        );
    }
    // Identity columns stay insertable, so the bracket is still needed.
    assert!(
        sessions[0]
            .calls
            .iter()
            .any(|(q, _)| q.contains("SET IDENTITY_INSERT") && q.contains("ON"))
    );
}

/// A table whose load fails still gets its constraints re-validated:
/// `NOCHECK` was applied, so leaving them switched off would be a hidden
/// hazard; `WITH CHECK` re-scans whatever rows are present.
#[tokio::test]
async fn failed_table_constraints_are_revalidated() {
    let root = temp_root("fail_recheck");
    write_description(&root, &identity_users_set()).expect("write description tree");
    let entry = snapshot_entry(&root, "dbo.users", 5);
    write_manifest(&root, &[entry]);

    // Locate the table's first INSERT with a probe run, then fail it.
    let mut probe = [FakeSession::new()];
    restore_descriptions(&mut probe, &root, &opts(false))
        .await
        .expect("probe run succeeds");
    let fail_at = probe[0]
        .calls
        .iter()
        .position(|(q, _)| q.contains("INSERT INTO [dbo].[users]"))
        .expect("an insert to fail");

    let mut sessions = [FakeSession::new()];
    sessions[0].fail_at = Some(fail_at);
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("non-strict restore reports the failure");
    let data = report.data.as_ref().expect("data phase must run");
    assert_eq!(data.failed.len(), 1, "{data:?}");
    assert_eq!(data.failed[0].0, "dbo.users");

    let calls: Vec<&String> = sessions[0].calls.iter().map(|(q, _)| q).collect();
    let insert_at = calls
        .iter()
        .position(|q| q.contains("INSERT INTO [dbo].[users]"))
        .expect("the failing insert was attempted");
    let recheck_at = calls
        .iter()
        .position(|q| q.contains("WITH CHECK CHECK CONSTRAINT ALL"))
        .expect("the failed table's constraints are re-validated");
    assert!(recheck_at > insert_at, "re-validation follows the failure");
    // The failed table rolled back to empty; it is not reported as loaded.
    assert_eq!(data.loaded, Vec::new());
}

/// Types and synonyms have no `CREATE OR ALTER` form in T-SQL: the DDL is
/// guarded by `IF TYPE_ID(...) IS NULL` / `IF OBJECT_ID(..., 'SN') IS NULL`
/// around a plain `CREATE`, so a restore run issues valid, idempotent DDL.
#[tokio::test]
async fn type_and_synonym_ddl_is_valid_tsql() {
    let root = temp_root("guarded_ddl");
    let set = DescriptionSet {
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
        types: vec![
            TypeDescription::Alias(AliasTypeDescription {
                schema: "dbo".into(),
                name: "code".into(),
                base_type: "nvarchar(10)".into(),
                nullable: true,
            }),
            TypeDescription::Table(TableTypeDescription {
                schema: "dbo".into(),
                name: "code_pair".into(),
                columns: vec![
                    Column {
                        name: "k".into(),
                        data_type: "int".into(),
                        nullable: false,
                        ..Column::default()
                    },
                    Column {
                        name: "v".into(),
                        data_type: "nvarchar(50)".into(),
                        ..Column::default()
                    },
                ],
                ..TableTypeDescription::default()
            }),
        ],
        synonyms: vec![SynonymDescription {
            schema: "dbo".into(),
            name: "u".into(),
            target_schema: "dbo".into(),
            target_name: "users".into(),
            ..SynonymDescription::default()
        }],
        ..DescriptionSet::default()
    };
    write_description(&root, &set).expect("write description tree");

    let mut sessions = [FakeSession::new()];
    let report = restore_descriptions(&mut sessions, &root, &opts(false))
        .await
        .expect("restore of types and a synonym must succeed");
    assert_eq!(report.failed, Vec::new());

    let sqls: Vec<&str> = sessions[0].calls.iter().map(|(q, _)| q.as_str()).collect();
    for q in &sqls {
        assert!(!q.contains("CREATE OR ALTER TYPE"), "invalid type DDL: {q}");
        assert!(
            !q.contains("CREATE OR ALTER SYNONYM"),
            "invalid synonym DDL: {q}"
        );
    }
    // Alias type: guarded by TYPE_ID, plain CREATE TYPE ... FROM.
    assert!(sqls.iter().any(|q| {
        q.contains("IF TYPE_ID(N'[dbo].[code]') IS NULL")
            && q.contains("CREATE TYPE [dbo].[code] FROM nvarchar(10) NULL")
    }));
    // Table type: same guard, CREATE TYPE ... AS TABLE.
    assert!(sqls.iter().any(|q| {
        q.contains("IF TYPE_ID(N'[dbo].[code_pair]') IS NULL")
            && q.contains("CREATE TYPE [dbo].[code_pair] AS TABLE")
    }));
    // Synonym: guarded by OBJECT_ID(..., 'SN'), plain CREATE SYNONYM.
    assert!(sqls.iter().any(|q| {
        q.contains("IF OBJECT_ID(N'[dbo].[u]', 'SN') IS NULL")
            && q.contains("CREATE SYNONYM [dbo].[u] FOR [dbo].[users]")
    }));
}

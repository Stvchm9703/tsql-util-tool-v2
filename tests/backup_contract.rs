//! Offline contract tests for `backup_database` against a fake [`DbSession`].
//! Live paths are opt-in (`--features live-tests` plus `TSQL_TEST_DATABASE_URL`
//! pointing at a DISPOSABLE SQL Server 2017 database); without a database the
//! live gate is reported blocked rather than passed.

use std::pin::Pin;

use futures::{Stream, StreamExt, stream};
use tsql_util_tool_v2::backup::{BackupOptions, backup_database};
use tsql_util_tool_v2::db::{DbRow, DbSession, DbValue};
use tsql_util_tool_v2::error::ToolError;
use tsql_util_tool_v2::object_selector::ObjectSelector;
use tsql_util_tool_v2::usecases::live::{BackupArgs, backup_selector};

/// Fake session: `query` answers catalog queries by SQL substring marker
/// (most-specific first); `stream_rows` answers data queries the same way,
/// yielding the canned results in order — including deliberate mid-stream
/// errors.
/// One canned stream item: a row or a mid-stream failure.
#[derive(Clone)]
enum FakeItem {
    Row(DbRow),
    Fail(&'static str),
}

#[derive(Clone)]
struct BackupFake {
    responses: Vec<(&'static str, Vec<DbRow>)>,
    streams: Vec<(&'static str, Vec<FakeItem>)>,
    /// Suspend once per row, so concurrent workers actually interleave
    /// like they would over real network-backed streams.
    slow: bool,
    /// Number of `query` calls seen; lets tests assert that the catalog
    /// was never read.
    queries: usize,
    /// OS thread ids `stream_rows` was called on; lets tests assert that
    /// sessions work on separate threads.
    thread_ids: Vec<std::thread::ThreadId>,
    /// `std::thread::sleep` before answering a data query: a plain OS
    /// pause (tokio has no "time" feature) that makes parallel workers
    /// overlap in real time.
    pause_ms: u64,
    /// Every SQL statement `stream_rows` was called with; lets tests
    /// assert on the shape of the streamed query (no WHERE without the
    /// split flag, range predicates with it).
    streamed_sql: Vec<String>,
}

impl BackupFake {
    fn new(
        responses: Vec<(&'static str, Vec<DbRow>)>,
        streams: Vec<(&'static str, Vec<FakeItem>)>,
    ) -> Self {
        Self {
            responses,
            streams,
            slow: false,
            queries: 0,
            thread_ids: Vec::new(),
            pause_ms: 0,
            streamed_sql: Vec::new(),
        }
    }
}

impl DbSession for BackupFake {
    async fn begin(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn execute(&mut self, _sql: &str, _params: &[DbValue]) -> Result<u64, ToolError> {
        Ok(0)
    }
    async fn query(&mut self, sql: &str, _params: &[DbValue]) -> Result<Vec<DbRow>, ToolError> {
        self.queries += 1;
        for (marker, rows) in &self.responses {
            if sql.contains(marker) {
                return Ok(rows.clone());
            }
        }
        Ok(Vec::new())
    }
    async fn commit(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    async fn rollback(&mut self) -> Result<(), ToolError> {
        Ok(())
    }
    fn stream_rows<'a>(
        &'a mut self,
        sql: &'a str,
    ) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>> {
        self.thread_ids.push(std::thread::current().id());
        self.streamed_sql.push(sql.to_string());
        if self.pause_ms > 0 {
            // A blocking pause on the calling thread: on the threaded
            // worker path each session pauses on its own OS thread, so
            // two workers overlap in real time.
            std::thread::sleep(std::time::Duration::from_millis(self.pause_ms));
        }
        for (marker, rows) in &self.streams {
            if sql.contains(marker) {
                let items: Vec<Result<DbRow, ToolError>> = rows
                    .iter()
                    .map(|item| match item {
                        FakeItem::Row(r) => Ok(r.clone()),
                        FakeItem::Fail(msg) => Err(ToolError::Db(msg.to_string())),
                    })
                    .collect();
                if self.slow {
                    return Box::pin(stream::iter(items).then(|item| async move {
                        tokio::task::yield_now().await;
                        item
                    }));
                }
                return Box::pin(stream::iter(items));
            }
        }
        Box::pin(stream::empty())
    }
}

fn row(pairs: &[(&str, DbValue)]) -> DbRow {
    DbRow {
        columns: pairs.iter().map(|(c, _)| c.to_string()).collect(),
        values: pairs.iter().map(|(_, v)| v.clone()).collect(),
    }
}

fn text(s: &str) -> DbValue {
    DbValue::Text(s.to_string())
}
fn int(n: i64) -> DbValue {
    DbValue::I64(n)
}
fn bit(b: bool) -> DbValue {
    DbValue::Bool(b)
}
fn null() -> DbValue {
    DbValue::Null
}

/// Catalog rows for the small table `dbo.items` (int id, nvarchar name).
fn items_column_rows() -> Vec<DbRow> {
    vec![
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("items")),
            ("column_name", text("id")),
            ("type_name", text("int")),
            ("max_length", int(4)),
            ("precision", int(10)),
            ("scale", int(0)),
            ("is_nullable", bit(false)),
            ("identity_seed", int(1)),
            ("identity_increment", int(1)),
            ("default_definition", null()),
            ("computed_definition", null()),
        ]),
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("items")),
            ("column_name", text("name")),
            ("type_name", text("nvarchar")),
            ("max_length", int(100)),
            ("precision", int(0)),
            ("scale", int(0)),
            ("is_nullable", bit(true)),
            ("identity_seed", null()),
            ("identity_increment", null()),
            ("default_definition", text("('n')")),
            ("computed_definition", null()),
        ]),
    ]
}

fn opts() -> BackupOptions {
    BackupOptions {
        skip_data: false,
        selector: ObjectSelector::all(),
        explicit_selection: false,
        exclude_tables: Vec::new(),
        emit_sql: false,
        db_name: "contract".to_string(),
        jobs: 1,
        chunk_rows: 0,
        split_tables: false,
        from_db_snapshot: false,
    }
}

/// Fresh scratch directory per test.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tsql_backup_contract_{}/{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn interrupted_backup_has_no_complete_manifest() {
    let dest = scratch("interrupted");
    let fake = BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![(
            "[dbo].[items]",
            vec![
                FakeItem::Row(row(&[("id", int(1)), ("name", text("a"))])),
                FakeItem::Row(row(&[("id", int(2)), ("name", text("b"))])),
                // The connection dies mid-stream, after rows were written.
                FakeItem::Fail("connection lost mid-stream"),
            ],
        )],
    );
    let result = backup_database(&mut [fake], &dest, &opts()).await;
    assert!(result.is_err());
    // No manifest may exist: the backup never became complete.
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn unsupported_or_lossy_value_fails() {
    let dest = scratch("lossy");
    let fake = BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![(
            "[dbo].[items]",
            // A malformed decimal cannot be stored losslessly; it must
            // error rather than be silently rounded or coerced.
            vec![FakeItem::Row(row(&[
                ("id", int(1)),
                ("name", DbValue::Decimal("1.2.3.4".to_string())),
            ]))],
        )],
    );
    let result = backup_database(&mut [fake], &dest, &opts()).await;
    assert!(result.is_err());
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn format_failed_backup_sql_is_raw() {
    let dest = scratch("format_failed");
    // Unterminated string literal: the formatter cannot parse this, so the
    // fallback must keep the entire raw definition.
    let raw = "CREATE PROCEDURE bad\nAS\nSELECT 'unterminated\n";
    let fake = BackupFake::new(
        vec![(
            "object_kind",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("bad")),
                ("object_kind", text("P")),
                ("body", text(raw)),
            ])],
        )],
        vec![],
    );
    let mut options = opts();
    options.emit_sql = true;
    options.skip_data = true;
    backup_database(&mut [fake], &dest, &options).await.unwrap();
    let sidecar = dest.join("sql/dbo.bad.sql");
    assert!(sidecar.exists(), "sql sidecar must exist");
    let content = std::fs::read_to_string(&sidecar).unwrap();
    assert_eq!(content, raw);
    // skip_data: descriptions only, no complete manifest.
    assert!(!dest.join("manifest.toml").exists());
}

#[tokio::test]
async fn empty_table_complete_has_valid_manifest() {
    let dest = scratch("empty_table");
    let fake = BackupFake::new(vec![("computed_definition", items_column_rows())], vec![]);
    let manifest = backup_database(&mut [fake], &dest, &opts()).await.unwrap();
    assert_eq!(manifest.tables.len(), 1);
    let entry = &manifest.tables[0];
    assert_eq!(entry.table, "dbo.items");
    assert_eq!(entry.row_count, 0);
    assert_eq!(entry.mode, tsql_util_tool_v2::data::SnapshotMode::Complete);

    let data_file = dest.join("data/dbo.items.parquet");
    assert!(data_file.exists(), "empty table still has a data file");

    // The recorded digest must match the published file bytes.
    let bytes = std::fs::read(&data_file).unwrap();
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(entry.sha256, digest);
    assert_eq!(digest.len(), 64);

    // The on-disk manifest is valid TOML with the documented shape.
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&raw).unwrap();
    assert_eq!(
        parsed["snapshot_format_version"].as_integer(),
        Some(1),
        "{raw}"
    );
    let tables = parsed["tables"].as_array().unwrap();
    assert_eq!(tables.len(), 1);
    assert_eq!(tables[0]["name"].as_str(), Some("dbo.items"));
    assert_eq!(tables[0]["mode"].as_str(), Some("complete"));
    assert_eq!(tables[0]["format"].as_str(), Some("parquet"));
    assert_eq!(tables[0]["path"].as_str(), Some("data/dbo.items.parquet"));
    assert_eq!(tables[0]["row_count"].as_integer(), Some(0));
    assert_eq!(tables[0]["sha256"].as_str(), Some(digest.as_str()));
    assert_eq!(parsed["consistency"].as_str(), Some("per-table"));
}

// ---------------------------------------------------------------------------
// Backup output safety (existing backups are never damaged).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn existing_backup_folder_is_refused() {
    // A complete manifest in the destination: the backup must refuse
    // before anything is created or the catalog is read, and the old
    // files must stay byte-identical.
    let dest = scratch("refuse_manifest");
    let old: &[u8] = b"old manifest bytes\n";
    std::fs::write(dest.join("manifest.toml"), old).unwrap();
    let mut sessions = [BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![],
    )];
    let err = backup_database(&mut sessions, &dest, &opts())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already holds a backup"), "{err}");
    assert_eq!(sessions[0].queries, 0, "the catalog was never read");
    assert_eq!(std::fs::read(dest.join("manifest.toml")).unwrap(), old);

    // Data files in `dest/data/`: refused the same way.
    let dest = scratch("refuse_data");
    std::fs::create_dir_all(dest.join("data")).unwrap();
    let old: &[u8] = b"old parquet bytes";
    std::fs::write(dest.join("data/dbo.items.parquet"), old).unwrap();
    let mut sessions = [BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![],
    )];
    let err = backup_database(&mut sessions, &dest, &opts())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already holds a backup"), "{err}");
    assert_eq!(sessions[0].queries, 0, "the catalog was never read");
    assert_eq!(
        std::fs::read(dest.join("data/dbo.items.parquet")).unwrap(),
        old
    );
    assert!(!dest.join("manifest.toml").exists());

    // `skip_data` runs are subject to the same guard.
    let dest = scratch("refuse_skip_data");
    let old: &[u8] = b"old manifest bytes\n";
    std::fs::write(dest.join("manifest.toml"), old).unwrap();
    let mut options = opts();
    options.skip_data = true;
    let mut sessions = [BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![],
    )];
    let err = backup_database(&mut sessions, &dest, &options)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already holds a backup"), "{err}");
    assert_eq!(sessions[0].queries, 0, "the catalog was never read");
    assert_eq!(std::fs::read(dest.join("manifest.toml")).unwrap(), old);

    // An existing but empty destination — even with an empty `data/` —
    // proceeds as before.
    let dest = scratch("proceeds_on_empty_data");
    std::fs::create_dir_all(dest.join("data")).unwrap();
    let manifest = backup_database(&mut [items_fake(2)], &dest, &opts())
        .await
        .unwrap();
    assert_eq!(manifest.tables[0].table, "dbo.items");
    assert_eq!(manifest.tables[0].row_count, 2);
    assert!(dest.join("manifest.toml").exists());
}

// ---------------------------------------------------------------------------
// Parallel table pull (work queue over several sessions).
// ---------------------------------------------------------------------------

/// One 12-field catalog column row, mirroring the extractor's shape.
#[allow(clippy::too_many_arguments)]
fn col_row(
    schema: &str,
    table: &str,
    column: &str,
    type_name: &str,
    max_length: i64,
    precision: i64,
    scale: i64,
    is_nullable: bool,
    identity: bool,
    default: Option<&str>,
) -> DbRow {
    row(&[
        ("schema_name", text(schema)),
        ("object_name", text(table)),
        ("column_name", text(column)),
        ("type_name", text(type_name)),
        ("max_length", int(max_length)),
        ("precision", int(precision)),
        ("scale", int(scale)),
        ("is_nullable", bit(is_nullable)),
        ("identity_seed", if identity { int(1) } else { null() }),
        ("identity_increment", if identity { int(1) } else { null() }),
        (
            "default_definition",
            match default {
                Some(d) => text(d),
                None => null(),
            },
        ),
        ("computed_definition", null()),
    ])
}

/// Catalog rows for `dbo.orders` (identity id, int amount, nullable note).
fn orders_column_rows() -> Vec<DbRow> {
    vec![
        col_row("dbo", "orders", "id", "int", 4, 10, 0, false, true, None),
        col_row(
            "dbo", "orders", "amount", "int", 4, 10, 0, false, false, None,
        ),
        col_row(
            "dbo", "orders", "note", "nvarchar", 100, 0, 0, true, false, None,
        ),
    ]
}

/// Catalog columns of the two-table fixture, in description order
/// (`dbo.items` first, `dbo.orders` second).
fn two_table_columns() -> Vec<DbRow> {
    let mut columns = items_column_rows();
    columns.extend(orders_column_rows());
    columns
}

fn items_stream_items() -> Vec<FakeItem> {
    vec![
        FakeItem::Row(row(&[("id", int(1)), ("name", text("a"))])),
        FakeItem::Row(row(&[("id", int(2)), ("name", text("b"))])),
    ]
}

fn orders_stream_items() -> Vec<FakeItem> {
    vec![
        FakeItem::Row(row(&[
            ("id", int(7)),
            ("amount", int(5)),
            ("note", text("x")),
        ])),
        FakeItem::Row(row(&[("id", int(8)), ("amount", int(6)), ("note", null())])),
    ]
}

/// Fully working session: catalog plus both data streams. `slow` suspends
/// between rows so parallel workers interleave.
fn working_fake(slow: bool) -> BackupFake {
    let fake = BackupFake::new(
        vec![("computed_definition", two_table_columns())],
        vec![
            ("[dbo].[items]", items_stream_items()),
            ("[dbo].[orders]", orders_stream_items()),
        ],
    );
    let mut fake = fake;
    fake.slow = slow;
    fake
}

/// Worker session whose every data stream dies mid-stream: whichever
/// table this session pulls is guaranteed to fail the run.
fn broken_worker_fake() -> BackupFake {
    BackupFake::new(
        vec![("computed_definition", two_table_columns())],
        vec![(
            "[dbo].",
            vec![FakeItem::Fail("worker connection lost mid-stream")],
        )],
    )
}

#[tokio::test]
async fn parallel_backup_matches_sequential() {
    // The same fixture dumped with one session (sequential) and with three
    // sessions (concurrent work queue) must yield identical manifests.
    let dest_seq = scratch("parallel_seq");
    let mut one = [working_fake(false)];
    let mut options = opts();
    options.jobs = 1;
    let seq = backup_database(&mut one, &dest_seq, &options)
        .await
        .unwrap();

    let dest_par = scratch("parallel_run");
    // Slow streams force the three workers to actually interleave tables.
    let mut three = [working_fake(true), working_fake(true), working_fake(true)];
    let mut options = opts();
    options.jobs = 3;
    let par = backup_database(&mut three, &dest_par, &options)
        .await
        .unwrap();

    assert_eq!(seq.tables.len(), 2);
    assert_eq!(par.tables.len(), seq.tables.len());
    for (s, p) in seq.tables.iter().zip(par.tables.iter()) {
        assert_eq!(s.table, p.table);
        assert_eq!(s.path, p.path);
        assert_eq!(s.row_count, p.row_count);
        assert_eq!(s.sha256, p.sha256);
        assert_eq!(s.mode, p.mode);
        assert_eq!(s.format, p.format);
    }
    // Manifest order is description order regardless of completion order.
    assert_eq!(par.tables[0].table, "dbo.items");
    assert_eq!(par.tables[1].table, "dbo.orders");
    // Both runs published every data file.
    for rel in ["data/dbo.items.parquet", "data/dbo.orders.parquet"] {
        assert!(dest_seq.join(rel).exists(), "{rel} missing (sequential)");
        assert!(dest_par.join(rel).exists(), "{rel} missing (parallel)");
    }
}

#[tokio::test]
async fn parallel_backup_failure_leaves_no_manifest_or_tmp() {
    // Three sessions; the worker connections die mid-stream, so the first
    // table pulled through a worker session fails the whole run.
    let dest = scratch("parallel_fail");
    let mut sessions = [
        working_fake(true),
        broken_worker_fake(),
        broken_worker_fake(),
    ];
    let mut options = opts();
    options.jobs = 3;
    let result = backup_database(&mut sessions, &dest, &options).await;
    assert!(result.is_err());
    // No manifest may exist: the backup never became complete.
    assert!(!dest.join("manifest.toml").exists());
    // No temp file of this run survives the failure.
    let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(dest.join("data"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "tmp"))
        .collect();
    assert!(leftovers.is_empty(), "tmp files left behind: {leftovers:?}");
}

// ---------------------------------------------------------------------------
// Plan-and-queue dispatch (largest job first, one thread per session).
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workers_run_on_separate_threads() {
    // On a multi-thread runtime with more than one session each session
    // works on its own OS thread. Each fake records the thread its data
    // stream was opened on and pauses there for 50 ms (a plain
    // `std::thread::sleep`: tokio has no "time" feature), so the two
    // streams must overlap on two different thread ids.
    let dest = scratch("separate_threads");
    let mut first = working_fake(false);
    first.pause_ms = 50;
    let mut second = working_fake(false);
    second.pause_ms = 50;
    let mut sessions = [first, second];
    let mut options = opts();
    options.jobs = 2;
    let manifest = backup_database(&mut sessions, &dest, &options)
        .await
        .unwrap();
    assert_eq!(manifest.tables.len(), 2);
    assert_eq!(
        sessions[0].thread_ids.len(),
        1,
        "one data stream per session"
    );
    assert_eq!(
        sessions[1].thread_ids.len(),
        1,
        "one data stream per session"
    );
    assert_ne!(
        sessions[0].thread_ids[0], sessions[1].thread_ids[0],
        "each session streamed on its own OS thread"
    );
}

#[tokio::test]
async fn manifest_order_is_description_order() {
    // The second table has the far larger estimate, so the queue is
    // drained orders-first and it completes first; its result still
    // lands in its own slot, so the manifest lists tables in
    // description order.
    let dest = scratch("manifest_order");
    let estimates = vec![
        row(&[
            ("schema_name", text("dbo")),
            ("table_name", text("items")),
            ("est_rows", int(1)),
        ]),
        row(&[
            ("schema_name", text("dbo")),
            ("table_name", text("orders")),
            ("est_rows", int(500)),
        ]),
    ];
    let fake = BackupFake::new(
        vec![
            ("dm_db_partition_stats", estimates),
            ("computed_definition", two_table_columns()),
        ],
        vec![
            ("[dbo].[items]", items_stream_items()),
            ("[dbo].[orders]", orders_stream_items()),
        ],
    );
    // Slow streams force the two workers to actually interleave tables.
    let mut first = fake.clone();
    first.slow = true;
    let mut second = fake;
    second.slow = true;
    let mut sessions = [first, second];
    let mut options = opts();
    options.jobs = 2;
    let manifest = backup_database(&mut sessions, &dest, &options)
        .await
        .unwrap();
    assert_eq!(
        manifest
            .tables
            .iter()
            .map(|t| t.table.as_str())
            .collect::<Vec<_>>(),
        ["dbo.items", "dbo.orders"]
    );
}

// ---------------------------------------------------------------------------
// Chunked table data (several files per table).
// ---------------------------------------------------------------------------

fn item_rows(n: i64) -> Vec<FakeItem> {
    (1..=n)
        .map(|i| FakeItem::Row(row(&[("id", int(i)), ("name", text(&format!("n{i}")))])))
        .collect()
}

fn items_fake(n: i64) -> BackupFake {
    BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![("[dbo].[items]", item_rows(n))],
    )
}

/// Read every `(id, name)` pair of a published table snapshot in order.
fn read_items(root: &std::path::Path, entry: &tsql_util_tool_v2::data::TableSnapshot) -> Vec<i64> {
    use tsql_util_tool_v2::data::{TypedValue, open_table_rows};
    open_table_rows(root, entry)
        .unwrap()
        .map(|r| match r.unwrap().get("id") {
            Some(TypedValue::Int(n)) => *n,
            other => panic!("unexpected id cell {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn large_table_is_split_into_validated_chunk_files() {
    let dest = scratch("chunked");
    let mut options = opts();
    options.chunk_rows = 2;
    let manifest = backup_database(&mut [items_fake(5)], &dest, &options)
        .await
        .unwrap();

    let entry = &manifest.tables[0];
    assert!(entry.is_chunked());
    assert_eq!(entry.row_count, 5);
    let files = entry.data_files();
    assert_eq!(
        files.iter().map(|f| f.row_count).collect::<Vec<_>>(),
        vec![2, 2, 1]
    );
    assert_eq!(files[0].path, "data/dbo.items.part00001.parquet");
    assert_eq!(files[2].path, "data/dbo.items.part00003.parquet");
    assert_eq!(entry.path, files[0].path);
    for f in &files {
        assert!(dest.join(&f.path).is_file(), "{} must exist", f.path);
    }
    assert!(
        !dest.join("data/dbo.items.parquet").exists(),
        "no single-file copy next to the chunks"
    );
    assert_eq!(
        entry.sha256,
        tsql_util_tool_v2::data::combined_digest(&files)
    );

    // `validate_snapshot` (datasync input) reads a bare table description;
    // give the snapshot one, then the published manifest round-trips and
    // every chunk validates.
    let set = tsql_util_tool_v2::description::read_description(&dest).unwrap();
    std::fs::write(
        dest.join("tables/dbo.items.toml"),
        toml::to_string(&set.tables[0]).unwrap(),
    )
    .unwrap();
    let validated = tsql_util_tool_v2::data::validate_snapshot(&dest).unwrap();
    assert_eq!(validated.tables[0], *entry);
    // Reading streams straight across the chunk boundaries, in order.
    assert_eq!(read_items(&dest, entry), vec![1, 2, 3, 4, 5]);
    // No temp file survives.
    assert!(
        std::fs::read_dir(dest.join("data")).unwrap().all(|e| e
            .unwrap()
            .path()
            .extension()
            .is_none_or(|x| x != "tmp"))
    );
}

#[tokio::test]
async fn exact_multiple_of_chunk_size_has_no_empty_trailing_chunk() {
    let dest = scratch("chunked_exact");
    let mut options = opts();
    options.chunk_rows = 2;
    let manifest = backup_database(&mut [items_fake(4)], &dest, &options)
        .await
        .unwrap();
    let files = manifest.tables[0].data_files();
    assert_eq!(
        files.iter().map(|f| f.row_count).collect::<Vec<_>>(),
        vec![2, 2]
    );
    assert!(!dest.join("data/dbo.items.part00003.parquet").exists());
}

#[tokio::test]
async fn table_within_chunk_size_keeps_single_file_layout() {
    let dest = scratch("chunked_single");
    let mut options = opts();
    options.chunk_rows = 100;
    let manifest = backup_database(&mut [items_fake(5)], &dest, &options)
        .await
        .unwrap();
    let entry = &manifest.tables[0];
    assert!(!entry.is_chunked());
    assert!(entry.files.is_empty(), "single file: no `files` list");
    assert_eq!(entry.path, "data/dbo.items.parquet");
    assert!(dest.join("data/dbo.items.parquet").is_file());
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    assert!(!raw.contains("files"), "classic manifest shape: {raw}");
    assert_eq!(read_items(&dest, entry), vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn corrupted_chunk_fails_snapshot_validation() {
    let dest = scratch("chunked_corrupt");
    let mut options = opts();
    options.chunk_rows = 2;
    let manifest = backup_database(&mut [items_fake(5)], &dest, &options)
        .await
        .unwrap();
    let victim = dest.join(&manifest.tables[0].data_files()[1].path);
    let mut bytes = std::fs::read(&victim).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&victim, bytes).unwrap();
    let err = tsql_util_tool_v2::data::validate_snapshot(&dest).unwrap_err();
    assert!(err.to_string().contains("SHA-256"), "{err}");
}

#[tokio::test]
async fn chunk_failure_leaves_no_files_and_no_manifest() {
    let dest = scratch("chunked_fail");
    let mut options = opts();
    options.chunk_rows = 2;
    let mut items = item_rows(3);
    items.push(FakeItem::Fail("connection lost in chunk two"));
    let fake = BackupFake::new(
        vec![("computed_definition", items_column_rows())],
        vec![("[dbo].[items]", items)],
    );
    assert!(backup_database(&mut [fake], &dest, &options).await.is_err());
    assert!(!dest.join("manifest.toml").exists());
    let leftovers: Vec<_> = std::fs::read_dir(dest.join("data"))
        .map(|d| d.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "no chunk or temp files: {leftovers:?}"
    );
}

#[tokio::test]
async fn plan_backup_sizes_tables_without_writing() {
    let fake = BackupFake::new(
        vec![
            (
                "dm_db_partition_stats",
                vec![row(&[
                    ("schema_name", text("dbo")),
                    ("table_name", text("items")),
                    ("est_rows", int(25)),
                ])],
            ),
            ("computed_definition", items_column_rows()),
        ],
        vec![],
    );
    let mut options = opts();
    options.chunk_rows = 10;
    let plan = tsql_util_tool_v2::backup::plan_backup(&mut [fake], &options)
        .await
        .unwrap();
    assert_eq!(plan.chunk_rows, 10);
    assert_eq!(plan.tables.len(), 1);
    assert_eq!(plan.tables[0].table, "dbo.items");
    assert_eq!(plan.tables[0].rows, Some(25));
    assert_eq!(plan.tables[0].chunks, Some(3));
    assert_eq!(plan.total_chunks(), 3);
}

#[tokio::test]
async fn plan_backup_without_estimates_is_still_a_plan() {
    let fake = BackupFake::new(vec![("computed_definition", items_column_rows())], vec![]);
    let plan = tsql_util_tool_v2::backup::plan_backup(&mut [fake], &opts())
        .await
        .unwrap();
    assert_eq!(plan.tables[0].rows, None);
    assert!(!plan.fully_estimated());
}

// ---------------------------------------------------------------------------
// Split tables (`--split-tables`: key ranges from index statistics).
// ---------------------------------------------------------------------------

/// The split-table fixture as one fake: the catalog `columns`, an
/// estimate of `est` rows for `table`, its `id` int clustered key
/// (statistics object 2) and the histogram `steps` (`high`, `rows`
/// pairs). The data streams come per test, matched by the range
/// predicate of the streamed SQL.
fn split_fake(
    table: &str,
    est: i64,
    columns: Vec<DbRow>,
    steps: Vec<(&str, i64)>,
    streams: Vec<(&'static str, Vec<FakeItem>)>,
) -> BackupFake {
    let hist: Vec<DbRow> = steps
        .into_iter()
        .map(|(high, rows)| row(&[("high", text(high)), ("rows", int(rows))]))
        .collect();
    BackupFake::new(
        vec![
            (
                "dm_db_partition_stats",
                vec![row(&[
                    ("schema_name", text("dbo")),
                    ("table_name", text(table)),
                    ("est_rows", int(est)),
                ])],
            ),
            (
                "split-key",
                vec![row(&[
                    ("column_name", text("id")),
                    ("type_name", text("int")),
                    ("stats_id", int(2)),
                ])],
            ),
            ("split-hist", hist),
            ("computed_definition", columns),
        ],
        streams,
    )
}

/// Split-on options for the fixtures: two workers, two rows per chunk
/// file, splitting enabled. One fake session still dumps the ranges one
/// after another; only the option count matters for the split decision.
fn split_opts() -> BackupOptions {
    let mut options = opts();
    options.jobs = 2;
    options.chunk_rows = 2;
    options.split_tables = true;
    options
}

/// One `(id, name)` row of a range stream.
fn item_row(id: i64, name: &str) -> FakeItem {
    FakeItem::Row(row(&[("id", int(id)), ("name", text(name))]))
}

/// No `*.tmp` file survives under `data/`.
fn no_tmp_files(dest: &std::path::Path) -> bool {
    std::fs::read_dir(dest.join("data"))
        .unwrap()
        .all(|e| e.unwrap().path().extension().is_none_or(|x| x != "tmp"))
}

#[tokio::test]
async fn split_table_publishes_parts_in_key_order() {
    let dest = scratch("split_key_order");
    // The estimate (3) exceeds the chunk rows (2) and the histogram
    // crosses the target once, so the table is cut into two ranges at
    // key 20: `[id] < 20` (2 rows) and `[id] >= 20` (1 row).
    let fake = split_fake(
        "items",
        3,
        items_column_rows(),
        vec![("10", 1), ("20", 2)],
        vec![
            ("[id] < 20", vec![item_row(1, "a"), item_row(2, "b")]),
            ("[id] >= 20", vec![item_row(3, "c")]),
        ],
    );
    let manifest = backup_database(&mut [fake], &dest, &split_opts())
        .await
        .unwrap();
    let entry = &manifest.tables[0];
    assert_eq!(entry.table, "dbo.items");
    assert_eq!(entry.row_count, 3);
    assert!(entry.is_chunked());
    let files = entry.data_files();
    assert_eq!(
        files.iter().map(|f| f.row_count).collect::<Vec<_>>(),
        vec![2, 1]
    );
    assert_eq!(files[0].path, "data/dbo.items.part00001.parquet");
    assert_eq!(files[1].path, "data/dbo.items.part00002.parquet");
    assert_eq!(entry.path, files[0].path);
    for f in &files {
        assert!(dest.join(&f.path).is_file(), "{} must exist", f.path);
    }
    assert!(!dest.join("data/dbo.items.parquet").exists());
    assert_eq!(
        entry.sha256,
        tsql_util_tool_v2::data::combined_digest(&files)
    );
    // Rows read back in key order, straight across the range parts.
    assert_eq!(read_items(&dest, entry), vec![1, 2, 3]);
    // A run that split a table records per-range consistency.
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&raw).unwrap();
    assert_eq!(parsed["consistency"].as_str(), Some("per-range"));
    assert!(no_tmp_files(&dest), "range temp stems must be gone");
}

#[tokio::test]
async fn db_snapshot_manifest_records_snapshot_consistency() {
    // A run whose sessions read a database snapshot saw one point in
    // time for every table and range: `consistency = "snapshot"` takes
    // precedence over the per-range value, even though a table was
    // split into key ranges.
    let dest = scratch("snapshot_consistency");
    let fake = split_fake(
        "items",
        3,
        items_column_rows(),
        vec![("10", 1), ("20", 2)],
        vec![
            ("[id] < 20", vec![item_row(1, "a"), item_row(2, "b")]),
            ("[id] >= 20", vec![item_row(3, "c")]),
        ],
    );
    let mut options = split_opts();
    options.from_db_snapshot = true;
    let manifest = backup_database(&mut [fake], &dest, &options).await.unwrap();
    assert_eq!(manifest.tables[0].table, "dbo.items");
    assert_eq!(manifest.tables[0].row_count, 3);
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&raw).unwrap();
    assert_eq!(parsed["consistency"].as_str(), Some("snapshot"));
}

#[tokio::test]
async fn empty_range_publishes_no_part() {
    let dest = scratch("split_empty_range");
    // The histogram crosses the target at 10 and 20: three ranges, the
    // middle one coming back empty.
    let fake = split_fake(
        "items",
        3,
        items_column_rows(),
        vec![("10", 2), ("20", 2)],
        vec![
            ("[id] < 10", vec![item_row(1, "a")]),
            ("[id] >= 10 AND [id] < 20", Vec::new()),
            ("[id] >= 20", vec![item_row(20, "c")]),
        ],
    );
    let manifest = backup_database(&mut [fake], &dest, &split_opts())
        .await
        .unwrap();
    let entry = &manifest.tables[0];
    assert_eq!(entry.row_count, 2);
    let files = entry.data_files();
    assert_eq!(
        files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(),
        [
            "data/dbo.items.part00001.parquet",
            "data/dbo.items.part00002.parquet"
        ]
    );
    assert_eq!(
        files.iter().map(|f| f.row_count).collect::<Vec<_>>(),
        vec![1, 1]
    );
    for f in &files {
        assert!(dest.join(&f.path).is_file(), "{} must exist", f.path);
    }
    // The empty range's temp file is gone: no *.tmp survives anywhere.
    assert!(no_tmp_files(&dest));
    assert_eq!(read_items(&dest, entry), vec![1, 20]);
}

#[tokio::test]
async fn all_ranges_empty_publishes_one_empty_file() {
    let dest = scratch("split_all_empty");
    // Three ranges, every one empty: exactly one (empty) data file is
    // published, in the single-file layout.
    let fake = split_fake(
        "items",
        3,
        items_column_rows(),
        vec![("10", 2), ("20", 2)],
        vec![
            ("[id] < 10", Vec::new()),
            ("[id] >= 10 AND [id] < 20", Vec::new()),
            ("[id] >= 20", Vec::new()),
        ],
    );
    let manifest = backup_database(&mut [fake], &dest, &split_opts())
        .await
        .unwrap();
    let entry = &manifest.tables[0];
    assert_eq!(entry.row_count, 0);
    assert!(!entry.is_chunked());
    assert!(entry.files.is_empty());
    assert_eq!(entry.path, "data/dbo.items.parquet");
    assert!(dest.join("data/dbo.items.parquet").is_file());
    assert!(!dest.join("data/dbo.items.part00001.parquet").exists());
    assert!(no_tmp_files(&dest));
}

#[tokio::test]
async fn column_null_in_one_range_restores() {
    let dest = scratch("split_null_column");
    // `dbo.spread` (int id, nullable int val): the first range holds
    // integers, the second only NULLs, so the parts fix different
    // Parquet storage kinds for `val` — the all-NULL part stores it as
    // nullable UTF-8 — and both must read back with their values intact.
    let columns = vec![
        col_row("dbo", "spread", "id", "int", 4, 10, 0, false, true, None),
        col_row("dbo", "spread", "val", "int", 4, 10, 0, true, false, None),
    ];
    let fake = split_fake(
        "spread",
        4,
        columns,
        // The estimate (4) exceeds the chunk rows (2) and the histogram
        // crosses once at key 20: two ranges.
        vec![("10", 1), ("20", 3)],
        vec![
            (
                "[id] < 20",
                vec![
                    FakeItem::Row(row(&[("id", int(1)), ("val", int(10))])),
                    FakeItem::Row(row(&[("id", int(2)), ("val", int(20))])),
                ],
            ),
            (
                "[id] >= 20",
                vec![
                    FakeItem::Row(row(&[("id", int(3)), ("val", null())])),
                    FakeItem::Row(row(&[("id", int(4)), ("val", null())])),
                ],
            ),
        ],
    );
    let manifest = backup_database(&mut [fake], &dest, &split_opts())
        .await
        .unwrap();
    let entry = &manifest.tables[0];
    assert_eq!(entry.table, "dbo.spread");
    assert_eq!(entry.row_count, 4);

    use tsql_util_tool_v2::data::{TypedValue, open_table_rows};
    let rows: Vec<(i64, Option<i64>)> = open_table_rows(&dest, entry)
        .unwrap()
        .map(|r| {
            let r = r.unwrap();
            let id = match r.get("id") {
                Some(TypedValue::Int(n)) => *n,
                other => panic!("unexpected id cell {other:?}"),
            };
            let val = match r.get("val") {
                Some(TypedValue::Int(n)) => Some(*n),
                Some(TypedValue::Null) | None => None,
                other => panic!("unexpected val cell {other:?}"),
            };
            (id, val)
        })
        .collect();
    assert_eq!(
        rows,
        vec![(1, Some(10)), (2, Some(20)), (3, None), (4, None)]
    );
}

#[tokio::test]
async fn no_split_without_the_flag() {
    let dest = scratch("no_split_flag");
    // The same fixture as the split tests, but the flag is off: one
    // whole-table job whose stream carries no WHERE.
    let mut sessions = [split_fake(
        "items",
        3,
        items_column_rows(),
        vec![("10", 1), ("20", 2)],
        vec![("[dbo].[items]", item_rows(3))],
    )];
    let mut options = split_opts();
    options.split_tables = false;
    let manifest = backup_database(&mut sessions, &dest, &options)
        .await
        .unwrap();
    assert_eq!(manifest.tables[0].table, "dbo.items");
    assert_eq!(manifest.tables[0].row_count, 3);
    assert_eq!(sessions[0].streamed_sql.len(), 1, "one whole-table stream");
    assert!(
        sessions[0]
            .streamed_sql
            .iter()
            .all(|sql| !sql.contains("WHERE")),
        "no range predicate without the flag: {:?}",
        sessions[0].streamed_sql
    );
    // Nothing was split, so the manifest keeps per-table consistency.
    let raw = std::fs::read_to_string(dest.join("manifest.toml")).unwrap();
    let parsed: toml::Value = toml::from_str(&raw).unwrap();
    assert_eq!(parsed["consistency"].as_str(), Some("per-table"));
}

// ---------------------------------------------------------------------------
// Scoped backup (T7-P2A): one selection drives every artifact.
// ---------------------------------------------------------------------------

/// Column rows for the second small table `dbo.other` (int id, nvarchar note).
fn other_column_rows() -> Vec<DbRow> {
    vec![
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("other")),
            ("column_name", text("id")),
            ("type_name", text("int")),
            ("max_length", int(4)),
            ("precision", int(10)),
            ("scale", int(0)),
            ("is_nullable", bit(false)),
            ("identity_seed", null()),
            ("identity_increment", null()),
            ("default_definition", null()),
            ("computed_definition", null()),
        ]),
        row(&[
            ("schema_name", text("dbo")),
            ("object_name", text("other")),
            ("column_name", text("note")),
            ("type_name", text("nvarchar")),
            ("max_length", int(80)),
            ("precision", int(0)),
            ("scale", int(0)),
            ("is_nullable", bit(true)),
            ("identity_seed", null()),
            ("identity_increment", null()),
            ("default_definition", null()),
            ("computed_definition", null()),
        ]),
    ]
}

/// A two-family catalog: tables `dbo.items` and `dbo.other`, views
/// `dbo.v_items` / `dbo.v_other`, procedure `dbo.p_items`, function
/// `dbo.f_items`, alias type `dbo.items_code`, index `IX_items_id` and
/// synonym `dbo.s_items`. The `other` family stays unselected in the
/// scoped tests below.
fn two_object_catalog() -> Vec<(&'static str, Vec<DbRow>)> {
    let mut columns = items_column_rows();
    columns.extend(other_column_rows());
    vec![
        (
            "sys.types",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("type_name", text("items_code")),
                ("base_type", text("varchar")),
                ("is_nullable", bit(true)),
                ("max_length", int(20)),
                ("precision", int(0)),
                ("scale", int(0)),
            ])],
        ),
        ("sys.table_types", vec![]),
        ("sys.key_constraints", vec![]),
        ("sys.foreign_keys", vec![]),
        ("sys.check_constraints", vec![]),
        (
            "sys.indexes",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("object_name", text("items")),
                ("index_name", text("IX_items_id")),
                ("is_unique", bit(false)),
                ("type_desc", text("NONCLUSTERED")),
                ("filter_definition", null()),
                ("is_included_column", bit(false)),
                ("is_descending_key", bit(false)),
                ("column_name", text("id")),
            ])],
        ),
        ("computed_definition", columns),
        (
            "sys.sql_modules",
            vec![
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("v_items")),
                    ("object_kind", text("V")),
                    ("body", text("CREATE VIEW dbo.v_items AS SELECT id FROM dbo.items")),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("v_other")),
                    ("object_kind", text("V")),
                    ("body", text("CREATE VIEW dbo.v_other AS SELECT note FROM dbo.other")),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("p_items")),
                    ("object_kind", text("P")),
                    ("body", text("CREATE PROCEDURE dbo.p_items AS SELECT id FROM dbo.items")),
                ]),
                row(&[
                    ("schema_name", text("dbo")),
                    ("object_name", text("f_items")),
                    ("object_kind", text("FN")),
                    ("body", text("CREATE FUNCTION dbo.f_items() RETURNS INT AS BEGIN RETURN 1 END")),
                ]),
            ],
        ),
        ("sys.parameters", vec![]),
        (
            "sys.synonyms",
            vec![row(&[
                ("schema_name", text("dbo")),
                ("synonym_name", text("s_items")),
                ("target_schema", text("dbo")),
                ("target_object", text("items")),
            ])],
        ),
    ]
}

/// One `(id, name)` data row for the items stream.
fn items_data_row() -> FakeItem {
    FakeItem::Row(row(&[("id", int(1)), ("name", text("a"))]))
}

#[tokio::test]
async fn include_object_scopes_descriptions_sidecars_and_data() {
    let dest = scratch("scoped_include");
    let fake = BackupFake::new(
        two_object_catalog(),
        vec![("[dbo].[items]", vec![items_data_row()])],
    );
    let mut options = opts();
    options.selector = ObjectSelector::new(
        &[
            "dbo.items".to_string(),
            "dbo.v_items".to_string(),
            "items_code".to_string(),
        ],
        &[],
    )
    .unwrap();
    options.explicit_selection = true;
    options.emit_sql = true;
    let manifest = backup_database(&mut [fake], &dest, &options).await.unwrap();

    // Only the selected table was dumped and recorded.
    assert_eq!(manifest.tables.len(), 1);
    assert_eq!(manifest.tables[0].table, "dbo.items");
    assert!(dest.join("data/dbo.items.parquet").exists());
    assert!(!dest.join("data/dbo.other.parquet").exists());

    // The description tree covers exactly the selection: the selected
    // table, view, alias type and index are present; the other family,
    // the procedure, the function and the synonym are not.
    let set = tsql_util_tool_v2::description::read_description(&dest).unwrap();
    assert_eq!(set.tables.len(), 1);
    assert_eq!(set.tables[0].name, "items");
    assert_eq!(set.views.len(), 1);
    assert_eq!(set.views[0].name, "v_items");
    assert_eq!(set.procedures.len(), 0);
    assert_eq!(set.functions.len(), 0);
    assert_eq!(set.types.len(), 1);
    assert_eq!(set.indexes.len(), 1);
    assert_eq!(set.indexes[0].name, "IX_items_id");
    assert_eq!(set.synonyms.len(), 0);

    // SQL sidecars follow the same selection.
    assert!(dest.join("sql/dbo.v_items.sql").exists());
    assert!(!dest.join("sql/dbo.v_other.sql").exists());

    // An explicit selection records its coverage.
    let meta = std::fs::read_to_string(dest.join("meta.toml")).unwrap();
    assert!(meta.contains("[coverage]"), "{meta}");
    assert!(meta.contains("dbo.items"), "{meta}");
}

#[tokio::test]
async fn table_prefix_regex_scopes_all_object_kinds() {
    let dest = scratch("scoped_prefix");
    let fake = BackupFake::new(two_object_catalog(), vec![]);
    let mut options = opts();
    options.selector = ObjectSelector::from_table_prefix("re:items").unwrap();
    options.explicit_selection = true;
    options.skip_data = true;
    backup_database(&mut [fake], &dest, &options).await.unwrap();

    // Every object kind whose name carries "items" is exported; the
    // `other` family is not.
    let set = tsql_util_tool_v2::description::read_description(&dest).unwrap();
    assert_eq!(set.tables.len(), 1);
    assert_eq!(set.tables[0].name, "items");
    assert_eq!(set.views.len(), 1);
    assert_eq!(set.views[0].name, "v_items");
    assert_eq!(set.procedures.len(), 1);
    assert_eq!(set.procedures[0].name, "p_items");
    assert_eq!(set.functions.len(), 1);
    assert_eq!(set.functions[0].name, "f_items");
    assert_eq!(set.types.len(), 1);
    assert_eq!(set.indexes.len(), 1);
    assert_eq!(set.indexes[0].name, "IX_items_id");
    assert_eq!(set.synonyms.len(), 1);
    assert_eq!(set.synonyms[0].name, "s_items");

    // The prefix selection is recorded as coverage, original spelling.
    let meta = std::fs::read_to_string(dest.join("meta.toml")).unwrap();
    assert!(meta.contains("[coverage]"), "{meta}");
    assert!(meta.contains("re:items"), "{meta}");
}

#[test]
fn table_prefix_and_include_object_conflict() {
    let args = BackupArgs {
        output: std::path::PathBuf::from("out"),
        db_name: None,
        table_prefix: Some("dbo.".to_string()),
        include_objects: vec!["dbo.items".to_string()],
        exclude_tables: Vec::new(),
        skip_data: false,
        emit_sql: false,
        jobs: 1,
        archive: false,
        chunk_rows: 0,
        split_tables: false,
        db_snapshot: false,
    };
    // Both selections together are refused before any connection opens.
    let error = backup_selector(&args).unwrap_err().to_string();
    assert!(error.contains("cannot be combined"), "{error}");

    // Either selection alone compiles; an invalid regex is a validation
    // error naming the pattern.
    let mut only_include = args.clone();
    only_include.table_prefix = None;
    assert!(backup_selector(&only_include).is_ok());
    let mut bad_regex = only_include.clone();
    bad_regex.include_objects = vec!["re:(unclosed".to_string()];
    let error = backup_selector(&bad_regex).unwrap_err().to_string();
    assert!(error.contains("(unclosed"), "{error}");
}

#[tokio::test]
async fn no_selection_exports_full_schema_without_coverage() {
    let dest = scratch("scoped_none");
    let fake = BackupFake::new(
        two_object_catalog(),
        vec![
            ("[dbo].[items]", vec![items_data_row()]),
            (
                "[dbo].[other]",
                vec![FakeItem::Row(row(&[("id", int(7)), ("note", text("x"))]))],
            ),
        ],
    );
    let manifest = backup_database(&mut [fake], &dest, &opts()).await.unwrap();

    // The default options keep the full-schema behavior: every object in
    // the tree, both tables dumped, and no coverage recorded.
    let set = tsql_util_tool_v2::description::read_description(&dest).unwrap();
    assert_eq!(set.tables.len(), 2);
    assert_eq!(set.views.len(), 2);
    assert_eq!(set.procedures.len(), 1);
    assert_eq!(set.functions.len(), 1);
    assert_eq!(set.synonyms.len(), 1);
    assert_eq!(manifest.tables.len(), 2);
    let meta = std::fs::read_to_string(dest.join("meta.toml")).unwrap();
    assert!(!meta.contains("[coverage]"), "{meta}");
}

#[tokio::test]
async fn empty_selection_publishes_nothing() {
    let dest = scratch("scoped_empty");
    let fake = BackupFake::new(two_object_catalog(), vec![]);
    let mut options = opts();
    options.selector = ObjectSelector::new(&["dbo.nomatch*".to_string()], &[]).unwrap();
    options.explicit_selection = true;
    let error = backup_database(&mut [fake], &dest, &options)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("no object matches the selection"),
        "{error}"
    );
    // Nothing was published: no manifest, no description tree — the
    // destination is still empty.
    assert!(!dest.join("manifest.toml").exists());
    assert!(!dest.join("meta.toml").exists());
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
}

#[tokio::test]
async fn exclude_table_stays_data_only() {
    let dest = scratch("scoped_exclude_data");
    let fake = BackupFake::new(
        two_object_catalog(),
        vec![("[dbo].[items]", vec![items_data_row()])],
    );
    let mut options = opts();
    options.selector =
        ObjectSelector::new(&["dbo.items".to_string(), "dbo.other".to_string()], &[]).unwrap();
    options.explicit_selection = true;
    options.exclude_tables = vec!["dbo.other".to_string()];
    let manifest = backup_database(&mut [fake], &dest, &options).await.unwrap();

    // The excluded table's schema is still exported ...
    let set = tsql_util_tool_v2::description::read_description(&dest).unwrap();
    assert_eq!(set.tables.len(), 2);
    // ... but its data is not: only the non-excluded table was dumped.
    assert_eq!(manifest.tables.len(), 1);
    assert_eq!(manifest.tables[0].table, "dbo.items");
    assert!(dest.join("data/dbo.items.parquet").exists());
    assert!(!dest.join("data/dbo.other.parquet").exists());
}

#[tokio::test]
async fn coverage_written_for_explicit_selection() {
    let dest = scratch("scoped_coverage");
    let fake = BackupFake::new(two_object_catalog(), vec![]);
    let mut options = opts();
    options.selector = ObjectSelector::from_table_prefix("dbo.").unwrap();
    options.explicit_selection = true;
    options.skip_data = true;
    backup_database(&mut [fake], &dest, &options).await.unwrap();
    let meta = std::fs::read_to_string(dest.join("meta.toml")).unwrap();
    assert!(meta.contains("[coverage]"), "{meta}");
    assert!(meta.contains("include = [\"dbo.\"]"), "{meta}");
}

# Backup Integrity and "Plan and Queue" Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop the data-loss and transaction faults found on 2026-12-24, then make backup run its plan as a central job queue across parallel workers.

**Architecture:** Fix value decoding and SQL sending in `src/db/session.rs` first, prove it with live round-trip tests, then replace the whole-table work index in `backup_database` with a job queue drained by one thread per session. Large tables can optionally be cut into clustered-key ranges, each range a job.

**Tech Stack:** Rust 2024, tokio, tiberius 0.13 (`tds73`), parquet/arrow 60, SQL Server 2017+.

**Spec:** `docs/superpowers/specs/2026-12-24-backup-integrity-and-plan-queue-design.md`

## Global Constraints

- SQL Server 2017, compatibility level 140.
- A value the tool cannot read is an error naming table and column. Never a silent NULL.
- Error text and logs never contain row values or credentials.
- `snapshot_format_version` stays 1; file names stay `data/<schema>.<table>[.partNNNNN].parquet`.
- Live tests run only against a **disposable** SQL Server with TCP and a SQL login, given in `TSQL_TEST_DATABASE_URL`. Never point them at the server in `.env` (192.168.98.7). LocalDB does not work: the driver cannot use named pipes.
- Live tests that use more than one worker use `#[tokio::test(flavor = "multi_thread")]`.
- Do not commit `copy_from_fms_uat.ps1` or anything under `.pi/`.
- Every task ends with `cargo test` passing and `cargo clippy --all-targets` clean **in the files it touched** (the repo carries pre-existing lints elsewhere: collapsible ifs in data/bundle.rs, data/plan.rs, restore/mod.rs, a large Err variant in migration, dead `is_known` in prisma/emit.rs — fix them only when a task owns that file anyway).

## Review Focus

1. Date and time values at the edges (`.997`, `datetimeoffset` crossing midnight) must round-trip exactly. Pinned in Task 1.
2. Rows newer than the table statistics must still be backed up when a table is split. Pinned in Task 9.
3. A key range with no rows must not publish an empty part file. Pinned in Task 9.
4. A tracker table that already holds duplicate versions must not block migrations. Pinned in Task 4.
5. A failed `--db-snapshot` run must not leave the database snapshot behind. Pinned in Task 10.

## Task order

| Board id | Task | Board depends on | Fixes review items |
|---|---|---|---|
| T6-P1A | 1. Read every value exactly | | 1 |
| T6-P2A | 2. Transactions and session SQL | P1A | 2, 3 |
| T6-P2B | 7. Backup output safety | P1A | 12-14 |
| T6-P3A | 3. Restore loads what backup saved | P2A | 7-10 |
| T6-P3B | 8. Plan and queue | P2B | feature |
| T6-P4A | 4. Tracker tables | P3A | 6, 4 |
| T6-P4B | 6. Round-trip acceptance | P3A | proof |
| T6-P5A | 5. Checks under the lock | P4A | 4, 5 |
| T6-P5B | 9. Split large tables | P3B, P4B | feature |
| T6-P6A | 10. Point-in-time backup | P5B | 11 |

Tasks sharing a phase number touch separate files and may run in parallel. Spec files are in `docs/tasks/T6/`.

**After Task 1, take the FMS_UAT backup again. Every backup taken before it is missing its date columns.**

---

### Task 1: Read every value exactly

**Files:**
- Modify: `src/db/session.rs` (`row_to_dbrow`, `column_value`, `row_to_dbrow_result`)
- Modify: `src/backup/mod.rs` (`select_sql`, `TableTask`, `select_tables`)
- Modify: `Cargo.toml` (add `chrono = { version = "0.4", default-features = false }`)
- Test: unit tests in `src/db/session.rs` and `src/backup/mod.rs`

**Interfaces:**
- Produces: `fn decode_cell(kind: tiberius::ColumnType, data: &tiberius::ColumnData<'static>) -> Result<DbValue, ToolError>`
- Produces: `fn row_to_dbrow(row: &Row) -> Result<DbRow, ToolError>`

Text forms (date types produce `DbValue::DateTime`):

| Type | Form |
|---|---|
| datetime | `YYYY-MM-DDTHH:MM:SS.mmm`, `ms = (ticks * 1000 + 150) / 300` |
| smalldatetime | `YYYY-MM-DDTHH:MM:00` |
| date | `YYYY-MM-DD` |
| time(s), datetime2(s) | exactly `s` fraction digits; no dot when `s = 0` |
| datetimeoffset(s) | local time (stored UTC plus offset) then `±HH:MM` |
| uniqueidentifier | upper case, hyphenated, `DbValue::Text` |
| xml | document text, `DbValue::Text` |
| money, smallmoney | `DbValue::Decimal` with 4 decimals |

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn decodes_datetime_edges() {
    use tiberius::time::DateTime;
    let at = |days, ticks| decode_cell(ColumnType::Datetime, &ColumnData::DateTime(Some(DateTime::new(days, ticks)))).unwrap();
    assert_eq!(at(0, 0), DbValue::DateTime("1900-01-01T00:00:00.000".into()));
    assert_eq!(at(0, 25_919_999), DbValue::DateTime("1900-01-01T23:59:59.997".into()));
    assert_eq!(at(-1, 2), DbValue::DateTime("1899-12-31T00:00:00.007".into()));
}

#[test]
fn decodes_offset_across_midnight() {
    // stored UTC 2024-03-01 16:30:00, offset +08:00
    assert_eq!(decoded_offset("2024-03-01", 59_400, 480), "2024-03-02T00:30:00+08:00");
    // stored UTC 2024-03-01 02:00:00, offset -05:00
    assert_eq!(decoded_offset("2024-03-01", 7_200, -300), "2024-02-29T21:00:00-05:00");
}

#[test]
fn null_of_every_variant_is_null_and_values_are_not() {
    assert_eq!(decode_cell(ColumnType::Guid, &ColumnData::Guid(None)).unwrap(), DbValue::Null);
    let id = tiberius::Uuid::from_u128(0x0123456789abcdef0123456789abcdef);
    assert_eq!(
        decode_cell(ColumnType::Guid, &ColumnData::Guid(Some(id))).unwrap(),
        DbValue::Text("01234567-89AB-CDEF-0123-456789ABCDEF".into())
    );
    assert_eq!(
        decode_cell(ColumnType::Money, &ColumnData::F64(Some(1234.5))).unwrap(),
        DbValue::Decimal("1234.5000".into())
    );
}
```

`decoded_offset(date, utc_seconds, offset_minutes) -> String` is a test helper building a scale-0 `DateTimeOffset`. Also add `date`, `datetime2(7)`, `time(3)`, `smalldatetime` and `xml` cases using the forms above.

In `src/backup/mod.rs`:

```rust
#[test]
fn money_columns_are_selected_as_exact_decimals() {
    let sql = select_sql("dbo", "t", &[column("amount", "money"), column("n", "int")]);
    assert_eq!(sql, "SELECT CONVERT(decimal(19,4), [amount]) AS [amount], [n] FROM [dbo].[t]");
}
```

- [ ] **Step 2: Run** `cargo test --lib -- decodes null_of money_columns` — Expected: FAIL to compile, `decode_cell` not found.

- [ ] **Step 3: Implement.** `match` on `ColumnData` with **no wildcard arm**, taking the column type from `Row::cells()` for the money cases. Delete the probing in `column_value`. `row_to_dbrow` returns `Result`; its two callers propagate it. `select_sql` takes `&[Column]`.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: read date, guid, xml and money values instead of writing NULL"`

---

### Task 2: Transactions, session settings, temp tables, app lock

**Files:**
- Modify: `src/db/session.rs` (`DbSession`, `SqlServerSession`)
- Modify: `src/migration/runner.rs` (`acquire_applock`, `stage_bundle`, `run_apply`, `failed`, `execute_script_batches`, schema paths)
- Modify: `src/migration/rollback.rs` (stage DDL), `src/restore/data.rs` (`IDENTITY_INSERT`), `src/restore/mod.rs` (`run_ddl`), `src/usecases/migrate.rs` (`execute_schema_script`)
- Create: `tests/live_transactions.rs` (`#![cfg(feature = "live-tests")]`)

**Interfaces:**
- Produces, on `DbSession`, with a default body so fakes need no change:

```rust
/// Run a statement that must outlive the call: transaction control, SET
/// options, temp-table DDL, and whole script batches. No parameters.
async fn execute_batch(&mut self, sql: &str) -> Result<(), ToolError> {
    self.execute(sql, &[]).await.map(|_| ())
}
```

`SqlServerSession` overrides it with `client.simple_query(sql)` and drains `into_results()` so later errors surface.

- [ ] **Step 1: Write the failing live tests**

```rust
#[tokio::test]
async fn transaction_round_trip() {
    let mut s = session().await;
    s.begin().await.unwrap();
    assert_eq!(trancount(&mut s).await, 1);
    s.rollback().await.unwrap();
    assert_eq!(trancount(&mut s).await, 0);
}

#[tokio::test]
async fn temp_table_and_identity_insert_survive_the_call() {
    let mut s = session().await;
    s.execute_batch("CREATE TABLE #t(id int IDENTITY(1,1), v int)").await.unwrap();
    s.execute_batch("SET IDENTITY_INSERT #t ON").await.unwrap();
    let n = s.execute("INSERT INTO #t(id, v) VALUES (@P1, @P2)", &[DbValue::I64(5), DbValue::I64(1)]).await.unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn second_runner_cannot_take_the_lock() {
    // session A: begin + acquire_applock succeeds; session B: acquire_applock is Err
    // containing "holds the application lock"
}

#[tokio::test]
async fn migration_applies_refuses_rerun_and_rolls_back() {
    // author a data bundle against a scratch table with an identity key;
    // apply_up Ok(phase "commit"); second apply_up Err(phase "preflight");
    // apply_down Ok; table equals its starting rows
}
```

`acquire_applock` must become `pub` for the third test.

- [ ] **Step 2: Run** `cargo test --features live-tests --test live_transactions -- --test-threads=1` — Expected: FAIL, error 266 ("Transaction count after EXECUTE").

- [ ] **Step 3: Implement.**
  - `begin`: `execute_batch("SET XACT_ABORT ON; BEGIN TRANSACTION")`; `commit`: `"COMMIT TRANSACTION"`; `rollback`: `"IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"`. `in_transaction` is cleared on rollback whatever the result.
  - Use `execute_batch` for: every `SET IDENTITY_INSERT`, every `CREATE TABLE #stage_*`, restore DDL, and every script batch.
  - Applock SQL, read with `query`: `DECLARE @r int; EXEC @r = sys.sp_getapplock @Resource = N'{APPLOCK_RESOURCE}', @LockMode = 'Exclusive', @LockOwner = 'Transaction', @LockTimeout = 0; SELECT @r AS result;`
  - After the script batches and before the tracker write, `execute_batch("IF @@TRANCOUNT <> 1 THROW 51000, 'a migration script changed the transaction boundary', 1;")`.

- [ ] **Step 4: Run** the live command and `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: send transaction and session statements as batches"`

---

### Task 3: Restore loads what backup saved

**Files:**
- Modify: `src/restore/data.rs` (insert column filter, `flush_chunk`, constraint re-validation)
- Modify: `src/restore/mod.rs` (`collect_objects` type and synonym DDL)
- Modify: `src/migration/runner.rs` (`stage_rows`), `src/data/plan.rs` (drop rowversion from upsert columns)
- Test: `tests/restore_contract.rs`, `tests/data_plan.rs`

**Interfaces:**
- Consumes: `execute_batch` (Task 2).
- Produces: `pub(crate) fn values_tuple(row: &[DbValue], next_param: &mut usize) -> String` in `src/db/session.rs`: `NULL` literal for `DbValue::Null`, `@Pn` otherwise. Used by `flush_chunk` and `stage_rows`, which then bind only non-null values.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn null_values_are_literals_not_parameters() {
    let mut n = 1;
    assert_eq!(values_tuple(&[DbValue::I64(1), DbValue::Null, DbValue::Text("a".into())], &mut n), "(@P1, NULL, @P2)");
    assert_eq!(n, 3);
}
```

In `tests/restore_contract.rs`, using the existing recording fake:
  - `rowversion_column_is_not_inserted`: a table with a `timestamp` column loads, and no `INSERT` statement contains that column name.
  - `failed_table_constraints_are_revalidated`: make the insert fail; the calls still contain `WITH CHECK CHECK CONSTRAINT ALL` for that table after the failure.
  - `type_and_synonym_ddl_is_valid_tsql`: no executed statement contains `CREATE OR ALTER TYPE` or `CREATE OR ALTER SYNONYM`; the guards are `IF TYPE_ID(N'[s].[n]') IS NULL` and `IF OBJECT_ID(N'[s].[n]', 'SN') IS NULL`.

In `tests/data_plan.rs`, `rowversion_is_never_staged`: the upsert columns of a plan over a table with a `timestamp` column do not include it.

- [ ] **Step 2: Run** `cargo test --test restore_contract --test data_plan` — Expected: FAIL.

- [ ] **Step 3: Implement.** The insert filter is `computed.is_none()` and data type not `timestamp`/`rowversion` (identity stays). Re-validate every table that had `NOCHECK` applied, loaded or failed.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: restore rowversion, NULL binary, types, synonyms and constraints"`

---

### Task 4: Tracker and history tables

**Files:**
- Modify: `src/migration/tracker.rs`, `src/migration/history.rs`, `src/migration/diagnostics.rs`, `src/migration/runner.rs`, `src/migration/rollback.rs`, `src/usecases/migrate.rs`
- Test: `tests/migration_repository.rs`

**Interfaces:**
- Produces:

```rust
pub async fn record_applied(session: &mut impl DbSession, cfg: &MigrationConfig, bundle: &MigrationBundle) -> Result<(), ToolError>
pub async fn append_history(session: &mut impl DbSession, cfg: &MigrationConfig, event: &HistoryEvent) -> Result<(), ToolError>
```

`record_failure` gains `cfg: &MigrationConfig`. `DEFAULT_TRACKING` is deleted.

- [ ] **Step 1: Write the failing tests**
  - `configured_table_names_are_used_for_writes`: with `tracking_schema = "ops"`, `tracking_table = "applied"`, `history_table = "log"`, the recorded SQL starts with `INSERT INTO ops.applied` and `INSERT INTO ops.log`; no SQL mentions `dbo.__migration`.
  - `tracker_gets_a_unique_version_index_unless_duplicates_exist`: `ensure_tracking_schema` issues one statement containing `CREATE UNIQUE INDEX UX_applied_version` guarded by both `NOT EXISTS (SELECT 1 FROM sys.indexes` and `HAVING COUNT(*) > 1`.

- [ ] **Step 2: Run** `cargo test --test migration_repository` — Expected: FAIL to compile.

- [ ] **Step 3: Implement** the signatures, update every caller, add the guarded index.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: honour configured tracker tables and make version unique"`

---

### Task 5: Re-check under the lock

**Files:**
- Modify: `src/migration/runner.rs` (`run_apply`, `run_schema_up`, `run_schema_down`, `verify_before_images`)
- Modify: `src/migration/rollback.rs` (`run_down`)
- Test: `tests/migration_apply.rs`, `tests/migration_down.rs`, `tests/live_transactions.rs`

**Interfaces:**
- Produces:

```rust
pub(crate) enum RowLock { None, UntilCommit } // UntilCommit => " WITH (UPDLOCK, HOLDLOCK)"
pub(crate) async fn verify_rows_match(session: &mut impl DbSession, table: &str, keys: &[String], paths: &[PathBuf], columns: &[String], lock: RowLock) -> Result<(), ToolError> // renamed from verify_before_images
```

The early preflight stays exactly as it is (`stale_before_snapshot_fails_without_writes` still passes). After `acquire_applock`, repeat the applied-version query with `RowLock::UntilCommit` and, for data bundles, the before-image check. A failure there reports phase `preflight` and rolls back.

- [ ] **Step 1: Write the failing tests.** Teach `FakeSession` to ignore the lock hint, and to run a hook when it sees `sp_getapplock`.
  - `version_applied_while_waiting_is_refused`: the hook inserts the version into `applied`; result is `Err` phase `preflight`; no `UPDATE`/`INSERT INTO dbo.Gizmo` was called.
  - `row_changed_after_preflight_is_refused`: the hook changes `Name`; same assertions.
  - `rollback_refuses_rows_changed_since_apply` (`migration_down.rs`): apply, change an upserted row, `apply_down` is `Err` phase `preflight`, the changed value is still there.

- [ ] **Step 2: Run** `cargo test --test migration_apply --test migration_down` — Expected: FAIL.

- [ ] **Step 3: Implement.** For rollback, call `verify_rows_match` on the `Upserts` sidecar under `RowLock::UntilCommit` before staging.

- [ ] **Step 4: Run** `cargo test` and the live tests — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: verify migration state inside the lock"`

---

### Task 6: Round-trip acceptance

**Files:**
- Create: `tests/live_roundtrip.rs` (`#![cfg(feature = "live-tests")]`)

**Interfaces:**
- Consumes: `backup_database`, `restore_descriptions`, Tasks 1 and 3.

- [ ] **Step 1: Write `every_type_survives_backup_and_restore`.** Create two scratch databases. In the source, create `dbo.every_type` with an identity key and one nullable column each of: bit, tinyint, smallint, int, bigint, decimal(38,10), money, smallmoney, float, real, date, time(7), datetime, datetime2(7), smalldatetime, datetimeoffset(7), char, varchar(max), nvarchar(max), binary, varbinary(max), uniqueidentifier, xml, rowversion. Insert three rows: all NULL, minimum values, maximum values. Add a user type and a synonym. Back up, restore into the empty database, then assert both of these return 0 (rowversion excluded from the column list, xml cast to nvarchar(max)):

```sql
SELECT COUNT(*) FROM (SELECT <cols> FROM src.dbo.every_type EXCEPT SELECT <cols> FROM dst.dbo.every_type) d
SELECT COUNT(*) FROM (SELECT <cols> FROM dst.dbo.every_type EXCEPT SELECT <cols> FROM src.dbo.every_type) d
```

- [ ] **Step 2: Run** `cargo test --features live-tests --test live_roundtrip` — Expected: PASS. A failing type is a bug in Task 1 or 3: add a unit test there, then fix it.

- [ ] **Step 3: Update `README.md`** "live release gate" line to name this test and `live_transactions`.

- [ ] **Step 4: Commit** — `git commit -m "test: live backup/restore round trip for every type"`

---

### Task 7: Backup output safety

**Files:**
- Modify: `src/backup/mod.rs` (`backup_database`, `publish_chunks`, `write_manifest`), `src/backup/parquet.rs` (`WrittenChunk`), `src/usecases/live.rs` (`archive_backup_dir`)
- Test: `tests/backup_contract.rs`

**Interfaces:**
- Produces: `WrittenChunk.lossy_values: u64`; `pub(crate) fn sync_file(path: &Path) -> Result<(), ToolError>` in `src/backup/mod.rs`. It opens with `OpenOptions::new().write(true)` because Windows cannot flush a read-only handle.

- [ ] **Step 1: Write the failing tests**
  - `existing_backup_folder_is_refused`: with `dest/manifest.toml` present, or `dest/data/` non-empty, `backup_database` is `Err` containing `already holds a backup`, and the old files are byte-identical afterwards.
  - `replaced_characters_are_counted`: a row value `"a\u{FFFD}"` yields `lossy_values == 1` (unit test in `parquet.rs`).

- [ ] **Step 2: Run** `cargo test -- replaced_characters existing_backup` — Expected: FAIL.

- [ ] **Step 3: Implement.** Refuse before reading the catalog. `sync_file` each temp chunk before rename, the manifest temp before rename, and the `.7z` before the folder is removed. After a table, `progress.warn("<schema>.<table>: N value(s) contained invalid text and were replaced")`.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "fix: protect existing backups and flush files before publishing"`

---

### Task 8: Plan and queue

**Files:**
- Create: `src/backup/queue.rs`
- Modify: `src/backup/mod.rs` (the worker loop of `backup_database` moves to `queue.rs`)
- Test: unit tests in `queue.rs`, `tests/backup_contract.rs`

**Interfaces:**
- Produces:

```rust
pub(crate) struct Job { pub table: usize, pub part: usize, pub est_rows: u64, pub predicate: Option<String> }
/// Largest estimate first; ties keep (table, part) order.
pub(crate) fn order_jobs(jobs: &mut [Job])
/// Drain the queue with one worker per session.
pub(crate) async fn run_workers<S: DbSession>(sessions: &mut [S], ctx: &WorkerCtx<'_>)
```

`WorkerCtx` borrows the tasks, jobs, progress bars and the shared `Mutex` state (next job, first error, chunks per job). In this task every table is exactly one job with `part = 0` and no predicate. The job list is built from the `ChunkPlan`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn largest_jobs_are_dispatched_first() {
    let mut jobs = vec![job(0, 0, 10), job(1, 0, 500), job(2, 0, 500), job(3, 0, 7)];
    order_jobs(&mut jobs);
    assert_eq!(jobs.iter().map(|j| j.table).collect::<Vec<_>>(), [1, 2, 0, 3]);
}
```

  - `workers_run_on_separate_threads` (multi_thread, 2 sessions, 2 tables): each fake `stream_rows` records `std::thread::current().id()` and sleeps 50 ms on first poll; two distinct ids are recorded.
  - `manifest_order_is_description_order`: give the second table the larger estimate; `manifest.tables` is still in description order.
  - The existing interrupted-backup test still passes: no manifest, no `*.tmp`.

- [ ] **Step 2: Run** `cargo test -- largest_jobs workers_run manifest_order` — Expected: FAIL.

- [ ] **Step 3: Implement.** The threading rule is the part the tests do not fix:

```rust
let handle = tokio::runtime::Handle::current();
if handle.runtime_flavor() == RuntimeFlavor::MultiThread && sessions.len() > 1 {
    tokio::task::block_in_place(|| std::thread::scope(|scope| {
        for session in sessions.iter_mut() {
            let handle = &handle;
            scope.spawn(move || handle.block_on(worker(session, ctx)));
        }
    }));
} else {
    // current-thread runtime: concurrent futures, as before
}
```

The network driver stays on the main runtime; row decoding, Parquet encoding and hashing now run on the worker threads. `cargo build` must still pass for the TUI, which spawns this future.

- [ ] **Step 4: Run** `cargo test` — Expected: PASS.

- [ ] **Step 5: Measure.** Time `backup -j 1` and `-j 8` on the same disposable database and record both in the commit message.

- [ ] **Step 6: Commit** — `git commit -m "feat: run the backup plan as a job queue on parallel threads"`

---

### Task 9: Split large tables (`--split-tables`)

**Files:**
- Create: `src/backup/split.rs`
- Modify: `src/backup/mod.rs`, `src/backup/queue.rs`, `src/cli.rs`, `src/usecases/live.rs` (`BackupArgs`), `src/tui/state.rs` (`split_tables: false`), `README.md`
- Test: unit tests in `split.rs`, `tests/backup_contract.rs`, `tests/live_roundtrip.rs`

**Interfaces:**
- Consumes: `Job`, `order_jobs`, `run_workers` (Task 8).
- Produces: `BackupOptions.split_tables: bool` and

```rust
pub(crate) struct SplitKey { pub column: String, pub type_name: String, pub stats_id: i64 }
pub(crate) async fn find_split_key<S: DbSession>(session: &mut S, table: &str) -> Option<SplitKey>
pub(crate) fn boundaries(steps: &[(String, u64)], target_rows: u64) -> Vec<String>
pub(crate) fn range_predicates(key: &SplitKey, bounds: &[String]) -> Result<Vec<String>, ToolError>
```

A table is split only when `split_tables && jobs > 1 && chunk_rows > 0`, its estimate exceeds `chunk_rows`, and its **clustered** index leads with a **NOT NULL** int, bigint, smallint, tinyint, date, datetime or datetime2 column. Otherwise it stays one job.

Key query (`/* split-key */` marks it for fakes) joins `sys.indexes` (`index_id = 1`), `sys.index_columns` (`key_ordinal = 1`), `sys.columns`. Steps come from `sys.dm_db_stats_histogram(OBJECT_ID(@P1), @P2)`: `CONVERT(nvarchar(40), range_high_key, 126)` and `CAST(range_rows + equal_rows AS bigint)`, ordered by `step_number`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn boundaries_cut_at_about_the_target() {
    let steps = [("10".into(), 40), ("20".into(), 70), ("30".into(), 50), ("40".into(), 60), ("50".into(), 10)];
    assert_eq!(boundaries(&steps, 100), ["20", "40"]);
    assert!(boundaries(&[], 100).is_empty());
}

#[test]
fn ranges_are_contiguous_and_open_at_both_ends() {
    assert_eq!(range_predicates(&int_key("id"), &["20".into(), "40".into()]).unwrap(),
        ["[id] < 20", "[id] >= 20 AND [id] < 40", "[id] >= 40"]);
}

#[test]
fn a_boundary_that_is_not_a_number_or_date_is_refused() {
    assert!(range_predicates(&int_key("id"), &["1; DROP TABLE t".into()]).is_err());
}
```

Date boundaries must match `^\d{4}-\d{2}-\d{2}(T\d{2}:\d{2}:\d{2}(\.\d+)?)?$` and are quoted. The open last range is what captures rows newer than the statistics.

In `tests/backup_contract.rs`:
  - `split_table_publishes_parts_in_key_order`: two ranges returning 2 and 1 rows give `part00001` (2) and `part00002` (1), `row_count == 3`, digest = `combined_digest(files)`.
  - `empty_range_publishes_no_part`: three ranges, the middle one empty, give exactly two files and no `*.tmp`.
  - `all_ranges_empty_publishes_one_empty_file`.
  - `column_null_in_one_range_restores`: a column all-NULL in one part and integer in another reads back through `open_table_rows`.
  - `no_split_without_the_flag`: the streamed SQL has no `WHERE`.

In `tests/live_roundtrip.rs`, `split_backup_restores_every_row`: 100 000 rows, `chunk_rows = 10_000`, `jobs = 4`, insert 500 rows with higher keys **after** `UPDATE STATISTICS`; `EXCEPT` both ways is 0.

- [ ] **Step 2: Run** `cargo test -- split boundar ranges empty_range` — Expected: FAIL.

- [ ] **Step 3: Implement.** A job's temp stem is `data/<schema>.<table>.rNNNN`, so `write_table_parquet` is unchanged. When a table's last job finishes, concatenate its chunks in part order, delete zero-row chunks (keep one if all are empty), then publish. The manifest `consistency` becomes `per-range` when any table was split. `--plan-only` prints the number of ranges per table. A table's progress bar finishes when its last job does.

- [ ] **Step 4: Run** `cargo test` and the live tests — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "feat: split large tables into key ranges across workers"`

---

### Task 10: Point-in-time backup (`--db-snapshot`)

**Files:**
- Create: `src/backup/db_snapshot.rs`
- Modify: `src/cli.rs`, `src/usecases/live.rs` (`run_backup`, `BackupArgs`), `src/backup/mod.rs` (`BackupOptions`, `write_manifest`), `src/tui/state.rs` (`db_snapshot: false`), `README.md`
- Test: unit tests in `db_snapshot.rs`, `tests/live_roundtrip.rs`

**Interfaces:**
- Produces: `BackupOptions.from_db_snapshot: bool` (manifest `consistency = "snapshot"`) and

```rust
pub(crate) fn create_sql(db: &str, name: &str, files: &[(String, String)]) -> String // (logical, physical)
pub(crate) fn drop_sql(name: &str) -> String
```

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn snapshot_sql_covers_every_data_file_and_escapes_names() {
    assert_eq!(
        create_sql("a]b", "a]b_bkp_1", &[("data".into(), r"D:\x'y.mdf".into())]),
        r"CREATE DATABASE [a]]b_bkp_1] ON (NAME = [data], FILENAME = N'D:\x''y.mdf.a]b_bkp_1.ss') AS SNAPSHOT OF [a]]b]"
    );
}
```

Live:
  - `db_snapshot_backup_ignores_later_writes`: create the snapshot, insert rows, back up with `--db-snapshot` behaviour; the new rows are absent.
  - `db_snapshot_is_dropped_after_failure`: force the backup to fail (output folder already holds a backup); `sys.databases` has no `%_bkp_%` entry.

- [ ] **Step 2: Run** `cargo test snapshot_sql` — Expected: FAIL.

- [ ] **Step 3: Implement** in `run_backup`: read files from `sys.database_files WHERE type = 0`; name is `{db}_bkp_{yyyymmddHHMMSS}`; create with `execute_batch`; open the worker sessions with that database name; run the backup; close them; drop the snapshot on **both** success and failure. If the drop fails, print the name and the `DROP DATABASE` statement. A missing permission fails before any file is written.

- [ ] **Step 4: Run** `cargo test` and the live tests — Expected: PASS.

- [ ] **Step 5: Commit** — `git commit -m "feat: optional point-in-time backup from a database snapshot"`

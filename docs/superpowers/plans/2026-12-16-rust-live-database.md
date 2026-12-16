# Rust Live SQL Server and Backup Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add tested SQL Server 2017 extraction, complete Parquet backup, SQL export and dependency-ordered restore to the offline Rust core.

**Architecture:** Keep DB access behind a narrow SQL Server session interface. Backup writes canonical TOML plus per-table Parquet and publishes a complete manifest only after validation; optional formatted `.sql` exports preserve the raw original on formatter failure. Restore consumes the same typed descriptions.

**Tech Stack:** Rust edition 2024, verified TDS/ODBC driver (do not assume SQLx supports MSSQL), Tokio where I/O concurrency is useful, Polars/Arrow/Parquet, Serde TOML, Clap and the offline formatter.

**Spec:** `docs/superpowers/specs/2026-12-16-rust-rewrite-design.md`

## Global Constraints

- Depends on Tasks 1–8 of `docs/superpowers/plans/2026-12-16-rust-offline-core.md`; share its `DescriptionSet`, `Engine`, `ToolError`, `split_go_batches`, `format_sql_or_original` and offline CLI.
- SQL Server 2017 compatibility level 140; verify actual server compatibility, TLS and credentials, bound parameters, identity handling and transactional behavior against a real test server before accepting a driver.
- Canonical TOML stores **raw** SQL; generated SQL sidecars are formatted only at output and fall back to the entire raw SQL on failure. Never label partial backup data `complete`.
- Live integration tests must require `TSQL_TEST_DATABASE_URL` and a disposable database; if unavailable, report the gate as **blocked**, not passed. Unit/fake tests remain runnable without credentials.
- TDD on each task: failing test, observed failure, minimal implementation, focused green tests, scoped commit; phase gate includes `cargo test`, fmt/clippy and opt-in real SQL Server integration.

## Review Focus

1. An interrupted table dump with some Parquet row groups written must not publish a complete manifest — Task 3 `interrupted_backup_has_no_complete_manifest`.
2. A table containing a large decimal, Unicode or varbinary value must not be silently coerced — Task 3 `unsupported_or_lossy_value_fails`.
3. A stored procedure with `GO` and SET options needs valid first-in-batch restoration — Task 4 `restore_modules_in_valid_batches`.
4. A source view relying on an alias/synonym must retain column provenance when backed up — Task 2 `backup_view_provenance`.
5. A live connection whose engine/compatibility disagrees with config must refuse writes — Task 1 `rejects_wrong_server_compatibility`.

## File map and shared interfaces

- `src/db/{mod,session,catalog}.rs`: SQL Server connection/session and error translation. Export `SqlServerConfig`, `SqlServerSession`, `DbSession`, `DbValue` and `DbRow`; keep driver-specific types private. `DbSession` is the narrow async, same-connection query/transaction/row-stream interface implemented by a real session and by test fakes. An ODBC-backed implementation must isolate blocking calls in a bounded blocking pool.
- `src/backup/{mod,extract,parquet}.rs`: catalog extraction, full-table streaming, atomic Parquet publication and optional SQL sidecar export.
- `src/data/{mod,manifest}.rs`: reusable `SnapshotManifest`, `TableSnapshot { table, mode, format, path, row_count, sha256 }` and `SnapshotMode::{Complete,Partial}`; data-migration plan consumes this exact manifest.
- `src/restore/mod.rs`: dependency-ordered SQL Server restore. `src/usecases/live.rs` and `src/cli.rs`: thin CLI wiring.
- `tests/{db_driver,live_extract,backup_contract,restore_contract,cli_live}.rs`: fake and live tests; sanitized fixtures only.

---

### Task 1: SQL Server driver feasibility and transaction session

**Files:** Create `src/db/{mod,session,catalog}.rs`, `tests/db_driver.rs`; modify `src/lib.rs`, `Cargo.toml`.
**Interfaces:** `async fn connect_sqlserver(cfg: &SqlServerConfig) -> Result<SqlServerSession, ToolError>`; `pub trait DbSession` with async `begin()`, `execute(sql: &str, params: &[DbValue]) -> Result<u64, ToolError>`, `query(sql: &str, params: &[DbValue]) -> Result<Vec<DbRow>, ToolError>`, `commit()`, `rollback()` and `stream_rows<'a>(&'a mut self, sql: &'a str) -> Pin<Box<dyn Stream<Item = Result<DbRow, ToolError>> + Send + 'a>>` for bounded backup reads. `SqlServerSession` implements `DbSession`; fake implementations let offline tests inject failures. `DbValue` covers typed SQL Server values including NULL, Unicode, decimal and bytes. Use Tokio; if a blocking ODBC driver is chosen, wrap it behind this API with bounded `spawn_blocking`. No SQLx dependency unless its actual SQL Server support is demonstrated. Declare a `live-tests` Cargo feature whose integration tests require `TSQL_TEST_DATABASE_URL`.

- [ ] **Step 1: Write failing tests** `rollback_does_not_commit_insert` asserts `begin→execute→rollback` leaves no inserted row; `rejects_wrong_server_compatibility` asserts a server below the configured required level rejects a write; `bound_quote_is_data` asserts an apostrophe in a value never changes SQL structure (e.g. `assert_eq!(rows_after_rollback, 0)`). Include fake unit paths and `#[cfg(feature = "live-tests")]` real integration paths requiring env.
- [ ] **Step 2: Run red** `cargo test --test db_driver` → FAIL on missing API; with a provisioned disposable DB also run `cargo test --features live-tests --test db_driver` → FAIL before implementation.
- [ ] **Step 3: Implement** the async session API and test driver error-code/TLS behavior; document selected driver in `src/db/mod.rs`. Do not skip real driver proof when test DB is unavailable; mark this task blocked at its live gate.
- [ ] **Step 4: Run green** `cargo test --test db_driver`; when `TSQL_TEST_DATABASE_URL` is set, also `cargo test --features live-tests --test db_driver` → PASS on SQL Server 2017.
- [ ] **Step 5: Commit** `git add src/lib.rs src/db tests/db_driver.rs Cargo.toml Cargo.lock && git commit -m "feat: connect to SQL Server with transactional session"` after both required gates.

### Task 2: Extract catalog objects and raw SQL definitions

**Files:** Create `src/backup/{mod,extract}.rs`, `tests/live_extract.rs`; modify `src/lib.rs`, `src/db/catalog.rs`.
**Interfaces:** `async fn extract_descriptions(session: &mut impl DbSession) -> Result<DescriptionSet, ToolError>`; cover table/column/constraints, view/procedure/function SQL bodies, indexes, alias/table types and synonyms. Use source `backup/ddl_extractor.py` and `tests/backup/` as behavioral reference; run the offline view provenance resolver after catalog extraction.

- [ ] **Step 1: Write failing tests** `backup_view_provenance` asserts alias-expanded view columns/provenance; `extracts_table_types_and_indexes` asserts supported object kinds; `unknown_catalog_type_is_error` asserts `assert!(extract_descriptions(&mut unsupported_catalog).await.is_err())`, not silently fabricated SQL.
- [ ] **Step 2: Run red** `cargo test --test live_extract` → FAIL on missing extractor.
- [ ] **Step 3: Implement** `extract_descriptions` against live catalog with fake query fixtures and a gated real-db fixture; preserve raw SQL exactly as returned by the DB driver.
- [ ] **Step 4: Run green** `cargo test --test live_extract && cargo test --test sql_parse` and gated `cargo test --features live-tests --test live_extract` → PASS.
- [ ] **Step 5: Commit** `git add src/backup src/db/catalog.rs src/lib.rs tests/live_extract.rs && git commit -m "feat: extract SQL Server descriptions"`.

### Task 3: Complete Parquet snapshots and SQL export

**Files:** Create `src/data/{mod,manifest}.rs`, `src/backup/parquet.rs`, `tests/backup_contract.rs`; modify `src/backup/mod.rs`, `src/lib.rs`, `Cargo.toml`.
**Interfaces:** `SnapshotManifest`, `TableSnapshot`, `SnapshotMode`; `async fn backup_database(session: &mut impl DbSession, dest: &Path, opts: &BackupOptions) -> Result<SnapshotManifest, ToolError>`, where `BackupOptions` includes `skip_data`, table prefix and `emit_sql`. Complete table data is Parquet; TOML contains raw definitions; optional `.sql` output passes Task 5 formatter.

- [ ] **Step 1: Write failing tests** `interrupted_backup_has_no_complete_manifest` simulates mid-stream failure and asserts no published complete entry; `unsupported_or_lossy_value_fails` exercises decimals/Unicode/bytes; `format_failed_backup_sql_is_raw` asserts optional SQL export equals raw DB definition on formatter failure; `empty_table_complete_has_valid_manifest` asserts zero rows with digest; e.g. `assert!(!dest.join("manifest.toml").exists())` after an interrupted dump.
- [ ] **Step 2: Run red** `cargo test --test backup_contract` → FAIL on missing manifest/writer.
- [ ] **Step 3: Implement** bounded streaming Parquet writer, verified checksum/row count and atomic per-table manifest publication; record per-table consistency scope and don't publish incomplete database backups as complete.
- [ ] **Step 4: Run green** `cargo test --test backup_contract && cargo test --test format_output` and gated `cargo test --features live-tests --test backup_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/data src/backup src/lib.rs tests/backup_contract.rs Cargo.toml Cargo.lock && git commit -m "feat: write validated Parquet backups"`.

### Task 4: Restore objects in dependency order

**Files:** Create `src/restore/mod.rs`, `tests/restore_contract.rs`; modify `src/lib.rs`.
**Interfaces:** `async fn restore_descriptions(session: &mut impl DbSession, source: &Path, strict: bool) -> Result<RestoreReport, ToolError>`; no restoration of data unless separately requested. Reference source `restore/runner.py`, `parse/dependency.py`; use GO splitter and dependency graph from offline plan.

- [ ] **Step 1: Write failing tests** `restore_modules_in_valid_batches` asserts table/type dependencies precede procedures and SET options/CREATE MODULE start legal batches; `strict_restore_aborts_on_error` asserts no false success; `cycle_is_reported` asserts actionable dependency-cycle diagnostic; e.g. `assert!(restore_descriptions(&mut session, &cyclic, true).await.is_err())`.
- [ ] **Step 2: Run red** `cargo test --test restore_contract` → FAIL on missing restore API.
- [ ] **Step 3: Implement** ordered restore and contextual error report; avoid claiming full DB rollback for DDL statements whose behavior was not verified in SQL Server integration tests.
- [ ] **Step 4: Run green** `cargo test --test restore_contract` and gated `cargo test --features live-tests --test restore_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/restore src/lib.rs tests/restore_contract.rs && git commit -m "feat: restore SQL Server objects in dependency order"`.

### Task 5: Live CLI use cases

**Files:** Create `src/usecases/live.rs`, `tests/cli_live.rs`; modify `src/usecases/mod.rs`, `src/cli.rs`, `Cargo.toml`.
**Interfaces:** `backup -o OUTPUT [--db-name NAME] [--table-prefix PREFIX] [--skip-data] [--emit-sql]`; `restore DESC-DIR [--strict]` preserves legacy error/exit behavior. Both use `backup_database` and `restore_descriptions`; database credentials stay outside `migrate.toml` and out of logs.

- [ ] **Step 1: Write failing tests** `backup_skip_data_creates_no_complete_manifest` asserts description-only output; `backup_export_sql_fallback_is_raw` asserts formatter fallback; `bad_credentials_fail_without_secret_leak` asserts stderr redaction and nonzero exit; e.g. `assert!(!output.status.success())` and `assert!(!stderr.contains("secret-password"))`.
- [ ] **Step 2: Run red** `cargo test --test cli_live` → FAIL on unavailable live commands.
- [ ] **Step 3: Implement** thin CLI dispatch and progress/error mapping using shared use cases. Check feature parity against source `cli.py` backup/restore flags.
- [ ] **Step 4: Run green** `cargo test --test cli_live && cargo test && cargo fmt --check && cargo clippy --all-targets --all-features`; gated full `cargo test --features live-tests` → PASS on disposable SQL Server 2017.
- [ ] **Step 5: Commit** `git add src/usecases src/cli.rs tests/cli_live.rs Cargo.toml Cargo.lock && git commit -m "feat: expose live backup and restore CLI"`.

**Exit gate:** Tasks 1–5 yield working live backup/restore with verified SQL Server 2017 integration; if the DB fixture is unavailable this plan is blocked, not complete. The migration-data plan depends on its session, Parquet writer and snapshot manifest contracts.

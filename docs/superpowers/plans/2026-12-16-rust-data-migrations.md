# Rust Data Migration and History Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace CSV `MERGE` with safe, inspectable, tool-managed SQL/data migration bundles supporting keyed upsert, conditional soft-delete, logical/exact down, local diagnostics and DB history.

**Architecture:** Validate source/target snapshot modes, compute deterministic operations, emit an immutable SQL+sidecar bundle, then stage bound values into SQL Server and run separate UPDATE/INSERT/soft-delete UPDATE within one transaction. Keep current applied-state tracker for compatibility; append successful/failure attempt summaries to a separate history table and persist detailed failure traces locally.

**Tech Stack:** Rust edition 2024, Serde TOML, Polars/Arrow/Parquet, CSV, SHA-256, SQL Server 2017 driver from live plan, Tokio if selected driver is async, Clap.

**Spec:** `docs/superpowers/specs/2026-12-16-rust-rewrite-design.md`

## Global Constraints

- Depends on offline Tasks 1–8 and live Tasks 1–5. Reuse `DescriptionSet`, `SnapshotManifest`, `TableSnapshot`, `SnapshotMode`, `DbSession`, `SqlServerSession`, `DbValue`, `split_go_batches` and `ToolError`. The data bundle is not standalone SQL; no SQL script contains raw row payloads.
- `complete/parquet` and `partial/csv` must both match explicit metadata. Complete *before* and *after* data are required for missing-key soft-delete. CSV omissions never delete or deactivate. Existing complete legacy CSVs require deliberate, validated conversion to Parquet.
- Per-table keys must be explicit/non-null/unique. Default soft-delete audit profile requires `RecordStatus`, `CreatedBy/On`, `ModifiedBy/On`, with deleted value and actor explicitly configured; lacking it fails preflight when a complete diff contains removals. **No automatic hard DELETE.**
- Filename remains `<UTC timestamp>_<slug>.sql`; preserve legacy `-- migrate:up/down` and up-section checksum. New format-2 migration hashes SQL + manifest + ordered sidecar digests, with a matching version/author/engine/dialect header. Descriptions remain schema version 2.
- Applied-state table and **append-only** history table are distinct. Detailed run/transaction errors go only to `{migration_project}/_diagnostics`; failure history is best-effort after rollback, with no row values or credentials. If source state cannot prove exact rollback, mark logical (new inserts soft-deleted) or irreversible and refuse automatic down when necessary.
- TDD on each task: failing test, observed failure, minimal implementation, focused green tests, scoped commit; real SQL Server 2017 tests gated by `TSQL_TEST_DATABASE_URL` and required before claiming live migration complete.

## Review Focus

1. An empty, truncated or wrongly tagged target CSV/Parquet must not soft-delete all live rows — Task 1 `wrong_mode_or_unpublished_data_fails`.
2. Duplicate/NULL keys or two names that collide under SQL Server collation must not update an arbitrary row — Task 2 `duplicate_collated_key_fails`.
3. Tampered/missing sidecars or an edited applied SQL file must fail before any DML — Task 3 `bundle_checksum_detects_change`, Task 4 `legacy_and_new_checksums_stable`.
4. Driver failure at any of staging/update/insert/status/tracker steps must roll back and leave a local diagnostic — Task 5 `phase_failure_rolls_back`, Task 7 `rollback_failure_persists_local_trace`.
5. A row inserted by up cannot be physically undone under no-hard-delete policy — Task 6 `new_insert_down_is_logical_only`.

## File map and shared interfaces

- `src/data/{snapshot,legacy_csv,plan,bundle}.rs`: manifest/read validation, explicit old CSV conversion, keyed change planner with per-table audit policy, deterministic staged sidecars.
- `src/migration/{mod,file,config,repository,tracker,history,runner,rollback,diagnostics}.rs`: authoring/parsing/checksum, project config, status, tracker and append-only history, transaction runner, inverse and local records.
- `src/usecases/migrate.rs`, `src/cli.rs`: CLI/TUI-shared migration commands (`datasync`, `migrate init/new/up/rollback/down/status/load/history`, explicit legacy conversion).
- `tests/{snapshot_modes,data_plan,migration_bundle,migration_repository,migration_apply,migration_down,migration_diagnostics,cli_migrate}.rs`: pure fake and opt-in real DB fixtures.

---

### Task 1: Validated complete/partial inputs and legacy conversion

**Files:** Create `src/data/{snapshot,legacy_csv}.rs`, `tests/snapshot_modes.rs`; modify `src/data/mod.rs`, `src/data/manifest.rs`.
**Interfaces:** `validate_snapshot(root: &Path) -> Result<SnapshotManifest, ToolError>`, `open_table_rows(root: &Path, table: &TableSnapshot) -> Result<RowStream, ToolError>` (`RowStream` yields `TypedRow` values without loading the whole input), `convert_legacy_csv(source: &Path, table: &TableDescription, dest: &Path, confirm_complete: bool) -> Result<TableSnapshot, ToolError>`. Never assume a historical CSV is complete without explicit confirmation, schema/row-count checks and a manifest recording provenance. Reference source `backup/data_dumper.py`, `datasync/csv_loader.py`.

- [ ] **Step 1: Write failing tests** `wrong_mode_or_unpublished_data_fails` tries missing/empty-without-manifest and CSV tagged complete; `partial_csv_omitted_columns_are_unchanged` distinguishes absent cells from explicit NULL; `legacy_conversion_requires_confirmation` asserts no Parquet/manifest without affirmative conversion; e.g. `assert!(validate_snapshot(&invalid).is_err())`.
- [ ] **Step 2: Run red** `cargo test --test snapshot_modes` → FAIL on missing API.
- [ ] **Step 3: Implement** mode/file/schema/digest validation and streamed typed decoding, with unambiguous CSV NULL/escape/binary behavior and explicit conversion path.
- [ ] **Step 4: Run green** `cargo test --test snapshot_modes && cargo test --test backup_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/data tests/snapshot_modes.rs Cargo.toml Cargo.lock && git commit -m "feat: validate full and partial data inputs"`.

### Task 2: Deterministic keyed plan and audit-aware soft-delete

**Files:** Create `src/data/plan.rs`, `tests/data_plan.rs`; modify `src/data/mod.rs`.
**Interfaces:** `TablePolicy { table, key_columns, collation, soft_delete: Option<SoftDeletePolicy> }`; `SoftDeletePolicy { status_column, deleted_value, created_by, created_on, modified_by, modified_on, actor, audit_clock: AuditClock }` with `AuditClock::{ServerLocal,ServerUtc}` explicitly configured (no client clock or arbitrary SQL expression); `plan_data_change(before: Option<(&Path, &TableSnapshot)>, after: (&Path, &TableSnapshot), policy: &TablePolicy) -> Result<DataPlan, ToolError>` (each `&Path` is that snapshot's root, resolving its relative file path). `DataPlan` exposes `soft_deleted_count() -> usize` and contains immutable ordered operation descriptions and staged transient rows/keys/before-images, not a fully materialized unbounded table.

- [ ] **Step 1: Write failing tests** `complete_diff_soft_deletes_only_before_only_keys` expects insert/update/soft-delete counts and configured deleted status/actor; `csv_patch_never_deletes_omitted_keys` expects `soft_deleted == 0`; `duplicate_collated_key_fails` uses keys differing only by case under a case-insensitive SQL Server collation; `missing_audit_policy_fails` expects preflight error, not hard delete or silent skip; `modified_on_uses_configured_clock` asserts the selected server-time source; e.g. `assert_eq!(patch_plan.soft_deleted_count(), 0)`.
- [ ] **Step 2: Run red** `cargo test --test data_plan` → FAIL on missing planner.
- [ ] **Step 3: Implement** deterministic keyed diff, collation-aware validation (or fail closed pending live validation if the SQL Server collation cannot be emulated offline), generated/identity/rowversion handling and bounded spill/staging for large inputs; stamps `ModifiedBy/On` on soft-delete without overwriting `CreatedBy/On`.
- [ ] **Step 4: Run green** `cargo test --test data_plan && cargo test --test snapshot_modes` → PASS.
- [ ] **Step 5: Commit** `git add src/data tests/data_plan.rs && git commit -m "feat: plan keyed updates and safe soft deletion"`.

### Task 3: Immutable SQL and data-sidecar bundle

**Files:** Create `src/data/bundle.rs`, `src/migration/{mod,file}.rs`, `tests/migration_bundle.rs`; modify `src/lib.rs`, `Cargo.toml`.
**Interfaces:** `MigrationMeta { version, author, engine, kind: MigrationKind, rollback: RollbackKind }`, `MigrationKind::{Schema,Data,Mixed}`, `RollbackKind::{Exact,Logical,Irreversible}`, `write_bundle(plan: &DataPlan, root: &Path, meta: &MigrationMeta) -> Result<MigrationBundle, ToolError>`, `read_migration(path: &Path) -> Result<MigrationBundle, ToolError>`. New file header includes migration-format 2, matching filename version and relative bundle manifest; `MigrationBundle` exposes `sql_path: PathBuf`, `up_sql: String`, `down_sql: Option<String>`, `checksum: String`, `sidecars: Vec<PathBuf>`. SQL holds typed staging + separate DML; sidecars hold changed rows/removed keys/prior values, with SHA-256 digests and original snapshot hashes.

- [ ] **Step 1: Write failing tests** `bundle_checksum_detects_change` modifies one byte of a sidecar and expects validation failure before database calls; `header_must_match_filename` rejects mismatch/duplicate version; `sql_file_contains_no_row_values` asserts sensitive fixture value absent from SQL; e.g. `assert!(read_migration(&tampered_sql_path).is_err())` after one sidecar byte changes.
- [ ] **Step 2: Run red** `cargo test --test migration_bundle` → FAIL on missing writer/parser.
- [ ] **Step 3: Implement** canonical UTF-8/line-ending/hash policy, atomically published sidecars/manifest/SQL, validated relative paths and mode-specific staging SQL; reject unsafe SQLCMD syntax.
- [ ] **Step 4: Run green** `cargo test --test migration_bundle && cargo test --test data_plan` → PASS.
- [ ] **Step 5: Commit** `git add src/data src/migration src/lib.rs tests/migration_bundle.rs Cargo.toml Cargo.lock && git commit -m "feat: generate immutable data migration bundles"`.

### Task 4: Applied status, legacy compatibility and history schema

**Files:** Create `src/migration/{config,repository,tracker,history}.rs`, `tests/migration_repository.rs`; modify `src/migration/mod.rs`.
**Interfaces:** `MigrationConfig { engine, tracking_schema, tracking_table, history_table, migrations_dir, data_tables: Vec<TablePolicy>, soft_delete_defaults: Option<SoftDeletePolicyDefaults>, default_author }` (project defaults may supply explicit deleted value, actor and `AuditClock`, with per-table overrides validated against actual audit columns), `read_migration_config(project: &Path) -> Result<MigrationConfig, ToolError>` (credentials remain in environment), `discover_migrations(root: &Path) -> Result<Vec<MigrationBundle>, ToolError>`, `compute_status(files: &[MigrationBundle], applied: &[AppliedMigration]) -> Vec<MigrationStatus>` with `MigrationState::{Applied,Pending,Drifted,Missing}`, `async fn ensure_tracking_schema(session: &mut impl DbSession, cfg: &MigrationConfig) -> Result<(), ToolError>`, `async fn record_applied(session: &mut impl DbSession, bundle: &MigrationBundle) -> Result<(), ToolError>`, `async fn append_history(session: &mut impl DbSession, event: &HistoryEvent) -> Result<(), ToolError>`. Existing current-state `__migrations` remains compatible; new `__migration_history` is append-only, keyed by run ID and records author, timestamps, direction, outcome, checksum kind/value and counts.

- [ ] **Step 1: Write failing tests** `legacy_and_new_checksums_stable` compares source legacy up-section digest with original Python behavior and checks full bundle digest on new files; `missing_and_drifted_are_reported` asserts status; `history_is_append_only` records up, down and failed attempt without rewriting prior events; `config_rejects_missing_deleted_value` rejects a soft-delete table lacking explicit status code/actor; e.g. `assert!(compute_status(&files, &applied).iter().any(|r| r.state == MigrationState::Drifted))`.
- [ ] **Step 2: Run red** `cargo test --test migration_repository` → FAIL on missing status/tracker API.
- [ ] **Step 3: Implement** config validation plus idempotent schema upgrade/backfill, v1/v2 checksum kinds, current-state and append-only history structures; do not mark legacy applied files drifted merely due to new header support.
- [ ] **Step 4: Run green** `cargo test --test migration_repository && cargo test --test migration_bundle`; gated `cargo test --features live-tests --test migration_repository` → PASS.
- [ ] **Step 5: Commit** `git add src/migration tests/migration_repository.rs && git commit -m "feat: track migration state and durable history"`.

### Task 5: Transactional up with bound staging and phase reports

**Files:** Create `src/migration/runner.rs`, `tests/migration_apply.rs`; modify `src/migration/mod.rs`.
**Interfaces:** `async fn apply_up(session: &mut impl DbSession, bundle: &MigrationBundle, cfg: &MigrationConfig) -> Result<AttemptReport, MigrationFailure>`; `MigrationFailure { report: AttemptReport, source: ToolError }` ensures a failed attempt's run ID/phase survive the error path. `AttemptReport` has stable `run_id`, version, direction, started/finished times, `phase: String`, per-table counts and sanitized driver error category. Single transaction/application lock covers staged rows, UPDATE, INSERT, optional soft-delete UPDATE, applied-state tracker and successful history event.

- [ ] **Step 1: Write failing tests** `phase_failure_rolls_back` injects failure at each DML/tracker phase and asserts no applied tracker or changed rows; `unrelated_live_row_not_deleted` asserts removed-key stage touches only keys present in *before* input; `stale_before_snapshot_fails_without_writes` detects live drift; `identity_insert_cleanup_after_rollback` verifies the same session can continue safely; `concurrent_apply_only_one_wins` uses a gated real DB; `rerun_is_idempotent` asserts status check prevents accidental double apply; e.g. `assert_eq!(apply_up(&mut session, &bundle, &cfg).await.unwrap_err().report.phase, "insert")` on an injected insert failure.
- [ ] **Step 2: Run red** `cargo test --test migration_apply` → FAIL on missing runner.
- [ ] **Step 3: Implement** preflight before mutation (bundles, live schema and expected before-state), session-scoped typed temp staging via bound parameters, lock/transaction/cleanup, phase attribution and success history. Do not fetch an entire Parquet file into memory.
- [ ] **Step 4: Run green** `cargo test --test migration_apply`; gated `cargo test --features live-tests --test migration_apply` → PASS, including a real rollback.
- [ ] **Step 5: Commit** `git add src/migration tests/migration_apply.rs && git commit -m "feat: apply data bundles transactionally"`.

### Task 6: Exact and logical down

**Files:** Create `src/migration/rollback.rs`, `tests/migration_down.rs`; modify `src/migration/runner.rs`.
**Interfaces:** `async fn apply_down(session: &mut impl DbSession, bundle: &MigrationBundle, cfg: &MigrationConfig) -> Result<AttemptReport, MigrationFailure>`; previous existing values/status/audit restored from before-image; newly inserted keys soft-deleted only with valid audit policy and labeled **logical**, never physical deletion. Missing previous values or unsupported audit policy marks irreversible and rejects automatic down; manual reviewed down remains possible.

- [ ] **Step 1: Write failing tests** `new_insert_down_is_logical_only` asserts row physically remains with deleted status; `existing_update_down_restores_prior_values` asserts audit/status restoration; `irreversible_down_fails_before_mutation` asserts no changes or tracker removal on refusal; e.g. `assert_eq!(status_after_down, "D")` for a configured logical down fixture.
- [ ] **Step 2: Run red** `cargo test --test migration_down` → FAIL on missing `apply_down`.
- [ ] **Step 3: Implement** reverse stage/guards inside one transaction; record down outcome in history and remove current applied-state row only after success.
- [ ] **Step 4: Run green** `cargo test --test migration_down && cargo test --test migration_apply`; gated `cargo test --features live-tests --test migration_down` → PASS.
- [ ] **Step 5: Commit** `git add src/migration tests/migration_down.rs && git commit -m "feat: restore previous data or mark logical rollback"`.

### Task 7: Local diagnostics and best-effort DB failure history

**Files:** Create `src/migration/diagnostics.rs`, `tests/migration_diagnostics.rs`; modify `src/migration/{runner,rollback,history}.rs`.
**Interfaces:** `write_diagnostic(project: &Path, attempt: &AttemptReport) -> Result<PathBuf, ToolError>` writes `{migration_project}/_diagnostics/<run-id>.json` atomically; runner rolls back first, then writes a sanitized local report and attempts a concise failure-history row in a new transaction. Full error details do not enter `__migration_history`.

- [ ] **Step 1: Write failing tests** `rollback_failure_persists_local_trace` asserts phase, SQLSTATE/native error and run ID after rolled-back failure; `db_down_keeps_local_record` asserts no false DB-history success claim; `diagnostic_rejects_secret_and_row_value` asserts redaction and local file restrictions; e.g. `assert!(project.join("_diagnostics").join(format!("{run_id}.json")).exists())`.
- [ ] **Step 2: Run red** `cargo test --test migration_diagnostics` → FAIL on missing writer/wiring.
- [ ] **Step 3: Implement** redacted atomic records and stderr fallback when local writing fails; best-effort failure-history append after rollback. Ignore `_diagnostics/` in project init's Git patterns.
- [ ] **Step 4: Run green** `cargo test --test migration_diagnostics && cargo test --test migration_apply && cargo test --test migration_down` → PASS.
- [ ] **Step 5: Commit** `git add src/migration tests/migration_diagnostics.rs && git commit -m "feat: persist local diagnostics and failure history"`.

### Task 8: Authoring, CLI and schema load/baseline

**Files:** Create `src/usecases/migrate.rs`, `tests/cli_migrate.rs`; modify `src/cli.rs`, `src/usecases/mod.rs`, `src/migration/{file,repository,runner}.rs`.
**Interfaces:** `migrate init [PROJECT] [--force]`, `new NAME [-C PROJECT] [--from-source DIR --from-target DIR] [--author ID]`, `up [-C PROJECT] [--continue-on-error]`, `rollback/down [-C PROJECT] [--steps N]`, `status [-C PROJECT] [--exit-code] [--quiet]`, `load [-C PROJECT] [--schema PATH]`, new `history [-C PROJECT]`; `datasync SOURCE TARGET -o OUTPUT [-C PROJECT] [--table-prefix PREFIX]` (new bundle output); explicit legacy CSV conversion. Author supplied by CLI/TUI/project config; header version must equal filename. `migrate load` baselines schema-only SQL and history without treating a data-sidecar migration as applied when its data was never loaded. Expose read-only status/history/diagnostic access to TUI plan.

- [ ] **Step 1: Write failing tests** `new_writes_version_author_and_bundle_ref` asserts header/data paths; `status_reports_pending_drift_missing` checks exit codes; `load_does_not_stamp_unexecuted_data_bundle` asserts no false history; `diagnostic_run_id_visible_from_history` asserts CLI correlation; e.g. `assert!(!drifted_status_output.status.success())`.
- [ ] **Step 2: Run red** `cargo test --test cli_migrate` → FAIL on unavailable migrate commands.
- [ ] **Step 3: Implement** shared use cases and thin Clap wiring; preserve source `migrate` flags/legacy files with documented differences for data bundles, and add explicit project-local diagnostics/history inspection.
- [ ] **Step 4: Run green** `cargo test --test cli_migrate && cargo test && cargo fmt --check && cargo clippy --all-targets --all-features`; gated `cargo test --features live-tests` → PASS on disposable SQL Server 2017.
- [ ] **Step 5: Commit** `git add src/usecases src/cli.rs src/migration tests/cli_migrate.rs Cargo.toml Cargo.lock && git commit -m "feat: expose auditable migrations through CLI"`.

**Exit gate:** Tasks 1–8 provide tool-managed sidecar migrations with fail-closed snapshot semantics, SQL Server 2017 transaction tests, local diagnostic trace and shared append-only history. TUI parity and Excel/JSON adapters follow in the interface plan.

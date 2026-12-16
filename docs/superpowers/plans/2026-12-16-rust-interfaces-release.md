# Rust Interfaces and Release Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Deliver complete CLI/TUI parity, explicit Excel/JSON/YAML interchange, safe operator workflows and a reproducible Rust release path.

**Architecture:** Clap and Ratatui call the same library use cases built in the offline, live and migration plans. Terminal state and rendering are separate, testable without a real terminal; data/description import-export adapters never change snapshot completeness by extension.

**Tech Stack:** Rust edition 2024, Clap, Ratatui/Crossterm, Serde TOML/JSON/YAML adapter, verified Excel reader/writer, Polars/Arrow/Parquet, Cargo test/fmt/clippy.

**Spec:** `docs/superpowers/specs/2026-12-16-rust-rewrite-design.md`

## Global Constraints

- Depends on Tasks 1–8 of the offline plan, 1–5 of the live plan and 1–8 of the data-migration plan. Reuse shared `ToolError`, `DescriptionSet`, `SnapshotManifest`, `TableSnapshot`, use cases and project config; no TUI-only execution path.
- SQL Server 2017 compatibility level 140; no second DB engine. Format SQL only on output for the T-SQL dialect, with full original-script fallback on formatter failure. No SQL value leakage in TUI previews, diagnostics or build logs.
- Complete snapshots are explicit Parquet + manifest, partial patches are CSV + manifest; Excel/JSON imports are never complete without a separate validated conversion to complete Parquet. Source Python repository is read-only and contains potentially sensitive snapshots.
- CLI runs non-interactively with useful stdout/stderr and exit codes; TUI requires a terminal and never bypasses preflight. Existing command semantics remain testable; document intentional changes.
- TDD on each task: failing test, observed failure, minimal implementation, focused green tests, scoped commit; phase gate includes `cargo test`, fmt/clippy and real SQL Server 2017 integration with a disposable DB.

## Review Focus

1. Piped stdin/stdout or no TTY must not leave the terminal in raw mode — Task 2 `non_tty_refuses_tui_cleanly`.
2. A user cancelling a destructive migration after preview must leave the DB/sidecars untouched — Task 4 `cancel_before_apply_has_no_side_effects`.
3. An Excel blank cell must not be interpreted as a complete-snapshot deletion or an unambiguous SQL NULL without policy — Task 1 `excel_blank_requires_null_policy`.
4. TUI status/history must distinguish an available local diagnostic from a missing DB failure-history entry — Task 4 `local_only_failure_is_visible`.
5. The release CLI/TUI must expose every source command and prevent undocumented flag regressions — Task 5 `command_inventory_matches_contract`.

## File map and shared interfaces

- `src/data/adapters.rs`, `src/description/adapters.rs`: explicit Excel/JSON data and JSON/YAML description interchange, all backed by canonical typed data.
- `src/tui/{mod,state,views}.rs`: terminal lifecycle, event/state transitions, read-only views and guarded action screens. Use existing `src/usecases/{offline,live,migrate}.rs` without duplicating migration logic.
- `src/main.rs`, `src/cli.rs`: `tui` command dispatch and CLI compatibility refinements.
- `tests/{adapters,tui_offline,tui_live,tui_migrate,release_contract}.rs`; `docs/rust-rewrite-usage.md`, `docs/migration-guide.md`: sanitized contract tests, operational docs and rollout checklist.

---

### Task 1: JSON/YAML descriptions and Excel/JSON data adapters

**Files:** Create `src/data/adapters.rs`, `src/description/adapters.rs`, `tests/adapters.rs`; modify `src/data/mod.rs`, `src/description/mod.rs`, `Cargo.toml`.
**Interfaces:** `export_descriptions(set: &DescriptionSet, format: DescriptionExport) -> Result<Vec<u8>, ToolError>`, `import_descriptions(bytes: &[u8], format: DescriptionExport) -> Result<DescriptionSet, ToolError>` for explicit JSON/YAML exchange (canonical TOML unchanged); `import_patch(input: &Path, format: DataInterchange, table: &TableDescription, dest: &Path) -> Result<TableSnapshot, ToolError>` and `export_table(root: &Path, table: &TableSnapshot, format: DataInterchange, dest: &Path) -> Result<(), ToolError>` for Excel/JSON with explicit SQL type/null policy. Imported data remains partial unless independently converted/verified as complete Parquet.

- [ ] **Step 1: Write failing tests** `excel_blank_requires_null_policy` fails on ambiguous blank/null import; `json_import_remains_partial` checks manifest mode; `json_yaml_description_round_trip` checks version-2 raw SQL/provenance; `unsupported_excel_type_is_explicit_error` rules out silent precision loss; e.g. `assert_eq!(import_patch(&json_file, DataInterchange::Json, &table, &dest)?.mode, SnapshotMode::Partial)`.
- [ ] **Step 2: Run red** `cargo test --test adapters` → FAIL on missing adapters.
- [ ] **Step 3: Implement** adapters after testing actual crate Excel read/write capabilities; use safe type conversions and no implicit completeness promotion.
- [ ] **Step 4: Run green** `cargo test --test adapters && cargo test --test snapshot_modes && cargo test --test description_contract` → PASS.
- [ ] **Step 5: Commit** `git add src/data src/description tests/adapters.rs Cargo.toml Cargo.lock && git commit -m "feat: add explicit data and description adapters"`.

### Task 2: TUI shell and offline operations

**Files:** Create `src/tui/{mod,state,views}.rs`, `tests/tui_offline.rs`; modify `src/lib.rs`, `src/cli.rs`, `src/main.rs`, `Cargo.toml`.
**Interfaces:** `async fn run_tui(project: &Path) -> Result<(), ToolError>`, `UiState::handle(event: UiEvent) -> UiAction` (event dispatch awaits async live/migration use cases); menus for `parse`, `diff`, `generate`, `init-template`, `version-check` and Prisma output. Read-only previews and results reuse `src/usecases/offline.rs`; display exact source/target paths and version warnings before writing.

- [ ] **Step 1: Write failing tests** `offline_menu_has_all_actions` enumerates five source commands plus Prisma; `non_tty_refuses_tui_cleanly` asserts nonzero error without raw-mode corruption; `template_preview_and_cancel` asserts no generated files before confirmation; e.g. `assert!(run_tui(&project_without_tty).await.is_err())` and raw mode is off.
- [ ] **Step 2: Run red** `cargo test --test tui_offline` → FAIL on missing TUI.
- [ ] **Step 3: Implement** state machine, terminal RAII guard, help/input/preview/result screens and shared offline calls; no subprocess invocation of Clap commands.
- [ ] **Step 4: Run green** `cargo test --test tui_offline && cargo test --test cli_offline` → PASS.
- [ ] **Step 5: Commit** `git add src/tui src/lib.rs src/cli.rs src/main.rs tests/tui_offline.rs Cargo.toml Cargo.lock && git commit -m "feat: add offline TUI workflows"`.

### Task 3: TUI live backup and restore

**Files:** Create `tests/tui_live.rs`; modify `src/tui/{state,views}.rs`.
**Interfaces:** Add backup/restore screens using `src/usecases/live.rs`, with connection/preflight display, `--table-prefix`, `--skip-data`, `--emit-sql` equivalents, progress/cancellation and a mandatory confirmation before restore.

- [ ] **Step 1: Write failing tests** `backup_shows_complete_snapshot_path` asserts manifest/mode information; `cancel_restore_before_connect` asserts no DB call; `formatter_fallback_warning_visible` asserts original SQL output warning is shown; e.g. `assert_eq!(fake_db.calls(), 0)` when restore is cancelled before connection.
- [ ] **Step 2: Run red** `cargo test --test tui_live` → FAIL on missing live actions.
- [ ] **Step 3: Implement** state transitions and progress updates through the shared live service; distinguish cancelled, failed and complete backups.
- [ ] **Step 4: Run green** `cargo test --test tui_live && cargo test --test tui_offline && cargo test --test cli_live` → PASS.
- [ ] **Step 5: Commit** `git add src/tui tests/tui_live.rs && git commit -m "feat: add backup and restore TUI workflows"`.

### Task 4: TUI migration authoring, history and guarded execution

**Files:** Create `tests/tui_migrate.rs`; modify `src/tui/{state,views}.rs`.
**Interfaces:** Add `datasync`, legacy conversion, `migrate init/new/up/rollback/down/status/load/history`, version/author input, snapshot completeness and soft-delete preview, rollback classification, local `_diagnostics` lookup by run ID and DB history listing. TUI calls `src/usecases/migrate.rs` and uses the same preflight as CLI.

- [ ] **Step 1: Write failing tests** `migration_menu_has_all_actions` checks exact command inventory; `cancel_before_apply_has_no_side_effects` checks no DB writes; `local_only_failure_is_visible` shows diagnostic when DB history failed; `logical_down_requires_acknowledgement` blocks unconfirmed soft-delete reversal; e.g. `assert_eq!(fake_db.writes(), 0)` after cancelling an apply preview.
- [ ] **Step 2: Run red** `cargo test --test tui_migrate` → FAIL on missing migration actions.
- [ ] **Step 3: Implement** TUI guarded mutation state machine and inspectable history/diagnostics without duplicating SQL execution; ensure post-failure terminal restoration.
- [ ] **Step 4: Run green** `cargo test --test tui_migrate && cargo test --test cli_migrate && cargo test --test tui_live` → PASS.
- [ ] **Step 5: Commit** `git add src/tui tests/tui_migrate.rs && git commit -m "feat: manage migrations and history in TUI"`.

### Task 5: Compatibility inventory, rollout guide and release gates

**Files:** Create `tests/release_contract.rs`, `docs/rust-rewrite-usage.md`, `docs/migration-guide.md`, `tests/fixtures/cli-inventory.txt` (sanitized); modify `Cargo.toml`, `src/cli.rs` only for documented compatibility fixes.
**Interfaces:** CLI help and TUI action inventories must cover all source commands and applicable flags. Document new complete Parquet/partial CSV semantics, explicit old CSV conversion, bundle transfer and digest checks, legacy checksum/status behavior, SQL Server 2017 driver prerequisites, formatter fallback, error trace location, DB history, Excel/JSON limitations and irreversible/logical down warnings.

- [ ] **Step 1: Write failing tests** `command_inventory_matches_contract` checks `parse/diff/backup/restore/datasync/generate/init-template/version-check` and all `migrate` actions; `bundle_without_sidecars_fails_release_smoke` asserts fail-closed deployment; `tool_reports_incompatible_dialect` asserts no SQL emission; e.g. `assert!(help.contains("migrate"))` and `assert!(Engine::from_config_pair("sqlserver", "mysql", 140).is_err())`.
- [ ] **Step 2: Run red** `cargo test --test release_contract` → FAIL on unimplemented inventory/docs/release invariant.
- [ ] **Step 3: Implement** compatibility refinements and operational docs; write a sanitized source-command inventory, never ship production snapshots or diagnostics. Include explicit migration rollback/drift dry-run operator checklist.
- [ ] **Step 4: Run green** `cargo test && cargo fmt --check && cargo clippy --all-targets --all-features && cargo test --doc && cargo build --release`; with provisioned disposable SQL Server 2017 run `cargo test --features live-tests` → PASS. If not provisioned, report live release gate blocked.
- [ ] **Step 5: Commit** `git add Cargo.toml Cargo.lock src/cli.rs tests/release_contract.rs tests/fixtures/cli-inventory.txt docs/rust-rewrite-usage.md docs/migration-guide.md && git commit -m "docs: verify Rust CLI TUI parity and rollout"`.

**Exit gate:** Tasks 1–5 pass; operators can complete every legacy CLI workflow and migration/template workflow from the TUI, inspect local diagnostics and DB history, and have a tested, documented path from Python snapshots to the new tool-managed bundle format. Do not replace Python in production until real SQL Server 2017, backup/restore parity and safe rollout gates pass.

# T7 Scoped Backup and Migration Authoring — Implementation Plan

> **For agentic workers:** each task below has a spec file in `docs/tasks/T7/`. The spec is the contract; this plan gives the order, the shared interfaces and the constraints every task must respect. Steps use checkbox (`- [ ]`) syntax in the specs.

**Goal:** Back up only the objects an operator selects, record what views really return, and author schema migrations from two snapshots as reviewable artifacts (diff report, annotated draft, published SQL, generation log) that survive generation failures. Let the TUI move a target database forward or back to a selected version. Put SQL Server behind a provider boundary that PostgreSQL can implement later.

**Spec:** `docs/superpowers/specs/2026-12-25-t7-scoped-backup-and-migration-authoring-design.md`

**Tech stack:** Rust 2024, tokio, tiberius 0.13, minijinja 3, regex, serde/toml/serde_json, clap 4, ratatui 0.30. New dependency: `similar` (line diff for routine hunks, T7-P1D only).

## Architecture

```mermaid
flowchart TD
    SEL[object_selector<br/>P1A] --> BK[scoped backup<br/>P2A]
    META[description metadata<br/>P1B] --> BK
    PROV[db provider<br/>P1C] --> BK
    BK --> VIEW[live view fields<br/>P3A]
    DIFF[typed diff detail<br/>P1D] --> VIEW
    DIFF --> AUTH[report + draft<br/>P3B]
    SEL --> CFG[migrate.toml T7 sections<br/>P2B]
    CFG --> AUTH
    META --> AUTH
    MARK[manual markers + rollback class<br/>P1E] --> PLAN[version planner<br/>P2C]
    PLAN --> RANGE[range execution<br/>P3C]
    AUTH --> REND[renderer + templates + policy<br/>P4A]
    MARK --> REND
    REND --> NEW[migrate new + generation log<br/>P5A]
    RANGE --> NEW
    NEW --> SNAP[migrate snapshot + db profiles<br/>P6A]
    VIEW --> SNAP
    SNAP --> README[init README<br/>P7A]
    SNAP --> TUI[TUI project view + version actions<br/>P7B]
    README --> ACC[acceptance + docs<br/>P8A]
    TUI --> ACC
```

Module layout after T7:

| Module | Owner task | Role |
|---|---|---|
| `src/object_selector.rs` | P1A | Include/exclude selection over every object kind; description-set filtering; coverage record. |
| `src/description/*` | P1B, P3A | Additive `[coverage]` in `meta.toml`; optional view field metadata. |
| `src/db/provider.rs` | P1C, P2A, P6A | `DatabaseProvider` trait + `SqlServerProvider`; connection roles and redacted labels. |
| `src/diff/detail.rs` | P1D, P3A | `ChangeRecord` with before/after detail and routine hunks; projects to the legacy `SchemaChange`. |
| `src/migration/file.rs` | P1E | Manual-work marker rules; `RollbackKind` on every bundle. |
| `src/migration/plan.rs` | P2C | Pure target-version planner. |
| `src/migration/config.rs` | P2B | `[objects]`, `[snapshots]`, `[database.*]`, `[generation]`. |
| `src/migration/authoring/` | P3B, P4A, P5A | `mod.rs` (scoped diff + artifact writing), `report.rs`, `draft.rs`, `render.rs`, `templates.rs`, `log.rs`. |
| `src/usecases/migrate.rs` | P3C, P5A, P6A, P7A | `run_to_version`, `run_new`, `run_snapshot`, target-profile sessions, `run_init` README. |
| `src/tui/*` | P2A, P7B | Backup selector field; project view with history and version actions. |

## Global constraints

- SQL Server 2017, compatibility level 140, is the only executing engine in T7.
- **Never connect to a server listed in `.env` from a test.** Live tests run only with `--features live-tests` against a disposable server in `TSQL_TEST_DATABASE_URL`. Never apply anything to FMS SIT or UAT.
- Credentials and connection strings never appear in errors, logs, reports, generation records, TUI text or test snapshots. Use `DatabaseProvider::label()` (server/database only).
- Every file the tool publishes is written to a `.tmp` sibling and renamed; an existing version or artifact is never overwritten.
- Existing snapshots (`schema_version = 2`) and migration files must still load. New TOML fields are optional and skipped when empty.
- The standalone `diff` command output and `diff_sets` results stay byte-for-byte as today (except P3A's documented view-metadata noise rule).
- Bulk `migrate up` and `migrate down --steps N` keep their current behavior.
- `snapshots/fms_migrate` is local, untracked input. Tests must not require it; the P8A smoke test is opt-in via `TSQL_FMS_SNAPSHOT_DIR`.
- Each task ends with `cargo test` green and `cargo clippy --all-targets` clean in the files it touched. Format only touched files with `rustfmt --edition 2024 <file>`; do not run plain `cargo fmt`.
- Do not commit anything under `.pi/`, `fms-migration-UAT/`, `output-template/` or `snapshots/`.

## Shared vocabulary

- **Selector pattern:** case-insensitive glob (`*` wildcard) or `re:`-prefixed regex (searched, not anchored). Tested against `name`, `schema.name`, and for indexes also `schema.table.index`.
- **Before / after:** snapshot `source` = before state, snapshot `target` = after state. Database profiles `[database.source]`/`[database.target]` are connection roles, independent of snapshot roles.
- **Manual marker:** the exact comment line `-- tsql-util:manual <change-id> <reason>` (P1E). In a published up section it is a parse error; in a down section it makes the migration irreversible.
- **Change id:** 4-digit, 1-based, assigned after deterministic sort (kind, qualified name, action) — `0001`.
- **Apply through V:** apply pending versions ≤ V ascending, V inclusive. **Revert to V:** undo applied versions > V descending; V stays applied. **Baseline:** undo all.

## Task order

| Board id | Task | Depends on | Spec |
|---|---|---|---|
| T7-P1A | Object selector | — | `docs/tasks/T7/P1-A_object_selector.mdx` |
| T7-P1B | Description coverage and view field metadata | — | `docs/tasks/T7/P1-B_description_coverage_and_view_field_metadata.mdx` |
| T7-P1C | Database provider boundary | — | `docs/tasks/T7/P1-C_database_provider_boundary.mdx` |
| T7-P1D | Typed diff detail | — | `docs/tasks/T7/P1-D_typed_diff_detail.mdx` |
| T7-P1E | Manual markers and rollback class | — | `docs/tasks/T7/P1-E_manual_markers_and_rollback_class.mdx` |
| T7-P2A | Scoped backup | P1A, P1B, P1C | `docs/tasks/T7/P2-A_scoped_backup.mdx` |
| T7-P2B | Migration config sections | P1A | `docs/tasks/T7/P2-B_migration_config_sections.mdx` |
| T7-P2C | Target version planner | P1E | `docs/tasks/T7/P2-C_target_version_planner.mdx` |
| T7-P3A | Live view fields | P2A, P1D | `docs/tasks/T7/P3-A_live_view_fields.mdx` |
| T7-P3B | Diff report and annotated draft | P2B, P1B, P1D, P2C | `docs/tasks/T7/P3-B_diff_report_and_annotated_draft.mdx` |
| T7-P3C | Range execution | P2C | `docs/tasks/T7/P3-C_range_execution.mdx` |
| T7-P4A | SQL renderer, templates and policy | P3B, P1E | `docs/tasks/T7/P4-A_sql_renderer_templates_and_policy.mdx` |
| T7-P5A | migrate new authoring flow and generation log | P4A, P3C, P2A | `docs/tasks/T7/P5-A_migrate_new_authoring_flow_and_generation_log.mdx` |
| T7-P6A | Snapshot capture and database profiles | P5A, P3A, P1C | `docs/tasks/T7/P6-A_snapshot_capture_and_database_profiles.mdx` |
| T7-P7A | Project README and init template | P6A | `docs/tasks/T7/P7-A_project_readme_and_init_template.mdx` |
| T7-P7B | TUI project history and version actions | P6A, P3C, P5A | `docs/tasks/T7/P7-B_tui_project_history_and_version_actions.mdx` |
| T7-P8A | T7 acceptance and docs | P7A, P7B, P3A | `docs/tasks/T7/P8-A_t7_acceptance_and_docs.mdx` |

Tasks sharing a phase number touch disjoint files and may run in parallel. Serial edges exist only where files are shared: `src/cli.rs` (P2A → P5A → P6A), `src/usecases/migrate.rs` (P3C → P5A → P6A → P7A), `src/tui/*` (P2A → P7B), `src/diff/*` (P1D → P3A), `src/backup/extract.rs` (P2A → P3A), `src/migration/mod.rs` (P1E → P2C → P3B).

---

## Phase 1 — foundations (parallel)

### T7-P1A Object selector
- Create `src/object_selector.rs`; expose the compiled pattern type from `src/table_filter.rs` (shared glob/regex matcher, no behavior change to `TableFilter`).
- `ObjectSelector::new(include, exclude)`, `from_table_prefix(prefix)` (literal = case-insensitive starts-with on name or `schema.name`; `re:` = regex), `matches`, `matches_index`, `is_all`, `patterns`.
- `select_description_set(set, selector) -> SelectedSet { set, missing_prerequisites }`: tables carry columns/constraints/indexes; indexes also selectable alone by `schema.table.index`; excludes win; missing prerequisites reported from `dependencies_references`, never auto-added.
- `SchemaCoverage` is defined in `src/description/model.rs` (P1B). To keep P1A independent, P1A exposes `patterns() -> (&[String], &[String])` (trimmed, original casing); P2A converts that into `SchemaCoverage`.

### T7-P1B Description coverage and view field metadata
- `MetaDescription.coverage: Option<SchemaCoverage { include: Vec<String>, exclude: Vec<String> }>` written as `[coverage]` in `meta.toml` only when `Some`.
- `ViewColumn` gains `ordinal: Option<u32>`, `data_type: Option<String>`, `nullable: Option<bool>`; `ViewDescription` gains `columns_origin: Option<ViewColumnsOrigin>` (`catalog` | `parser`). All skipped when `None`.
- Round-trip and legacy-read tests.

### T7-P1C Database provider boundary
- `src/db/provider.rs`: `ConnectionRole`, `DatabaseProvider` trait (generic, native async fn, no `dyn`), `SqlServerProvider` built from the existing env resolution or from a named env var; `label()` redacted; `connect()`; `capture_descriptions(&mut session)`; `snapshot_capability()` wrapping `backup/db_snapshot.rs`.
- `usecases/live.rs` `session_from_env`/`sessions_from_env` delegate to the provider; behavior unchanged.

### T7-P1D Typed diff detail
- `src/diff/detail.rs`: `ChangeRecord`, `ChangeAction`, `ObjectDetail`, `Hunk`, `HunkLine`, `diff_sets_detailed(before, after) -> Vec<ChangeRecord>`, `ChangeRecord::to_schema_change()`.
- `diff_sets(b, a) == diff_sets_detailed(b, a).iter().map(to_schema_change)` (same order) — pinned by a test over every fixture.
- Routine hunks for procedures, functions, views: CRLF-normalized, 1-based line numbers, 3 lines of context, via `similar`.
- `load_description_side(dir, strict)` made `pub(crate)` for P3B.

### T7-P1E Manual markers and rollback class
- `MigrationBundle.rollback: RollbackKind` (format-2: header; legacy: `Exact` when the down section has executable content and no manual marker, else `Irreversible`).
- A down section that contains only comments/whitespace → `down_sql = None` (today it executes as a no-op and deletes the tracker row — a silent fake rollback).
- Manual marker in the up section of a published file → `ToolError::Validation` naming the change id.
- `pub const MANUAL_MARKER: &str = "-- tsql-util:manual"`; `pub fn manual_markers(section) -> Vec<String>`.

## Phase 2

### T7-P2A Scoped backup
- CLI: repeatable `--include-object`; `--table-prefix` accepts `re:`; both together → validation error before connecting. TUI backup form gains an include field with the same parsing.
- `extract_descriptions_selected(session, &ObjectSelector)` inventories names, applies selection, then converts only selected definitions (an unsupported unrelated alias type must not fail the backup). Provider `capture_descriptions` gains the selector.
- The selected set drives descriptions, SQL sidecars, plan-only output, row planning, Parquet and manifest. `--exclude-table` stays data-only.
- Explicit selection matching nothing → error, nothing published. Coverage written to `meta.toml` only for explicit selections. Missing prerequisites listed as warnings in the result.

### T7-P2B Migration config sections
- Parse/validate `[objects]`, `[snapshots]`, `[database.source|target]`, `[generation]` exactly as the spec example. Regexes compiled via `ObjectSelector::new`; snapshot and template paths resolved against the project and refused if they escape it; `on_generation_error` defaults to `error`; template keys limited to `TEMPLATE_OPERATIONS`.
- `connection_env` must be a valid env-var name; its value is never read here.

### T7-P2C Target version planner
- `src/migration/plan.rs`: `VersionTarget { Through(v), RevertTo(v), Baseline }`, `plan_to_version(files, applied, target) -> Result<VersionPlan, Vec<PlanBlock>>`.
- Blocks: unknown target, missing file, drift, duplicate tracker rows, pending version earlier than an applied one inside the path, irreversible down inside the path, target already reached (empty plan is `Ok` with zero steps — reported, not blocked).

## Phase 3

### T7-P3A Live view fields
- New catalog query for view output columns (`sys.columns` on `o.type = 'V'`, ordered by `column_id`, with type text via `column_type_text` and `is_nullable`). Extraction fills names/ordinal/type/nullability from it (`columns_origin = catalog`) and merges source provenance from the parser where names match unambiguously. Metadata unreadable → keep parser result, `columns_origin = parser`, warning.
- Template context exposes the new fields; Prisma maps verified types/nullability through the existing table-column mapping, no `@id` invented.
- Diff: a view compared across `columns_origin` `None/parser` vs `catalog` ignores type/nullability/ordinal and compares names only; two `catalog` sides compare fully.

### T7-P3B Diff report and annotated draft
- `src/migration/authoring/{mod,report,draft}.rs`: `ScopedDiff::load(before_dir, after_dir, selector)` with the spec's coverage rules; `write_report_and_draft(project, version, slug, &ScopedDiff, &ReportContext) -> ArtifactPaths` writing `_diff/<version>_<slug>.schema-diff.md` and `_drafts/<version>_<slug>.draft.sql` atomically, refusing overwrite.
- Comment blocks follow the user's format (`-- 0001 [dbo.table1][AccountCode]`, `---- [source] :`, `----    data_type = "nvarchar(20)"`, `---- line 12:`, `---- - …`, `---- + …`). `comment_line()` neutralizes `GO`, section markers, `:r`, `$(`.

### T7-P3C Range execution
- `usecases::migrate::preview_to_version(project, target) -> VersionPreview` (read-only, never creates tracker tables) and `run_to_version(project, &VersionPreview) -> RangeReport`.
- Before each step: re-read the tracker and require it to equal the confirmed starting state plus the steps this run committed; recheck file checksums. Inside the lock (runner/rollback): new `expected_next` check refusing if any later version is applied (up) or the version is not the newest applied (down). Failure → `RangeReport { committed, failed, remaining }`.

## Phase 4

### T7-P4A SQL renderer, templates and policy
- `render.rs`: per-change default renderers (alter/add/drop column with explicit `NULL`/`NOT NULL`; module create/alter via `CREATE OR ALTER` from the after body; module/index/synonym drops; constraint and type changes via the existing `diff::emit` paths); dependency order; every module statement in its own `GO` batch.
- `templates.rs`: strict MiniJinja over project-local files; context `{ change, direction, before, after, quoted }`; SQL template replaces default SQL; message template appended as a generation message.
- Policy: `error` stops at first failure; `warn` continues independent changes, marks dependents blocked. Down: complete inverse only when every change is safely reversible; otherwise the whole inverse is emitted as comments plus a manual marker.
- `validate_assembled(up, down)`: `split_go_batches`, `reject_sqlcmd`, no embedded section markers, no manual marker in up when `complete`.

## Phase 5

### T7-P5A migrate new authoring flow and generation log
- `run_new` → `Result<NewOutcome, ToolError>` with `Published | Draft | NoChanges | Blank`. CLI pair wins over config pair; `--blank` forces a scaffold. Error-mode failure returns `Err` whose message lists artifact paths.
- Order: validate → scoped diff → write report + draft → render → validate → publish SQL (atomic) → remove draft → write generation record. Required artifact or record write failure → `Err`.
- `log.rs`: `GenerationRecord` JSON at `_generation/<run-id>.json`, `read_generation_log(project) -> Vec<GenerationRecord>` sorted by start time, tolerant of unreadable records (reported, not fatal).

## Phase 6

### T7-P6A Snapshot capture and database profiles
- `migrate snapshot --from source|target --as source|target` → captures the selected schema through the role's provider into the configured snapshot path (refuses a non-empty destination; writes coverage).
- `project_target_session(project, cfg)`: configured `[database.target]` → that env var only (missing/invalid → error, no fallback); unconfigured → legacy env resolution. All project commands (`up`, `down`, `status`, `load`, `history`, `run_to_version`, TUI) use it.

## Phase 7 (parallel)

### T7-P7A Project README and init template
- `migrate init` writes `README.md` (from `src/migration/readme_template.md` via `include_str!`) only if absent, even with `--force`; `INIT_CONFIG_TEMPLATE` gains commented T7 sections. `docs/migration-guide.md` updated.

### T7-P7B TUI project history and version actions
- Opening a project shows three panes: migration files with status, generation history, DB history (or "unknown"/"unreachable"/"fresh target" state). Read-only until confirmation.
- Actions on the selected file: Apply through, Revert to, Revert all (baseline). Preview lists target label and ordered steps; blocks are shown with reasons and cannot be confirmed. Confirm re-resolves; result screen shows committed/failed/remaining then refreshes.
- `migrate new` result shows Published/Draft/NoChanges with artifact paths.

## Phase 8

### T7-P8A T7 acceptance and docs
- Run the live suites added in P2A, P3A, P3C, P6A against a disposable server; opt-in FMS smoke (`TSQL_FMS_SNAPSHOT_DIR`) in a temp project; update `docs/rust-rewrite-usage.md`; record results in the commit message.

## Review focus

1. A scoped snapshot compared with a full one must never report out-of-scope objects as drops (P3B).
2. A comment-only or manual-marked down must refuse rollback instead of deleting the tracker row (P1E).
3. Drafts and reports must never be discovered as runnable migrations; a published file with an up manual marker must fail to parse (P1E, P5A).
4. Range execution must stop, not re-plan, when another runner changes the tracker mid-range (P3C).
5. No credential text in any artifact (P1C, P5A, P6A).
6. Comment text from snapshots (procedure bodies) must not inject `GO`/markers into executable batches (P3B).

# T7 design: scoped backups and reviewable migrations

## Goal

Let an operator capture only the database objects they need, compare two schema snapshots, and review or finish the migration SQL even when automatic generation cannot handle every change. When opening a migration project in the TUI, the operator can inspect history and move the target database forward or back to a selected version. SQL Server remains the supported engine in T7; the database provider boundary prepares for a later PostgreSQL implementation.

## What the repository does today

- [`backup_database`](../../../src/backup/mod.rs#L246) writes the full description set and optional SQL sidecars before applying the literal `--table-prefix` to table-data work. [`TableFilter`](../../../src/table_filter.rs#L28) already supports case-insensitive `re:` exclusions.
- [`extract_descriptions`](../../../src/backup/extract.rs#L22) reads the SQL Server catalog. The [view resolver](../../../src/sql/parse.rs#L1237) infers names and provenance from the view SQL and related objects; the [Prisma emitter](../../../src/prisma/emit.rs#L519) maps view columns to optional `String` placeholders.
- [`migrate new`](../../../src/usecases/migrate.rs#L212) runs a strict diff-to-SQL operation before writing anything, and leaves `down` empty. [`SchemaChange`](../../../src/diff/changes.rs#L61) identifies changes but drops the definitions needed to explain and render them. The [existing emitter](../../../src/diff/emit.rs#L151) rejects many adds and replacements.
- The [TUI preview](../../../src/tui/mod.rs#L556) previews all pending `up` migrations or the last N `down` migrations. [History](../../../src/tui/mod.rs#L829) reads DB execution events. [`migrate init`](../../../src/usecases/migrate.rs#L94) does not scaffold a README.
- [`DbSession`](../../../src/db/session.rs#L209) abstracts transport and transactions, but connection setup, catalog SQL, and database snapshot lifecycle remain tied to SQL Server. The runner also has SQL Server-specific transaction, staging, and tracker semantics.

The local `snapshots/fms_migrate/_snap` SIT/UAT pair is a schema-version-2, SQL Server compatibility-level-140 example. A read-only raw TOML comparison found 15 changed shared table descriptions and 35 changed shared procedure descriptions; these are not normalized migration counts. `views/dbo.viewAmountTable.toml` is a useful `SELECT *` case: it carries source-column names but no output types or nullability. The FMS snapshots are local test inputs, not required checked-in fixtures.

## 1. Backup object selection and view fields

### Selection

- Add repeatable `backup --include-object PATTERN` for case-insensitive globs and explicit `re:` regexes. Match against bare names and `schema.name`; indexes also have `schema.table.index` identity. Includes are ORed. Regexes use search semantics unless anchored. Compile patterns before opening a database or creating output.
- Keep `--table-prefix` as the compatibility spelling for a single literal prefix or explicit `re:` regex. Its literal matching stays case-insensitive and anchored to the start as today, but in T7 the selected scope also controls schema and SQL export across object kinds. Document this change. Reject mixing this flag with `--include-object`; use repeated includes for multiple patterns. With neither supplied, the full schema remains the default. Keep `--exclude-table` as a data-only exclusion.
- Use one selected scope for descriptions, SQL sidecars, row planning, Parquet, and the data manifest; plan-only and TUI must agree with the command. Supported objects are tables, views, procedures, functions, types, indexes, and synonyms. Columns and constraints travel with the table; a table selection includes its indexes. Report missing prerequisites for the selected objects without silently exporting additional independent objects. A scoped backup is not necessarily a standalone restore. An explicit selection matching nothing fails with a clear diagnostic instead of publishing an empty backup.
- Inventory names and inspect related metadata as needed, but determine selection before converting or validating full definitions for export; an unsupported unrelated object must not fail the selected backup. Record schema coverage separately from row coverage in optional description metadata, so schema-only exports also record their scope. Compare scoped snapshots only over a known common selection: full coverage can be narrowed, and matching scoped selections can be compared. Mismatched recorded scopes fail unless both can be reduced to the same explicitly requested scope using an identical recorded selector or full coverage. Do not attempt to prove arbitrary regex containment. Treat legacy descriptions without coverage metadata as the operator-supplied scope; never describe that coverage as verified.

### View fields

Read the view's published output columns from SQL Server catalog metadata, in column order. Record the exported name (including aliases), ordinal, SQL type including modifiers, and nullability when available. Resolve source table/view and column from related metadata where unambiguous. Computed and ambiguous fields still appear in the export; their origin stays unknown. Do not infer the output list for a live view by expanding today's base-table `*` when it disagrees with the published view shape. Do not refresh views or query their rows during this scan. If published metadata is unavailable, preserve the raw view SQL, warn, and mark the field list unverified; any parser fallback is best-effort, not an authoritative empty list.

Store fields in the existing `[[view.columns]]` entries with additive optional fields. Older descriptions remain readable. Pass metadata to the template context and use verified types and nullability in Prisma where a supported mapping exists; do not invent keys. Comparing a legacy description to an enriched one must not report a view change solely because formerly unknown metadata was filled in. Two verified output shapes can be compared. Keep current parser-based provenance for offline inputs with no live catalog.

## 2. Migration project configuration and input resolution

Example additions to `migrate.toml` (existing `[engine]`, author, tracking, and data policies still apply):

```toml
[objects]
include = ['re:^dbo\.(FMS_|usp_|vw_)']
exclude = ['re:_bak$']

[snapshots]
source = '_snap/before'
target = '_snap/after'

[database.source]
connection_env = 'TSQL_SOURCE_CONNECTION'

[database.target]
connection_env = 'TSQL_TARGET_CONNECTION'

[generation]
on_generation_error = 'error' # error | warn

[generation.templates.alter_column]
sql = 'templates/alter_column.sql.j2'

[generation.templates.alter_procedure]
message = 'templates/alter_procedure.message.j2'
```

- Apply object patterns identically to both snapshot inputs. Excludes win. Apply the selection at the owning-object level, so table columns and constraints are not mistaken for independently missing objects. No includes means all objects in scope. This config governs schema authoring, not the existing data-sync table policies.
- For `migrate new`, an explicit CLI snapshot pair wins over the config pair; either pair must be complete. No pair keeps the existing blank scaffold workflow. Provide an explicit `--blank` path for projects with configured snapshots. Config-relative paths are rooted at the project, not the caller's working directory.
- Generation is offline; a missing snapshot is an error, never a trigger to connect. Add an explicit schema-only capture operation, `migrate snapshot --from <source|target> --as <source|target>`, using the corresponding connection profile and configured snapshot destination. Apply the same selection and refuse a nonempty destination. Capture may read from either profile into either snapshot role: snapshot `source` is the **before** state and snapshot `target` is the **after** state, not the identities of the two database connections. For example, to bring a deployment DB in line with a reference DB, capture the deployment into `source` and the reference into `target`. Command and TUI previews show the resolved direction.
- Project migration execution and DB history use `[database.target]` when configured; preserve the legacy environment fallback for existing projects with no target profile. A configured profile with missing or invalid credentials fails rather than falling back to another database. TOML stores environment variable names, not credentials. Reports, logs, TUI, and errors use redacted database labels and never print connection strings or passwords.
- `migrate init` scaffolds a README and commented config examples. Explain input direction, capture, selectors, warn/error behavior, editing and publishing drafts, forward/revert semantics, templates, history, and credentials. Initialization must not overwrite an existing README, including when `--force` is used for config.

## 3. Scan, write artifacts, then render SQL

```mermaid
flowchart LR
    A[Before and after snapshots] --> B[Scoped typed diff]
    B --> C[Write full report and annotation-only draft]
    C --> D[Render and validate SQL]
    D -->|Complete up section| E[Publish migration]
    D -->|Unresolved up changes or validation failure| F[Keep non-runnable draft]
    E --> G[Record generation outcome]
    F --> G
```

### Diff and artifacts

1. Validate paths, selectors, and compatible snapshot formats before scanning. Keep the existing fail-closed behavior for unreadable selected input: an unreadable object is not a drop. The SQL generation policy never downgrades input, credential, or filesystem errors.
2. Produce a deterministic change list with stable ids, object and parent identity, action, typed before/after details, dependency information, and routine body hunks with line numbers. Include table and column changes, constraints, indexes, types, synonyms, views, procedures, and functions when detected. Reuse existing normalization (for example, auto-generated constraint names) rather than report metadata noise. Keep a compatibility projection for callers of the legacy `diff` API.
3. Persist a human-readable report at `_diff/<version>_<slug>.schema-diff.md` and an annotation-only SQL draft at `_drafts/<version>_<slug>.draft.sql` **before** rendering any operation. Retain the complete scanned diff in both even when generation stops on the first failure. The draft uses the existing `-- migrate:up` and `-- migrate:down` markers, with stable numbered comment blocks, source/target values, and routine hunks. The `down` section identifies the inverse and reverses the order of work where appropriate. Prefix and escape diagnostic text so it cannot inject `GO`, section markers, or SQLCMD tokens into executable batches; the report retains the original evidence. For failure before a reliable diff exists, record the attempted stage and error; do not invent changes or publish SQL.
4. Render operations with dependency-aware ordering and valid SQL Server batches. Initially support straightforward column changes and module adds/changes with usable definitions; use existing safe emitters for other verified operations. Include explicit `NULL`/`NOT NULL` when rendering `ALTER COLUMN`. A change that cannot be handled safely gets a manual-work marker, never placeholder executable DDL. Keep existing behavior of the standalone `diff` command; route `migrate new` through the new authoring flow.

### Generation policy and publication

| Outcome | Command result | Files |
|---|---|---|
| Complete, validated `up` | Success | Publish SQL atomically in `migrations/`; keep the report and log. Remove the intermediate draft once publication succeeds. |
| No selected schema changes | Success; report no changes | Keep the empty diff report and log, but do not publish a version. An explicitly requested blank scaffold still creates a version. |
| Per-change failure, `error` (default) | Nonzero; stop rendering on the first failure | Keep the full report and draft, generated SQL up to the failure, and identifiers for skipped changes. No runnable migration. |
| Per-change failure, `warn` | Warn on stderr, continue independent renderable changes, exit successfully with an explicit **draft** result | Keep the full report and draft; explain failures and dependency-blocked work in comments. No runnable migration. |
| Invalid final SQL structure, publication failure, or required artifact/log write failure | Nonzero | Keep diagnostic artifacts that were successfully written; never present the run as successful. Do not publish SQL that failed validation. |

Discovery and execution ignore `_drafts/` and `_diff/`. The README shows how to complete the draft, resolve all manual `up` markers, and publish it under the standard SQL filename only after review. Validation rejects unresolved `up` markers in a published T7 file. Use atomic staged writes and never overwrite an existing version or artifact. An unfinished inverse is not a `down` migration: if any step cannot be reversed safely, put the entire inverse in comments and make rollback refuse it. A reversible schema statement is not a claim that dropped data can be recovered. An author may supply and review a complete inverse before enabling rollback.

### Templates and log

- Reuse the project's strict MiniJinja support for per-operation project-local templates. The context includes operation/direction, structured before/after values, and dialect-quoted identifiers. Paths must stay inside the project, and the final assembly still validates batches and section boundaries. Templates are trusted project code, not data from a snapshot. A SQL template replaces the default SQL for its operation; an optional message template emits a **generation** message after rendering that operation. If the project needs SQL Server `PRINT` at execution time, put it in the SQL template at a valid batch boundary. A template failure follows the generation policy; it cannot silently erase an operation.
- Store local append-only generation history as one atomically written `_generation/<run-id>.json` record per attempt, with UTC start/end, duration, version, mode and outcome, redacted source/target identifiers, relative artifact paths, counts and diagnostic summaries. This is separate from the target DB's append-only apply/rollback history. Stage success records and SQL publication so history readers can distinguish a published output from an interrupted attempt; do not claim cross-file atomicity. Label draft, failed, and successful attempts distinctly in both CLI and TUI output.

## 4. TUI project history and target-version actions

Opening a migration project displays migration files with status, local generation attempts, and separate DB execution history when accessible. Opening, refreshing, previewing, and canceling are read-only: do not create tracker or history tables. Offline, keep the local views available and show that DB state is unknown, not that every file is pending. A confirmed fresh target with no tracking tables is distinct from a network or permission failure.

| Action | Meaning |
|---|---|
| **Apply through selected version** | Apply pending versions in ascending order, through the selected version inclusive. Never skip earlier pending versions to reach it. |
| **Revert to selected version** | Undo applied versions newer than the selected version in descending order; keep the selected version applied. Offer a baseline choice to undo all applied versions. |

Use a shared planner in the migration use case, not SQL or range logic in the TUI. Preview the actual target DB and ordered files, and require explicit confirmation. Block a plan before any migration writes when the selected range cannot be proven safe, including missing files, checksum drift, duplicate tracker rows, a pending file before a later applied version in the path, or an irreversible down in the path. Do not silently reinterpret an unknown tracker as empty. Re-resolve the exact selected versions, checksums, and target at confirmation. Under the existing execution lock, check that each version is still next in the confirmed direction and that the tracker has only changed by the steps this run committed. If concurrent changes invalidate the path, stop without selecting replacement versions. Keep the existing per-migration transaction guarantees; a range is not atomic. After a failure show the committed prefix, failed entry, and remaining work, then refresh status. Existing bulk CLI `up` and `down --steps` usages remain available.

## 5. Database provider boundary

Keep `DbSession` as the low-level query/transaction contract. Add a narrow provider trait at the live-use-case boundary for resolved connection roles, catalog/description capture (including view fields), and optional consistent snapshot lifecycle. Implement it first with the existing SQL Server driver and catalog behavior. Place SQL Server-only catalog and snapshot code behind that implementation; keep command orchestration, snapshot file writing, and diff/report generation independent of TDS. A fake provider exercises input selection and capture without a live DB. Make unsupported engine and capability errors explicit. Do not abstract T-SQL by renaming it: module batches, tracker SQL, application locks, and data staging remain explicitly SQL Server-specific in T7.

## Acceptance and non-goals

- Test CLI and TUI selector parity, the full-export default, invalid regex and empty-result behavior, table/index ownership, consistent object/data artifacts, overlapping or mismatched snapshot scope, and old snapshot compatibility.
- Test live-output metadata against a disposable SQL Server and test offline fallback without one: `SELECT *`, aliases, joins, nested views, computed fields, type and nullability, inaccessible metadata, and selected views whose base-table definitions are not exported. Assert no view rows are sampled or dumped.
- Test deterministic diffs and SQL comments, procedure/function line hunks, valid batch and section boundaries, partial dependency failures under both policies, parser/runner rejection of unresolved `up` markers, irreversible rollback refusal, no duplicate publication, and redacted generation records. Test CLI pair precedence, offline no-fallback behavior, named source/target capture with a fake provider, and preservation of an existing README. Cover lock races and interrupted runs with existing fake-session patterns and a disposable live server where needed.
- Test TUI project open and preview with zero writes, offline and permission/error states, ascending apply and descending revert, confirmation cancellation, target drift and checksum refusal, refresh after success/partial failure, and recorded versus live history.
- Use the FMS pair as an opt-in, read-only smoke input with outputs in a temporary project. Use small synthetic checked-in fixtures for repeatable CI and a disposable database for execution tests; never apply to SIT or UAT as part of acceptance.
- Out of scope: actual PostgreSQL support, cross-engine migration, view-row exports, automatic refresh of view metadata, automatic recovery of dropped data, and an all-or-nothing transaction spanning a version range.
